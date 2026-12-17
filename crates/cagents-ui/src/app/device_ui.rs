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
mod tests {
    use super::*;
    use crate::agent::Provider;
    use crate::workspace_model::{
        ModelProject,
        delta::{EditEffects, EditReceipt},
    };
    use iced::advanced::widget::{Operation as WidgetOperation, operation};
    use iced::runtime::{UserInterface, user_interface::Cache};
    use workspace_model_sync::{ModelRequest, ModelUpdate, test_server};

    #[derive(Default)]
    struct MountedFileList {
        offset: Option<f32>,
        bounds: Option<iced::Rectangle>,
        focus: Option<widget::Id>,
    }

    impl WidgetOperation for MountedFileList {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn WidgetOperation)) {
            visit(self);
        }

        fn scrollable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            _content: iced::Rectangle,
            translation: iced::Vector,
            _state: &mut dyn operation::Scrollable,
        ) {
            if id == Some(&widget::Id::new(FILE_LIST_SCROLL)) {
                self.offset = Some(translation.y);
                self.bounds = Some(bounds);
            }
        }

        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            _bounds: iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if state.is_focused() {
                self.focus = id.cloned();
            }
        }
    }

    fn file_list_entries() -> Vec<crate::device_service::Entry> {
        (0..1_000)
            .map(|index| crate::device_service::Entry {
                name: format!("file-{index}.txt"),
                directory: false,
                symlink: false,
            })
            .collect()
    }

    #[test]
    fn device_file_window_projects_only_nearby_rows_and_clamps_after_reload() {
        let view = 10.0 * FILE_ROWS.pitch();
        let mut list = FileList::default();
        list.scroll.reported(0.0, view);
        assert_eq!(list.built(0), 0..0);
        assert_eq!(list.built(20_000), 0..20);

        // A partially visible first row at a deep offset, with one viewport
        // of overscan on each side.
        list.scroll.reported(FILE_ROWS.top(12_000) + 1.0, view);
        assert_eq!(list.built(20_000), 11_990..12_021);
        assert_eq!(list.built(30), 9..30);
        assert_eq!(list.built(3), 0..3);

        list.scroll.reported(FILE_ROWS.top(20_000), view);
        assert_eq!(list.built(20_000), 19_979..20_000);

        list.scroll.reported(FILE_ROWS.top(20_000), 132.0);
        assert_eq!(
            list.built(15),
            0..15,
            "the list may now fit a taller viewport"
        );
    }

    #[test]
    fn keyboard_rows_keep_the_focused_row_its_neighbors_and_the_end_stops() {
        let list = FileList {
            focus_stops: vec![1, 4, 8, 12, 15],
            ..FileList::default()
        };
        assert_eq!(list.keyboard_rows(false).collect::<Vec<_>>(), [1, 15]);
        list.focused.set(Some(8));
        assert_eq!(
            list.keyboard_rows(false).collect::<Vec<_>>(),
            [1, 15, 4, 8, 12]
        );
        assert_eq!(list.keyboard_rows(true).collect::<Vec<_>>(), [8]);
        // Reload can leave focus on a row that is no longer a Tab stop.
        list.focused.set(Some(9));
        assert_eq!(
            list.keyboard_rows(false).collect::<Vec<_>>(),
            [1, 15, 8, 9, 12]
        );
    }

    #[test]
    fn tab_from_a_wheel_scrolled_file_focuses_the_next_file_in_directory_order() {
        use iced::{Event, advanced::clipboard, mouse};
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.device_ui
            .replace_file_entries("/remote/docs".into(), file_list_entries());
        let size = iced::Size::new(1200.0, 850.0);
        let mut renderer = super::super::tests::headless_renderer();
        let mut ui = UserInterface::build(
            app.device_file_list(false),
            size,
            Cache::new(),
            &mut renderer,
        );
        let original = entry_id("file-3.txt");
        ui.operate(
            &renderer,
            &mut operation::focusable::focus(original.clone()),
        );
        let mut mounted = MountedFileList::default();
        ui.operate(&renderer, &mut mounted);
        assert_eq!(mounted.focus, Some(original.clone()));
        let mut messages = Vec::new();
        // Drawn first, as the list always is before the wheel reaches it.
        ui.update(
            &[
                Event::Window(iced::window::Event::RedrawRequested(
                    iced::time::Instant::now(),
                )),
                Event::Mouse(mouse::Event::WheelScrolled {
                    delta: mouse::ScrollDelta::Pixels {
                        x: 0.0,
                        y: -FILE_ROWS.top(300),
                    },
                }),
            ],
            mouse::Cursor::Available(mounted.bounds.unwrap().center()),
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        let cache = ui.into_cache();
        let [
            ..,
            Message::Device(Action::FilesScrolled { offset, height }),
        ] = messages.as_slice()
        else {
            panic!("wheel scroll must report the list viewport");
        };
        drop(app.update_device(Action::FilesScrolled {
            offset: *offset,
            height: *height,
        }));
        assert!(
            !app.device_ui
                .file_list
                .built(app.device_ui.entries.len())
                .contains(&3)
        );
        let mut ui = UserInterface::build(app.device_file_list(false), size, cache, &mut renderer);
        let mut after_wheel = MountedFileList::default();
        ui.operate(&renderer, &mut after_wheel);
        assert_eq!(after_wheel.focus, Some(original));
        assert_eq!(after_wheel.offset, Some(*offset));

        // This is the operation COSMIC runs for Tab, including its second pass.
        let mut tab: Box<dyn WidgetOperation> = Box::new(operation::focusable::focus_next());
        loop {
            ui.operate(&renderer, tab.as_mut());
            match tab.finish() {
                operation::Outcome::Chain(next) => tab = next,
                _ => break,
            }
        }
        let mut after_tab = MountedFileList::default();
        ui.operate(&renderer, &mut after_tab);
        assert_eq!(after_tab.focus, Some(entry_id("file-4.txt")));
    }

    #[test]
    fn directory_reload_keeps_the_mounted_scroll_position_and_focus() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let path = "/remote/docs";
        let entries = file_list_entries();
        app.device_ui.open = true;
        app.device_ui.path = path.into();
        app.device_ui
            .replace_file_entries(path.into(), entries.clone());
        let offset = FILE_ROWS.top(403);
        let focus = entry_id("file-407.txt");
        drop(app.update_device(Action::FilesScrolled {
            offset,
            height: 680.0,
        }));

        let size = iced::Size::new(1200.0, 850.0);
        let mut renderer = super::super::tests::headless_renderer();
        let mut ui = UserInterface::build(
            app.device_dialog_layout(size),
            size,
            Cache::new(),
            &mut renderer,
        );
        ui.operate(
            &renderer,
            &mut operation::scrollable::scroll_to(
                widget::Id::new(FILE_LIST_SCROLL),
                iced::widget::scrollable::AbsoluteOffset {
                    x: None,
                    y: Some(offset),
                },
            ),
        );
        ui.operate(&renderer, &mut operation::focusable::focus(focus.clone()));
        let cache = ui.into_cache();

        drop(app.update_device(Action::Browse));
        assert!(app.device_ui.busy);
        let mut ui =
            UserInterface::build(app.device_dialog_layout(size), size, cache, &mut renderer);
        let mut during = MountedFileList::default();
        ui.operate(&renderer, &mut during);
        assert_eq!(during.offset, Some(offset));
        assert_eq!(during.focus.as_ref(), Some(&focus));
        let cache = ui.into_cache();

        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Directory {
                path: path.into(),
                entries,
            }),
        }));
        assert!(!app.device_ui.busy);
        let mut ui =
            UserInterface::build(app.device_dialog_layout(size), size, cache, &mut renderer);
        let mut after = MountedFileList::default();
        ui.operate(&renderer, &mut after);
        assert_eq!(after.offset, Some(offset));
        assert_eq!(after.focus, Some(focus));
    }

    fn publish_device_project_result(
        app: &mut Cagents,
        request: ModelRequest,
        effects: EditEffects,
    ) {
        let receipt = EditReceipt {
            identity: app.workspace_model.identity,
            sequence: app.workspace_model.sequence + 1,
            effects,
        };
        let updates = test_server::publish_updates(request, receipt, Vec::new());
        assert!(matches!(
            updates.as_slice(),
            [
                ModelUpdate::Committed { .. } | ModelUpdate::ReopenCommitted { .. },
                ModelUpdate::DeviceProjectPicked { .. }
            ]
        ));
        for update in updates {
            drop(app.update(Message::WorkspaceModelObserved(Box::new(update))));
        }
    }

    fn accept_device_project_pick(app: &mut Cagents, request: ModelRequest) {
        let pick = request
            .device_project_pick
            .as_ref()
            .expect("selected project");
        let row = ModelProject {
            repository: pick.repository.clone(),
            name: "Test project".into(),
            kind: ProjectKind::Git,
            ordinal: 1,
        };
        publish_device_project_result(
            app,
            request,
            EditEffects {
                projects: vec![row],
                ..Default::default()
            },
        );
    }

    #[test]
    fn an_unsaved_automation_blocks_switching_but_can_open_another_window() {
        use crate::automation_ui::{Action as AutomationAction, Field};

        let mut app = super::super::tests::context_inspector_test_app(false);
        app.device_ui.devices = vec!["fixture-device".into()];
        app.automation_ui.update(AutomationAction::New);
        app.automation_ui.update(AutomationAction::Field(
            Field::Name,
            "Unsaved automation".into(),
        ));

        // Keep the task lazy. These tests replay the destination response
        // without launching a device or touching this user's placement file.
        drop(app.update(Message::Device(Action::Device(0))));
        assert!(app.automation_ui.draft_dirty());
        assert!(!app.device_ui.busy());
        assert!(app.device_ui.switching.is_none());
        assert!(app.notices.recent().any(|entry| {
            entry
                .notice
                .details
                .as_deref()
                .is_some_and(|detail| detail.contains("automation has unsaved changes"))
        }));

        drop(app.update(Message::Device(Action::OpenDeviceWindow(0))));
        assert!(app.device_ui.busy());
        drop(app.update(Message::Device(Action::DeviceOpened {
            device: "fixture-device".into(),
            result: Ok(None),
            replace: false,
            source_token: None,
        })));
        assert!(app.automation_ui.draft_dirty());
        assert!(app.exit.is_none());
    }

    #[test]
    fn an_edit_during_switch_keeps_the_source_open_until_finish_uses_the_same_window() {
        use super::super::tests::{editing_repository_app, repository_runtime};

        let (mut app, card) = editing_repository_app();
        let (mut editor, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "");
        editor.set_auto_save(false);
        app.cards
            .insert(card, CardRuntime::Repository(Box::new(editor)));
        let window = window::Id::unique();
        app.core.set_main_window_id(Some(window));
        app.device_ui.devices = vec!["fixture-device".into()];
        let (window_name, opened) = OpenedSwitch::target("fixture-device", None);
        let slot = opened.slot.clone();
        assert_eq!(
            slot,
            crate::device::scoped_window_slot("fixture-device", &window_name)
        );
        assert!(opened.origin.is_none());
        let ready = Action::DeviceOpened {
            device: "fixture-device".into(),
            result: Ok(Some(opened)),
            replace: true,
            source_token: None,
        };

        drop(app.update(Message::Device(Action::Device(0))));
        assert_eq!(app.device_ui.switching.as_deref(), Some("fixture-device"));
        assert!(app.device_ui.busy());
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card,
                action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
            })),
        );

        drop(app.update(Message::Device(ready)));
        assert!(app.exit.is_none());
        assert_eq!(app.core.main_window_id(), Some(window));
        assert_eq!(
            repository_runtime(&app, card).editor_text().as_deref(),
            Some("x")
        );
        assert!(repository_runtime(&app, card).is_dirty());
        assert!(app.device_ui.switching.is_none());
        assert!(!app.device_ui.busy());
        assert_eq!(app.device_ui.ready_switch.as_ref().unwrap().slot, slot);
        assert!(
            app.notices
                .recent()
                .any(|entry| entry.notice.message == "Opened fixture-device in a separate window")
        );

        // Selecting the same device again consults the retained switch.
        drop(app.update(Message::Device(Action::Device(0))));
        assert!(!app.device_ui.busy());
        assert!(app.exit.is_none());
        app.chrome_ui.close_popup(chrome_ui::Popup::Notices);

        drop(app.update(Message::Repository(RepositoryAction::DiscardEdits { card })));
        drop(app.update(Message::Device(Action::Device(0))));
        assert!(app.device_ui.busy());
        assert!(app.device_ui.switching.is_none(), "no second device launch");
        assert_eq!(app.device_ui.ready_switch.as_ref().unwrap().slot, slot);
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card,
                action: text_editor::Action::Edit(text_editor::Edit::Insert('y')),
            })),
        );
        drop(
            app.update(Message::Device(Action::SwitchDestinationChecked {
                slot: slot.clone(),
                result: Ok(true),
                source_token: None,
            })),
        );
        assert!(app.exit.is_none());
        assert!(repository_runtime(&app, card).is_dirty());

        drop(app.update(Message::Repository(RepositoryAction::DiscardEdits { card })));
        drop(app.update(Message::Device(Action::FinishSwitch)));
        drop(
            app.update(Message::Device(Action::SwitchDestinationChecked {
                slot,
                result: Ok(true),
                source_token: None,
            })),
        );
        assert!(app.exit.is_some());
        assert!(app.core.main_window_id().is_none());
    }

    #[test]
    fn finishing_with_a_closed_destination_preserves_the_source() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let window = window::Id::unique();
        app.core.set_main_window_id(Some(window));
        let (_, opened) = OpenedSwitch::target("fixture-device", Some("primary".into()));
        let slot = opened.slot.clone();
        app.device_ui.ready_switch = Some(opened);

        drop(app.update(Message::Device(Action::FinishSwitch)));
        drop(
            app.update(Message::Device(Action::SwitchDestinationChecked {
                slot,
                result: Ok(false),
                source_token: None,
            })),
        );

        assert_eq!(app.core.main_window_id(), Some(window));
        assert!(app.device_ui.ready_switch.is_none());
        assert!(!app.device_ui.busy());
        assert!(app.notices.recent().any(|entry| {
            entry
                .notice
                .message
                .contains("window on fixture-device closed")
        }));
    }

    #[test]
    fn refused_branch_worktree_creation_refocuses_the_preserved_draft() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let main = PathBuf::from("/device/demo");
        let source = WorktreeSource {
            project_id: ProjectId::new(),
            repository: main.join(".git"),
            main: main.clone(),
            base: "feature".into(),
            branch: "topic/derived".into(),
            folder: "custom-folder".into(),
            recreates: None,
        };
        let request = Operation::Git {
            root: main,
            operation: GitOperation::CreateWorktreeFromBranch {
                repository: source.repository.clone(),
                name: source.folder.clone(),
                branch: source.branch.clone(),
                base: source.base.clone(),
            },
        };
        app.device_ui.open = true;
        app.device_ui.busy = true;
        app.device_ui.generation = 1;
        app.device_ui.pending = Some(request);
        app.device_ui.worktree_source = Some(source);

        let refusal = "The starting branch no longer exists.";
        let focus = app.update_device(Action::Loaded {
            generation: 1,
            result: Err(refusal.into()),
        });

        let draft = app.device_ui.worktree_source.as_ref().unwrap();
        assert!(app.device_ui.open);
        assert!(!app.device_ui.busy);
        assert_eq!(app.device_ui.notice.as_deref(), Some(refusal));
        assert_eq!(draft.branch, "topic/derived");
        assert_eq!(draft.folder, "custom-folder");
        assert_eq!(
            super::super::tests::focused_element(app.device_dialog(), focus),
            Some(widget::Id::new(WORKTREE_BRANCH_ID)),
        );
    }

    #[test]
    fn a_device_ssh_cannot_reach_is_reported_without_asking_it_more() {
        let reason = "build-host could not be reached over SSH: connect to host build-host port 22: Connection timed out. Check that `ssh build-host` connects without asking for a password, then try again.";
        // Each question would wait out another SSH connection timeout.
        let failure = diagnose_with("build-host", Some(reason), None, |arguments| {
            panic!("asked the device again: {arguments:?}")
        });
        assert!(matches!(failure, OpenFailure::Other(message) if message == reason));
        // Nor is one SSH reached that then said nothing (#4486).
        let slow = "build-host was reached over SSH, but its cagents daemon did not answer within 30 seconds. It may be busy or stuck: try again, or check it with `ssh build-host cagents daemon status`.";
        let failure = diagnose_with("build-host", Some(slow), None, |arguments| {
            panic!("asked the device again: {arguments:?}")
        });
        assert!(matches!(failure, OpenFailure::Other(message) if message == slow));
        // Any other failure is still looked into.
        let asked = std::cell::Cell::new(0);
        let _ = diagnose_with("build-host", Some("the daemon stopped"), None, |_| {
            asked.set(asked.get() + 1);
            Ok((false, String::new()))
        });
        assert_eq!(asked.get(), 2);
    }

    #[test]
    fn a_peer_reachability_failure_skips_update_and_status_probes() {
        let output =
            r#"{"ok":false,"error":{"kind":"device_unreachable","message":"Peer is offline."}}"#;
        let reason = device_update_ui::error_message(output);
        let reachability = device_update_ui::reachability(output);
        let failure = diagnose_with("office", reason.as_deref(), reachability, |arguments| {
            panic!("asked the offline peer again: {arguments:?}")
        });
        assert!(matches!(failure, OpenFailure::Other(message) if message == "Peer is offline."));
    }

    #[test]
    fn a_failed_command_is_read_from_the_json_it_wrote_to_stderr() {
        let refusal = r#"{"ok":false,"error":{"kind":"device_incompatible","message":"old runs an older cagents","details":{"device":"old","expected":210,"protocol":208}}}"#;
        let stderr = format!("2026-11-26 WARN reconnecting\n{refusal}\n");
        let printed = json_result(false, b"", stderr.as_bytes());
        // A device that is older says so, so the window offers the update.
        assert_eq!(device_update_ui::mismatch(&printed), Some(208));
        assert_eq!(
            device_update_ui::error_message(&printed).as_deref(),
            Some("old runs an older cagents")
        );
        assert_eq!(
            json_result(true, b"{\"ok\":true}\n", b"noise"),
            "{\"ok\":true}\n"
        );
        assert_eq!(json_result(false, b"", b"ssh: no route\n"), "");
    }

    #[test]
    fn devices_menu_and_keyboard_chat_picker_transfer_keyboard_ownership() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.settings.show_status_bar = true;
        app.core.set_keyboard_nav(true);
        drop(app.new_native_chat(Provider::Codex, Some(PathBuf::from("/unused"))));
        drop(app.update(Message::RunCommand(
            workspace_widget::GlobalShortcut::ChatPermissions,
        )));
        assert!(app.chat_picker_owns_keyboard());
        assert!(!app.core.keyboard_nav());
        drop(app.update(Message::Device(Action::Menu(true))));
        assert!(app.device_menu_open());
        assert!(!app.chat_picker_owns_keyboard());
        // Its Tab walks the chooser alone, which may be a surface of its
        // own that the window's traversal would run on from.
        assert!(!app.core.keyboard_nav(), "Devices owns Tab");
        // Its keyboard is its own: a shortcut waits for it to close, as a
        // press in the window beyond it closes it.
        drop(app.update(Message::RunCommand(
            workspace_widget::GlobalShortcut::ChatPermissions,
        )));
        assert!(app.device_menu_open());
        assert!(!app.chat_picker_owns_keyboard());
        drop(app.update(Message::ChromeUi(chrome_ui::Action::Close)));
        assert!(!app.device_menu_open());
        assert!(app.core.keyboard_nav(), "the reader's traversal is back");
        drop(app.update(Message::RunCommand(
            workspace_widget::GlobalShortcut::ChatPermissions,
        )));
        assert!(app.chat_picker_owns_keyboard());
        assert!(!app.core.keyboard_nav());
    }

    // ProjectDirs uses the isolated XDG config directory on Linux.
    #[cfg(target_os = "linux")]
    #[test]
    fn saved_device_reload_failure_keeps_selection_and_allows_retry() {
        const CHILD: &str = "CAGENTS_TEST_DEVICE_RELOAD_CONFIG";
        if std::env::var_os(CHILD).is_none() {
            let directory = tempfile::tempdir().unwrap();
            let config = directory.path().join("config");
            std::fs::create_dir(&config).unwrap();
            std::fs::write(config.join(".device-reload-fixture"), []).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "app::device_ui::tests::saved_device_reload_failure_keeps_selection_and_allows_retry",
                    "--nocapture",
                ])
                .env(CHILD, &config)
                .env("XDG_CONFIG_HOME", &config)
                .env("XDG_DATA_HOME", directory.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }

        let path = crate::device::configuration_path().unwrap();
        let config = PathBuf::from(std::env::var_os(CHILD).unwrap());
        assert!(
            path.starts_with(&config) && config.join(".device-reload-fixture").is_file(),
            "test requires a private device registry"
        );
        let device = crate::device::Device {
            name: "test-workstation".into(),
            host: "fixture-host".into(),
            executable: "cagents".into(),
        };
        crate::device::save(device.clone()).unwrap();
        crate::device::select(Some(&device.name)).unwrap();

        let mut app = super::super::tests::context_inspector_test_app(false);
        app.device_ui.set_devices(vec![device.clone()]);
        let before = app.device_ui.devices.clone();
        drop(app.update(Message::Device(Action::Configure)));
        drop(app.update(Message::Device(Action::ConfigName("new-device".into()))));
        app.device_ui.busy = true;

        std::fs::write(path, b"incomplete JSON").unwrap();
        drop(app.update(Message::Device(Action::ConfigSaved(Ok(())))));

        assert!(!app.device_ui.busy);
        assert!(app.device_ui.open && app.device_ui.configure);
        assert_eq!(app.device_ui.devices, before);
        assert_eq!(crate::device::selected().unwrap().name, device.name);
        assert_eq!(app.device_ui.config_name, "new-device");
        assert!(
            app.device_ui
                .notice
                .as_deref()
                .unwrap()
                .starts_with("Saved, but the device list could not be read:")
        );
    }

    /// A device window's Files lists the device's checkout with its Git
    /// status, keeps it current on the device timer, and opens its rows on
    /// the device rather than on this computer.
    #[test]
    fn a_device_windows_files_lists_the_checkout_and_opens_rows_in_device_panes() {
        use super::super::context_sections::{Action as ContextAction, WorkspaceView};
        use crate::repository::{ChangeArea, ChangeKind, ChangedPath, RepoPath, WorkingFiles};

        const CHILD: &str = "CAGENTS_TEST_DEVICE_FILES";
        const TEST: &str = "app::device_ui::tests::a_device_windows_files_lists_the_checkout_and_opens_rows_in_device_panes";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .env("XDG_STATE_HOME", root.path().join("state"))
                .env("XDG_CACHE_HOME", root.path().join("cache"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        crate::device::save(crate::device::Device {
            name: "files-test".into(),
            host: "fixture-device".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        crate::device::select(Some("files-test")).unwrap();

        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        app.sidebar_model = sidebar::test_support::panel_model();
        app.sidebar_model.device = Some("files-test".into());
        app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
        app.open_pane_inspector_now(card);
        let generation = app.refresh_ui.source_generation;
        drop(app.handle_context_section(ContextAction::Show(WorkspaceView::Files)));
        assert_eq!(app.workspace_view_shown(), Some(WorkspaceView::Files));
        assert_eq!(
            app.refresh_ui.source_generation,
            generation.wrapping_add(1),
            "showing Files asks the device for its checkout"
        );
        let key = app
            .sidebar_model
            .source_control
            .as_ref()
            .unwrap()
            .key
            .clone();
        let path = |path: &str| RepoPath::parse(path).unwrap();
        let snapshot = RepositorySnapshot {
            status: StatusSnapshot {
                entries: vec![ChangedPath {
                    path: path("src/main.rs"),
                    old_path: None,
                    area: ChangeArea::Unstaged,
                    kind: ChangeKind::Modified,
                    conflict: None,
                    submodule: false,
                    added_lines: None,
                    removed_lines: None,
                    index_oid: None,
                    link: Some(false),
                }],
                ..StatusSnapshot::default()
            },
            files: WorkingFiles {
                paths: vec![path("README.md"), path("src/main.rs")],
                tracked_count: 2,
                ..WorkingFiles::default()
            },
            remotes: Vec::new(),
            local_refs: Vec::new(),
            remote_refs: Vec::new(),
            remote_heads: Vec::new(),
            operation: None,
        };
        let read = source_control_ui::source_control_read(
            key.clone(),
            None,
            snapshot,
            Some(crate::repository::SnapshotDigest::fixture(1)),
            FileTree::Built,
        );
        let request = app.refresh_ui.source_generation;
        drop(app.source_control_loaded(key.clone(), request, Ok(read)));
        let source = app.sidebar_model.source_control.as_ref().unwrap();
        assert!(source.files_built());
        assert!(
            source
                .files
                .iter()
                .any(|row| row.path == path("src/main.rs")),
            "the device's files are listed"
        );
        assert!(
            app.refresh_ui.source_reload.due().is_some(),
            "with no watcher on the device, shown Files are read again on a timer"
        );

        // A file opens in a pane that reads it on the device, at the
        // device's path, rather than in the Device files dialog.
        drop(app.update(Message::Sidebar(SidebarAction::OpenFile {
            key: key.clone(),
            path: path("src/main.rs"),
        })));
        assert!(!app.device_ui.open);
        let pending = app
            .pending_panel_open
            .as_ref()
            .expect("the file opens in a pane");
        assert_eq!(pending.path, Path::new("src/main.rs"));
        assert!(
            matches!(
                app.cards.get(&pending.card),
                Some(CardRuntime::Repository(runtime))
                    if runtime.files_on_device()
                        && runtime.descriptor.worktree == key.canonical_path
            ),
            "the pane reads the device's checkout"
        );
        // Its save takes nothing into this computer's crash recovery: device
        // paths aren't counted, so however many there are, the save starts.
        let card = pending.card;
        let others = (0..300)
            .map(|index| {
                let runtime = RepositoryRuntime::new_directory(RepositoryView {
                    project: key.project_id,
                    repository: format!("/remote/other-{index}").into(),
                    worktree: format!("/remote/other-{index}").into(),
                    selected_file: None,
                });
                let other = CardId::new();
                app.cards
                    .insert(other, CardRuntime::Repository(Box::new(runtime)));
                other
            })
            .collect::<Vec<_>>();
        app.status = None;
        assert!(app.prepare_editor_save(card));
        assert!(app.status.is_none(), "{:?}", app.status);
        for other in others {
            app.cards.remove(&other);
        }
        let settle = |app: &mut Cagents| {
            app.device_ui.busy = false;
            app.device_ui.pending = None;
            app.device_ui.open = false;
        };
        settle(&mut app);

        // This computer's file manager can't reach it; the device's browser
        // shows the file's folder, or the folder itself.
        for (row, folder) in [("src/main.rs", "src"), ("src", "src"), ("README.md", "")] {
            settle(&mut app);
            app.device_ui.path.clear();
            drop(app.update(Message::Sidebar(SidebarAction::FileCommand {
                key: key.clone(),
                path: path(row),
                command: sidebar::FileCommand::RevealInFileManager,
            })));
            assert!(app.device_ui.open, "{row}");
            assert_eq!(app.device_ui.panel, Panel::Files);
            assert_eq!(
                PathBuf::from(&app.device_ui.path),
                key.canonical_path.join(folder),
                "{row}"
            );
        }
        settle(&mut app);

        // An external editor would open this computer's path.
        app.status = None;
        drop(
            app.update(Message::Sidebar(SidebarAction::OpenFileInEditor {
                key: key.clone(),
                path: path("src/main.rs"),
                editor_id: "code".into(),
            })),
        );
        assert!(!app.device_ui.open);
        assert!(app.status.is_some());

        // A folder project on the device is listed through the device too,
        // and a poll that finds it as it was leaves the rows alone.
        let folder = ProjectId::new();
        *app.sidebar_model.projects = vec![
            SidebarProject::new(
                folder,
                RepositoryId::new(),
                "Notes".into(),
                "/srv/notes".into(),
                Vec::new(),
                Vec::new(),
            )
            .with_kind(ProjectKind::Folder),
        ];
        app.active_workspace = Some("/srv/notes".into());
        drop(app.rebind_source_control());
        let source = app.sidebar_model.source_control.as_ref().unwrap();
        assert_eq!(source.key.canonical_path, Path::new("/srv/notes"));
        assert!(
            app.refresh_ui.source_cancel.is_some(),
            "the device is asked"
        );
        let key = source.key.clone();
        let listing = || {
            Ok(repository_widget::FileMatches::listing(vec![
                repository_widget::RepositoryFile {
                    path: "docs".into(),
                    directory: true,
                    ..Default::default()
                },
                repository_widget::RepositoryFile {
                    path: "todo.md".into(),
                    ..Default::default()
                },
            ]))
        };
        // What the worker answers for the panel the window shows.
        let land = |app: &mut Cagents| {
            let previous = app
                .sidebar_model
                .source_control
                .as_ref()
                .and_then(|source| source.folder_listing().cloned());
            let result = source_control_ui::folder_read(
                key.clone(),
                previous.as_deref(),
                String::new(),
                listing(),
            );
            drop(app.update(Message::DirectoryFilesLoaded {
                key: key.clone(),
                request: app.refresh_ui.source_generation,
                result,
            }));
        };
        land(&mut app);
        let listed = app.sidebar_model.source_control.clone().unwrap();
        assert!(listed.files.iter().any(|row| row.path == path("todo.md")));
        app.refresh_ui.focused = false;
        for _ in 0..2 {
            let due = app.refresh_ui.source_reload.due().unwrap();
            drop(app.update_refresh(super::super::refresh_ui::Action::SourceReload(due)));
            assert!(
                app.refresh_ui.source_cancel.is_some(),
                "the poll reads it again"
            );
            land(&mut app);
            assert_eq!(app.sidebar_model.source_control.as_ref(), Some(&listed));
        }
        assert!(
            app.refresh_ui.source_reload.due().unwrap() > Instant::now() + Duration::from_secs(20),
            "an unchanged folder is polled less often"
        );

        // Typing in the filter searches the device once the typing pauses,
        // and nothing is asked of it per keystroke.
        drop(
            app.update(Message::Sidebar(SidebarAction::ToggleFilesFilter {
                key: key.clone(),
            })),
        );
        let mut owed = Vec::new();
        for query in ["t", "to"] {
            drop(
                app.update(Message::Sidebar(SidebarAction::FilesQueryChanged {
                    key: key.clone(),
                    query: query.into(),
                })),
            );
            assert!(app.refresh_ui.source_cancel.is_none(), "{query}");
            owed.push(app.refresh_ui.source_reload.due().unwrap());
        }
        assert!(owed[1] >= owed[0], "a keystroke puts the search off");
        assert!(owed[1] < Instant::now() + Duration::from_secs(1));
        assert_eq!(
            app.sidebar_model
                .source_control
                .as_ref()
                .unwrap()
                .progress_label(),
            Some("Refreshing…"),
            "the panel shows it is searching"
        );
        // The superseded deadline starts nothing; the settled one searches.
        drop(app.update_refresh(super::super::refresh_ui::Action::SourceReload(owed[0])));
        assert!(app.refresh_ui.source_cancel.is_none() || owed[0] == owed[1]);
        drop(app.update_refresh(super::super::refresh_ui::Action::SourceReload(owed[1])));
        assert!(
            app.refresh_ui.source_cancel.is_some(),
            "the device is searched"
        );
        // Its results stand without polling, until the window is returned to.
        let result = source_control_ui::folder_read(key.clone(), None, "to".into(), listing());
        drop(app.update(Message::DirectoryFilesLoaded {
            key: key.clone(),
            request: app.refresh_ui.source_generation,
            result,
        }));
        assert_eq!(app.refresh_ui.source_reload.due(), None);
        app.device_source_activity(true);
        let due = app
            .refresh_ui
            .source_reload
            .due()
            .expect("returning searches again");
        drop(app.update_refresh(super::super::refresh_ui::Action::SourceReload(due)));
        assert!(app.refresh_ui.source_cancel.is_some());
        // A search that lost the device says so rather than showing no
        // matches.
        drop(app.update(Message::DirectoryFilesLoaded {
            key: key.clone(),
            request: app.refresh_ui.source_generation,
            result: Err("Lost the connection to fw16 while listing this folder.".into()),
        }));
        let failed = app.sidebar_model.source_control.as_ref().unwrap();
        assert!(matches!(
            &failed.data_state,
            sidebar::SidebarDataState::Error(error) if error.contains("Lost the connection")
        ));
    }

    /// A device folder's links to folders open in the tree, and a search
    /// lists them rather than walking through them.
    #[test]
    fn device_folder_listings_leave_out_git_and_follow_links_only_in_the_tree() {
        let entry = |name: &str, directory, symlink| crate::device_service::Entry {
            name: name.into(),
            directory,
            symlink,
        };
        let entries = || {
            vec![
                entry(".git", true, false),
                entry("docs", true, false),
                entry("linked", true, true),
                entry("notes.md", false, false),
            ]
        };
        let listed = |follow_links| {
            crate::device_folders::device_listing_files(Path::new("sub"), entries(), follow_links)
                .into_iter()
                .map(|file| (file.path, file.directory))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            listed(true),
            vec![
                (PathBuf::from("sub/docs"), true),
                (PathBuf::from("sub/linked"), true),
                (PathBuf::from("sub/notes.md"), false),
            ],
            "a link to a folder opens in the tree"
        );
        assert_eq!(
            listed(false),
            vec![
                (PathBuf::from("sub/docs"), true),
                (PathBuf::from("sub/linked"), false),
                (PathBuf::from("sub/notes.md"), false),
            ],
            "a search lists a link rather than walking through it"
        );
    }

    #[test]
    fn remote_row_navigation_and_metadata_keep_daemon_paths() {
        const CHILD: &str = "CAGENTS_TEST_REMOTE_NAVIGATION";
        const TEST: &str =
            "app::device_ui::tests::remote_row_navigation_and_metadata_keep_daemon_paths";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        crate::device::save(crate::device::Device {
            name: "navigation-test".into(),
            host: "build-host".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        crate::device::select(Some("navigation-test")).unwrap();
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(app.update(Message::GitUi(git_ui::Action::Changed)));
        drop(
            app.update(Message::ProjectUi(project_ui::Action::EditorsLoaded(Ok(
                Vec::new(),
            )))),
        );
        assert!(
            app.status.is_none(),
            "Background local completions must not warn in a device window"
        );
        let root = tempfile::tempdir().unwrap();
        let local_target = root.path().join("unrelated-local");
        std::fs::create_dir(&local_target).unwrap();
        let path = root.path().join("daemon-path");
        std::os::unix::fs::symlink(&local_target, &path).unwrap();
        let linked = root.path().join("daemon-linked");
        std::os::unix::fs::symlink(&local_target, &linked).unwrap();
        let project_id = ProjectId::new();
        // Even a metadata directory named .git need not be in the checkout.
        let repository = root.path().join("daemon-metadata/.git");
        *app.sidebar_model.projects = vec![SidebarProject::new(
            project_id,
            RepositoryId(project_id.as_uuid()),
            "Remote".into(),
            repository.clone(),
            Vec::new(),
            Vec::new(),
        )];
        let navigation = crate::device_service::Navigation {
            repository: repository.clone(),
            worktrees: vec![
                crate::device_service::NavigationWorktree {
                    path: path.clone(),
                    branch: Some("refs/heads/main".into()),
                    ..Default::default()
                },
                crate::device_service::NavigationWorktree {
                    path: linked.clone(),
                    branch: Some("refs/heads/topic".into()),
                    ..Default::default()
                },
            ],
        };
        let cached = crate::repository::stable_worktree_id(&path);
        app.sidebar_model.projects[0].worktrees = vec![SidebarWorktree::from_durable(
            cached,
            path.clone(),
            Some("main".into()),
        )];
        drop(app.update(Message::Sidebar(SidebarAction::OpenWorktree {
            project_id,
            worktree_id: cached,
            path: path.clone(),
        })));
        assert!(app.durable.channels.is_empty());
        assert!(app.durable.active_channel.is_none());
        app.sidebar_model.projects[0].worktrees.clear();
        app.status = None;

        app.repository_generations.insert(project_id, 2);
        drop(app.device_project_loaded(project_id, 1, Ok(navigation.clone())));
        assert!(
            app.sidebar_model
                .project(project_id)
                .unwrap()
                .worktrees
                .is_empty()
        );
        let mut unlocated = navigation.clone();
        unlocated.worktrees[0].path = repository.clone();
        drop(app.device_project_loaded(project_id, 2, Ok(unlocated)));
        let project = app.sidebar_model.project(project_id).unwrap();
        assert_eq!(project.worktrees.len(), 1);
        assert!(!project.is_primary_worktree(&linked));

        app.repository_generations.insert(project_id, 3);
        drop(app.device_project_loaded(project_id, 3, Ok(navigation)));
        let project = app.sidebar_model.project(project_id).unwrap();
        assert_eq!(project.folder(), path);
        assert!(project.is_primary_worktree(&path));
        assert!(!project.is_primary_worktree(&linked));
        let worktree = project.worktrees[0].id;
        let linked_id = project.worktrees[1].id;
        let main_channel = app
            .create_channel(
                project_id,
                "Existing main channel".into(),
                crate::model::ChannelTitleSource::Manual,
                None,
            )
            .unwrap();
        drop(app.update(Message::Sidebar(SidebarAction::SelectRows {
            row: sidebar::SelectionRow::Worktree(project_id, worktree),
            intent: sidebar::SelectionIntent::Navigate,
        })));
        assert!(!app.device_ui.open);
        drop(app.update(Message::Sidebar(SidebarAction::OpenWorktree {
            project_id,
            worktree_id: worktree,
            path: path.clone(),
        })));
        assert!(!app.device_ui.open);
        // Source control reads the device's Git at the daemon's path, never
        // what that path resolves to on this computer.
        assert_eq!(
            app.sidebar_model
                .source_control
                .as_ref()
                .map(|source| &source.key.canonical_path),
            Some(&path)
        );
        assert_eq!(app.active_workspace.as_deref(), Some(path.as_path()));
        assert_ne!(app.active_workspace.as_ref(), Some(&local_target));
        assert_eq!(app.durable.active_channel, Some(main_channel));
        assert_eq!(app.durable.channels.len(), 1);
        for _ in 0..2 {
            drop(app.update(Message::Sidebar(SidebarAction::OpenWorktree {
                project_id,
                worktree_id: linked_id,
                path: linked.clone(),
            })));
            assert_eq!(app.active_workspace.as_deref(), Some(linked.as_path()));
            let channel = app
                .durable
                .channels
                .iter()
                .find(|channel| Some(channel.id) == app.durable.active_channel)
                .unwrap();
            assert_eq!(channel.checkout.as_deref(), Some(linked.as_path()));
            assert_eq!(app.durable.channels.len(), 2);
        }
        drop(app.update(Message::Sidebar(SidebarAction::OpenWorktree {
            project_id,
            worktree_id: worktree,
            path,
        })));
        assert_eq!(app.durable.active_channel, Some(main_channel));
        assert_eq!(app.durable.channels.len(), 2);
        drop(app.update(Message::Sidebar(SidebarAction::ClearRowSelection)));
        assert!(!app.device_ui.open);
        // A closed project's late RPC cannot leave a global in-flight fence
        // that suppresses catalog refresh for all surviving projects.
        let closed = ProjectId::new();
        let other = ProjectId::new();
        app.sidebar_model.projects.push(SidebarProject::new(
            other,
            RepositoryId(other.as_uuid()),
            "Other remote".into(),
            "/remote/other/.git".into(),
            Vec::new(),
            Vec::new(),
        ));
        app.refresh_ui
            .projects
            .insert(closed, CancellationToken::new());
        app.repository_generations.insert(closed, 2);
        drop(app.device_project_loaded(closed, 1, Err(ReadFailure::Failed("late reply".into()))));
        app.refresh_ui.focused = true;
        assert!(
            app.refresh_ui.projects.contains_key(&closed),
            "a late result must not erase a newer remote read's fence"
        );
        // Closing retires that generation. The scheduler ignores and prunes
        // its leftover marker before it chooses a surviving project.
        app.repository_generations.remove(&closed);
        app.refresh_ui.schedule_remote_started(project_id);
        drop(app.update(Message::RefreshUi(refresh_ui::Action::Tick)));
        assert!(!app.refresh_ui.projects.contains_key(&closed));
        assert!(app.refresh_ui.projects.contains_key(&other));

        // Exercise the actual document-link entry point in the isolated remote process.
        let mut links = super::super::tests::context_inspector_test_app(false);
        let directory = PathBuf::from("/remote/chat-only-project");
        links.active_workspace = Some(directory.clone());
        drop(links.new_native_chat(Provider::Codex, Some(directory)));
        let chat = links.workspace.focused().unwrap();
        assert!(matches!(links.cards.get(&chat), Some(CardRuntime::Chat(_))));
        // A device file a link names opens in a pane that reads it on the
        // device, never in Device files.
        let device_pane = |app: &Cagents, directory: &str, file: &str| {
            app.cards.values().any(|runtime| {
                matches!(
                    runtime,
                    CardRuntime::Repository(runtime)
                        if runtime.files_on_device()
                            && runtime.descriptor.worktree == Path::new(directory)
                            && runtime.descriptor.selected_file.as_deref() == Some(Path::new(file))
                )
            })
        };
        // A link from a pane that is gone opens nothing.
        drop(links.open_document_link(Some(CardId::new()), "file:///remote/other.txt"));
        assert!(!device_pane(&links, "/remote", "other.txt"));
        drop(links.open_document_link(Some(chat), "file:///remote/other.txt"));
        assert!(device_pane(&links, "/remote", "other.txt"));
        drop(links.open_document_link(Some(chat), "src/main.rs:2:3"));
        assert!(device_pane(
            &links,
            "/remote/chat-only-project/src",
            "main.rs"
        ));
        assert!(!links.device_ui.open);
        assert!(links.device_ui.pending.is_none());

        let mut navigation = super::super::tests::context_inspector_test_app(false);
        drop(
            navigation.update(Message::Sidebar(SidebarAction::SearchChanged(
                "remote".into(),
            ))),
        );
        assert_eq!(navigation.sidebar_state.query(), "remote");
        assert!(!navigation.device_ui.open);
        drop(navigation.update(Message::Sidebar(SidebarAction::SetFilter(
            sidebar::SidebarFilter::Attention,
        ))));
        assert_eq!(
            navigation.sidebar_state.filter(),
            sidebar::SidebarFilter::Attention
        );
        assert!(!navigation.device_ui.open);
    }

    #[test]
    fn separate_git_directory_device_project_uses_main_checkout_name() {
        use crate::device_service::{Navigation, NavigationWorktree};
        use crate::workspace_model::ModelEdit;

        let main = Path::new("/device/primary");
        let linked = Path::new("/device/topic");
        for key in ["/device/git-metadata", "/device/git-metadata/.git"] {
            let repository = PathBuf::from(key);
            let mut app = super::super::tests::context_inspector_test_app(false);
            app.workspace_model.identity = uuid::Uuid::new_v4();
            let (publisher, requests) = workspace_model_sync::test_model_channel();
            app.workspace_model_tx = publisher;
            let id = ProjectId::new();
            app.sidebar_model.projects.push(SidebarProject::new(
                id,
                RepositoryId(id.as_uuid()),
                "git-metadata".into(),
                repository.clone(),
                Vec::new(),
                Vec::new(),
            ));
            let navigation = |primary: &Path| Navigation {
                repository: repository.clone(),
                worktrees: [primary, linked]
                    .map(|path| NavigationWorktree {
                        path: path.to_owned(),
                        ..Default::default()
                    })
                    .into(),
            };

            app.repository_generations.insert(id, 2);
            drop(app.device_project_loaded(id, 1, Ok(navigation(main))));
            assert_eq!(app.sidebar_model.project(id).unwrap().name, "git-metadata");
            assert!(requests.try_recv().is_err());

            let held = key.ends_with("/.git");
            if held {
                app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));
            }
            drop(app.device_project_loaded(id, 2, Ok(navigation(main))));
            let project = app.sidebar_model.project(id).unwrap();
            assert_eq!(project.name, "primary");
            assert_eq!(project.repository, repository);
            assert!(project.is_primary_worktree(main));
            if held {
                assert!(requests.try_recv().is_err());
                app.set_workspace_reopening(None);
                drop(app.resume_workspace_project_writes());
            }
            assert_eq!(
                requests.try_recv().unwrap(),
                ModelEdit::OpenProject {
                    repository: repository.clone(),
                    name: "primary".into(),
                    kind: ProjectKind::Git,
                }
            );

            app.repository_generations.insert(id, 3);
            drop(app.device_project_loaded(id, 3, Ok(navigation(main))));
            assert_eq!(app.sidebar_model.project(id).unwrap().name, "primary");
            assert!(requests.try_recv().is_err());

            let unresolved = crate::workspace_model::primary_checkout(&repository);
            drop(app.device_project_loaded(id, 3, Ok(navigation(unresolved))));
            assert_eq!(app.sidebar_model.project(id).unwrap().name, "primary");
            assert!(requests.try_recv().is_err());

            drop(app.update_device(Action::Path(linked.display().to_string())));
            drop(app.update_device(Action::OpenProject));
            drop(app.update_device(Action::Loaded {
                generation: app.device_ui.generation,
                result: Ok(Reply::Project {
                    path: linked.to_owned(),
                    key: repository.clone(),
                    kind: ProjectKind::Git,
                }),
            }));
            assert_eq!(
                requests.try_recv().unwrap(),
                ModelEdit::OpenProject {
                    repository,
                    name: "primary".into(),
                    kind: ProjectKind::Git,
                }
            );
        }
    }

    #[test]
    fn device_checkout_reads_verify_saved_paths_and_fall_back_to_the_key() {
        use crate::device_service::{Navigation, NavigationWorktree};
        let metadata = Path::new("/device/metadata");
        let main = Path::new("/device/checkout");
        let linked = Path::new("/device/linked");
        let navigation = |key: &Path, primary: &Path| Navigation {
            repository: key.to_owned(),
            worktrees: [primary, linked]
                .map(|path| NavigationWorktree {
                    path: path.to_owned(),
                    ..Default::default()
                })
                .into(),
        };
        let saved = [linked.to_owned(), main.to_owned()];
        let read_paths = std::cell::RefCell::new(Vec::new());
        let restored = run(read_device_checkouts(metadata, None, &saved, |path| {
            let result = navigation(metadata, &path);
            read_paths.borrow_mut().push(path);
            std::future::ready(Ok(result))
        }))
        .unwrap();
        assert_eq!(restored, navigation(metadata, main));
        assert_eq!(*read_paths.borrow(), [metadata, main]);

        read_paths.borrow_mut().clear();
        let legacy = run(read_device_checkouts(metadata, Some(main), &[], |path| {
            let result = navigation(&path, metadata);
            read_paths.borrow_mut().push(path);
            std::future::ready(Ok(result))
        }))
        .unwrap();
        assert_eq!(legacy, navigation(metadata, metadata));
        assert_eq!(*read_paths.borrow(), [main, metadata]);
    }

    #[test]
    fn picking_a_linked_checkout_does_not_replace_a_known_device_primary() {
        use crate::device_service::{Navigation, NavigationWorktree};
        let external = Path::new("/device/external");
        let metadata = external.join(".git");
        let linked = external.join("linked");
        let main = Path::new("/device/checkout");
        let navigation = |primary: &Path| Navigation {
            repository: metadata.clone(),
            worktrees: [primary, linked.as_path()]
                .map(|path| NavigationWorktree {
                    path: path.to_owned(),
                    ..Default::default()
                })
                .into(),
        };
        let read_paths = std::cell::RefCell::new(Vec::new());
        let result = run(read_device_checkouts(
            &metadata,
            Some(&linked),
            &[main.to_owned()],
            |path| {
                let primary = if path == linked { external } else { &path };
                let result = navigation(primary);
                read_paths.borrow_mut().push(path);
                std::future::ready(Ok(result))
            },
        ))
        .unwrap();
        assert_eq!(result, navigation(main));
        assert_eq!(*read_paths.borrow(), [linked.as_path(), main]);
    }

    #[test]
    fn opening_a_project_replaces_the_previous_directory_listing_even_on_failure() {
        for succeeds in [true, false] {
            let mut app = loaded_file();
            app.workspace_model.identity = uuid::Uuid::new_v4();
            let (publisher, requests) = super::super::workspace_model_sync::test_model_channel();
            app.workspace_model_tx = publisher;
            drop(app.update_device(Action::DiscardChanges));
            app.device_ui.entries = vec![crate::device_service::Entry {
                name: "old-file".into(),
                directory: false,
                symlink: false,
            }];
            app.device_ui.output = "old Git output".into();
            drop(app.update_device(Action::Path("/remote/other".into())));
            drop(app.update_device(Action::OpenProject));
            drop(app.update_device(Action::Path("/remote/draft".into())));
            drop(app.update_device(Action::Loaded {
                generation: app.device_ui.generation,
                result: Ok(Reply::Project {
                    path: "/remote/other".into(),
                    key: "/remote/other/.git".into(),
                    kind: ProjectKind::Git,
                }),
            }));
            let request = requests.try_recv_request().unwrap();
            assert!(matches!(
                &request.edit,
                crate::workspace_model::ModelEdit::OpenProject { repository, .. }
                    if repository == Path::new("/remote/other/.git")
            ));
            assert!(request.reopen.is_none());
            accept_device_project_pick(&mut app, request);
            assert_eq!(app.device_ui.directory, Path::new("/remote/other"));
            assert_eq!(app.device_ui.path, "/remote/draft");
            assert!(app.device_ui.file.is_none());
            assert!(app.device_ui.entries.is_empty());
            assert!(app.device_ui.output.is_empty());
            assert!(
                matches!(&app.device_ui.pending, Some(Operation::List { path })
                if path == Path::new("/remote/other"))
            );
            let result = if succeeds {
                Ok(Reply::Directory {
                    path: "/remote/other".into(),
                    entries: vec![crate::device_service::Entry {
                        name: "new-file".into(),
                        directory: false,
                        symlink: false,
                    }],
                })
            } else {
                Err("Cannot list the selected project".into())
            };
            drop(app.update_device(Action::Loaded {
                generation: app.device_ui.generation,
                result,
            }));
            assert_eq!(app.device_ui.path, "/remote/draft");
            if succeeds {
                assert_eq!(app.device_ui.entries[0].name, "new-file");
            } else {
                assert!(app.device_ui.entries.is_empty());
                assert!(
                    app.device_ui
                        .notice
                        .as_deref()
                        .unwrap()
                        .contains("Cannot list")
                );
            }
        }
    }

    #[test]
    fn browsing_while_opening_a_project_runs_after_discovery() {
        for outcome in ["opened", "not a project", "closed while discovering"] {
            let mut app = super::super::tests::context_inspector_test_app(false);
            app.workspace_model.identity = uuid::Uuid::new_v4();
            let (publisher, requests) = super::super::workspace_model_sync::test_model_channel();
            app.workspace_model_tx = publisher;
            app.device_ui.open = true;
            drop(app.update_device(Action::Path("/remote/project".into())));
            drop(app.update_device(Action::OpenProject));
            let generation = app.device_ui.generation;
            assert!(app.device_ui.can_browse());
            drop(app.update_device(Action::Path("/remote/queued".into())));
            drop(app.update_device(Action::Browse));
            assert_eq!(app.device_ui.generation, generation);

            if outcome == "closed while discovering" {
                app.workspace_model
                    .closed_projects
                    .push("/remote/project/.git".into());
            }
            let result = if outcome != "not a project" {
                Ok(Reply::Project {
                    path: "/remote/project".into(),
                    key: "/remote/project/.git".into(),
                    kind: ProjectKind::Git,
                })
            } else {
                Err("Not a project folder".into())
            };
            drop(app.update_device(Action::Loaded { generation, result }));
            if outcome == "opened" {
                let request = requests.try_recv_request().unwrap();
                assert!(matches!(
                    &request.edit,
                    crate::workspace_model::ModelEdit::OpenProject { repository, .. }
                        if repository == Path::new("/remote/project/.git")
                ));
                assert!(request.reopen.is_none());
                accept_device_project_pick(&mut app, request);
                assert_eq!(
                    app.active_workspace.as_deref(),
                    Some(Path::new("/remote/project"))
                );
            } else {
                assert!(requests.try_recv_request().is_err());
                assert!(app.active_workspace.is_none());
                let notice = if outcome == "not a project" {
                    "Not a project folder"
                } else {
                    "Could not open the project. Try opening it again."
                };
                assert_eq!(app.device_ui.notice.as_deref(), Some(notice));
            }
            assert!(
                matches!(&app.device_ui.pending, Some(Operation::List { path })
                if path == Path::new("/remote/queued"))
            );
            assert_eq!(app.device_ui.path, "/remote/queued");
            drop(app.update_device(Action::Loaded {
                generation: app.device_ui.generation,
                result: Ok(Reply::Directory {
                    path: "/remote/queued".into(),
                    entries: Vec::new(),
                }),
            }));
            assert_eq!(app.device_ui.directory, Path::new("/remote/queued"));
            assert!(!app.device_ui.busy);
        }
    }

    #[test]
    fn a_peer_close_answers_only_the_device_project_selection_it_overtook() {
        for choosing in [false, true] {
            let mut app = super::super::tests::context_inspector_test_app(false);
            let (publisher, requests) = workspace_model_sync::test_model_channel();
            app.workspace_model_tx = publisher;
            let registry = uuid::Uuid::new_v4();
            app.workspace_model.identity = registry;
            app.device_ui.open = true;
            app.device_ui.choosing = choosing;
            app.device_ui.directory = "/remote/home".into();
            app.device_ui.entries.push(crate::device_service::Entry {
                name: "old listing".into(),
                directory: false,
                symlink: false,
            });
            let open = |app: &mut Cagents, path: &str| {
                drop(app.update_device(Action::Path(path.into())));
                drop(app.update_device(Action::OpenProject));
                drop(app.update_device(Action::Loaded {
                    generation: app.device_ui.generation,
                    result: Ok(Reply::Project {
                        path: path.into(),
                        key: Path::new(path).join(".git"),
                        kind: ProjectKind::Git,
                    }),
                }));
                requests.try_recv_request().unwrap()
            };
            let original = open(&mut app, "/remote/project");
            let pick = original.device_project_pick.as_ref().unwrap().clone();
            assert!(app.device_ui.open && app.device_ui.busy);
            assert!(app.device_ui.entering.is_none());
            if !choosing {
                drop(app.update_device(Action::Path("/remote/independent".into())));
                drop(app.update_device(Action::Browse));
            }

            // The daemon sends a committed receipt, with an absent row for
            // the open overtaken by the peer. No observer notification has arrived.
            publish_device_project_result(
                &mut app,
                original,
                EditEffects {
                    removed_projects: vec![pick.repository.clone()],
                    ..Default::default()
                },
            );
            assert!(app.device_ui.open);
            assert_eq!(app.device_ui.choosing, choosing);
            assert!(app.device_ui.entering.is_none());
            assert_eq!(app.device_ui.directory, Path::new("/remote/home"));
            assert_eq!(app.device_ui.entries[0].name, "old listing");
            assert_eq!(
                app.device_ui.notice.as_deref(),
                Some("The project closed while it was opening. Open it again.")
            );
            if !choosing {
                assert!(
                    matches!(app.device_ui.pending, Some(Operation::List { ref path }) if path == Path::new("/remote/independent"))
                );
                drop(app.update_device(Action::Loaded {
                    generation: app.device_ui.generation,
                    result: Ok(Reply::Directory {
                        path: "/remote/independent".into(),
                        entries: vec![],
                    }),
                }));
                assert_eq!(app.device_ui.directory, Path::new("/remote/independent"));
            }

            let replacement = open(&mut app, "/remote/project");
            assert!(!Arc::ptr_eq(
                replacement.device_project_pick.as_ref().unwrap(),
                &pick
            ));
            drop(app.update(Message::WorkspaceModelObserved(Box::new(
                ModelUpdate::DeviceProjectPicked {
                    pick,
                    registry,
                    result: Err("Late receipt for the first selection".into()),
                },
            ))));
            assert!(app.device_ui.open && app.device_ui.busy);
            assert!(app.device_ui.notice.is_none());
            accept_device_project_pick(&mut app, replacement);
            assert_eq!(app.device_ui.directory, Path::new("/remote/project"));
            assert_eq!(app.device_ui.open, !choosing);
        }
    }

    #[test]
    fn a_device_discovery_cannot_open_its_result_in_a_replacement_registry() {
        for choosing in [false, true] {
            let mut app = super::super::tests::context_inspector_test_app(false);
            let (publisher, requests) = workspace_model_sync::test_model_channel();
            app.workspace_model_tx = publisher;
            app.workspace_model.identity = uuid::Uuid::new_v4();
            app.device_ui.open = true;
            app.device_ui.choosing = choosing;
            app.device_ui.directory = "/remote/home".into();
            drop(app.update_device(Action::Path("/remote/project".into())));
            drop(app.update_device(Action::OpenProject));
            let generation = app.device_ui.generation;

            if !choosing {
                drop(app.update_device(Action::Path("/remote/queued".into())));
                drop(app.update_device(Action::Browse));
            }
            app.workspace_model.identity = uuid::Uuid::new_v4();
            drop(app.update_device(Action::Loaded {
                generation,
                result: Ok(Reply::Project {
                    path: "/remote/project".into(),
                    key: "/remote/project/.git".into(),
                    kind: ProjectKind::Git,
                }),
            }));
            assert!(requests.try_recv_request().is_err());
            assert!(app.device_ui.open);
            assert!(app.device_ui.entering.is_none());
            assert_eq!(app.device_ui.choosing, choosing);
            assert_eq!(
                app.device_ui.notice.as_deref(),
                Some("The workspace changed. Open the project again.")
            );
            if choosing {
                assert_eq!(app.device_ui.path, "/remote/project");
                assert!(!app.device_ui.busy);
            } else {
                assert!(matches!(
                    app.device_ui.pending,
                    Some(Operation::List { ref path }) if path == Path::new("/remote/queued")
                ));
            }
        }
    }

    #[test]
    fn git_uses_the_browsed_directory_while_the_address_is_a_draft() {
        let mut app = loaded_file();
        drop(app.update_device(Action::Path("/remote/other-checkout".into())));
        drop(app.update_device(Action::Git(GitOperation::Commit {
            message: "change".into(),
        })));
        assert!(
            matches!(&app.device_ui.pending, Some(Operation::Git { root, .. })
            if root == Path::new("/remote/project"))
        );
        assert_eq!(app.device_ui.directory, Path::new("/remote/project"));
        assert_eq!(app.device_ui.content.text(), "unsaved draft");
    }

    #[test]
    fn linked_file_browses_its_parent_then_reads_and_positions_the_file() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(app.update_device(Action::OpenFile {
            path: "/remote/project/src/main.rs".into(),
            fragment: Some("L2:3".into()),
        }));
        assert!(app.device_ui.open);
        assert!(
            matches!(&app.device_ui.pending, Some(Operation::List { path })
            if path == Path::new("/remote/project/src"))
        );
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Directory {
                path: "/remote/project/src".into(),
                entries: vec![],
            }),
        }));
        assert!(
            matches!(&app.device_ui.pending, Some(Operation::Read { root, path })
            if root == Path::new("/remote/project/src") && path == Path::new("main.rs"))
        );
        assert_eq!(
            app.device_ui.linked_file.as_deref(),
            Some(Path::new("main.rs")),
            "The link keeps focus intent until its read succeeds"
        );
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Text("first\nsecond\nthird".into())),
        }));
        assert_eq!(app.device_ui.file.as_deref(), Some(Path::new("main.rs")));
        assert_eq!(
            app.device_ui.content.cursor().position,
            text_editor::Position { line: 1, column: 2 }
        );
        assert!(app.device_ui.linked_file.is_none());
        assert!(app.device_ui.linked_fragment.is_none());
        assert!(!app.device_ui.dirty());
    }

    #[test]
    fn a_refused_link_read_scrolls_the_new_directory_to_the_top() {
        use iced::futures::{FutureExt, StreamExt};
        use iced::runtime::{Action as RuntimeAction, task};

        let mut app = super::super::tests::context_inspector_test_app(false);
        app.device_ui.open = true;
        let entries = file_list_entries();
        app.device_ui
            .replace_file_entries("/remote/old".into(), entries.clone());
        let offset = FILE_ROWS.top(300);
        drop(app.update_device(Action::FilesScrolled {
            offset,
            height: 680.0,
        }));
        drop(app.update_device(Action::OpenFile {
            path: "/remote/deleting/file-0.txt".into(),
            fragment: Some("L2".into()),
        }));
        app.project_ui.begin_deleting("/remote/deleting".into());

        let mut renderer = super::super::tests::headless_renderer();
        let size = iced::Size::new(1200.0, 850.0);
        let mut ui = UserInterface::build(
            app.device_file_list(false),
            size,
            Cache::new(),
            &mut renderer,
        );
        ui.operate(
            &renderer,
            &mut operation::scrollable::scroll_to(
                widget::Id::new(FILE_LIST_SCROLL),
                iced::widget::scrollable::AbsoluteOffset {
                    x: None,
                    y: Some(offset),
                },
            ),
        );
        let cache = ui.into_cache();
        let effect = app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Directory {
                path: "/remote/deleting".into(),
                entries,
            }),
        });
        assert_eq!(app.device_ui.directory, Path::new("/remote/deleting"));
        assert!(app.device_ui.pending.is_none());
        assert!(app.device_ui.linked_file.is_none());
        assert!(app.device_ui.linked_fragment.is_none());
        assert!(app.status.is_some());
        assert_eq!(app.device_ui.file_list.scroll.current(), 0.0);

        let mut ui = UserInterface::build(app.device_file_list(false), size, cache, &mut renderer);
        let mut before = MountedFileList::default();
        ui.operate(&renderer, &mut before);
        assert_eq!(before.offset, Some(offset));
        let mut effects = task::into_stream(effect).expect("reset the mounted scrollable");
        let Some(RuntimeAction::Widget(mut scroll)) = effects.next().now_or_never().flatten()
        else {
            panic!("the directory reply must emit a scroll operation");
        };
        ui.operate(&renderer, scroll.as_mut());
        let mut after = MountedFileList::default();
        ui.operate(&renderer, &mut after);
        assert_eq!(after.offset, Some(0.0));
    }

    #[test]
    fn browsing_away_while_a_link_loads_drops_the_linked_file_read() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(app.update_device(Action::OpenFile {
            path: "/remote/project/src/main.rs".into(),
            fragment: Some("L2:3".into()),
        }));
        drop(app.update_device(Action::Path("/remote/other".into())));
        drop(app.update_device(Action::Browse));
        for path in ["/remote/project/src", "/remote/other"] {
            drop(app.update_device(Action::Loaded {
                generation: app.device_ui.generation,
                result: Ok(Reply::Directory {
                    path: path.into(),
                    entries: Vec::new(),
                }),
            }));
        }
        assert_eq!(app.device_ui.directory, Path::new("/remote/other"));
        assert!(!app.device_ui.busy);
        assert!(app.device_ui.linked_file.is_none());
        assert!(app.device_ui.linked_fragment.is_none());
    }

    #[test]
    fn linked_image_reads_the_exact_device_file_without_listing_its_parent() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let path = PathBuf::from("/remote/worktree/docs/界 #% literal-*.PNG");
        let task = app.update_device(Action::OpenFile {
            path: path.clone(),
            fragment: None,
        });
        assert!(app.device_ui.open && app.device_ui.busy && app.device_ui.can_close());
        assert!(
            matches!(&app.device_ui.pending, Some(Operation::ReadImage { root, path: sent })
            if root == Path::new("/") && *sent == path)
        );
        assert_eq!(app.device_ui.image.as_ref().unwrap().path, path);
        assert!(app.device_ui.linked_file.is_none());
        let handle = iced::widget::image::Handle::from_rgba(1, 1, vec![3, 240, 3, 255]);
        drop(app.update_device(Action::ImageLoaded {
            generation: app.device_ui.generation,
            result: Ok(handle),
        }));
        assert!(!app.device_ui.open && !app.device_ui.busy);
        assert!(app.device_ui.pending.is_none() && app.device_ui.image.is_none());
        assert!(app.chat_ui.image_dialog.is_some());
        assert!(
            app.device_ui.file.is_none(),
            "an image never becomes editable text"
        );
        drop(task);
    }

    /// An image chosen from the Files list closes back into that list, with
    /// the keyboard on the file it was chosen from (#7284).
    #[test]
    fn closing_a_listed_image_returns_to_its_row() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.device_ui.open = true;
        let image_index = 10_000;
        let mut entries: Vec<_> = (0..20_000)
            .map(|index| crate::device_service::Entry {
                name: format!("notes-{index:05}.md"),
                directory: false,
                symlink: false,
            })
            .collect();
        entries[image_index].name = "chart.png".into();
        app.device_ui
            .replace_file_entries("/remote/docs".into(), entries);
        drop(app.update_device(Action::Read("chart.png".into())));
        drop(app.update_device(Action::ImageLoaded {
            generation: app.device_ui.generation,
            result: Ok(iced::widget::image::Handle::from_rgba(
                1,
                1,
                vec![0, 0, 0, 255],
            )),
        }));
        assert!(!app.device_ui.open && app.chat_ui.image_dialog.is_some());

        // Escape as the window delivers it: the dialog answers it first,
        // then the same key reaches the window, which must leave the Files
        // dialog it closed back to open.
        let escape = crate::app::dialog_ui::tests::key_press(iced::keyboard::key::Named::Escape);
        let messages = {
            use iced::advanced::clipboard;
            use iced::runtime::{UserInterface, user_interface::Cache};
            let mut renderer = super::super::tests::headless_renderer();
            let element = app.chat_ui.image_dialog.as_ref().unwrap().dialog_view();
            let mut ui = UserInterface::build(
                element,
                iced::Size::new(1200.0, 800.0),
                Cache::new(),
                &mut renderer,
            );
            let mut messages = Vec::new();
            let _ = ui.update(
                &[iced::Event::Keyboard(escape.clone())],
                iced::mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            messages
        };
        assert!(!messages.is_empty(), "the dialog answers its Escape");
        let task = iced::Task::batch(messages.into_iter().map(|message| app.update(message)));
        drop(app.update(Message::KeyEvent {
            event: escape,
            captured: true,
        }));
        assert!(app.chat_ui.image_dialog.is_none() && app.device_ui.open);
        assert!(
            app.device_ui.file_list.built(20_000).contains(&image_index),
            "the image row is mounted before the focus task runs"
        );
        assert_eq!(
            super::super::tests::task_focuses(task, &entry_id("chart.png")),
            (true, false)
        );
        // The row it names is the one drawn for that file.
        let size = iced::Size::new(1200.0, 800.0);
        let mut view = app.device_file_list(false);
        let renderer = super::super::tests::headless_renderer();
        let mut tree = iced::advanced::widget::Tree::new(view.as_widget());
        let node = view.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &iced::advanced::layout::Limits::new(iced::Size::ZERO, size),
        );
        let mut ids = Vec::new();
        struct Ids<'a>(&'a mut Vec<widget::Id>);
        impl iced::advanced::widget::Operation for Ids<'_> {
            fn traverse(
                &mut self,
                operate: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation),
            ) {
                operate(self);
            }
            fn focusable(
                &mut self,
                id: Option<&widget::Id>,
                _bounds: iced::Rectangle,
                _state: &mut dyn iced::advanced::widget::operation::Focusable,
            ) {
                self.0.extend(id.cloned());
            }
        }
        view.as_widget_mut().operate(
            &mut tree,
            iced::advanced::Layout::new(&node),
            &renderer,
            &mut Ids(&mut ids),
        );
        assert!(ids.contains(&entry_id("chart.png")), "{ids:?}");
        assert!(ids.len() < 100, "mounted {} file rows", ids.len());
    }

    #[test]
    fn cancelled_device_image_cannot_reopen_or_replace_a_newer_request() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let old = app.update_device(Action::OpenFile {
            path: "/remote/old.png".into(),
            fragment: None,
        });
        let old_generation = app.device_ui.generation;
        let aborted = app.device_ui.image.as_ref().unwrap().task.clone();
        drop(app.update_device(Action::Close));
        assert!(
            aborted.is_aborted(),
            "cancellation also removes queued work from the image workers"
        );
        assert!(!app.device_ui.open && !app.device_ui.busy);
        assert!(app.device_ui.pending.is_none() && app.device_ui.image.is_none());
        let handle = || iced::widget::image::Handle::from_rgba(1, 1, vec![3, 240, 3, 255]);
        drop(app.update_device(Action::ImageLoaded {
            generation: old_generation,
            result: Ok(handle()),
        }));
        assert!(app.chat_ui.image_dialog.is_none());
        let new = app.update_device(Action::OpenFile {
            path: "/remote/new.png".into(),
            fragment: None,
        });
        let new_generation = app.device_ui.generation;
        drop(app.update_device(Action::ImageLoaded {
            generation: old_generation,
            result: Err("old failure".into()),
        }));
        assert!(app.device_ui.busy && app.device_ui.notice.is_none());
        assert_eq!(
            app.device_ui.image.as_ref().unwrap().path,
            Path::new("/remote/new.png")
        );
        drop(app.update_device(Action::ImageLoaded {
            generation: new_generation,
            result: Err("Cannot preview /remote/new.png on FW16: missing".into()),
        }));
        assert!(!app.device_ui.busy && app.device_ui.open && app.device_ui.can_close());
        assert!(
            app.device_ui
                .notice
                .as_deref()
                .unwrap()
                .contains("/remote/new.png on FW16")
        );
        assert!(app.chat_ui.image_dialog.is_none());
        drop((old, new));
    }

    #[test]
    fn browsing_an_image_uses_its_device_directory_and_the_same_read_only_gallery() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.device_ui.directory = "/remote/selected-worktree/docs".into();
        let task = app.update_device(Action::Read("image #%.png".into()));
        assert!(
            matches!(&app.device_ui.pending, Some(Operation::ReadImage { path, .. })
            if path == Path::new("/remote/selected-worktree/docs/image #%.png"))
        );
        assert!(app.device_ui.file.is_none());
        drop(app.update_device(Action::Close));
        drop(task);
    }

    #[test]
    fn closing_device_tools_discards_late_file_and_project_reads() {
        for action in [
            Action::Read("/remote/old-project/notes.md".into()),
            Action::OpenProject,
        ] {
            let mut app = super::super::tests::context_inspector_test_app(false);
            app.device_ui.open = true;
            app.device_ui.directory = "/remote/old-project".into();
            app.device_ui.path = "/remote/old-project".into();
            drop(app.update_device(action));
            assert!(matches!(
                &app.device_ui.pending,
                Some(Operation::Read { path, .. } | Operation::Discover { path })
                    if path.starts_with("/remote/old-project")
            ));
            assert!(app.device_ui.busy && app.device_ui.can_close());
            let abandoned = app.device_ui.generation;
            drop(app.update_device(Action::Close));
            assert!(!app.device_ui.open && !app.device_ui.busy);
            assert!(app.device_ui.pending.is_none());

            drop(app.update_device(Action::OpenAt("/remote/new-project".into())));
            let current = app.device_ui.generation;
            assert_ne!(current, abandoned);
            assert!(matches!(
                &app.device_ui.pending,
                Some(Operation::List { path }) if path == Path::new("/remote/new-project")
            ));
            drop(app.update_device(Action::Loaded {
                generation: abandoned,
                result: Err("abandoned read failed".into()),
            }));
            assert!(app.device_ui.open && app.device_ui.busy);
            assert_eq!(app.device_ui.generation, current);
            assert!(app.device_ui.notice.is_none());
        }
    }

    #[test]
    fn linked_image_preserves_unsaved_device_text_and_busy_operation_guards() {
        let mut app = loaded_file();
        let generation = app.device_ui.generation;
        drop(app.update_device(Action::OpenFile {
            path: "/remote/image.png".into(),
            fragment: None,
        }));
        assert!(app.device_ui.dirty() && app.device_ui.image.is_none());
        assert_eq!(app.device_ui.content.text(), "unsaved draft");
        assert_eq!(app.device_ui.generation, generation);
        assert!(
            app.device_ui
                .notice
                .as_deref()
                .unwrap()
                .contains("Unsaved changes")
        );

        drop(app.update_device(Action::DiscardChanges));
        drop(app.update_device(Action::Git(GitOperation::Status)));
        let generation = app.device_ui.generation;
        drop(app.update_device(Action::OpenFile {
            path: "/remote/image.png".into(),
            fragment: None,
        }));
        assert_eq!(app.device_ui.generation, generation);
        assert!(app.device_ui.image.is_none());
        assert!(matches!(app.device_ui.pending, Some(Operation::Git { .. })));
        assert!(!app.device_ui.can_close());
        drop(app.update_device(Action::Close));
        assert!(
            app.device_ui.busy,
            "Git work cannot be cancelled using the image path"
        );
        // A listing is only a read, so closing abandons it.
        drop(app.update_device(Action::Loaded {
            generation,
            result: Ok(Reply::Text(String::new())),
        }));
        drop(app.update_device(Action::Browse));
        assert!(app.device_ui.busy && app.device_ui.can_close());
        drop(app.update_device(Action::Close));
        assert!(!app.device_ui.busy && !app.device_ui.open);
        // A linked file abandoned while its folder lists isn't read later,
        // into whatever folder the dialog lists next.
        drop(app.update_device(Action::OpenFile {
            path: "/remote/notes.md".into(),
            fragment: None,
        }));
        assert!(matches!(
            app.device_ui.pending,
            Some(Operation::List { .. })
        ));
        drop(app.update_device(Action::Close));
        assert!(!app.device_ui.open);
        drop(app.update_device(Action::Open));
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Directory {
                path: "/elsewhere".into(),
                entries: Vec::new(),
            }),
        }));
        assert!(
            app.device_ui.pending.is_none(),
            "{:?}",
            app.device_ui.pending
        );
        assert!(app.device_ui.notice.is_none());
    }

    #[test]
    fn remote_sidebar_actions_run_use_their_device_equivalent_or_say_why() {
        let project_id = ProjectId::new();
        let worktree_id = crate::model::WorktreeId::new();
        let on = |worktree_id, command| SidebarAction::ProjectCommand {
            project_id,
            worktree_id,
            command,
        };
        let command = |command| on(Some(worktree_id), command);
        let channel = crate::model::ChannelId::new();
        let url = Url::parse("https://github.com/example/demo/pull/7").unwrap();
        for action in [
            SidebarAction::SearchChanged("project".into()),
            SidebarAction::SetFilter(sidebar::SidebarFilter::Attention),
            SidebarAction::HideReadAttention,
            SidebarAction::Resize { width: 300.0 },
            SidebarAction::ReorderMember {
                project: project_id,
                source: sidebar::SelectionRow::Channel(channel),
                before: None,
            },
            SidebarAction::ReorderProject {
                project: project_id,
                before: None,
            },
            SidebarAction::OpenRepositoryPicker,
            SidebarAction::OpenAutomations,
            SidebarAction::OpenWork,
            SidebarAction::NewChannel { project_id },
            SidebarAction::RenameChannel(channel),
            SidebarAction::MarkChannelRead(channel),
            SidebarAction::DeleteChannel {
                channel_id: channel,
            },
            SidebarAction::DeleteRow(sidebar::SelectionRow::Channel(channel)),
            SidebarAction::DeleteRow(sidebar::SelectionRow::Project(project_id)),
            on(None, sidebar::ProjectCommand::Remove),
            command(sidebar::ProjectCommand::NewChannel),
            command(sidebar::ProjectCommand::NewTerminal),
            command(sidebar::ProjectCommand::CopyPath),
            command(sidebar::ProjectCommand::CopyBranch),
            command(sidebar::ProjectCommand::ResetSidebarOrder),
        ] {
            assert_eq!(sidebar_route(&action), None, "{action:?}");
        }
        for worktree_id in [Some(worktree_id), None] {
            assert_eq!(
                sidebar_route(&on(worktree_id, sidebar::ProjectCommand::Reveal)),
                Some(SidebarRoute::BrowseOnDevice {
                    project_id,
                    worktree_id,
                })
            );
        }
        for action in [
            command(sidebar::ProjectCommand::NewWorktree),
            SidebarAction::NewWorktree {
                project_id,
                repository: "/srv/demo/.git".into(),
            },
        ] {
            assert_eq!(
                sidebar_route(&action),
                Some(SidebarRoute::DeviceWorktrees {
                    project_id,
                    from: None
                }),
                "{action:?}"
            );
        }
        assert_eq!(
            sidebar_route(&command(sidebar::ProjectCommand::NewWorktreeFromBranch)),
            Some(SidebarRoute::DeviceWorktrees {
                project_id,
                from: Some(worktree_id)
            }),
        );
        // Deletion runs through the local confirmation, by the device's Git.
        for action in [
            command(sidebar::ProjectCommand::Delete),
            SidebarAction::DeleteRow(sidebar::SelectionRow::Worktree(project_id, worktree_id)),
            SidebarAction::DeleteSelectedRows,
            SidebarAction::RetryWorktreeDeletion {
                project_id,
                worktree_id,
            },
            SidebarAction::DismissWorktreeDeletion {
                project_id,
                worktree_id,
            },
        ] {
            assert_eq!(sidebar_route(&action), None, "{action:?}");
        }
        // A pull request opens in this window's review, which reads it with
        // the device's gh and Git, as a local window's does with its own.
        for action in [
            SidebarAction::OpenPullRequest {
                project_id,
                number: 7,
                url: url.clone(),
            },
            SidebarAction::BrowsePullRequests { project_id },
        ] {
            assert_eq!(sidebar_route(&action), None, "{action:?}");
        }
        assert_eq!(
            sidebar_route(&command(sidebar::ProjectCommand::PullRequest)),
            Some(SidebarRoute::PullRequest {
                project_id,
                worktree_id: Some(worktree_id),
            })
        );
        let key = sidebar::ActiveWorktreeKey {
            project_id,
            worktree_id,
            canonical_path: "/srv/demo".into(),
        };
        // Changes asks the device's Git as a local panel asks this computer's.
        for action in [
            SidebarAction::RefreshWorktree { key: key.clone() },
            SidebarAction::OpenChange {
                key: key.clone(),
                path: crate::repository::RepoPath::parse("src/main.rs").unwrap(),
                area: crate::repository::ChangeArea::Unstaged,
            },
            SidebarAction::Stage {
                key: key.clone(),
                selection: Vec::new(),
            },
        ] {
            assert_eq!(sidebar_route(&action), None, "{action:?}");
        }
        // So does Files, whose rows open through the device.
        for action in [
            SidebarAction::ToggleFilesFilter { key: key.clone() },
            SidebarAction::ToggleDirectory {
                key: key.clone(),
                path: crate::repository::RepoPath::parse("src").unwrap(),
            },
            SidebarAction::OpenFile {
                key: key.clone(),
                path: crate::repository::RepoPath::parse("src/main.rs").unwrap(),
            },
            SidebarAction::FileCommand {
                key: key.clone(),
                path: crate::repository::RepoPath::parse("src/main.rs").unwrap(),
                command: sidebar::FileCommand::RevealInFileManager,
            },
        ] {
            assert_eq!(sidebar_route(&action), None, "{action:?}");
        }
        for action in [
            SidebarAction::DismissWorktreeOperation(crate::model::OperationId::new()),
            SidebarAction::CancelDiscard,
            SidebarAction::CancelGitConfirmation,
            SidebarAction::CancelPublish,
        ] {
            assert_eq!(sidebar_route(&action), None, "{action:?}");
        }
        // GitHub opens here at the repository the device's gh named, and the
        // device's gh creates a pull request from this window's dialog.
        assert_eq!(
            sidebar_route(&command(sidebar::ProjectCommand::RepositoryUrl)),
            Some(SidebarRoute::GitHub { project_id })
        );
        assert_eq!(
            sidebar_route(&SidebarAction::CreatePullRequest {
                project_id,
                worktree: Some("/srv/demo".into()),
            }),
            None
        );
        for action in [
            SidebarAction::RetryWorktreeOperation(crate::model::OperationId::new()),
            command(sidebar::ProjectCommand::OpenEditor("code".into())),
            SidebarAction::OpenFileInEditor {
                key,
                path: crate::repository::RepoPath::parse("src/main.rs").unwrap(),
                editor_id: "code".into(),
            },
        ] {
            assert!(
                matches!(sidebar_route(&action), Some(SidebarRoute::Unavailable(reason)) if !reason.is_empty()),
                "{action:?}"
            );
        }
    }

    #[test]
    fn a_device_window_menu_offers_nothing_its_routing_refuses() {
        let project_id = ProjectId::new();
        for worktree_id in [None, Some(crate::model::WorktreeId::new())] {
            for command in sidebar::device_menu_commands(project_id, worktree_id, "amd") {
                let action = SidebarAction::ProjectCommand {
                    project_id,
                    worktree_id,
                    command,
                };
                assert!(
                    !matches!(sidebar_route(&action), Some(SidebarRoute::Unavailable(_))),
                    "{action:?} is offered but refused"
                );
            }
        }
    }

    /// A device window keeps a pull request pane on screen current as a
    /// local window does: on the cadence's tick and at once on a return to
    /// the window, through the same pacing.
    #[test]
    fn a_device_windows_pull_request_pane_keeps_current() {
        const CHILD: &str = "CAGENTS_TEST_DEVICE_PULL_REQUEST_FRESHNESS";
        const TEST: &str =
            "app::device_ui::tests::a_device_windows_pull_request_pane_keeps_current";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        crate::device::save(crate::device::Device {
            name: "freshness-test".into(),
            host: "build-host".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        crate::device::select(Some("freshness-test")).unwrap();
        assert!(crate::device::is_remote());
        let (mut app, _) = super::super::tests::pull_request_test_app(&[]);
        let window = iced::window::Id::RESERVED;
        app.core.set_main_window_id(Some(window));
        app.active_workspace = Some("/repo".into());
        let (browser, _) = app.add_pull_requests_card("/repo".into());
        app.workspace.resize_viewport(2400.0);
        app.workspace.native_scroll(0.0, 2400.0);
        assert_eq!(
            app.workspace.visibility(browser),
            Some(crate::workspace::VisibilityClass::Visible)
        );
        let make_due = |app: &mut Cagents| {
            let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&browser) else {
                panic!("PR browser")
            };
            crate::pull_request_review::test_support::ready_due_browser(&mut pane.review);
        };
        let refreshing = |app: &Cagents| {
            let Some(CardRuntime::PullRequests(pane)) = app.cards.get(&browser) else {
                panic!("PR browser")
            };
            pane.review.browser_is_refreshing()
        };
        let focus = |app: &mut Cagents, focused| {
            drop(app.update(Message::RefreshUi(
                super::super::refresh_ui::Action::Focused(window, focused),
            )));
        };

        focus(&mut app, true);
        make_due(&mut app);
        drop(app.update_refresh(super::super::refresh_ui::Action::Tick));
        assert!(refreshing(&app), "the tick reads a due list");

        focus(&mut app, false);
        make_due(&mut app);
        assert!(!refreshing(&app));
        focus(&mut app, true);
        assert!(refreshing(&app), "a return to the window reads it at once");

        // So does a review open in the pane.
        let review_refreshing = |app: &Cagents| {
            let Some(CardRuntime::PullRequests(pane)) = app.cards.get(&browser) else {
                panic!("PR review")
            };
            pane.review.review_is_refreshing()
        };
        let make_review_due = |app: &mut Cagents| {
            let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&browser) else {
                panic!("PR review")
            };
            crate::pull_request_review::test_support::ready_due_review(
                &mut pane.review,
                crate::pull_request_review::test_support::target(41),
            );
        };
        make_review_due(&mut app);
        drop(app.update_refresh(super::super::refresh_ui::Action::Tick));
        assert!(review_refreshing(&app), "the tick reads a due review");
        focus(&mut app, false);
        make_review_due(&mut app);
        assert!(!review_refreshing(&app));
        focus(&mut app, true);
        assert!(
            review_refreshing(&app),
            "a return to the window reads a stale review at once"
        );
    }

    /// A device window's pull request pane, opened or restored, reviews in
    /// place with the device's gh and Git: its file reads reach it, and
    /// Check out says how to check the pull request out on the device
    /// rather than preparing one on this computer.
    #[test]
    fn a_device_window_reviews_pull_requests_in_its_pane() {
        const CHILD: &str = "CAGENTS_TEST_DEVICE_REVIEW";
        const TEST: &str =
            "app::device_ui::tests::a_device_window_reviews_pull_requests_in_its_pane";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        crate::device::save(crate::device::Device {
            name: "review-test".into(),
            host: "build-host".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        crate::device::select(Some("review-test")).unwrap();
        let mut app = super::super::tests::context_inspector_test_app(false);
        // A path that exists only on the device.
        let repository = PathBuf::from("/srv/device-only/demo");
        let project_id = ProjectId::new();
        *app.sidebar_model.projects = vec![SidebarProject::new(
            project_id,
            RepositoryId(project_id.as_uuid()),
            "demo".into(),
            repository.clone(),
            Vec::new(),
            Vec::new(),
        )];
        let card = CardId::new();
        drop(app.attach_pull_request_pane(
            card,
            crate::model::PullRequestView {
                repository: repository.clone(),
                selected_number: Some(41),
                file_panel_width: None,
                file_panel_collapsed: None,
            },
        ));
        assert!(
            matches!(app.cards.get(&card), Some(CardRuntime::PullRequests(_))),
            "restored as a review, not refused"
        );
        // The pane's file reads reach it rather than being held as local Git.
        let read = Message::Repository(RepositoryAction::BackToFiles { card });
        assert!(matches!(app.hold(read), ControlFlow::Continue(_)));

        app.status = None;
        let target = pull_request_review::CheckoutTarget::read_only(
            repository,
            41,
            crate::repository::Oid::parse("a".repeat(40)).unwrap(),
        );
        drop(app.prepare_pr_checkout(card, project_id, target));
        assert!(app.status.is_none(), "nothing prepared here");
        assert!(!app.notices.has(super::super::NoticeKey::PrCheckout(card)));
        assert!(app.worktree_operations.is_empty());
        // The pane says how to check it out on the device, as information.
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get(&card) else {
            panic!("the review stays open");
        };
        let notice = pane.review.notice_text().unwrap_or_default();
        assert!(
            notice.contains("\"gh pr checkout 41\"")
                && notice.contains("on review-test")
                && !notice.contains("Could not"),
            "{notice}"
        );
    }

    /// A device channel's removed worktree, and the folder of a Work row,
    /// are on the device: Recreate has the device check the worktree's
    /// branch out again where it was, else offers its new-branch dialog, and
    /// Open folder browses the device's files, with nothing read from or
    /// opened on this computer.
    #[test]
    fn device_recreate_and_open_folder_stay_on_the_device() {
        const CHILD: &str = "CAGENTS_TEST_DEVICE_RECREATE";
        const TEST: &str =
            "app::device_ui::tests::device_recreate_and_open_folder_stay_on_the_device";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        crate::device::save(crate::device::Device {
            name: "recreate-test".into(),
            host: "build-host".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        crate::device::select(Some("recreate-test")).unwrap();
        let mut app = super::super::tests::context_inspector_test_app(false);
        // Paths that exist only on the device.
        let main = PathBuf::from("/srv/device-only/demo");
        let linked = main.join(".worktrees/reporting");
        let project_id = ProjectId::new();
        *app.sidebar_model.projects = vec![SidebarProject::new(
            project_id,
            RepositoryId(project_id.as_uuid()),
            "demo".into(),
            main.join(".git"),
            Vec::new(),
            Vec::new(),
        )];
        let row = |path: &Path, branch: &str| crate::device_service::NavigationWorktree {
            path: path.to_path_buf(),
            branch: Some(format!("refs/heads/{branch}")),
            ..Default::default()
        };
        let load = |app: &mut Cagents, generation, worktrees| {
            app.repository_generations.insert(project_id, generation);
            drop(app.device_project_loaded(
                project_id,
                generation,
                Ok(crate::device_service::Navigation {
                    repository: main.join(".git"),
                    worktrees,
                }),
            ));
        };
        load(
            &mut app,
            1,
            vec![row(&main, "main"), row(&linked, "feat/reporting")],
        );
        let channel = crate::model::ChannelId::new();
        Arc::make_mut(&mut app.durable)
            .channels
            .push(crate::model::ProjectChannel {
                title_source: crate::model::ChannelTitleSource::Manual,
                id: channel,
                project_id,
                title: "Reporting".into(),
                ordinal: 1,
                shared: true,
                cards: Vec::new(),
                focused: None,
                checkout: Some(linked.clone()),
            });
        app.refresh_sidebar_channels();
        Arc::make_mut(&mut app.durable).active_channel = Some(channel);
        assert_eq!(app.missing_checkout(channel), None, "still listed");
        // The banner's and the inspector's Recreate, by name, each with what
        // it shows and whether it can be pressed.
        use iced_accessibility::accesskit::Role;
        let controls = |app: &Cagents| {
            let renderer = super::super::tests::headless_renderer();
            let size = iced::Size::new(1200.0, 800.0);
            let missing = app.missing_checkout(channel).expect("missing");
            let mut nodes = super::super::tests::accessible_nodes(
                &mut app.missing_checkout_banner(),
                &renderer,
                size,
            );
            nodes.extend(super::super::tests::accessible_nodes(
                &mut app.removed_body(&missing),
                &renderer,
                size,
            ));
            nodes
                .iter()
                .map(|node| {
                    (
                        node.node().role(),
                        node.node().label().map(str::to_owned),
                        node.node().is_disabled(),
                    )
                })
                .collect::<Vec<_>>()
        };

        // The worktree is removed on the device.
        load(&mut app, 2, vec![row(&main, "main")]);
        let missing = app.missing_checkout(channel).expect("missing");
        assert_eq!(missing.branch.as_deref(), Some("feat/reporting"));
        let recreate = |app: &mut Cagents| {
            drop(app.update(Message::MissingCheckout(
                channel_ui::missing_checkout::Action::Recreate(channel),
            )));
        };
        let answer = |app: &mut Cagents, result: Result<Reply, String>| {
            drop(app.update_device(Action::Loaded {
                generation: app.device_ui.generation,
                result,
            }));
        };
        use crate::device_service::Unanswered;
        // The device's answer to the Recreate.
        let reply = |app: &mut Cagents, result: Result<Reply, Unanswered>| {
            drop(app.update_device(Action::Recreated {
                path: linked.clone(),
                result,
            }));
        };
        let made = || {
            Ok(Reply::WorktreeCreated {
                path: linked.clone(),
            })
        };
        let in_place = |branch: Option<&str>| {
            Some(Operation::Git {
                root: main.clone(),
                operation: GitOperation::RecreateWorktree {
                    repository: main.join(".git"),
                    path: linked.clone(),
                    branch: branch.map(str::to_owned),
                },
            })
        };
        // The device checks the worktree's own branch out again where it was.
        let offered = controls(&app);
        recreate(&mut app);
        assert!(app.worktree_dialog.is_none(), "not this computer's dialog");
        assert!(!app.device_ui.open, "nothing to ask");
        assert_eq!(app.device_ui.pending, in_place(Some("feat/reporting")));
        assert!(app.recreating_device_worktree(&linked));
        let waiting = controls(&app);
        // The banner's button and the inspector's, with whether each can be
        // pressed, and how many places say it is under way.
        let recreate_buttons = |nodes: &[(Role, Option<String>, bool)]| {
            let buttons = nodes
                .iter()
                .filter(|(role, label, _)| {
                    *role == Role::Button
                        && label
                            .as_deref()
                            .is_some_and(|label| label.starts_with("Recreat"))
                })
                .map(|(_, label, disabled)| (label.clone().unwrap(), *disabled))
                .collect::<Vec<_>>();
            let under_way = nodes
                .iter()
                .filter(|(role, label, _)| {
                    *role == Role::Paragraph && label.as_deref() == Some("Recreating worktree…")
                })
                .count();
            (buttons, under_way)
        };
        assert_eq!(
            recreate_buttons(&offered),
            (
                vec![
                    ("Recreate worktree".into(), false),
                    ("Recreate feat/reporting".into(), false)
                ],
                0
            )
        );
        assert_eq!(
            recreate_buttons(&waiting),
            (
                vec![
                    ("Recreating worktree…".into(), true),
                    ("Recreating feat/reporting".into(), true)
                ],
                2
            )
        );
        recreate(&mut app);
        assert!(app.notices.entries.iter().any(|entry| {
            entry.notice.message
                == "Wait for the current device operation to finish, then try again."
        }));
        reply(&mut app, made());
        assert_eq!(
            app.status.as_ref().map(|notice| notice.message.as_str()),
            Some("Recreated the reporting worktree on feat/reporting.")
        );
        assert!(!app.device_ui.busy);
        assert!(!app.device_ui.open);
        // Still recreating until the project's reload lists it, so neither
        // Recreate is offered again in between; an older read doesn't count.
        assert!(app.recreating_device_worktree(&linked));
        assert_eq!(controls(&app), waiting);
        let reload = app.repository_generations[&project_id];
        drop(app.device_project_loaded(
            project_id,
            reload.wrapping_sub(1),
            Ok(crate::device_service::Navigation {
                repository: main.join(".git"),
                worktrees: vec![row(&main, "main")],
            }),
        ));
        assert!(app.recreating_device_worktree(&linked));
        load(
            &mut app,
            reload,
            vec![row(&main, "main"), row(&linked, "feat/reporting")],
        );
        assert!(!app.recreating_device_worktree(&linked));
        assert_eq!(app.missing_checkout(channel), None, "the banner is gone");
        // A reload that can't reach the device ends it too.
        load(&mut app, reload + 1, vec![row(&main, "main")]);
        recreate(&mut app);
        reply(&mut app, made());
        let reload = app.repository_generations[&project_id];
        drop(app.device_project_loaded(
            project_id,
            reload,
            Err(ReadFailure::Failed("unreachable".into())),
        ));
        assert!(!app.recreating_device_worktree(&linked));
        // Once read again, without it, Recreate is offered again.
        load(&mut app, reload + 1, vec![row(&main, "main")]);
        assert_eq!(controls(&app), offered);
        // Nor does a project closed before its reload lands keep it.
        recreate(&mut app);
        reply(&mut app, made());
        assert!(app.recreating_device_worktree(&linked));
        app.repository_generations.remove(&project_id);
        assert!(!app.recreating_device_worktree(&linked));
        load(&mut app, reload + 2, vec![row(&main, "main")]);

        // A device that doesn't answer leaves Recreate to be tried again,
        // with no dialog.
        recreate(&mut app);
        reply(
            &mut app,
            Err(Unanswered::Unreached(
                "recreate-test isn't reachable right now.".into(),
            )),
        );
        assert!(!app.device_ui.open);
        assert!(!app.device_ui.busy);
        assert_eq!(
            app.status.as_ref().map(|notice| notice.message.as_str()),
            Some("Couldn't recreate reporting: recreate-test isn't reachable right now.")
        );
        assert_eq!(controls(&app), offered);

        // Any other refusal, such as the branch being checked out elsewhere,
        // still offers the new-branch dialog, saying why.
        recreate(&mut app);
        let elsewhere = "feat/reporting is already checked out at /srv/device-only/other; use \
                         that worktree or switch its branch first.";
        reply(&mut app, Err(Unanswered::Refused(elsewhere.into())));
        assert!(app.device_ui.open);
        assert_eq!(
            app.device_ui.notice.clone(),
            Some(format!(
                "recreate-test couldn't recreate reporting where it was: {elsewhere} Make it on \
                 a new branch below."
            ))
        );
        let source = app.device_ui.worktree_source.as_ref().unwrap();
        assert_eq!(
            (source.base.as_str(), source.branch.as_str()),
            ("feat/reporting", "")
        );
        app.device_ui.worktree_source = None;
        app.device_ui.open = false;
        // Git records it on another branch than the window knew: the dialog
        // starts from that one.
        recreate(&mut app);
        reply(
            &mut app,
            Err(Unanswered::Refused(format!(
                "Git records the worktree at {} on feat/report-v2, not feat/reporting.",
                linked.display()
            ))),
        );
        let source = app.device_ui.worktree_source.as_ref().unwrap();
        assert_eq!(
            (source.base.as_str(), source.branch.as_str()),
            ("feat/report-v2", "")
        );
        app.device_ui.worktree_source = None;
        app.device_ui.open = false;

        // An older device can't, and says to update it; meanwhile its
        // new-branch dialog starts from the worktree's branch, in its folder.
        recreate(&mut app);
        let outdated = crate::device_service::recreate_outdated(Some("recreate-test"));
        assert!(outdated.contains("cagents device update recreate-test"));
        assert!(outdated.ends_with("or make it on a new branch below."));
        reply(&mut app, Err(Unanswered::Outdated(outdated.clone())));
        assert!(app.device_ui.open);
        assert_eq!(app.device_ui.notice.as_deref(), Some(outdated.as_str()));
        let source = app
            .device_ui
            .worktree_source
            .as_ref()
            .expect("device dialog");
        assert_eq!(source.project_id, project_id);
        assert_eq!(source.main, main);
        assert_eq!(source.base, "feat/reporting");
        assert_eq!(source.branch, "", "the new branch is asked for");
        assert_eq!(source.folder, "reporting", "where the channel looks for it");
        assert_eq!(
            source
                .recreates
                .as_ref()
                .map(|recreation| recreation.name()),
            Some("reporting".into())
        );
        assert!(source.restores_channel());
        // Another folder can't be where the channel looks.
        drop(app.update_device(Action::WorktreeName("elsewhere".into())));
        assert!(
            !app.device_ui
                .worktree_source
                .as_ref()
                .unwrap()
                .restores_channel()
        );
        drop(app.update_device(Action::WorktreeName("reporting".into())));
        // Its own name and folder are kept from the creation it asks for.
        let create = |branch: &str, base: &str| {
            Some(Operation::Git {
                root: main.clone(),
                operation: GitOperation::CreateWorktreeFromBranch {
                    repository: main.join(".git"),
                    name: "reporting".into(),
                    branch: branch.into(),
                    base: base.into(),
                },
            })
        };
        drop(app.update_device(Action::CreateWorktreeFromBranch));
        assert_eq!(app.device_ui.pending, None, "a new branch is named first");
        drop(app.update_device(Action::WorktreeBranch("feat/reporting-2".into())));
        drop(app.update_device(Action::CreateWorktreeFromBranch));
        assert_eq!(
            app.device_ui.pending,
            create("feat/reporting-2", "feat/reporting")
        );
        // The device has deleted the branch too: the dialog starts from the
        // main checkout's branch instead, and says so.
        answer(
            &mut app,
            Err("The starting branch feat/reporting no longer exists on this device.".into()),
        );
        let source = app.device_ui.worktree_source.as_ref().unwrap();
        assert_eq!(source.base, "main");
        assert_eq!(source.branch, "feat/reporting-2", "what was typed stays");
        assert_eq!(
            app.device_ui.notice.as_deref(),
            Some(
                "feat/reporting no longer exists on the device, so the worktree starts from main instead."
            )
        );
        // Only once: a second refusal is shown as it is.
        drop(app.update_device(Action::CreateWorktreeFromBranch));
        assert_eq!(app.device_ui.pending, create("feat/reporting-2", "main"));
        let refusal = "The starting branch main no longer exists on this device.";
        answer(&mut app, Err(refusal.into()));
        assert_eq!(app.device_ui.notice.as_deref(), Some(refusal));
        assert_eq!(app.device_ui.worktree_source.as_ref().unwrap().base, "main");
        app.device_ui.worktree_source = None;
        app.device_ui.open = false;

        // The worktree's branch is gone from the device: the dialog starts
        // from the main checkout's branch, on a new one of the gone name.
        recreate(&mut app);
        reply(
            &mut app,
            Err(Unanswered::Refused(
                "The branch feat/reporting no longer exists.".into(),
            )),
        );
        assert_eq!(
            app.device_ui.notice.as_deref(),
            Some(
                "reporting's branch feat/reporting no longer exists on recreate-test. Make it on \
                 a new branch below."
            )
        );
        let source = app.device_ui.worktree_source.as_ref().unwrap();
        assert_eq!(
            (source.base.as_str(), source.branch.as_str()),
            ("main", "feat/reporting")
        );
        assert!(
            source
                .recreates
                .as_ref()
                .is_some_and(|recreation| recreation.fallback.is_none())
        );
        app.device_ui.worktree_source = None;
        app.device_ui.open = false;

        // With no branch the device listed, its Git's record names it: one
        // gone is still the new branch's name.
        app.channel_ui.known_branches.clear();
        recreate(&mut app);
        assert_eq!(app.device_ui.pending, in_place(None));
        reply(
            &mut app,
            Err(Unanswered::Refused(
                "The branch feat/old no longer exists.".into(),
            )),
        );
        let source = app.device_ui.worktree_source.as_ref().unwrap();
        assert_eq!(
            (source.base.as_str(), source.branch.as_str()),
            ("main", "feat/old")
        );
        app.device_ui.worktree_source = None;
        app.device_ui.open = false;
        // When the record is gone too, the dialog starts from the main
        // checkout's.
        recreate(&mut app);
        reply(
            &mut app,
            Err(Unanswered::Refused(
                crate::device_service::RECREATED_BRANCH_UNKNOWN.into(),
            )),
        );
        assert_eq!(
            app.device_ui.notice.as_deref(),
            Some(
                "recreate-test no longer records which branch reporting was on. Make it on a new \
                 branch below."
            )
        );
        let source = app
            .device_ui
            .worktree_source
            .as_ref()
            .expect("device dialog");
        assert_eq!((source.base.as_str(), source.branch.as_str()), ("main", ""));
        app.device_ui.worktree_source = None;
        app.device_ui.open = false;

        // A Work row's Open folder browses the device's files there.
        drop(
            app.update(Message::PullRequestUi(pull_request_ui::Action::OpenFolder(
                main.clone(),
            ))),
        );
        assert!(app.device_ui.open);
        assert!(app.device_ui.worktree_source.is_none());
        assert_eq!(app.device_ui.panel, Panel::Files);
        assert_eq!(app.device_ui.path, main.display().to_string());
    }

    #[test]
    fn remote_sidebar_commands_create_channels_and_open_the_matching_device_tool() {
        const CHILD: &str = "CAGENTS_TEST_REMOTE_SIDEBAR_COMMANDS";
        const TEST: &str = "app::device_ui::tests::remote_sidebar_commands_create_channels_and_open_the_matching_device_tool";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        crate::device::save(crate::device::Device {
            name: "sidebar-test".into(),
            host: "build-host".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        crate::device::select(Some("sidebar-test")).unwrap();
        let mut app = super::super::tests::context_inspector_test_app(false);
        // Paths that exist only on the device.
        let main = PathBuf::from("/srv/device-only/demo");
        let linked = main.join(".worktrees/feature");
        let project_id = ProjectId::new();
        *app.sidebar_model.projects = vec![SidebarProject::new(
            project_id,
            RepositoryId(project_id.as_uuid()),
            "demo".into(),
            main.join(".git"),
            Vec::new(),
            Vec::new(),
        )];
        app.repository_generations.insert(project_id, 1);
        drop(app.device_project_loaded(
            project_id,
            1,
            Ok(crate::device_service::Navigation {
                repository: main.join(".git"),
                worktrees: vec![
                    crate::device_service::NavigationWorktree {
                        path: main.clone(),
                        branch: Some("refs/heads/main".into()),
                        ..Default::default()
                    },
                    crate::device_service::NavigationWorktree {
                        path: linked.clone(),
                        branch: Some("refs/heads/feature".into()),
                        ..Default::default()
                    },
                ],
            }),
        ));
        let worktrees = app
            .sidebar_model
            .project(project_id)
            .unwrap()
            .worktrees
            .clone();
        let linked_id = worktrees
            .iter()
            .find(|worktree| worktree.path == linked)
            .unwrap()
            .id;

        // The project menu's New channel asks for `NewChannel`, which the
        // test delivers itself, since it doesn't run the returned task.
        let channels = app.durable.channels.len();
        drop(app.update(Message::Sidebar(SidebarAction::ProjectCommand {
            project_id,
            worktree_id: None,
            command: sidebar::ProjectCommand::NewChannel,
        })));
        assert!(
            !app.device_ui.open,
            "New channel must not open the device tools"
        );
        assert!(app.status.is_none());
        drop(app.update(Message::Sidebar(SidebarAction::NewChannel { project_id })));
        assert!(
            !app.device_ui.open,
            "New channel must not open the device tools"
        );
        assert_eq!(app.durable.channels.len(), channels + 1);
        let channel = app.durable.channels.last().unwrap();
        assert_eq!(channel.project_id, project_id);
        assert_eq!(app.durable.active_channel, Some(channel.id));

        // New terminal starts a terminal pane in the checkout.
        drop(app.update(Message::Sidebar(SidebarAction::ProjectCommand {
            project_id,
            worktree_id: Some(linked_id),
            command: sidebar::ProjectCommand::NewTerminal,
        })));
        assert!(!app.device_ui.open);
        assert_eq!(app.active_workspace.as_deref(), Some(linked.as_path()));
        let focused = app.durable.focused.expect("new terminal is focused");
        let card = app
            .durable
            .cards
            .iter()
            .find(|card| card.id == focused)
            .unwrap();
        assert!(
            matches!(&card.kind, CardKind::Terminal(session) if session.launch.working_directory == linked),
            "{:?}",
            card.kind
        );

        // Rename and delete the created channel through their own controls.
        let created = app.durable.channels.last().unwrap().id;
        drop(app.update(Message::Sidebar(SidebarAction::RenameChannel(created))));
        drop(
            app.update(Message::ChromeUi(chrome_ui::Action::RenameChanged(
                "Remote work".into(),
            ))),
        );
        drop(app.update(Message::ChromeUi(chrome_ui::Action::RenameSubmit)));
        assert!(!app.device_ui.open);
        assert_eq!(
            app.durable
                .channels
                .iter()
                .find(|channel| channel.id == created)
                .unwrap()
                .title,
            "Remote work"
        );
        drop(app.update(Message::Sidebar(SidebarAction::DeleteRow(
            sidebar::SelectionRow::Channel(created),
        ))));
        drop(app.update(Message::ChannelUi(channel_ui::Action::ConfirmDelete)));
        assert!(!app.device_ui.open);
        assert!(
            app.channel_ui.is_deleting(created)
                || !app
                    .durable
                    .channels
                    .iter()
                    .any(|channel| channel.id == created)
        );

        // Show in file manager browses the project's main checkout, not its
        // Git directory, and a worktree row's own checkout.
        drop(app.update(Message::Sidebar(SidebarAction::ProjectCommand {
            project_id,
            worktree_id: None,
            command: sidebar::ProjectCommand::Reveal,
        })));
        assert!(app.device_ui.open);
        assert_eq!(app.device_ui.path, main.display().to_string());
        let settle = |app: &mut Cagents| {
            let generation = app.device_ui.generation;
            drop(app.update_device(Action::Loaded {
                generation,
                result: Err("offline".into()),
            }));
            drop(app.update_device(Action::Close));
            assert!(!app.device_ui.open);
        };
        settle(&mut app);

        drop(app.update(Message::Sidebar(SidebarAction::ProjectCommand {
            project_id,
            worktree_id: Some(linked_id),
            command: sidebar::ProjectCommand::Reveal,
        })));
        assert!(app.device_ui.open);
        assert_eq!(app.device_ui.panel, Panel::Files);
        assert_eq!(app.device_ui.path, linked.display().to_string());
        settle(&mut app);

        // New worktree uses the device's worktree tools at the main checkout.
        drop(app.update(Message::Sidebar(SidebarAction::NewWorktree {
            project_id,
            repository: main.join(".git"),
        })));
        assert!(app.device_ui.open);
        assert_eq!(app.device_ui.panel, Panel::Worktrees);
        assert_eq!(app.device_ui.path, main.display().to_string());
        settle(&mut app);

        // The selected checkout supplies the base branch and the project
        // supplies its managed directory, independent of the file browser.
        drop(app.update(Message::Sidebar(SidebarAction::ProjectCommand {
            project_id,
            worktree_id: Some(linked_id),
            command: sidebar::ProjectCommand::NewWorktreeFromBranch,
        })));
        app.device_ui.directory = PathBuf::from("/unrelated");
        assert!(app.device_ui.open);
        drop(app.update_device(Action::WorktreeBranch("topic/derived".into())));
        drop(app.update_device(Action::CreateWorktreeFromBranch));
        assert_eq!(
            app.device_ui.pending,
            Some(Operation::Git {
                root: main.clone(),
                operation: GitOperation::CreateWorktreeFromBranch {
                    repository: main.join(".git"),
                    name: "topic-derived".into(),
                    branch: "topic/derived".into(),
                    base: "feature".into(),
                },
            })
        );
        let generation = app.device_ui.generation;
        drop(app.update_device(Action::Loaded {
            generation,
            result: Err("The starting branch no longer exists.".into()),
        }));
        assert!(app.device_ui.open);
        assert_eq!(
            app.device_ui.worktree_source.as_ref().unwrap().branch,
            "topic/derived"
        );
        assert!(
            app.device_ui
                .notice
                .as_deref()
                .unwrap()
                .contains("starting branch")
        );
        drop(app.update_device(Action::Close));
        assert!(!app.device_ui.open);
        assert!(app.device_ui.worktree_source.is_none());

        // Deleting a linked worktree asks first, in the same confirmation
        // as a local one, rather than sending the user to the device tools.
        let dismiss = |app: &mut Cagents| {
            drop(app.update(Message::ProjectUi(project_ui::Action::Dismiss)));
            assert!(!app.project_ui.modal_open());
        };
        for action in [
            SidebarAction::DeleteRow(sidebar::SelectionRow::Worktree(project_id, linked_id)),
            SidebarAction::ProjectCommand {
                project_id,
                worktree_id: Some(linked_id),
                command: sidebar::ProjectCommand::Delete,
            },
        ] {
            drop(app.update(Message::Sidebar(action.clone())));
            assert!(!app.device_ui.open, "{action:?}");
            assert!(app.project_ui.modal_open(), "{action:?}");
            dismiss(&mut app);
        }
        // So does Device worktrees' own Remove, for a checkout the sidebar
        // lists; the dialog gives way to the confirmation.
        drop(app.update_device(Action::OpenIn {
            path: Some(main.clone()),
            panel: Panel::Worktrees,
        }));
        app.device_ui.busy = false;
        app.device_ui.directory = main.clone();
        drop(app.update_device(Action::Git(GitOperation::RemoveWorktree {
            name: "feature".into(),
        })));
        assert!(!app.device_ui.open);
        assert!(app.project_ui.modal_open());
        dismiss(&mut app);
        drop(app.update(Message::Sidebar(SidebarAction::ProjectCommand {
            project_id,
            worktree_id: None,
            command: sidebar::ProjectCommand::NewWorktree,
        })));
        assert!(app.device_ui.open);
        assert!(app.device_ui.worktree_name.is_empty());
        settle(&mut app);

        // Several worktrees delete together, as they do locally.
        let main_id = app.sidebar_model.project(project_id).unwrap().worktrees[0].id;
        app.status = None;
        crate::app::tests::offer_sidebar_checkouts(&mut app);
        drop(
            app.update(Message::Sidebar(SidebarAction::SetWorktreeDisplay {
                project_id,
                mode: Some(crate::settings::SidebarWorktrees::Expanded),
            })),
        );
        drop(app.update(Message::Sidebar(SidebarAction::ClearRowSelection)));
        for worktree in [main_id, linked_id] {
            drop(app.update(Message::Sidebar(SidebarAction::SelectRows {
                row: sidebar::SelectionRow::Worktree(project_id, worktree),
                intent: sidebar::SelectionIntent::Toggle,
            })));
        }
        drop(app.update(Message::Sidebar(SidebarAction::DeleteSelectedRows)));
        assert!(!app.device_ui.open);
        assert!(
            app.sidebar_selection_ui.dialog.is_some(),
            "{:?}",
            app.status
        );
        drop(app.update(Message::SidebarSelection(
            sidebar_selection_ui::Action::Dismiss,
        )));
        drop(app.update(Message::Sidebar(SidebarAction::ClearRowSelection)));

        // A routed command waits behind an open dialog, as it does locally.
        drop(app.update_device(Action::OpenIn {
            path: Some(main.clone()),
            panel: Panel::Files,
        }));
        drop(app.update(Message::Sidebar(SidebarAction::ProjectCommand {
            project_id,
            worktree_id: None,
            command: sidebar::ProjectCommand::NewWorktree,
        })));
        assert_eq!(app.device_ui.panel, Panel::Files);
        settle(&mut app);

        // Before its checkouts load, a project's worktree tools still open in
        // its main checkout, never its Git directory.
        let unloaded = ProjectId::new();
        app.sidebar_model.projects.push(SidebarProject::new(
            unloaded,
            RepositoryId(unloaded.as_uuid()),
            "other".into(),
            PathBuf::from("/srv/device-only/other/.git"),
            Vec::new(),
            Vec::new(),
        ));
        drop(app.update(Message::Sidebar(SidebarAction::NewWorktree {
            project_id: unloaded,
            repository: "/srv/device-only/other/.git".into(),
        })));
        assert_eq!(app.device_ui.path, "/srv/device-only/other");
        settle(&mut app);

        // Confirming a worktree's deletion passes the device window's gate
        // rather than being refused as local work. Here, without session
        // storage, the dialog's own first check then declines it.
        drop(app.update(Message::Sidebar(SidebarAction::ProjectCommand {
            project_id,
            worktree_id: Some(linked_id),
            command: sidebar::ProjectCommand::Delete,
        })));
        assert!(app.project_ui.modal_open());
        app.status = None;
        drop(app.update(Message::ProjectUi(project_ui::Action::ConfirmDelete)));
        assert!(app.status.is_none(), "{:?}", app.status);
        assert!(
            format!("{:?}", app.project_ui).contains("Session storage is unavailable"),
            "{:?}",
            app.project_ui
        );
        dismiss(&mut app);

        // Remove project asks first, as locally, and says the files stay
        // on the device; nothing opens the device tools.
        app.status = None;
        drop(app.update(Message::Sidebar(SidebarAction::ProjectCommand {
            project_id,
            worktree_id: None,
            command: sidebar::ProjectCommand::Remove,
        })));
        assert!(!app.device_ui.open);
        assert!(app.status.is_none(), "{:?}", app.status);
        assert!(app.project_ui.modal_open());
        assert_eq!(
            project_ui::files_stay(),
            "on sidebar-test",
            "the confirmation names where the files stay"
        );
        // Its buttons answer it here rather than being refused as local work.
        drop(app.update(Message::ProjectUi(project_ui::Action::Dismiss)));
        assert!(!app.project_ui.modal_open());
        assert!(app.status.is_none(), "{:?}", app.status);
        // So does Delete on a selected project row.
        drop(app.update(Message::Sidebar(SidebarAction::DeleteRow(
            sidebar::SelectionRow::Project(project_id),
        ))));
        assert!(!app.device_ui.open);
        assert!(app.project_ui.modal_open());
        drop(app.update(Message::ProjectUi(project_ui::Action::Dismiss)));
        assert!(!app.project_ui.modal_open());

        // Confirming starts the removal rather than being refused as local
        // work; the device's answer arrives later.
        drop(app.update(Message::Sidebar(SidebarAction::ProjectCommand {
            project_id,
            worktree_id: None,
            command: sidebar::ProjectCommand::Remove,
        })));
        drop(app.update(Message::ProjectUi(project_ui::Action::ConfirmRemove)));
        assert!(!app.project_ui.modal_open());
        assert!(app.status.is_none(), "{:?}", app.status);
        assert!(app.project_ui.removing.contains_key(&main.join(".git")));

        // Removing it compares the device's paths as the device reported
        // them, never resolving one on this computer's disk.
        let resolutions = project_ui::scope_resolutions();
        assert!(
            project_ui::device_aware_scope_contains(&[main.clone()], &linked),
            "device paths compare as the device reported them"
        );
        assert_eq!(project_ui::scope_resolutions(), resolutions);
    }

    #[test]
    fn linked_coordinates_preserve_unicode_boundaries_and_clamp_to_the_file() {
        let mut state = State {
            content: text_editor::Content::with_text("first\néx"),
            ..State::default()
        };
        state.jump_to_fragment("L2:2");
        assert_eq!(
            state.content.cursor().position,
            text_editor::Position { line: 1, column: 2 }
        );
        state.jump_to_fragment("L99:99");
        assert_eq!(
            state.content.cursor().position,
            text_editor::Position { line: 1, column: 3 }
        );
    }

    fn editor_revision(inode: u64) -> FileRevision {
        serde_json::from_value(serde_json::json!({
            "device": 3, "inode": inode, "changed_seconds": 7, "changed_nanoseconds": 9,
        }))
        .unwrap()
    }

    fn acknowledge_editor_save(app: &mut Cagents, durability_error: Option<&str>) {
        let generation = app.device_ui.generation;
        drop(app.update_device(Action::EditorLoaded {
            generation,
            result: Ok(editor::Reply::Saved(editor::Saved {
                revision: Some(editor_revision(generation + 10)),
                durability_error: durability_error.map(str::to_owned),
            })),
        }));
    }

    fn loaded_file() -> Cagents {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.device_ui.open = true;
        app.device_ui.directory = "/remote/project".into();
        app.device_ui.path = "/remote/project".into();
        drop(app.update_device(Action::Read("first".into())));
        drop(app.update_device(Action::EditorLoaded {
            generation: app.device_ui.generation,
            result: Ok(editor::Reply::Read(editor::Loaded {
                text: "original".into(),
                revision: Some(editor_revision(1)),
            })),
        }));
        assert!(!app.device_ui.dirty());
        app.device_ui.replace_content_text("unsaved draft");
        app
    }

    /// Files shows a file a copy saved again however it names it: from the
    /// file's own folder, or from a folder above it as a project or a chat
    /// link opens it. A different file, or one with edits in Files, stays.
    #[test]
    fn files_reloads_the_file_a_copy_saved_by_its_whole_path() {
        for (directory, file) in [
            ("/remote/project/docs", "notes.md"),
            ("/remote/project", "docs/notes.md"),
        ] {
            let mut app = super::super::tests::context_inspector_test_app(false);
            app.device_ui.open = true;
            app.device_ui.directory = directory.into();
            app.device_ui.path = directory.into();
            drop(app.update_device(Action::Read(file.into())));
            drop(app.update_device(Action::EditorLoaded {
                generation: app.device_ui.generation,
                result: Ok(editor::Reply::Read(editor::Loaded {
                    text: "notes".into(),
                    revision: Some(editor_revision(1)),
                })),
            }));
            assert!(!app.device_ui.busy);

            drop(app.reload_device_file_saved_elsewhere(
                Path::new("/remote/project/docs"),
                Path::new("other.md"),
            ));
            assert!(!app.device_ui.busy, "another file stays");

            app.device_ui.replace_content_text("edited in Files");
            drop(app.reload_device_file_saved_elsewhere(
                Path::new("/remote/project/docs"),
                Path::new("notes.md"),
            ));
            assert!(!app.device_ui.busy, "edits in Files stay");

            app.device_ui.replace_content_text("notes");
            drop(app.reload_device_file_saved_elsewhere(
                Path::new("/remote/project/docs"),
                Path::new("notes.md"),
            ));
            assert!(
                matches!(
                    &app.device_ui.pending,
                    Some(Operation::Read { root, path })
                        if root == Path::new(directory) && path == Path::new(file)
                ),
                "{directory} {file}: {:?}",
                app.device_ui.pending
            );
        }
    }

    #[test]
    fn markdown_opens_rendered_and_toggles_to_its_text_and_back() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.device_ui.open = true;
        app.device_ui.directory = "/remote/project".into();
        app.device_ui.path = "/remote/project".into();
        drop(app.update_device(Action::Read("notes.md".into())));
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Text("# Plan\n\nFirst".into())),
        }));
        assert!(app.device_ui.preview.is_some(), "Markdown opens rendered");

        drop(app.update_device(Action::Preview(false)));
        assert!(app.device_ui.preview.is_none());
        app.device_ui.replace_content_text("# Plan\n\nSecond");
        drop(app.update_device(Action::Preview(true)));
        let rendered =
            |app: &Cagents| format!("{:?}", app.device_ui.preview.as_ref().unwrap().items);
        assert!(
            rendered(&app).contains("Second"),
            "the preview shows the draft"
        );

        drop(app.update_device(Action::DiscardChanges));
        assert!(app.device_ui.preview.is_some(), "discarding keeps the mode");
        assert!(
            rendered(&app).contains("First"),
            "and renders the saved text"
        );
    }

    #[test]
    fn plain_text_and_markdown_opened_at_a_place_show_their_text() {
        let mut app = loaded_file();
        assert!(
            app.device_ui.preview.is_none(),
            "a plain file has no preview"
        );
        drop(app.update_device(Action::Preview(true)));
        assert!(app.device_ui.preview.is_none());

        drop(app.update_device(Action::DiscardChanges));
        drop(app.update_device(Action::OpenFile {
            path: "/remote/project/notes.md".into(),
            fragment: Some("L2".into()),
        }));
        if matches!(&app.device_ui.pending, Some(Operation::List { .. })) {
            drop(app.update_device(Action::Loaded {
                generation: app.device_ui.generation,
                result: Ok(Reply::Directory {
                    path: "/remote/project".into(),
                    entries: vec![],
                }),
            }));
        }
        assert!(matches!(
            &app.device_ui.pending,
            Some(Operation::Read { .. })
        ));
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Text("# Plan\n\nFirst".into())),
        }));
        assert_eq!(app.device_ui.file, Some("notes.md".into()));
        assert!(
            app.device_ui.preview.is_none(),
            "a link to a line opens the text, where the line is"
        );
    }

    #[test]
    fn git_output_and_back_preserve_the_loaded_file_and_unsaved_draft() {
        let mut app = loaded_file();
        drop(app.update_device(Action::Git(GitOperation::Status)));
        assert_eq!(app.device_ui.panel, Panel::Changes);
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Text("git status output".into())),
        }));
        assert_eq!(app.device_ui.output, "git status output");
        drop(app.update_device(Action::BackToFile));
        assert_eq!(app.device_ui.panel, Panel::Files);
        assert_eq!(app.device_ui.file, Some("first".into()));
        assert_eq!(app.device_ui.directory, PathBuf::from("/remote/project"));
        assert_eq!(app.device_ui.original, "original");
        assert_eq!(app.device_ui.content.text(), "unsaved draft");
        drop(app.update_device(Action::Save));
        assert!(
            matches!(&app.device_ui.pending, Some(Operation::Write { path, expected, content, .. })
            if path == &PathBuf::from("first") && expected == "original" && content == "unsaved draft")
        );
    }

    #[test]
    fn derived_stage_path_follows_selection_but_keeps_an_explicit_path_within_its_root() {
        let mut app = loaded_file();
        drop(app.update_device(Action::DiscardChanges));
        drop(app.update_device(Action::Read("second".into())));
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Text("second content".into())),
        }));
        assert_eq!(app.device_ui.pathspec, "second");
        drop(app.update_device(Action::Pathspec("explicit".into())));
        drop(app.update_device(Action::Read("third".into())));
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Text("third content".into())),
        }));
        assert_eq!(app.device_ui.pathspec, "explicit");
        app.device_ui.path = "/another/project".into();
        drop(app.update_device(Action::Browse));
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Directory {
                path: "/another/project".into(),
                entries: Vec::new(),
            }),
        }));
        assert!(app.device_ui.pathspec.is_empty());
        assert!(app.device_ui.pathspec_auto);
    }

    #[test]
    fn opening_source_control_browses_the_requested_root_before_loading_status() {
        for (panel, expected) in [
            (Panel::Changes, GitOperation::Status),
            (Panel::Worktrees, GitOperation::Worktrees),
        ] {
            let mut app = super::super::tests::context_inspector_test_app(false);
            drop(app.update_device(Action::OpenIn {
                path: Some("/remote/project".into()),
                panel,
            }));
            assert!(
                matches!(&app.device_ui.pending, Some(Operation::List { path }) if path == &PathBuf::from("/remote/project"))
            );
            drop(app.update_device(Action::Loaded {
                generation: app.device_ui.generation,
                result: Ok(Reply::Directory {
                    path: "/remote/project".into(),
                    entries: Vec::new(),
                }),
            }));
            assert_eq!(app.device_ui.panel, panel);
            assert!(
                matches!(&app.device_ui.pending, Some(Operation::Git { root, operation }) if root == &PathBuf::from("/remote/project") && operation == &expected)
            );
        }
    }

    #[test]
    fn changes_keeps_drafts_typed_while_loading_the_root_and_git_status() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(app.update_device(Action::OpenIn {
            path: Some("/remote/project".into()),
            panel: Panel::Changes,
        }));
        drop(app.update_device(Action::Pathspec("src/lib.rs".into())));
        drop(app.update_device(Action::CommitMessage("Fix startup".into())));
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Directory {
                path: "/remote/project".into(),
                entries: Vec::new(),
            }),
        }));
        assert_eq!(app.device_ui.pathspec, "src/lib.rs");
        assert!(!app.device_ui.pathspec_auto);
        assert_eq!(app.device_ui.commit_message, "Fix startup");

        let generation = app.device_ui.generation;
        drop(app.update_device(Action::CommitMessage("Fix startup ordering".into())));
        drop(app.update_device(Action::Git(GitOperation::Commit {
            message: app.device_ui.commit_message.clone(),
        })));
        assert_eq!(app.device_ui.generation, generation);
        drop(app.update_device(Action::Loaded {
            generation,
            result: Ok(Reply::Text("Git status".into())),
        }));
        assert_eq!(app.device_ui.output, "Git status");
        assert_eq!(app.device_ui.commit_message, "Fix startup ordering");
    }

    #[test]
    fn committing_clears_only_an_unedited_message_on_success() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.device_ui.directory = "/remote/project".into();
        drop(app.update_device(Action::CommitMessage("Fix startup".into())));
        for (edit, result, expected) in [
            (None, Err("Commit rejected".into()), "Fix startup"),
            (
                Some("Next change"),
                Ok(Reply::Text("Committed".into())),
                "Next change",
            ),
            (None, Ok(Reply::Text("Committed again".into())), ""),
        ] {
            drop(app.update_device(Action::Git(GitOperation::Commit {
                message: app.device_ui.commit_message.clone(),
            })));
            if let Some(edit) = edit {
                drop(app.update_device(Action::CommitMessage(edit.into())));
            }
            drop(app.update_device(Action::Loaded {
                generation: app.device_ui.generation,
                result,
            }));
            assert_eq!(app.device_ui.commit_message, expected);
            assert!(!app.device_ui.busy);
        }
    }

    #[test]
    fn worktrees_keeps_drafts_typed_while_listing_worktrees() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.device_ui.directory = "/remote/project".into();
        drop(app.update_device(Action::Panel(Panel::Worktrees)));
        let generation = app.device_ui.generation;
        drop(app.update_device(Action::WorktreeName("fix-startup".into())));
        drop(app.update_device(Action::WorktreeBranch("fix/startup".into())));
        drop(app.update_device(Action::Git(GitOperation::CreateWorktree {
            name: app.device_ui.worktree_name.clone(),
            branch: app.device_ui.worktree_branch.clone(),
        })));
        assert_eq!(app.device_ui.generation, generation);
        drop(app.update_device(Action::Loaded {
            generation,
            result: Ok(Reply::Text("Existing worktrees".into())),
        }));
        assert_eq!(app.device_ui.worktree_output, "Existing worktrees");
        assert_eq!(app.device_ui.worktree_name, "fix-startup");
        assert_eq!(app.device_ui.worktree_branch, "fix/startup");
    }

    #[test]
    fn tool_modes_request_their_context_without_losing_an_unsaved_editor() {
        let mut app = loaded_file();
        app.device_ui.output = "Old output".into();
        drop(app.update_device(Action::Panel(Panel::Changes)));
        assert_eq!(app.device_ui.panel, Panel::Changes);
        assert_eq!(app.device_ui.pathspec, "first");
        assert_eq!(app.device_ui.output, "Old output");
        assert!(matches!(
            app.device_ui.pending,
            Some(Operation::Git {
                operation: GitOperation::Status,
                ..
            })
        ));
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Text("Git status".into())),
        }));
        drop(app.update_device(Action::Panel(Panel::Worktrees)));
        assert_eq!(app.device_ui.panel, Panel::Worktrees);
        assert_eq!(app.device_ui.output, "Git status");
        assert!(app.device_ui.worktree_output.is_empty());
        assert!(matches!(
            app.device_ui.pending,
            Some(Operation::Git {
                operation: GitOperation::Worktrees,
                ..
            })
        ));
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Text("Worktrees".into())),
        }));
        drop(app.update_device(Action::Panel(Panel::Files)));
        assert_eq!(app.device_ui.panel, Panel::Files);
        assert_eq!(app.device_ui.content.text(), "unsaved draft");
        assert_eq!(app.device_ui.output, "Git status");
        assert_eq!(app.device_ui.worktree_output, "Worktrees");
        assert!(app.device_ui.pending.is_none());
    }

    #[test]
    fn window_close_preserves_device_edits_until_explicit_resolution() {
        let mut app = loaded_file();
        let window = cosmic::iced::window::Id::unique();
        app.core.set_main_window_id(Some(window));
        drop(app.update(Message::WindowCloseRequested(window)));
        assert!(app.exit.is_none());
        assert_eq!(app.transient_work_close, Some(window));
        assert_eq!(app.device_ui.content.text(), "unsaved draft");
        drop(app.update(Message::ReturnToDeviceBeforeClose));
        assert!(app.transient_work_close.is_none());
        assert!(app.device_ui.open);
        drop(app.update_device(Action::Save));
        drop(app.update(Message::WindowCloseRequested(window)));
        assert!(
            app.exit.is_none(),
            "an in-flight save must keep the UI alive"
        );
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Err("write failed".into()),
        }));
        drop(app.update(Message::CancelTransientWorkClose));
        assert!(
            app.device_ui.dirty(),
            "failed save must not clear the dirty buffer"
        );
        drop(app.update(Message::WindowCloseRequested(window)));
        assert!(app.exit.is_none());
        drop(app.update(Message::CancelTransientWorkClose));
        drop(app.update_device(Action::DiscardChanges));
        drop(app.update(Message::WindowCloseRequested(window)));
        assert!(app.exit.is_some());
    }

    #[test]
    fn unsaved_file_blocks_navigation_and_close_until_explicit_save_or_discard() {
        for action in [
            Action::Close,
            Action::Open,
            Action::OpenFile {
                path: "/other/file.rs".into(),
                fragment: Some("L2".into()),
            },
            Action::OpenIn {
                path: Some("/other".into()),
                panel: Panel::Changes,
            },
            Action::Configure,
            Action::Browse,
            Action::Visit("/elsewhere".into()),
            Action::Read("second".into()),
            Action::OpenProject,
            Action::ChooseProject,
        ] {
            let mut app = loaded_file();
            let generation = app.device_ui.generation;
            drop(app.update_device(action));
            assert_eq!(app.device_ui.generation, generation);
            assert!(!app.device_ui.busy);
            assert!(app.device_ui.open);
            assert_eq!(app.device_ui.file, Some("first".into()));
            assert_eq!(app.device_ui.content.text(), "unsaved draft");
            assert!(
                app.device_ui
                    .notice
                    .as_deref()
                    .unwrap()
                    .contains("Unsaved changes")
            );
        }
        let mut app = loaded_file();
        // Escape follows the application's shared modal cancellation path.
        drop(app.cancel_form_dialog());
        assert!(app.device_ui.open);
        assert_eq!(app.device_ui.content.text(), "unsaved draft");
        drop(app.update_device(Action::DiscardChanges));
        assert_eq!(app.device_ui.content.text(), "original");
        assert!(!app.device_ui.dirty());
        drop(app.update_device(Action::Close));
        assert!(!app.device_ui.open);
        let mut app = loaded_file();
        drop(app.update_device(Action::Save));
        acknowledge_editor_save(&mut app, None);
        assert!(!app.device_ui.dirty());
        drop(app.update_device(Action::Read("second".into())));
        assert!(
            matches!(&app.device_ui.pending, Some(Operation::Read { path, .. }) if path == &PathBuf::from("second"))
        );
    }

    #[test]
    fn save_acknowledgement_leaves_edits_made_during_the_write_dirty() {
        for (durability_error, notice) in [
            (None, "Saved on device"),
            (
                Some("directory sync failed"),
                "Saved on device; durability could not be confirmed: directory sync failed",
            ),
        ] {
            let mut app = loaded_file();
            drop(app.update_device(Action::Save));
            let generation = app.device_ui.generation;
            drop(app.update_device(Action::Edit(text_editor::Action::Move(
                text_editor::Motion::DocumentEnd,
            ))));
            drop(app.update_device(Action::Edit(text_editor::Action::Edit(
                text_editor::Edit::Insert('!'),
            ))));
            assert_eq!(app.device_ui.content.text(), "unsaved draft!");

            drop(app.update_device(Action::Save));
            assert_eq!(app.device_ui.generation, generation);
            assert!(matches!(&app.device_ui.pending,
                Some(Operation::Write { expected, content, .. })
                    if expected == "original" && content == "unsaved draft"
            ));
            acknowledge_editor_save(&mut app, durability_error);
            assert!(!app.device_ui.busy);
            assert_eq!(app.device_ui.notice.as_deref(), Some(notice));
            assert_eq!(app.device_ui.content.text(), "unsaved draft!");
            assert!(app.device_ui.dirty());

            drop(app.update_device(Action::Save));
            assert!(matches!(&app.device_ui.pending,
                Some(Operation::Write { expected, content, .. })
                    if expected == "unsaved draft" && content == "unsaved draft!"
            ));
            acknowledge_editor_save(&mut app, None);
            assert_eq!(app.device_ui.content.text(), "unsaved draft!");
            assert!(!app.device_ui.dirty());
        }
    }

    /// Files opens the open file in this computer's app from the device's
    /// path while its dialog covers the workspace. The copy's progress, its
    /// failure and the opener's go to the dialog while it is open, since
    /// the window's notices can't be opened over it; what the copy is, saving
    /// back to the device or read-only and with or without the unsaved edits,
    /// is said once it has opened.
    #[test]
    fn files_opens_the_saved_file_in_this_computers_app() {
        let opening = |app: &Cagents| {
            app.device_file_opens
                .values()
                .map(|open| open.source.path().to_owned())
                .collect::<Vec<_>>()
        };
        // What the window's notices hold, which `update` reports `status` to.
        let in_window = |app: &Cagents, message: &str| {
            app.status
                .iter()
                .chain(app.notices.recent().map(|entry| &entry.notice))
                .any(|notice| notice.message == message)
        };
        let only = |app: &Cagents| {
            let mut ids = app.device_file_opens.keys().copied();
            let id = ids.next().unwrap();
            assert!(ids.next().is_none());
            id
        };
        let mut app = loaded_file();
        app.status = None;
        drop(app.update_device(Action::OpenInSystemApp));
        assert_eq!(opening(&app), [PathBuf::from("/remote/project/first")]);
        assert_eq!(
            app.device_ui.notice.as_deref(),
            Some("Opening first from the device…")
        );
        assert!(app.status.is_none(), "the dialog says it, not the window");
        assert!(app.device_ui.open && !app.device_ui.busy);
        assert_eq!(app.device_ui.content.text(), "unsaved draft");
        drop(app.update_device(Action::OpenInSystemApp));
        assert_eq!(
            opening(&app).len(),
            1,
            "a copy under way isn't started twice"
        );

        let id = only(&app);
        drop(app.update(Message::DeviceFileFetched(
            id,
            Ok(super::file_ui::Fetched {
                copy: "/cache/first".into(),
                save_back: Some(Err(super::file_ui::ReadOnly::Outdated)),
            }),
        )));
        assert_eq!(
            app.device_ui.notice.as_deref(),
            Some(
                "Opened first as saved on the device, without your unsaved edits here; \
                 save first to include them. The copy is read-only: the device runs an older \
                 cagents that can't take edits back; update it from the device banner."
            )
        );
        assert!(
            app.device_copies.is_empty(),
            "a read-only copy isn't watched"
        );
        drop(app.update(Message::SystemFileOpened {
            name: "first".into(),
            in_dialog: true,
            result: Err("no application handles it".into()),
        }));
        assert_eq!(
            app.device_ui.notice.as_deref(),
            Some("Couldn't open first in its default app: no application handles it")
        );
        assert!(!in_window(
            &app,
            "Couldn't open first in its default app: no application handles it"
        ));

        // A press after a save copies the saved file again rather than
        // joining the copy of what was saved before.
        let mut app = loaded_file();
        drop(app.update_device(Action::OpenInSystemApp));
        drop(app.update_device(Action::Save));
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Saved),
        }));
        assert!(!app.device_ui.dirty());
        drop(app.update_device(Action::OpenInSystemApp));
        assert_eq!(opening(&app).len(), 2);
        let saved = blake3::hash(b"unsaved draft");
        let (&id, _) = app
            .device_file_opens
            .iter()
            .find(|(_, open)| open.dialog.as_ref().unwrap().saved == Some(saved))
            .unwrap();
        let test = super::device_copy::tests::writable("/remote/project", "first", "unsaved draft");
        let copy = test.copy.clone();
        drop(app.update(Message::DeviceFileFetched(
            id,
            Ok(super::file_ui::Fetched {
                copy: copy.clone(),
                save_back: Some(Ok(test.writable.clone())),
            }),
        )));
        assert_eq!(
            app.device_ui.notice.as_deref(),
            Some("Opened first in this computer's app. Saves there go back to the device.")
        );
        assert!(
            app.device_copies
                .values()
                .any(|watched| watched.copy == copy),
            "a writable copy is watched"
        );

        // A failed copy says why in the dialog, or in the window's notices
        // once the dialog has closed.
        for close in [false, true] {
            let mut app = loaded_file();
            app.status = None;
            drop(app.update_device(Action::DiscardChanges));
            drop(app.update_device(Action::OpenInSystemApp));
            let id = only(&app);
            if close {
                drop(app.update_device(Action::Close));
                assert!(!app.device_ui.open);
            }
            drop(app.update(Message::DeviceFileFetched(
                id,
                Err("first isn't on the device any more.".into()),
            )));
            let error = "first isn't on the device any more.";
            assert_eq!(in_window(&app, error), close);
            if !close {
                assert_eq!(app.device_ui.notice.as_deref(), Some(error));
            }
        }

        let mut app = loaded_file();
        app.device_ui.busy = true;
        drop(app.update_device(Action::OpenInSystemApp));
        assert!(
            opening(&app).is_empty(),
            "nothing opens while the dialog is busy"
        );
        let mut app = loaded_file();
        app.device_ui.open = false;
        drop(app.update_device(Action::OpenInSystemApp));
        assert!(opening(&app).is_empty(), "only the open dialog asks");
    }

    /// A dialog on `/remote/project` listing a PDF, a text file, a linked
    /// file and a folder.
    fn listed_files() -> Cagents {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.device_ui.open = true;
        app.device_ui.directory = "/remote/project".into();
        app.device_ui.path = "/remote/project".into();
        let entry = |name: &str, directory, symlink| crate::device_service::Entry {
            name: name.into(),
            directory,
            symlink,
        };
        app.device_ui.entries = vec![
            entry("docs", true, false),
            entry("linked.pdf", false, true),
            entry("notes.txt", false, false),
            entry("report.pdf", false, false),
        ];
        app
    }

    /// What the dialog is copying here, by device path, and whether each
    /// copy started from loaded text.
    fn dialog_opens(app: &Cagents) -> Vec<(PathBuf, Option<blake3::Hash>)> {
        app.device_file_opens
            .values()
            .map(|open| {
                (
                    open.source.path().to_owned(),
                    open.dialog.as_ref().unwrap().saved,
                )
            })
            .collect()
    }

    /// A file Read refuses as binary, not UTF-8 or too large takes the open
    /// file's place, saying why and offering this computer's app, which
    /// copies the device's file at its absolute path. Any other failure
    /// stays a failure.
    #[test]
    fn a_file_files_cannot_show_offers_this_computers_app() {
        use crate::device_service::ReadRefusal;
        for refusal in [
            ReadRefusal::Binary,
            ReadRefusal::NotUtf8,
            ReadRefusal::TooLarge,
        ] {
            let mut app = listed_files();
            drop(app.update_device(Action::Read("notes.txt".into())));
            drop(app.update_device(Action::EditorLoaded {
                generation: app.device_ui.generation,
                result: Ok(editor::Reply::Read(editor::Loaded {
                    text: "notes".into(),
                    revision: Some(editor_revision(1)),
                })),
            }));
            drop(app.update_device(Action::Read("report.pdf".into())));
            // An editor read reports the daemon's refusal as its message
            // alone, from the editor operation or an older daemon's Read.
            drop(app.update_device(Action::EditorLoaded {
                generation: app.device_ui.generation,
                result: Err(refusal.message().into()),
            }));
            let refused = app.device_ui.refused.as_ref().expect("shown as refused");
            assert_eq!(refused.name, Path::new("report.pdf"));
            assert_eq!(refused.refusal, refusal);
            assert!(
                app.device_ui.file.is_none(),
                "nothing is left to edit or save"
            );
            assert!(app.device_ui.file_revision.is_none());
            assert!(!app.device_ui.dirty());
            assert_eq!(app.device_ui.content.text(), "");
            assert!(app.device_ui.notice.is_none(), "the placeholder says why");

            drop(app.update_device(Action::OpenListedInSystemApp("report.pdf".into())));
            assert_eq!(
                dialog_opens(&app),
                [(PathBuf::from("/remote/project/report.pdf"), None)]
            );
            assert_eq!(
                app.device_ui.notice.as_deref(),
                Some("Opening report.pdf from the device…")
            );
            let id = *app.device_file_opens.keys().next().unwrap();
            drop(app.update(Message::DeviceFileFetched(
                id,
                Ok(super::file_ui::Fetched {
                    copy: "/cache/report.pdf".into(),
                    save_back: Some(Err(super::file_ui::ReadOnly::NotText)),
                }),
            )));
            // Files can't save it either, so the notice offers no way back.
            assert_eq!(
                app.device_ui.notice.as_deref(),
                Some(
                    "Opened a read-only copy of report.pdf: only text files up to 512 KiB \
                     save back to the device."
                )
            );

            // A text file read next replaces it.
            drop(app.update_device(Action::Read("notes.txt".into())));
            drop(app.update_device(Action::EditorLoaded {
                generation: app.device_ui.generation,
                result: Ok(editor::Reply::Read(editor::Loaded {
                    text: "notes".into(),
                    revision: Some(editor_revision(1)),
                })),
            }));
            assert!(app.device_ui.refused.is_none());
            assert_eq!(app.device_ui.file.as_deref(), Some(Path::new("notes.txt")));
        }

        let mut app = listed_files();
        drop(app.update_device(Action::Read("report.pdf".into())));
        drop(app.update_device(Action::EditorLoaded {
            generation: app.device_ui.generation,
            result: Err("No such file or directory (os error 2)".into()),
        }));
        assert!(app.device_ui.refused.is_none());
        assert_eq!(
            app.device_ui.notice.as_deref(),
            Some("No such file or directory (os error 2)")
        );
    }

    /// A listed file's menu opens it in this computer's app without reading
    /// it first; the open file opens as saved, as the header's button does.
    /// Folders, linked files and names the listing doesn't show open nothing.
    #[test]
    fn a_listed_files_menu_opens_it_in_this_computers_app() {
        let mut app = listed_files();
        for name in ["docs", "linked.pdf", "elsewhere.pdf"] {
            drop(app.update_device(Action::OpenListedInSystemApp(name.into())));
        }
        assert!(app.device_file_opens.is_empty());
        drop(app.update_device(Action::OpenListedInSystemApp("report.pdf".into())));
        assert_eq!(
            dialog_opens(&app),
            [(PathBuf::from("/remote/project/report.pdf"), None)]
        );
        assert!(app.status.is_none(), "the dialog says it, not the window");

        // A text file opened from its menu saves back as one Files read.
        let mut app = listed_files();
        drop(app.update_device(Action::OpenListedInSystemApp("notes.txt".into())));
        let id = *app.device_file_opens.keys().next().unwrap();
        let test = super::device_copy::tests::writable("/remote/project", "notes.txt", "notes");
        drop(app.update(Message::DeviceFileFetched(
            id,
            Ok(super::file_ui::Fetched {
                copy: test.copy.clone(),
                save_back: Some(Ok(test.writable.clone())),
            }),
        )));
        assert_eq!(
            app.device_ui.notice.as_deref(),
            Some("Opened notes.txt in this computer's app. Saves there go back to the device.")
        );
        assert!(
            app.device_copies
                .values()
                .any(|watched| watched.copy == test.copy),
            "a writable copy is watched"
        );

        let mut app = loaded_file();
        drop(app.update_device(Action::OpenListedInSystemApp("first".into())));
        assert_eq!(
            dialog_opens(&app),
            [(
                PathBuf::from("/remote/project/first"),
                Some(blake3::hash(b"original"))
            )]
        );

        let mut app = listed_files();
        app.device_ui.busy = true;
        drop(app.update_device(Action::OpenListedInSystemApp("report.pdf".into())));
        assert!(app.device_file_opens.is_empty(), "nothing opens while busy");
        let mut app = listed_files();
        app.device_ui.open = false;
        drop(app.update_device(Action::OpenListedInSystemApp("report.pdf".into())));
        assert!(
            app.device_file_opens.is_empty(),
            "only the open dialog asks"
        );
    }

    /// A copy whose progress went to the window while the dialog was closed
    /// leaves no progress notice behind when it fails after the dialog
    /// reopened; the failure goes to the dialog.
    #[test]
    fn a_failed_copy_withdraws_its_progress_from_the_window() {
        let mut app = listed_files();
        drop(app.update_device(Action::OpenListedInSystemApp("report.pdf".into())));
        let id = *app.device_file_opens.keys().next().unwrap();
        drop(app.update_device(Action::Close));
        let part = crate::device_service::file_download::PART_BYTES as u64;
        drop(app.update(Message::DeviceFileProgress(id, 2 * part, 4 * part)));
        let key = NoticeKey::DeviceFileOpen(id);
        assert!(
            app.notices.has(key.clone())
                || app
                    .status
                    .as_ref()
                    .is_some_and(|notice| notice.key == Some(key.clone())),
            "the closed dialog's copy reports to the window"
        );
        app.device_ui.open = true;
        drop(app.update(Message::DeviceFileFetched(
            id,
            Err("report.pdf isn't on the device any more.".into()),
        )));
        assert!(!app.notices.has(key.clone()));
        assert!(
            !app.status
                .as_ref()
                .is_some_and(|notice| notice.key == Some(key.clone())),
            "no progress is left standing in the window"
        );
        assert_eq!(
            app.device_ui.notice.as_deref(),
            Some("report.pdf isn't on the device any more.")
        );
    }

    fn fail_device_save(app: &mut Cagents, message: &str, outcome_unknown: bool) {
        drop(app.update_device(Action::SaveFailed {
            generation: app.device_ui.generation,
            failure: FileSaveFailure {
                message: message.into(),
                outcome_unknown,
            },
        }));
    }

    #[test]
    fn a_legacy_file_keeps_selection_but_cannot_be_edited_until_reopened() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.device_ui.directory = "/remote/project".into();
        drop(app.update_device(Action::Read("notes".into())));
        drop(app.update_device(Action::EditorLoaded {
            generation: app.device_ui.generation,
            result: Ok(editor::Reply::Read(editor::Loaded {
                text: "legacy text".into(),
                revision: None,
            })),
        }));
        drop(app.update_device(Action::Edit(text_editor::Action::SelectAll)));
        assert_eq!(
            app.device_ui.content.selection().as_deref(),
            Some("legacy text")
        );
        drop(app.update_device(Action::Edit(text_editor::Action::Edit(
            text_editor::Edit::Insert('!'),
        ))));
        drop(app.update_device(Action::Save));
        assert_eq!(app.device_ui.content.text(), "legacy text");
        assert!(!app.device_ui.dirty());
        assert!(app.device_ui.pending.is_none());

        drop(app.update_device(Action::Read("notes".into())));
        drop(app.update_device(Action::EditorLoaded {
            generation: app.device_ui.generation,
            result: Ok(editor::Reply::Read(editor::Loaded {
                text: "after upgrade".into(),
                revision: Some(editor_revision(1)),
            })),
        }));
        drop(app.update_device(Action::Edit(text_editor::Action::SelectAll)));
        drop(app.update_device(Action::Edit(text_editor::Action::Edit(
            text_editor::Edit::Insert('!'),
        ))));
        assert!(app.device_ui.dirty());
        assert_eq!(app.device_ui.content.text(), "!");
    }

    #[test]
    fn a_legacy_read_cannot_resolve_an_unconfirmed_device_save() {
        let mut app = loaded_file();
        drop(app.update_device(Action::Save));
        fail_device_save(&mut app, "connection closed before replying", true);
        drop(app.update_device(Action::Save));
        drop(app.update_device(Action::SaveVerified {
            generation: app.device_ui.generation,
            result: Ok(editor::Loaded {
                text: "unsaved draft".into(),
                revision: None,
            }),
        }));
        assert!(app.device_ui.pending.is_none());
        assert!(app.device_ui.unconfirmed_save.is_some());
        assert_eq!(app.device_ui.file_revision, Some(editor_revision(1)));
        assert_eq!(app.device_ui.original, "original");
        assert_eq!(app.device_ui.content.text(), "unsaved draft");
        assert!(app.device_ui.dirty());
    }

    #[test]
    fn a_lost_device_save_reply_reconciles_the_submitted_bytes_before_writing_new_edits() {
        for observed in ["unsaved draft", "original"] {
            let mut app = loaded_file();
            drop(app.update_device(Action::Save));
            fail_device_save(&mut app, "connection closed before replying", true);
            assert_eq!(app.device_ui.original, "original");

            app.device_ui.replace_content_text("second draft");
            drop(app.update_device(Action::Save));
            let verifying = app.device_ui.generation;
            assert!(!app.device_ui.can_close());
            app.device_ui.replace_content_text("third draft");
            drop(app.update_device(Action::SaveVerified {
                generation: verifying,
                result: Ok(editor::Loaded {
                    text: observed.into(),
                    revision: Some(editor_revision(if observed == "original" { 1 } else { 2 })),
                }),
            }));
            assert_ne!(app.device_ui.generation, verifying);
            assert_eq!(app.device_ui.original, observed);
            assert!(matches!(&app.device_ui.pending,
                Some(Operation::Write { expected, content, .. })
                    if expected == observed && content == "second draft"
            ));

            acknowledge_editor_save(&mut app, None);
            assert_eq!(app.device_ui.original, "second draft");
            assert_eq!(app.device_ui.content.text(), "third draft");
            assert!(app.device_ui.dirty());
        }
    }

    #[test]
    fn verification_can_recognize_a_prior_save_that_published_while_a_retry_was_waiting() {
        let mut app = loaded_file();
        drop(app.update_device(Action::Save));
        fail_device_save(&mut app, "connection closed before replying", true);

        app.device_ui.replace_content_text("second draft");
        drop(app.update_device(Action::Save));
        drop(app.update_device(Action::SaveVerified {
            generation: app.device_ui.generation,
            result: Ok(editor::Loaded {
                text: "original".into(),
                revision: Some(editor_revision(1)),
            }),
        }));
        assert!(matches!(&app.device_ui.pending,
            Some(Operation::Write { expected, content, .. })
                if expected == "original" && content == "second draft"
        ));
        fail_device_save(&mut app, "file changed on the device", false);

        assert_eq!(
            app.device_ui.unconfirmed_save.as_ref().unwrap().submissions,
            HashSet::from([blake3::hash(b"unsaved draft")])
        );

        drop(app.update_device(Action::Save));
        drop(app.update_device(Action::SaveVerified {
            generation: app.device_ui.generation,
            result: Ok(editor::Loaded {
                text: "unsaved draft".into(),
                revision: Some(editor_revision(2)),
            }),
        }));
        assert!(matches!(&app.device_ui.pending,
            Some(Operation::Write { expected, content, .. })
                if expected == "unsaved draft" && content == "second draft"
        ));
        acknowledge_editor_save(&mut app, None);
        assert_eq!(app.device_ui.original, "second draft");
        assert!(!app.device_ui.dirty());
    }

    #[test]
    fn a_lost_device_save_reply_keeps_an_edit_back_to_the_original_dirty() {
        let mut app = loaded_file();
        drop(app.update_device(Action::Save));
        drop(app.update_device(Action::Edit(text_editor::Action::SelectAll)));
        drop(app.update_device(Action::Edit(text_editor::Action::Edit(
            text_editor::Edit::Paste(std::sync::Arc::new("original".into())),
        ))));
        assert_eq!(app.device_ui.content.text(), "original");

        fail_device_save(&mut app, "connection closed before replying", true);
        assert!(app.device_ui.dirty());
        drop(app.update_device(Action::Close));
        assert!(app.device_ui.open);

        drop(app.update_device(Action::Save));
        drop(app.update_device(Action::SaveVerified {
            generation: app.device_ui.generation,
            result: Ok(editor::Loaded {
                text: "unsaved draft".into(),
                revision: Some(editor_revision(2)),
            }),
        }));
        assert!(matches!(
            &app.device_ui.pending,
            Some(Operation::Write { expected, content, .. })
                if expected == "unsaved draft" && content == "original"
        ));
        fail_device_save(&mut app, "connection closed before replying again", true);
        assert!(app.device_ui.dirty());
        drop(app.update_device(Action::DiscardChanges));
        assert!(!app.device_ui.dirty());
        drop(app.update_device(Action::Close));
        assert!(!app.device_ui.open);
    }

    #[test]
    fn verification_of_a_lost_device_save_reply_never_reloads_a_dirty_editor() {
        let mut app = loaded_file();
        drop(app.update_device(Action::Save));
        fail_device_save(&mut app, "connection closed before replying", true);
        app.device_ui.replace_content_text("new edits");

        drop(app.update_device(Action::Save));
        let generation = app.device_ui.generation;
        drop(app.update_device(Action::SaveVerified {
            generation: generation.wrapping_sub(1),
            result: Ok(editor::Loaded {
                text: "unsaved draft".into(),
                revision: Some(editor_revision(2)),
            }),
        }));
        assert!(app.device_ui.busy());
        drop(app.update_device(Action::SaveVerified {
            generation,
            result: Err("device offline".into()),
        }));
        assert!(!app.device_ui.busy());

        drop(app.update_device(Action::Save));
        drop(app.update_device(Action::SaveVerified {
            generation: app.device_ui.generation,
            result: Ok(editor::Loaded {
                text: "other person's edits".into(),
                revision: Some(editor_revision(3)),
            }),
        }));
        assert!(!app.device_ui.busy());
        assert!(app.device_ui.pending.is_none());
        assert_eq!(app.device_ui.original, "original");
        assert_eq!(app.device_ui.content.text(), "new edits");
        assert!(app.device_ui.dirty());
        assert!(
            app.device_ui
                .notice
                .as_deref()
                .unwrap()
                .contains("changed on the device")
        );

        app.device_ui.replace_content_text("unsaved draft");
        drop(app.update_device(Action::Save));
        drop(app.update_device(Action::SaveVerified {
            generation: app.device_ui.generation,
            result: Ok(editor::Loaded {
                text: "unsaved draft".into(),
                revision: Some(editor_revision(2)),
            }),
        }));
        assert!(!app.device_ui.busy());
        assert!(app.device_ui.pending.is_none());
        assert!(!app.device_ui.dirty());
    }

    #[test]
    fn device_save_verification_checks_the_revision_even_when_the_bytes_match() {
        for submitted_baseline in [false, true] {
            let mut app = loaded_file();
            let original = editor_revision(4);
            let replacement = editor_revision(5);
            app.device_ui.file_revision = Some(original);
            if submitted_baseline {
                app.device_ui.replace_content_text("original");
            }
            drop(app.update_device(Action::Save));
            fail_device_save(&mut app, "connection closed before replying", true);
            drop(app.update_device(Action::Save));
            drop(app.update_device(Action::SaveVerified {
                generation: app.device_ui.generation,
                result: Ok(editor::Loaded {
                    text: "original".into(),
                    revision: Some(replacement),
                }),
            }));
            assert!(app.device_ui.pending.is_none());
            if submitted_baseline {
                assert_eq!(app.device_ui.file_revision, Some(replacement));
                assert!(!app.device_ui.dirty());
            } else {
                assert_eq!(app.device_ui.file_revision, Some(original));
                assert_eq!(app.device_ui.content.text(), "unsaved draft");
                assert!(
                    app.device_ui
                        .notice
                        .as_deref()
                        .unwrap()
                        .contains("changed on the device")
                );
            }
        }
    }

    #[test]
    fn queued_reads_cannot_rebind_a_pending_file_or_accept_a_stale_reply() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.device_ui.directory = "/remote/project".into();
        drop(app.update_device(Action::Read("first".into())));
        let generation = app.device_ui.generation;
        drop(app.update_device(Action::Read("second".into())));
        drop(app.update_device(Action::Path("/remote/other".into())));
        assert!(!app.device_ui.can_browse());
        drop(app.update_device(Action::Browse));
        assert_eq!(app.device_ui.generation, generation);
        assert!(app.device_ui.queued_browse_caption().is_none());
        assert!(app.device_ui.file.is_none());
        drop(app.update_device(Action::Loaded {
            generation: generation.wrapping_add(1),
            result: Ok(Reply::Text("wrong".into())),
        }));
        assert!(app.device_ui.busy);
        drop(app.update_device(Action::Loaded {
            generation,
            result: Ok(Reply::Text("first content".into())),
        }));
        assert_eq!(app.device_ui.file, Some("first".into()));
        assert_eq!(app.device_ui.original, "first content");
        assert!(!app.device_ui.busy);
        assert_eq!(app.device_ui.path, "/remote/other");
        drop(app.update_device(Action::Read("second".into())));
        let generation = app.device_ui.generation;
        drop(app.update_device(Action::Loaded {
            generation,
            result: Err("unreadable".into()),
        }));
        assert_eq!(app.device_ui.file, Some("first".into()));
        assert_eq!(app.device_ui.original, "first content");
    }

    #[test]
    fn device_windows_offer_to_resume_the_devices_conversations() {
        const CHILD: &str = "CAGENTS_TEST_REMOTE_RESUME";
        const TEST: &str =
            "app::device_ui::tests::device_windows_offer_to_resume_the_devices_conversations";
        let resume = |entries: &[(String, String, Message)]| {
            entries
                .iter()
                .any(|(_, _, message)| matches!(message, Message::ResumeConversation(_)))
        };
        let device_only = std::path::Path::new("/srv/cagents-test-only-on-the-device");
        if std::env::var_os(CHILD).is_none() {
            // A local window offers it everywhere, and finds a folder gone
            // by looking for it here.
            let app = super::super::tests::context_inspector_test_app(false);
            assert!(app.directory_gone(device_only));
            assert!(resume(&app.palette_entries()));
            assert!(
                chrome_ui::new_tab_choices()
                    .any(|(_, _, kind, _)| matches!(kind, chrome_ui::NewTab::Resume))
            );
            let root = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        crate::device::save(crate::device::Device {
            name: "resume-test".into(),
            host: "build-host".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        crate::device::select(Some("resume-test")).unwrap();
        // The device's daemon reads its histories (#688), so a device window
        // offers Resume conversation wherever a local one does.
        let mut app = super::super::tests::context_inspector_test_app(false);
        assert!(resume(&app.palette_entries()));
        assert!(
            chrome_ui::new_tab_choices()
                .any(|(_, _, kind, _)| matches!(kind, chrome_ui::NewTab::Resume))
        );
        // A device's folder exists there, not here: it is gone only once the
        // device says so.
        let mut recipe = super::super::tests::launch_recipe("/var/tmp");
        recipe.working_directory = device_only.to_path_buf();
        let launch = crate::chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe,
            session_id: Some("a1b2c3d4-1111-4111-8111-123456789abc".into()),
            draft_model: None,
        };
        // Missing here too, yet its Claude history stays live until the
        // device reports the folder gone.
        assert!(launch.needs_read_only_history());
        assert!(!app.directory_gone(device_only));
        assert!(!app.reads_history_only(&launch));
        app.resume_ui.missing.insert(device_only.to_path_buf());
        assert!(app.directory_gone(device_only));
        assert!(app.reads_history_only(&launch));
    }

    #[test]
    fn device_project_discovery_waits_for_the_writer_and_can_be_cancelled() {
        for cancel in [false, true] {
            let mut app = super::super::tests::context_inspector_test_app(false);
            let (send, queued) = workspace_model_sync::test_model_channel();
            app.workspace_model_tx = send;
            app.workspace_model.identity = uuid::Uuid::new_v4();
            let path = PathBuf::from("/srv/project");
            let key = path.join(".git");
            app.device_ui.generation = 1;
            app.device_ui.open = true;
            app.device_ui.choosing = true;
            app.device_ui.busy = true;
            app.device_ui.pending = Some(Operation::Discover { path: path.clone() });
            app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));

            drop(app.update_device(Action::Loaded {
                generation: 1,
                result: Ok(Reply::Project {
                    path,
                    key: key.clone(),
                    kind: ProjectKind::Git,
                }),
            }));
            assert!(app.device_ui.open && app.device_ui.choosing);
            assert!(app.device_ui.entering.is_none());
            assert!(queued.try_recv().is_err());
            assert_eq!(
                app.device_ui.opening_caption().as_deref(),
                Some("Opening project…")
            );
            if cancel {
                drop(app.update_device(Action::Close));
                assert_eq!(app.device_ui.opening_caption(), None);
            }

            app.set_workspace_reopening(None);
            drop(app.resume_device_workspace_open());
            if cancel {
                assert!(!app.device_ui.open && !app.device_ui.choosing);
            } else {
                let request = queued.try_recv_request().unwrap();
                assert!(
                    matches!(&request.edit, crate::workspace_model::ModelEdit::OpenProject { repository, .. } if *repository == key)
                );
                assert!(request.reopen.is_none());
                assert!(app.device_ui.open && app.device_ui.choosing && app.device_ui.busy);
                accept_device_project_pick(&mut app, request);
                assert!(!app.device_ui.open && !app.device_ui.choosing);
            }
            drop(app.resume_device_workspace_open());
            assert!(queued.try_recv().is_err());
        }
    }

    #[test]
    fn device_discovery_keeps_the_close_seen_before_waiting_for_the_writer() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (send, queued) = workspace_model_sync::test_model_channel();
        app.workspace_model_tx = send;
        let registry = uuid::Uuid::new_v4();
        let path = PathBuf::from("/srv/project");
        let key = path.join(".git");
        let first = crate::workspace_model::WorkspaceModel {
            identity: registry,
            sequence: 3,
            closed_projects: vec![key.clone()],
            ..Default::default()
        };
        assert!(app.install_workspace_model_snapshot(first.clone()));
        app.device_ui.open = true;
        app.device_ui.choosing = true;
        app.device_ui.path = path.display().to_string();
        drop(app.update_device(Action::OpenProject));
        let generation = app.device_ui.generation;
        app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));
        drop(app.update_device(Action::Loaded {
            generation,
            result: Ok(Reply::Project {
                path,
                key: key.clone(),
                kind: ProjectKind::Git,
            }),
        }));
        assert!(queued.try_recv().is_err());

        assert!(
            app.install_workspace_model_snapshot(crate::workspace_model::WorkspaceModel {
                sequence: 10,
                ..first
            })
        );
        app.set_workspace_reopening(None);
        drop(app.resume_device_workspace_open());
        let request = queued.try_recv_request().unwrap();
        assert!(
            matches!(request.edit, crate::workspace_model::ModelEdit::ReopenProject { repository, .. } if repository == key)
        );
        assert_eq!(
            request.reopen.unwrap().observed_close,
            crate::workspace_model::ProjectCloseObservation {
                registry,
                through: 3
            },
        );
    }

    #[test]
    fn chooser_keeps_folder_edits_when_the_home_listing_arrives() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(app.update_device(Action::ChooseProject));
        assert!(app.device_ui.choosing && app.device_ui.busy);
        drop(app.update_device(Action::Path("/remote/my project/".into())));
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Directory {
                path: "/remote/home".into(),
                entries: vec![crate::device_service::Entry {
                    name: "projects".into(),
                    directory: true,
                    symlink: false,
                }],
            }),
        }));
        assert_eq!(app.device_ui.directory, Path::new("/remote/home"));
        assert_eq!(app.device_ui.entries[0].name, "projects");
        assert_eq!(app.device_ui.path, "/remote/my project/");
        assert!(!app.device_ui.busy);
    }

    #[test]
    fn chooser_and_files_browse_the_latest_submitted_folder_after_a_directory_read() {
        for (open, first_result) in [
            (Action::ChooseProject, Err("Home unavailable".into())),
            (
                Action::Open,
                Ok(Reply::Directory {
                    path: "/remote/home".into(),
                    entries: Vec::new(),
                }),
            ),
        ] {
            let mut app = super::super::tests::context_inspector_test_app(false);
            drop(app.update_device(open));
            assert!(app.device_ui.can_browse());
            let home_generation = app.device_ui.generation;
            for path in ["/remote/first", "/remote/second/"] {
                drop(app.update_device(Action::Path(path.into())));
                drop(app.update_device(Action::Browse));
                assert_eq!(app.device_ui.generation, home_generation);
            }
            drop(app.update_device(Action::Path("/remote/third".into())));
            drop(app.update_device(Action::Loaded {
                generation: home_generation,
                result: first_result,
            }));
            let browse_generation = app.device_ui.generation;
            assert_ne!(browse_generation, home_generation);
            assert!(
                matches!(&app.device_ui.pending, Some(Operation::List { path })
                if path.as_os_str() == "/remote/second/")
            );
            assert!(app.device_ui.notice.is_none());
            assert_eq!(app.device_ui.path, "/remote/third");

            drop(app.update_device(Action::Loaded {
                generation: browse_generation,
                result: Ok(Reply::Directory {
                    path: "/remote/second".into(),
                    entries: Vec::new(),
                }),
            }));
            assert_eq!(app.device_ui.directory, Path::new("/remote/second"));
            assert_eq!(app.device_ui.path, "/remote/third");
            assert!(!app.device_ui.busy);
        }
    }

    #[test]
    fn a_late_window_reply_cannot_let_browse_swallow_a_commit_result() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.device_ui.directory = "/remote/project".into();
        drop(app.update_device(Action::OpenIn {
            path: Some("/remote/project".into()),
            panel: Panel::Changes,
        }));
        let listing = app.device_ui.generation;
        // Replay the reply independently of the window-open admission guard.
        drop(app.update_device(Action::DeviceOpened {
            device: "other-device".into(),
            result: Ok(None),
            replace: false,
            source_token: None,
        }));
        drop(app.update_device(Action::CommitMessage("Fix startup".into())));
        let commit = Action::Git(GitOperation::Commit {
            message: "Fix startup".into(),
        });
        drop(app.update_device(commit.clone()));
        drop(app.update_device(Action::Path("/remote/queued".into())));
        drop(app.update_device(Action::Browse));
        drop(app.update_device(Action::Loaded {
            generation: listing,
            result: Ok(Reply::Directory {
                path: "/remote/project".into(),
                entries: Vec::new(),
            }),
        }));
        assert!(
            matches!(&app.device_ui.pending, Some(Operation::List { path })
            if path == Path::new("/remote/queued"))
        );
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Directory {
                path: "/remote/queued".into(),
                entries: Vec::new(),
            }),
        }));
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Text("Git status".into())),
        }));

        drop(app.update_device(commit));
        let committing = app.device_ui.generation;
        drop(app.update_device(Action::Path("/remote/later".into())));
        drop(app.update_device(Action::Browse));
        drop(app.update_device(Action::Loaded {
            generation: committing,
            result: Ok(Reply::Text("Committed".into())),
        }));
        assert_eq!(app.device_ui.output, "Committed");
        assert!(app.device_ui.commit_message.is_empty());
        assert!(!app.device_ui.busy);
        assert!(app.device_ui.pending.is_none());
    }

    #[test]
    fn a_device_configuration_reply_does_not_unlock_a_pending_operation() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(app.update_device(Action::OpenAt("/remote/project".into())));
        drop(app.update_device(Action::ConfigSaved(Err("Save failed".into()))));
        assert!(app.device_ui.busy);
        assert_eq!(app.device_ui.notice.as_deref(), Some("Save failed"));
    }

    #[test]
    fn reopening_the_chooser_clears_old_folders_during_home_and_queued_reads() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(app.update_device(Action::ChooseProject));
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Directory {
                path: "/remote/old".into(),
                entries: vec![crate::device_service::Entry {
                    name: "old-folder".into(),
                    directory: true,
                    symlink: false,
                }],
            }),
        }));
        drop(app.update_device(Action::Close));
        drop(app.update_device(Action::ChooseProject));
        assert!(app.device_ui.entries.is_empty());
        drop(app.update_device(Action::Path("/remote/new".into())));
        drop(app.update_device(Action::Browse));
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Directory {
                path: "/remote/home".into(),
                entries: vec![crate::device_service::Entry {
                    name: "home-folder".into(),
                    directory: true,
                    symlink: false,
                }],
            }),
        }));
        assert!(app.device_ui.busy);
        assert!(app.device_ui.entries.is_empty());
    }

    #[test]
    fn a_failed_home_read_leaves_no_parent_in_a_reopened_chooser() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.device_ui.directory = "/remote/old/folder".into();
        drop(app.update_device(Action::ChooseProject));
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Err("Home unavailable".into()),
        }));
        assert!(app.device_ui.directory.parent().is_none());
        assert_eq!(app.device_ui.notice.as_deref(), Some("Home unavailable"));
    }

    #[test]
    fn submitting_the_folder_already_loading_drops_the_queued_browse() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(app.update_device(Action::OpenAt("/remote/loading".into())));
        let generation = app.device_ui.generation;
        drop(app.update_device(Action::Path("/remote/queued".into())));
        drop(app.update_device(Action::Browse));
        assert_eq!(
            app.device_ui.queued_browse_caption().as_deref(),
            Some("Waiting to go to queued…")
        );
        drop(app.update_device(Action::Path("/remote/loading/".into())));
        drop(app.update_device(Action::Browse));
        drop(app.update_device(Action::Loaded {
            generation,
            result: Ok(Reply::Directory {
                path: "/remote/loading".into(),
                entries: Vec::new(),
            }),
        }));
        assert_eq!(app.device_ui.generation, generation);
        assert_eq!(app.device_ui.path, "/remote/loading");
        assert!(!app.device_ui.busy);
    }

    #[test]
    fn an_empty_files_path_does_not_replace_a_queued_browse_or_start_a_read() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(app.update_device(Action::Open));
        drop(app.update_device(Action::Path("/remote/projects".into())));
        drop(app.update_device(Action::Browse));
        drop(app.update_device(Action::Path(String::new())));
        drop(app.update_device(Action::Browse));
        assert_eq!(
            app.device_ui.queued_browse_caption().as_deref(),
            Some("Waiting to go to projects…")
        );

        drop(app.update_device(Action::Close));
        drop(app.update_device(Action::Browse));
        assert!(app.device_ui.pending.is_none());
    }

    #[test]
    fn cancelling_the_chooser_abandons_its_queued_browse() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(app.update_device(Action::ChooseProject));
        let home_generation = app.device_ui.generation;
        drop(app.update_device(Action::Path("/remote/queued".into())));
        drop(app.update_device(Action::Browse));
        drop(app.update_device(Action::Close));
        drop(app.update_device(Action::Loaded {
            generation: home_generation,
            result: Ok(Reply::Directory {
                path: "/remote/home".into(),
                entries: Vec::new(),
            }),
        }));
        assert!(!app.device_ui.open && !app.device_ui.busy);
        assert!(app.device_ui.pending.is_none() && app.device_ui.directory_read.is_none());
    }

    /// Closes the open dialog and returns the device project entry its
    /// closing releases.
    /// The one device project entry `task` releases.
    fn released_entry(task: Task<Message>) -> Message {
        let entries = super::super::tests::ready_app_messages(task)
            .into_iter()
            .filter(|message| matches!(message, Message::EnterDeviceProject))
            .collect::<Vec<_>>();
        let [entry] = <[Message; 1]>::try_from(entries).expect("the entry is released once");
        entry
    }

    /// The entry closing the open dialog releases.
    fn released_device_entry(app: &mut Cagents) -> Message {
        released_entry(app.update(Message::CancelDialog))
    }

    /// A device project, `demo`, whose main checkout the device has listed.
    struct ListedProject {
        id: ProjectId,
        key: PathBuf,
        main: PathBuf,
    }

    impl ListedProject {
        fn install(app: &mut Cagents) -> Self {
            let key = PathBuf::from("/srv/device-only/demo/.git");
            let main = PathBuf::from("/srv/device-only/demo");
            let id = ProjectId::new();
            let mut project = SidebarProject::new(
                id,
                RepositoryId(id.as_uuid()),
                "demo".into(),
                key.clone(),
                Vec::new(),
                Vec::new(),
            );
            project.device_primary = Some(main.clone());
            project.worktrees = vec![SidebarWorktree::from_repository(
                &WorktreeRecord {
                    id: crate::repository::stable_worktree_id(&main),
                    path: main.clone(),
                    branch: Some("refs/heads/main".into()),
                    head_oid: None,
                    detached: false,
                    bare: false,
                    lock: crate::repository::WorktreeLock::default(),
                    prunable_reason: None,
                    created_at_unix_ms: None,
                },
                None,
            )];
            app.sidebar_model.projects.push(project);
            Self { id, key, main }
        }

        /// The user has just chosen its main checkout in the chooser.
        fn choose(&self, app: &mut Cagents) {
            app.device_ui.entering = Some(ProjectEntry {
                repository: self.key.clone(),
                path: self.main.clone(),
                kind: ProjectEntryKind::Choose,
                held_registry: None,
            });
        }
    }

    /// Whether the window has said `message`, now or in its notice history.
    fn noticed(app: &Cagents, message: &str) -> bool {
        app.status
            .iter()
            .chain(app.notices.entries.iter().map(|entry| &entry.notice))
            .any(|notice| notice.message == message)
    }

    fn queued_entries(app: &Cagents) -> usize {
        app.deferred_navigation
            .iter()
            .filter(|message| matches!(message, Message::EnterDeviceProject))
            .count()
    }

    /// A listed device project waits only for a dialog or a save, as a local
    /// open does: unsaved edits in the focused pane don't hold it back, and
    /// a project gone meanwhile takes its entry with it.
    #[test]
    fn a_listed_device_project_waits_only_for_a_dialog() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        super::super::tests::insert_dirty_repository(&mut app, card);
        let project = ListedProject::install(&mut app);
        let workspace_before = app.active_workspace.clone();

        // Under a dialog the entry waits, once however often it is tried,
        // and the window stays where it is.
        project.choose(&mut app);
        app.resume_ui.open = true;
        drop(app.enter_chosen_device_project());
        drop(app.enter_chosen_device_project());
        assert!(app.device_ui.entering.is_some());
        assert_eq!(queued_entries(&app), 1);
        assert_eq!(app.active_workspace, workspace_before);
        // Closing the dialog releases it, though the focused pane is still
        // unsaved, and the window moves to the project.
        let replay = released_device_entry(&mut app);
        assert!(
            matches!(&app.cards[&card], CardRuntime::Repository(runtime) if runtime.is_dirty())
        );
        assert_eq!(queued_entries(&app), 0);
        drop(app.update(replay));
        assert!(app.device_ui.entering.is_none());
        assert_eq!(queued_entries(&app), 0);
        assert_eq!(
            app.active_workspace.as_deref(),
            Some(project.main.as_path())
        );

        // A project removed while its entry waited is not entered later.
        project.choose(&mut app);
        app.resume_ui.open = true;
        drop(app.enter_chosen_device_project());
        app.sidebar_model.projects.clear();
        let replay = released_device_entry(&mut app);
        drop(app.update(replay));
        assert!(app.device_ui.entering.is_none());
    }

    /// Unsaved edits alone never hold the entry: the window moves at once.
    #[test]
    fn unsaved_edits_alone_do_not_hold_a_device_project_entry() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        super::super::tests::insert_dirty_repository(&mut app, card);
        let project = ListedProject::install(&mut app);
        assert_ne!(
            app.active_workspace.as_deref(),
            Some(project.main.as_path())
        );
        project.choose(&mut app);
        drop(app.enter_chosen_device_project());
        assert!(app.device_ui.entering.is_none());
        assert_eq!(queued_entries(&app), 0);
        assert_eq!(
            app.active_workspace.as_deref(),
            Some(project.main.as_path())
        );
    }

    /// A save in flight in the focused pane holds the entry until it
    /// settles. The durability warning the save leaves still guards the pane,
    /// but not the entry.
    #[test]
    fn a_save_in_flight_holds_a_device_project_entry_until_it_settles() {
        use crate::repository_widget::RepositoryRuntime;

        // The settled save reloads the pane's diff on the runtime.
        let executor = super::super::tests::current_thread_runtime();
        let _entered = executor.enter();
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let (runtime, saved) = RepositoryRuntime::post_persist_failure_fixture(card);
        app.cards
            .insert(card, CardRuntime::Repository(Box::new(runtime)));
        let project = ListedProject::install(&mut app);
        let workspace_before = app.active_workspace.clone();
        project.choose(&mut app);
        drop(app.enter_chosen_device_project());
        assert!(app.device_ui.entering.is_some());
        assert_eq!(queued_entries(&app), 1);
        assert_eq!(app.active_workspace, workspace_before);

        let replay = released_entry(app.update(Message::Repository(saved)));
        assert!(matches!(
            &app.cards[&card],
            CardRuntime::Repository(runtime) if !runtime.is_saving() && runtime.blocks_navigation()
        ));
        assert_eq!(queued_entries(&app), 0);
        drop(app.update(replay));
        assert!(app.device_ui.entering.is_none());
        assert_eq!(
            app.active_workspace.as_deref(),
            Some(project.main.as_path())
        );
    }

    /// An entry held while the window changed workspaces is not entered in
    /// the other one; the window says to open the project again.
    #[test]
    fn a_workspace_change_while_held_drops_the_device_project_entry() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let project = ListedProject::install(&mut app);
        let workspace_before = app.active_workspace.clone();
        project.choose(&mut app);
        app.resume_ui.open = true;
        drop(app.enter_chosen_device_project());
        assert_eq!(queued_entries(&app), 1);
        app.workspace_model.identity = uuid::Uuid::new_v4();
        let replay = released_device_entry(&mut app);
        drop(app.update(replay));
        assert!(app.device_ui.entering.is_none());
        assert_eq!(app.active_workspace, workspace_before);
        assert!(noticed(
            &app,
            "The workspace changed. Open the project again."
        ));
    }

    /// A read of the project failing while its entry is held drops the
    /// entry: a later replay, or reload, enters nothing, and the failure is
    /// what the window says.
    #[test]
    fn a_read_failing_while_held_drops_the_device_project_entry() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let project = ListedProject::install(&mut app);
        let workspace_before = app.active_workspace.clone();
        project.choose(&mut app);
        app.resume_ui.open = true;
        drop(app.enter_chosen_device_project());
        assert_eq!(queued_entries(&app), 1);
        app.repository_generations.insert(project.id, 7);
        drop(app.device_project_loaded(
            project.id,
            7,
            Err(ReadFailure::Failed("Git refused the listing".into())),
        ));
        assert!(app.device_ui.entering.is_none());
        let replay = released_device_entry(&mut app);
        drop(app.update(replay));
        assert_eq!(app.active_workspace, workspace_before);
        assert!(noticed(&app, "Git refused the listing"));
    }

    /// A worktree created from a branch on the device is entered once the
    /// project's own listing names it. Another project's read settling in
    /// between, with the older listing still in the sidebar, neither enters
    /// it nor says it has gone.
    #[test]
    fn a_created_device_worktree_waits_for_its_own_listing() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let project = ListedProject::install(&mut app);
        let other = ProjectId::new();
        app.sidebar_model.projects.push(SidebarProject::new(
            other,
            RepositoryId(other.as_uuid()),
            "other".into(),
            PathBuf::from("/srv/device-only/other/.git"),
            Vec::new(),
            Vec::new(),
        ));
        let linked = project.main.join(".worktrees/topic");
        let workspace_before = app.active_workspace.clone();
        app.device_ui.open = true;
        app.device_ui.worktree_source = Some(WorktreeSource {
            project_id: project.id,
            repository: project.key.clone(),
            main: project.main.clone(),
            base: "main".into(),
            branch: "topic".into(),
            folder: "topic".into(),
            recreates: None,
        });
        drop(app.update_device(Action::CreateWorktreeFromBranch));
        assert!(matches!(
            &app.device_ui.pending,
            Some(Operation::Git {
                operation: GitOperation::CreateWorktreeFromBranch { .. },
                ..
            })
        ));
        let generation = app.device_ui.generation;
        drop(app.update_device(Action::Loaded {
            generation,
            result: Ok(Reply::WorktreeCreated {
                path: linked.clone(),
            }),
        }));
        assert!(!app.device_ui.open);
        assert!(app.sidebar_model.project(project.id).unwrap().reloading);
        assert!(app.device_ui.entering.as_ref().is_some_and(|entry| {
            entry.kind == ProjectEntryKind::CreatedWorktree && entry.path == linked
        }));

        // Another project's listing settles first.
        app.repository_generations.insert(other, 50);
        drop(app.device_project_loaded(
            other,
            50,
            Ok(crate::device_service::Navigation {
                repository: PathBuf::from("/srv/device-only/other/.git"),
                worktrees: Vec::new(),
            }),
        ));
        assert!(app.device_ui.entering.is_some());
        assert_eq!(app.active_workspace, workspace_before);
        assert!(!noticed(
            &app,
            "The device created the worktree but it is no longer in the checkout list."
        ));

        // The project's own listing names the new worktree: it opens.
        let generation = app.repository_generations[&project.id];
        let row = |path: &Path, branch: &str| crate::device_service::NavigationWorktree {
            path: path.to_path_buf(),
            branch: Some(format!("refs/heads/{branch}")),
            ..Default::default()
        };
        drop(app.device_project_loaded(
            project.id,
            generation,
            Ok(crate::device_service::Navigation {
                repository: project.key.clone(),
                worktrees: vec![row(&project.main, "main"), row(&linked, "topic")],
            }),
        ));
        assert!(app.device_ui.entering.is_none());
        assert_eq!(app.active_workspace.as_deref(), Some(linked.as_path()));
    }

    #[test]
    fn choosing_a_project_on_a_device_closes_once_the_project_opens() {
        const CHILD: &str = "CAGENTS_TEST_REMOTE_CHOOSE_PROJECT";
        const TEST: &str =
            "app::device_ui::tests::choosing_a_project_on_a_device_closes_once_the_project_opens";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        crate::device::save(crate::device::Device {
            name: "chooser-test".into(),
            host: "build-host".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        crate::device::select(Some("chooser-test")).unwrap();
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.workspace_model.identity = uuid::Uuid::new_v4();
        let (publisher, requests) = super::super::workspace_model_sync::test_model_channel();
        app.workspace_model_tx = publisher;
        drop(app.project_workspace(false));
        // Open repository is a project chooser on the device.
        drop(app.update(Message::OpenRepository));
        assert!(app.device_ui.open);
        assert!(app.device_ui.choosing);
        assert_eq!(app.device_ui.panel, Panel::Files);
        let generation = app.device_ui.generation;
        drop(app.update_device(Action::Loaded {
            generation,
            result: Ok(Reply::Directory {
                path: "/srv/device-only".into(),
                entries: vec![
                    crate::device_service::Entry {
                        name: "demo".into(),
                        directory: true,
                        symlink: false,
                    },
                    crate::device_service::Entry {
                        name: "notes.txt".into(),
                        directory: false,
                        symlink: false,
                    },
                ],
            }),
        }));
        assert!(app.device_ui.choosing, "browsing keeps the chooser");
        drop(app.update_device(Action::Visit("/srv/device-only/demo".into())));
        let generation = app.device_ui.generation;
        drop(app.update_device(Action::Loaded {
            generation,
            result: Ok(Reply::Directory {
                path: "/srv/device-only/demo".into(),
                entries: Vec::new(),
            }),
        }));
        // A refusal keeps the chooser open and says why.
        drop(app.update_device(Action::OpenProject));
        assert!(matches!(
            &app.device_ui.pending,
            Some(Operation::Discover { path }) if path == Path::new("/srv/device-only/demo")
        ));
        let generation = app.device_ui.generation;
        drop(app.update_device(Action::Loaded {
            generation,
            result: Err("Not a project folder".into()),
        }));
        assert!(app.device_ui.open && app.device_ui.choosing);
        assert_eq!(
            app.device_ui.notice.as_deref(),
            Some("Not a project folder")
        );
        assert_eq!(app.device_ui.opening_caption(), None);
        // Success closes the chooser. A subfolder names its checkout's project.
        drop(app.update_device(Action::Path("/srv/device-only/demo/src  ".into())));
        drop(app.update_device(Action::OpenProject));
        assert!(matches!(
            &app.device_ui.pending,
            Some(Operation::Discover { path }) if path == Path::new("/srv/device-only/demo/src")
        ));
        // It says which folder is opening, as the button named it.
        assert_eq!(
            app.device_ui.opening_caption().as_deref(),
            Some("Opening src…")
        );
        let generation = app.device_ui.generation;
        let key = PathBuf::from("/srv/device-only/demo/.git");
        drop(app.update_device(Action::Loaded {
            generation,
            result: Ok(Reply::Project {
                path: "/srv/device-only/demo/src".into(),
                key: key.clone(),
                kind: ProjectKind::Git,
            }),
        }));
        let request = requests.try_recv_request().unwrap();
        assert!(matches!(
            &request.edit,
            crate::workspace_model::ModelEdit::OpenProject { repository, name, .. }
                if repository == Path::new("/srv/device-only/demo/.git") && name == "demo"
        ));
        assert!(request.reopen.is_none());
        assert!(app.device_ui.open && app.device_ui.choosing && app.device_ui.busy);
        // Still opening while the daemon holds the admitted open.
        assert_eq!(
            app.device_ui.opening_caption().as_deref(),
            Some("Opening src…")
        );
        accept_device_project_pick(&mut app, request);
        assert!(!app.device_ui.open);
        assert!(!app.device_ui.choosing);
        assert_eq!(app.device_ui.opening_caption(), None);
        assert!(!app.device_ui.busy);
        // The chooser is gone, so another dialog can own the window by the
        // time the device lists its checkouts.
        app.resume_ui.open = true;
        let workspace_before = app.active_workspace.clone();
        let focused_before = app.durable.focused;
        let main = PathBuf::from("/srv/device-only/demo");
        let project_id = ProjectId::new();
        *app.sidebar_model.projects = vec![SidebarProject::new(
            project_id,
            RepositoryId(project_id.as_uuid()),
            "demo".into(),
            key.clone(),
            Vec::new(),
            Vec::new(),
        )];
        app.repository_generations.insert(project_id, 1);
        drop(app.update(Message::DeviceProjectLoaded {
            project_id,
            generation: 1,
            result: Ok(crate::device_service::Navigation {
                repository: key.clone(),
                worktrees: vec![crate::device_service::NavigationWorktree {
                    path: main.clone(),
                    branch: Some("refs/heads/main".into()),
                    ..Default::default()
                }],
            }),
        }));
        // The checkouts are listed under the dialog, but the window stays put.
        assert_eq!(app.sidebar_model.projects[0].worktrees.len(), 1);
        assert_eq!(app.active_workspace, workspace_before);
        assert_eq!(app.durable.focused, focused_before);
        assert!(app.device_ui.entering.is_some());
        // Closing the dialog releases the entry. A dialog opened before it
        // runs holds it back again.
        let replay = released_device_entry(&mut app);
        app.resume_ui.open = true;
        drop(app.update(replay));
        assert_eq!(app.active_workspace, workspace_before);
        assert!(app.device_ui.entering.is_some());
        // Once the window is free, it enters the checkout holding the chosen
        // folder, with a pane, as a local open does.
        let replay = released_device_entry(&mut app);
        drop(app.update(replay));
        assert!(app.device_ui.entering.is_none());
        assert_eq!(app.active_workspace.as_deref(), Some(main.as_path()));
        let focused = app.durable.focused.expect("the entered project has a pane");
        let card = app.durable.cards.iter().find(|card| card.id == focused);
        assert!(
            card.is_some_and(|card| match &card.kind {
                CardKind::Terminal(session) => session.launch.working_directory == main,
                CardKind::Chat(session) => session.launch.recipe.working_directory == main,
                _ => false,
            }),
            "{card:?}"
        );
        // A later reload enters nothing again.
        let cards = app.durable.cards.len();
        app.repository_generations.insert(project_id, 2);
        drop(app.device_project_loaded(
            project_id,
            2,
            Ok(crate::device_service::Navigation {
                repository: key.clone(),
                worktrees: vec![crate::device_service::NavigationWorktree {
                    path: main.clone(),
                    branch: Some("refs/heads/main".into()),
                    ..Default::default()
                }],
            }),
        ));
        assert_eq!(app.durable.cards.len(), cards);
        // Choosing a folder the device already listed enters it at once: the
        // chooser closing doesn't hold back its own entry.
        drop(app.update(Message::OpenRepository));
        let generation = app.device_ui.generation;
        drop(app.update_device(Action::Loaded {
            generation,
            result: Ok(Reply::Directory {
                path: main.clone(),
                entries: Vec::new(),
            }),
        }));
        drop(app.update_device(Action::Path(main.display().to_string())));
        drop(app.update_device(Action::OpenProject));
        let generation = app.device_ui.generation;
        drop(app.update_device(Action::Loaded {
            generation,
            result: Ok(Reply::Project {
                path: main.clone(),
                key: key.clone(),
                kind: ProjectKind::Git,
            }),
        }));
        // Entering the project before published edits of its own.
        let pick = std::iter::from_fn(|| requests.try_recv_request().ok())
            .find(|request| request.device_project_pick.is_some())
            .expect("the choice asks to open the project");
        accept_device_project_pick(&mut app, pick);
        assert!(!app.device_ui.open);
        assert!(app.device_ui.entering.is_none());
        assert!(
            !app.deferred_navigation
                .iter()
                .any(|message| matches!(message, Message::EnterDeviceProject))
        );
        // The chooser starts at home again, and Cancel works while it lists.
        drop(app.update(Message::OpenRepository));
        assert!(app.device_ui.choosing && app.device_ui.busy);
        assert!(matches!(
            &app.device_ui.pending,
            Some(Operation::List { path }) if path != Path::new("/srv/device-only/demo/src")
        ));
        assert!(app.device_ui.can_close());
        let abandoned = app.device_ui.generation;
        drop(app.update_device(Action::Close));
        assert!(!app.device_ui.open && !app.device_ui.busy && !app.device_ui.choosing);
        drop(app.update_device(Action::Loaded {
            generation: abandoned,
            result: Ok(Reply::Directory {
                path: "/late".into(),
                entries: Vec::new(),
            }),
        }));
        assert!(!app.device_ui.open, "a late listing reopens nothing");
        // Browsing the device afterwards is the ordinary file browser.
        drop(app.update_device(Action::OpenIn {
            path: Some("/srv/device-only/demo".into()),
            panel: Panel::Files,
        }));
        assert!(app.device_ui.open);
        assert!(!app.device_ui.choosing);
    }

    /// Escape returns the keyboard to the device control that opened its
    /// menu; a press outside the menu leaves it where the press put it.
    #[test]
    fn dismissing_the_device_menu_returns_to_its_control() {
        use crate::app::tests::task_focuses;
        let mut app = super::super::tests::context_inspector_test_app(false);
        let control = widget::Id::new(MENU_CONTROL_ID);
        let dismiss = || {
            let Message::ChromeUi(dismiss) = chrome_ui::Popup::Device.close().dismiss() else {
                unreachable!("a chrome popup dismisses through the chrome");
            };
            dismiss
        };
        drop(app.update_device(Action::Menu(true)));
        assert!(app.device_menu_open());
        let task = app.update_chrome(dismiss());
        assert!(!app.device_menu_open());
        assert_eq!(task_focuses(task, &control), (true, false));
        let task = app.update_chrome(dismiss());
        assert_eq!(
            task_focuses(task, &control),
            (false, true),
            "already closed"
        );
        drop(app.update_device(Action::Menu(true)));
        let task = app.update_device(Action::Menu(false));
        assert_eq!(task_focuses(task, &control), (false, true), "outside");
    }

    fn disconnected(detail: &str) -> ReadFailure {
        ReadFailure::Disconnected {
            device: "amd".into(),
            detail: detail.into(),
        }
    }

    /// Runs `future` on a clock that moves only when every task waits, so
    /// the retry waits are exact rather than timed.
    fn run<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(future)
    }

    /// A read that loses its connection is sent again with growing waits,
    /// and a reset that passes leaves no error behind.
    #[test]
    fn a_lost_device_read_is_sent_again_until_it_is_answered() {
        let attempts = std::cell::Cell::new(0);
        let result = run(read_with_retry(
            &CancellationToken::new(),
            Duration::from_millis(1),
            Duration::from_secs(5),
            || {
                attempts.set(attempts.get() + 1);
                let attempt = attempts.get();
                async move {
                    if attempt < 3 {
                        Err(disconnected("Connection reset by peer (os error 104)"))
                    } else {
                        Ok(attempt)
                    }
                }
            },
        ));
        assert_eq!(result, Ok(3));
    }

    /// The device's answer is not a lost connection and is not sent again,
    /// nor is a read a newer one superseded, and a loss that outlasts the
    /// budget is returned as one.
    #[test]
    fn only_a_lost_connection_within_its_budget_is_retried() {
        let count = |cancelled: bool, budget: Duration, failure: ReadFailure| {
            let attempts = std::cell::Cell::new(0);
            let cancellation = CancellationToken::new();
            if cancelled {
                cancellation.cancel();
            }
            let result = run(read_with_retry(
                &cancellation,
                Duration::from_millis(10),
                budget,
                || {
                    attempts.set(attempts.get() + 1);
                    let failure = failure.clone();
                    async move { Err::<(), _>(failure) }
                },
            ));
            assert_eq!(result, Err(failure));
            attempts.get()
        };
        let answer = ReadFailure::Failed("fatal: not a git repository".into());
        assert_eq!(count(false, Duration::from_secs(5), answer), 1);
        assert_eq!(
            count(true, Duration::from_secs(5), disconnected("reset")),
            1
        );
        // Waits of 10, 20, 40 and 80 ms fit a 200 ms budget; 160 more would
        // not.
        assert_eq!(
            count(false, Duration::from_millis(200), disconnected("reset")),
            5
        );
    }

    /// A read superseded while it waits to be sent again is not sent again.
    #[test]
    fn a_read_superseded_during_its_wait_is_not_sent_again() {
        let attempts = std::cell::Cell::new(0);
        let cancellation = CancellationToken::new();
        let result = run(async {
            let superseding = cancellation.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(5)).await;
                superseding.cancel();
            });
            read_with_retry(
                &cancellation,
                Duration::from_millis(10),
                Duration::from_secs(5),
                || {
                    attempts.set(attempts.get() + 1);
                    async { Err::<(), _>(disconnected("reset")) }
                },
            )
            .await
        });
        assert_eq!(result, Err(disconnected("reset")));
        assert_eq!(attempts.get(), 1);
    }

    /// A project whose read kept losing the connection says so in words, not
    /// as an OS error, keeps the transport's text for the notice's details,
    /// and is probed until a read succeeds.
    #[test]
    fn a_lost_connection_reads_plainly_and_is_probed_until_it_returns() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let project_id = ProjectId::new();
        let repository = PathBuf::from("/srv/device-only/repositories");
        *app.sidebar_model.projects = vec![SidebarProject::new(
            project_id,
            RepositoryId(project_id.as_uuid()),
            "repositories".into(),
            repository.clone(),
            Vec::new(),
            Vec::new(),
        )];
        app.repository_generations.insert(project_id, 1);
        let detail =
            "I/O error while transferring IPC frame: Connection reset by peer (os error 104)";
        drop(app.device_project_loaded(project_id, 1, Err(disconnected(detail))));
        let project = app.sidebar_model.project(project_id).unwrap();
        assert_eq!(
            project.unreachable.as_deref(),
            Some("lost the connection to amd")
        );
        let notice = app.status.as_ref().unwrap();
        assert_eq!(
            notice.message,
            "Couldn’t read project repositories: lost the connection to amd"
        );
        assert_eq!(notice.details.as_deref(), Some(detail));
        assert!(app.device_ui.disconnected.contains(&project_id));

        // The probe failing again while the device is away doesn't
        // raise the notice again over whatever came since.
        app.status = Some(TransientNotice::warning("Something else"));
        app.repository_generations.insert(project_id, 2);
        drop(app.device_project_loaded(project_id, 2, Err(disconnected(detail))));
        assert_eq!(app.status.as_ref().unwrap().message, "Something else");
        // But one someone asked for with Try again says why it failed.
        app.sidebar_model.projects[0].reloading = true;
        app.repository_generations.insert(project_id, 2);
        drop(app.device_project_loaded(project_id, 2, Err(disconnected(detail))));
        assert_eq!(
            app.status.as_ref().unwrap().message,
            "Couldn’t read project repositories: lost the connection to amd"
        );
        assert!(!app.sidebar_model.project(project_id).unwrap().reloading);

        // An answer from the device is a checkout that cannot be read, which
        // is retried from its row instead.
        app.repository_generations.insert(project_id, 2);
        drop(app.device_project_loaded(
            project_id,
            2,
            Err(ReadFailure::Failed(
                "Project directory is unavailable".into(),
            )),
        ));
        assert!(!app.device_ui.disconnected.contains(&project_id));
        assert_eq!(
            app.status.as_ref().unwrap().message,
            "Project directory is unavailable"
        );

        app.repository_generations.insert(project_id, 3);
        drop(app.device_project_loaded(project_id, 3, Err(disconnected(detail))));
        app.repository_generations.insert(project_id, 4);
        drop(app.device_project_loaded(
            project_id,
            4,
            Ok(crate::device_service::Navigation {
                repository: repository.clone(),
                worktrees: vec![crate::device_service::NavigationWorktree {
                    path: repository,
                    ..Default::default()
                }],
            }),
        ));
        assert!(
            app.sidebar_model
                .project(project_id)
                .unwrap()
                .unreachable
                .is_none()
        );
        assert!(!app.device_ui.disconnected.contains(&project_id));
    }

    /// The probe comes round soon after a loss and never more than a few
    /// seconds apart while the outage is recent, less often once the device
    /// has been away for minutes, and at once when it answers or someone
    /// looks again.
    #[test]
    fn the_lost_probe_waits_a_few_seconds_at_most() {
        let now = Instant::now();
        let project = ProjectId::new();
        let mut probe = LostProbe::default();
        assert_eq!(probe.due_at(), None);
        let waits = (0..=LOST_PROBE_PATIENCE)
            .map(|_| {
                probe.reading(project, now);
                probe.lost(project, now);
                probe.due_at().unwrap() - now
            })
            .collect::<Vec<_>>();
        assert_eq!(
            waits[..4],
            [2, 4, 5, 5].map(Duration::from_secs),
            "doubling from {LOST_PROBE_FIRST:?} up to {LOST_PROBE_CAP:?}"
        );
        let (long, recent) = waits.split_last().unwrap();
        assert_eq!(*long, LOST_PROBE_IDLE, "a long outage");
        assert!(recent[3..].iter().all(|&wait| wait == LOST_PROBE_CAP));
        probe.wake(now);
        assert_eq!(probe.due_at(), Some(now), "the window regained focus");
        probe.lost(project, now);
        assert_eq!(probe.due_at(), Some(now + LOST_PROBE_IDLE));
        probe.answered(now);
        assert_eq!(probe.due_at(), Some(now));
        probe.reading(project, now);
        probe.lost(project, now);
        assert_eq!(probe.due_at(), Some(now + LOST_PROBE_FIRST), "starts over");
        // A probe whose answer never comes, as when its project closes,
        // doesn't stop the next.
        probe.started(project, now);
        assert_eq!(probe.due_at(), Some(now + LOST_PROBE_CAP));
    }

    /// A project that keeps losing the connection while the device answers
    /// others is what fails, and waits on its own, longer each time, rather
    /// than being read every few seconds; the rest are read as usual.
    #[test]
    fn a_project_that_fails_while_the_device_answers_waits_on_its_own() {
        let now = Instant::now();
        let [failing, other] = [ProjectId::new(), ProjectId::new()];
        let mut probe = LostProbe::default();
        let strike = |probe: &mut LostProbe, at: Instant| {
            probe.reading(failing, at);
            probe.recovered(other, at + Duration::from_millis(1));
            probe.lost(failing, at + Duration::from_millis(2));
            probe.benched[&failing].1 - (at + Duration::from_millis(2))
        };
        assert_eq!(
            strike(&mut probe, now),
            LOST_PROBE_CAP,
            "once may be chance"
        );
        assert_eq!(strike(&mut probe, now), LOST_PROJECT_FIRST);
        assert_eq!(strike(&mut probe, now), LOST_PROJECT_FIRST * 2);
        assert!(!probe.eligible(failing, now + LOST_PROJECT_FIRST));
        assert!(probe.eligible(failing, now + LOST_PROJECT_FIRST * 3));
        assert!(probe.eligible(other, now));
        // Someone looking again gives it another read, in case a connection
        // that dropped and returned repeatedly benched it unfairly.
        probe.wake(now);
        assert!(probe.eligible(failing, now));
        assert_eq!(strike(&mut probe, now), LOST_PROBE_CAP);
        // Its own answer clears it, as does a read ending some other way.
        probe.recovered(failing, now);
        assert!(probe.eligible(failing, now));
        strike(&mut probe, now);
        probe.forget(failing);
        assert!(probe.eligible(failing, now));
        assert!(probe.reading.is_empty());
    }

    fn device_projects(names: &[&str]) -> (Cagents, Vec<ProjectId>) {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let ids = names.iter().map(|_| ProjectId::new()).collect::<Vec<_>>();
        *app.sidebar_model.projects = ids
            .iter()
            .zip(names)
            .map(|(&id, name)| {
                SidebarProject::new(
                    id,
                    RepositoryId(id.as_uuid()),
                    (*name).into(),
                    PathBuf::from(format!("/srv/device-only/{name}")),
                    Vec::new(),
                    Vec::new(),
                )
            })
            .collect();
        // Generations from the loads below start above the test app's.
        app.repository_load_sequence = 1;
        (app, ids)
    }

    /// The project the probe reads at `now`, if it reads one.
    fn probed(app: &mut Cagents, now: Instant) -> Option<ProjectId> {
        drop(app.probe_lost_projects(now)?);
        app.device_ui.probe.last
    }

    fn answer(
        app: &Cagents,
        project: ProjectId,
    ) -> Result<crate::device_service::Navigation, ReadFailure> {
        Ok(crate::device_service::Navigation {
            repository: app
                .sidebar_model
                .project(project)
                .unwrap()
                .repository
                .clone(),
            worktrees: Vec::new(),
        })
    }

    /// Completes the read out for `project`: answered, or failed.
    fn finish(app: &mut Cagents, project: ProjectId, result: Result<(), ReadFailure>) {
        let generation = app.repository_generations[&project];
        let result = result.and_then(|()| answer(app, project));
        drop(app.device_project_loaded(project, generation, result));
    }

    /// With one project and nothing else to read the device, the probe alone
    /// notices it is back: lost projects are read in turn, once each and only
    /// one at a time, and the device answering one reads the rest at once.
    #[test]
    fn lost_projects_are_probed_in_turn_until_the_device_answers() {
        let (mut app, ids) = device_projects(&["first", "second", "fine"]);
        let [first, second, fine] = ids[..] else {
            unreachable!()
        };
        let now = Instant::now();
        assert_eq!(probed(&mut app, now), None, "nothing is lost");
        for project in [first, second] {
            app.repository_generations.insert(project, 1);
            drop(app.device_project_loaded(project, 1, Err(disconnected("reset"))));
        }
        let now = Instant::now();
        assert_eq!(probed(&mut app, now), None, "not yet due");
        let due = app.device_ui.probe.due_at().unwrap();
        assert!(due - now <= LOST_PROBE_CAP);

        assert_eq!(probed(&mut app, due), Some(first));
        assert!(app.read_in_flight());
        assert_eq!(
            probed(&mut app, due + LOST_PROBE_CAP),
            None,
            "one at a time"
        );
        finish(&mut app, first, Err(disconnected("reset")));
        let due = app.device_ui.probe.due_at().unwrap();
        assert_eq!(probed(&mut app, due), Some(second), "the next in turn");
        finish(&mut app, second, Err(disconnected("reset")));
        let due = app.device_ui.probe.due_at().unwrap();
        assert_eq!(probed(&mut app, due), Some(first), "round again");

        // The device is back: the first answers, and the second is read
        // straight after rather than at the probe's next turn.
        finish(&mut app, first, Ok(()));
        assert!(!app.device_ui.disconnected.contains(&first));
        let now = Instant::now();
        assert!(app.device_ui.probe.due_at().unwrap() <= now);
        assert_eq!(probed(&mut app, now), Some(second));
        finish(&mut app, second, Ok(()));
        assert!(app.device_ui.disconnected.is_empty());
        assert_eq!(probed(&mut app, Instant::now() + LOST_PROBE_CAP), None);
        assert!(!app.device_ui.disconnected.contains(&fine));
    }

    /// With every lost project waiting on its own failures, nothing is read
    /// until the first may be, and the probe's deadline says when.
    #[test]
    fn a_project_waiting_on_its_own_failures_is_read_at_its_turn() {
        let (mut app, ids) = device_projects(&["failing", "fine"]);
        let [failing, fine] = ids[..] else {
            unreachable!()
        };
        for _ in 0..2 {
            app.repository_generations.insert(failing, 1);
            app.device_ui.probe.reading(failing, Instant::now());
            app.repository_generations.insert(fine, 1);
            drop(app.device_project_loaded(fine, 1, answer(&app, fine)));
            drop(app.device_project_loaded(failing, 1, Err(disconnected("reset"))));
        }
        let until = app.device_ui.probe.benched[&failing].1;
        let now = Instant::now();
        assert!(until >= now + LOST_PROJECT_FIRST - Duration::from_secs(1));
        assert_eq!(probed(&mut app, now), None);
        assert_eq!(app.device_ui.probe.due_at(), Some(until));
        assert_eq!(probed(&mut app, until), Some(failing));
    }

    /// The daemon answering again after being away means the device is
    /// back, so a lost project is read then, not at the probe's next turn.
    #[test]
    fn the_daemon_answering_again_probes_at_once() {
        let (mut app, ids) = device_projects(&["lost"]);
        app.repository_generations.insert(ids[0], 1);
        drop(app.device_project_loaded(ids[0], 1, Err(disconnected("reset"))));
        let away = crate::daemon_health::State::Unreachable {
            since: std::time::SystemTime::now(),
        };
        drop(app.update(Message::DaemonHealth(away)));
        assert!(app.device_ui.probe.due_at().unwrap() > Instant::now());
        drop(app.update(Message::DaemonHealth(
            crate::daemon_health::State::Responsive,
        )));
        assert!(app.device_ui.probe.due_at().unwrap() <= Instant::now());
        assert_eq!(probed(&mut app, Instant::now()), Some(ids[0]));
    }

    /// A project whose read lost its connection during the outage the
    /// window's banner names waits on it quietly, rather than offering a Try
    /// again that could only fail the same way (#7245). It keeps waiting
    /// once the device answers until a read sent after that settles, so it
    /// never flashes a failure on the way back, and recovers by itself.
    /// Losing the connection while the device answers, or a read the device
    /// refused, is the project's own failure, with its reason.
    #[test]
    fn a_lost_project_waits_on_the_outage_and_recovers_by_itself() {
        use sidebar::StandIn;
        let (mut app, ids) = device_projects(&["website", "notes"]);
        let [website, notes] = ids[..] else {
            unreachable!()
        };
        let stand_in = |app: &Cagents, id| {
            let project = app.sidebar_model.project(id).unwrap();
            match project.stand_in() {
                Some(StandIn::Unreadable(reason)) => Some(format!("failed: {reason}")),
                Some(StandIn::Waiting(device)) => Some(format!("waiting: {device}")),
                None => None,
            }
        };
        let away = || {
            Message::DaemonHealth(crate::daemon_health::State::Unreachable {
                since: std::time::SystemTime::now(),
            })
        };
        let back = || Message::DaemonHealth(crate::daemon_health::State::Responsive);
        let lose = |app: &mut Cagents, id, generation| {
            app.repository_generations.insert(id, generation);
            app.device_ui.probe.reading(id, Instant::now());
            drop(app.device_project_loaded(id, generation, Err(disconnected("reset"))));
        };

        // A local window has no device to wait for.
        drop(app.update(away()));
        lose(&mut app, website, 2);
        assert_eq!(
            stand_in(&app, website).as_deref(),
            Some("failed: lost the connection to amd")
        );
        drop(app.update(back()));
        finish(&mut app, website, Ok(()));
        assert_eq!(stand_in(&app, website), None);

        app.sidebar_model.device = Some("studio".into());
        // Lost before the window notices the outage: as far as it knows, the
        // device answers, so the failure is the project's.
        app.status = None;
        lose(&mut app, website, 3);
        assert_eq!(
            stand_in(&app, website).as_deref(),
            Some("failed: lost the connection to amd")
        );
        assert!(app.status.is_some());
        // The banner names the outage: the row waits on it instead, and the
        // notice saying the same is withdrawn.
        drop(app.update(away()));
        assert_eq!(stand_in(&app, website).as_deref(), Some("waiting: studio"));
        assert!(app.status.is_none(), "{:?}", app.status);
        // A read lost during the outage waits from the start, and raises no
        // notice beside the banner; the probe losing it again changes nothing.
        lose(&mut app, notes, 3);
        assert_eq!(stand_in(&app, notes).as_deref(), Some("waiting: studio"));
        assert!(app.status.is_none(), "{:?}", app.status);
        lose(&mut app, notes, 4);
        assert_eq!(stand_in(&app, notes).as_deref(), Some("waiting: studio"));
        // One project had been failing on its own before the outage.
        app.device_ui
            .probe
            .benched
            .insert(website, (3, Instant::now() + LOST_PROJECT_CAP));
        // A read is out on the connection the outage took.
        app.repository_generations.insert(notes, 5);
        app.device_ui
            .probe
            .reading(notes, Instant::now() - Duration::from_millis(1));

        // The device answers: each row waits until a read sent since
        // settles, rather than flashing a failure meanwhile.
        drop(app.update(back()));
        assert_eq!(stand_in(&app, website).as_deref(), Some("waiting: studio"));
        drop(app.device_project_loaded(notes, 5, Err(disconnected("reset"))));
        assert_eq!(stand_in(&app, notes).as_deref(), Some("waiting: studio"));
        assert!(app.device_ui.probe.due_at().unwrap() <= Instant::now());
        // Both are read now, the one benched before the outage too, since
        // what it failed on was the connection that is gone.
        let first = probed(&mut app, Instant::now()).unwrap();
        finish(&mut app, first, Ok(()));
        assert_eq!(stand_in(&app, first), None);
        let second = probed(&mut app, Instant::now()).unwrap();
        assert_ne!(first, second);
        // The device answers, but cannot read this one: that failure is the
        // project's own, with its reason and Try again.
        drop(app.device_project_loaded(
            second,
            app.repository_generations[&second],
            Err(ReadFailure::Failed(
                "Project directory is unavailable".into(),
            )),
        ));
        assert_eq!(
            stand_in(&app, second).as_deref(),
            Some("failed: Project directory is unavailable")
        );
    }

    /// Another project answering means the device is back, so a lost one is
    /// read then; a project removed or closing while lost is no longer probed.
    #[test]
    fn an_answer_from_the_device_probes_at_once_and_closed_projects_are_dropped() {
        let (mut app, ids) = device_projects(&["lost", "closed", "closing", "fine"]);
        let [lost, closed, closing, fine] = ids[..] else {
            unreachable!()
        };
        for project in [lost, closed, closing] {
            app.repository_generations.insert(project, 1);
            drop(app.device_project_loaded(project, 1, Err(disconnected("reset"))));
        }
        app.repository_generations.insert(fine, 1);
        drop(app.device_project_loaded(fine, 1, answer(&app, fine)));
        app.sidebar_model
            .projects
            .retain(|project| project.id != closed);
        app.project_ui
            .closed
            .insert(PathBuf::from("/srv/device-only/closing"));
        let now = Instant::now();
        assert_eq!(probed(&mut app, now), Some(lost));
        assert_eq!(
            app.device_ui.disconnected,
            HashSet::from([lost]),
            "a closed project isn't probed"
        );
    }

    #[test]
    fn dirty_tracks_edits_undo_save_and_reload_without_recomputing_on_reads() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.device_ui.open = true;
        app.device_ui.directory = "/remote/project".into();
        app.device_ui.path = "/remote/project".into();

        // Loading a file starts clean with zero recomputes.
        drop(app.update_device(Action::Read("notes.txt".into())));
        drop(app.update_device(Action::EditorLoaded {
            generation: app.device_ui.generation,
            result: Ok(editor::Reply::Read(editor::Loaded {
                text: "alpha\nbeta".into(),
                revision: Some(editor_revision(1)),
            })),
        }));
        assert!(!app.device_ui.dirty());
        assert_eq!(app.device_ui.dirty_recomputes, 0);

        // Repeated dirty() calls and non-edit actions (cursor moves,
        // selection, scrolling) never recompute or serialize the buffer.
        for _ in 0..32 {
            assert!(!app.device_ui.dirty());
        }
        drop(app.update_device(Action::Edit(text_editor::Action::Move(
            text_editor::Motion::DocumentEnd,
        ))));
        drop(app.update_device(Action::Edit(text_editor::Action::SelectWord)));
        drop(app.update_device(Action::Edit(text_editor::Action::ClearSelection)));
        assert!(!app.device_ui.dirty());
        assert_eq!(app.device_ui.dirty_recomputes, 0);

        // Typing makes it dirty; repeated dirty() reads stay cached.
        drop(app.update_device(Action::Edit(text_editor::Action::Move(
            text_editor::Motion::DocumentEnd,
        ))));
        drop(app.update_device(Action::Edit(text_editor::Action::Edit(
            text_editor::Edit::Insert('!'),
        ))));
        assert!(app.device_ui.dirty());
        let after_insert = app.device_ui.dirty_recomputes;
        assert_eq!(after_insert, 1);
        for _ in 0..32 {
            assert!(app.device_ui.dirty());
        }
        assert_eq!(app.device_ui.dirty_recomputes, after_insert);

        // Editing back to the exact original text clears dirty cleanly.
        drop(app.update_device(Action::Edit(text_editor::Action::Edit(
            text_editor::Edit::Backspace,
        ))));
        assert!(!app.device_ui.dirty());
        assert_eq!(app.device_ui.dirty_recomputes, after_insert + 1);

        // Edit again, save, and verify clean after acknowledgement.
        drop(app.update_device(Action::Edit(text_editor::Action::Edit(
            text_editor::Edit::Insert('?'),
        ))));
        assert!(app.device_ui.dirty());
        drop(app.update_device(Action::Save));
        acknowledge_editor_save(&mut app, None);
        assert!(!app.device_ui.dirty());
        let after_save = app.device_ui.dirty_recomputes;
        for _ in 0..16 {
            assert!(!app.device_ui.dirty());
        }
        assert_eq!(app.device_ui.dirty_recomputes, after_save);

        // Reloading a new version resets dirty without scanning.
        drop(app.update_device(Action::Read("notes.txt".into())));
        drop(app.update_device(Action::EditorLoaded {
            generation: app.device_ui.generation,
            result: Ok(editor::Reply::Read(editor::Loaded {
                text: "alpha\nbeta?\ngamma".into(),
                revision: Some(editor_revision(3)),
            })),
        }));
        assert!(!app.device_ui.dirty());
        assert_eq!(app.device_ui.dirty_recomputes, after_save);
    }

    #[test]
    fn content_matches_str_agrees_with_serialized_text() {
        let samples = [
            "",
            "single",
            "alpha\nbeta",
            "trailing\n",
            "windows\r\nlines\r\n",
            "unicode café 雪\nsecond",
        ];
        for sample in samples {
            let content = text_editor::Content::with_text(sample);
            let serialized = content.text();
            assert!(content_matches_str(&content, &serialized));
            assert!(!content_matches_str(&content, &format!("{serialized}x")));
            if !serialized.is_empty() {
                let shorter = &serialized[..serialized.floor_char_boundary(serialized.len() - 1)];
                assert!(!content_matches_str(&content, shorter));
            }
        }
    }
}
