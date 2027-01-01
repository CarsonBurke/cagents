//! Device window actions, sidebar routes, switch results, and file-list state.

use super::*;

/// What a device window does instead of a sidebar action's local handling.
/// Actions with no route here need nothing from this computer's files or Git
/// and run as they do locally: channels, panes and projects live in the
/// device's registry, and terminals and chats start on the device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) enum SidebarRoute {
    /// The device's file browser stands in for this computer's file manager.
    BrowseOnDevice {
        project_id: ProjectId,
        worktree_id: Option<crate::model::WorktreeId>,
    },
    /// A checkout's pull request opens in this window, or one is created by
    /// the device's gh.
    PullRequest {
        project_id: ProjectId,
        worktree_id: Option<crate::model::WorktreeId>,
    },
    /// The project's repository opens on GitHub.
    GitHub { project_id: ProjectId },
}

/// Routes a sidebar action in a device window, or `None` to run it as
/// locally. Nothing here opens the device tools for an action that has
/// nothing to do with them: a command either runs or uses its
/// device equivalent.
pub(in crate::app) fn sidebar_route(action: &SidebarAction) -> Option<SidebarRoute> {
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
        | SidebarAction::FocusProjectGrip(_)
        // Its files are read on the device.
        | SidebarAction::OpenProjectPage(_)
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
        | SidebarAction::CloseProjectPanes { .. }
        | SidebarAction::ToggleProjectErrorDetails(_)
        // Only this computer's windows adopt shared checkouts, so a device
        // window never draws an unavailable one.
        | SidebarAction::RetryUnavailableProject(_)
        | SidebarAction::RemoveUnavailableProject(_)
        | SidebarAction::ToggleUnavailableErrorDetails(_)
        | SidebarAction::ToggleProjects
        | SidebarAction::SetProjectsCollapsed(_)
        | SidebarAction::ToggleProject(_)
        | SidebarAction::ToggleWorktrees(_)
        | SidebarAction::SetWorktreeDisplay { .. }
        | SidebarAction::ToggleCheckouts
        | SidebarAction::DragWindow
        | SidebarAction::MaximizeWindow
        | SidebarAction::WindowMenu
        | SidebarAction::OpenSettings
        | SidebarAction::EnterBotMode
        | SidebarAction::ExitBotMode
        | SidebarAction::ToggleBotsSection
        | SidebarAction::BotSearchChanged(_)
        | SidebarAction::OpenBot(_)
        | SidebarAction::TogglePinBot { .. }
        | SidebarAction::NewBot { .. }
        | SidebarAction::AddBuiltinBot(_)
        | SidebarAction::Bots(_)
        | SidebarAction::NextDecision
        | SidebarAction::NextFailed
        | SidebarAction::OpenRepositoryPicker
        | SidebarAction::NewChannel { .. }
        | SidebarAction::NewChannelChat(_)
        | SidebarAction::NewChannelTerminal(_)
        | SidebarAction::RenameChannel(_)
        | SidebarAction::MarkChannelRead(_)
        | SidebarAction::ReopenTabs(_)
        | SidebarAction::MarkWorktreeRead(..)
        | SidebarAction::MarkAllRead
        | SidebarAction::MarkDone(_)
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
        // Dismissing a finished creation's row, or cancelling a confirmation,
        // changes nothing outside this window.
        | SidebarAction::DismissWorktreeOperation(_)
        // The review is this window's dialog, over requests it already read.
        | SidebarAction::ReviewRequest { .. }
        | SidebarAction::CancelDiscard
        | SidebarAction::CancelGitConfirmation
        | SidebarAction::CancelPublish { .. }
        // Source control asks the device's Git through the device's daemon,
        // and a change opens in an editor pane on the device's checkout, so
        // the Changes panel works as a local one does.
        | SidebarAction::ChangeGroup { .. }
        | SidebarAction::SelectChanges { .. }
        | SidebarAction::ClearPickedChanges { .. }
        | SidebarAction::ChangePicked { .. }
        | SidebarAction::OpenCommit { .. }
        | SidebarAction::CommitCommand { .. }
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
        | SidebarAction::AmendedMessageRead { .. }
        | SidebarAction::Commit { .. }
        | SidebarAction::CommitAll { .. }
        | SidebarAction::Push { .. }
        | SidebarAction::Fetch { .. }
        | SidebarAction::TogglePullChoice { .. }
        | SidebarAction::Pull { .. }
        | SidebarAction::CancelMutation { .. }
        | SidebarAction::ToggleGitOutput { .. }
        | SidebarAction::CopyGitOutput { .. }
        | SidebarAction::CopyCommand { .. }
        | SidebarAction::OpenPublish { .. }
        | SidebarAction::PublishRemoteChanged { .. }
        | SidebarAction::PublishBranchChanged { .. }
        | SidebarAction::LoadMoreHistory { .. }
        | SidebarAction::RequestStageConflictMarkers { .. }
        | SidebarAction::ConfirmStageConflictMarkers { .. }
        | SidebarAction::RequestAbortOperation { .. }
        | SidebarAction::ConfirmAbortOperation { .. }
        | SidebarAction::StashesRead { .. }
        | SidebarAction::Stash { .. }
        | SidebarAction::ToggleStash { .. }
        | SidebarAction::StashFilesRead { .. }
        | SidebarAction::OpenStashFile { .. }
        | SidebarAction::RestoreStash { .. }
        | SidebarAction::RequestDropStash { .. }
        | SidebarAction::ConfirmDropStash { .. }
        | SidebarAction::ContinueOperation { .. }
        | SidebarAction::SkipOperation { .. }
        | SidebarAction::UndoDiscard { .. }
        | SidebarAction::DismissDiscardUndo { .. }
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
            | ProjectCommand::NewBot
            | ProjectCommand::CopyPath
            | ProjectCommand::CopyBranch
            | ProjectCommand::Rename
            | ProjectCommand::MoveUp
            | ProjectCommand::MoveDown
            | ProjectCommand::ResetSidebarOrder
            // The editors offered reach the device over SSH themselves.
            | ProjectCommand::OpenEditor(_)
            | ProjectCommand::Remove
            // The queue is the daemon's this window works with, on the device.
            | ProjectCommand::Steward(_)
            | ProjectCommand::Delete
            // They are listed in this window with the device's gh.
            | ProjectCommand::PullRequests
            // The dialog is this window's while the device's Git resolves and
            // creates what it asks for.
            | ProjectCommand::NewWorktree
            | ProjectCommand::NewWorktreeFromBranch => return None,
            ProjectCommand::Reveal => SidebarRoute::BrowseOnDevice {
                project_id: *project_id,
                worktree_id: *worktree_id,
            },
            ProjectCommand::PullRequest => SidebarRoute::PullRequest {
                project_id: *project_id,
                worktree_id: *worktree_id,
            },
            ProjectCommand::RepositoryUrl => SidebarRoute::GitHub {
                project_id: *project_id,
            },
        },
        // Pull requests are reviewed here with the device's gh and Git, and
        // the dialog is this window's while the device's gh creates one.
        SidebarAction::OpenPullRequest { .. }
        | SidebarAction::BrowsePullRequests { .. }
        | SidebarAction::CreatePullRequest { .. }
        // So are the creation dialog and the rows of what it started.
        | SidebarAction::NewWorktree { .. }
        | SidebarAction::CancelWorktreeOperation(_)
        | SidebarAction::EditWorktreeOperation(_)
        | SidebarAction::RetryWorktreeOperation(_) => return None,
        // Files lists the device's checkout as Changes does. A file opens
        // in a pane that reads it on the device; Reveal shows its folder in
        // Device files.
        SidebarAction::FileCommand { .. }
        | SidebarAction::NewEntry { .. }
        | SidebarAction::ToggleFilesFilter { .. }
        | SidebarAction::FilesPage { .. }
        | SidebarAction::FilesQueryChanged { .. }
        | SidebarAction::ToggleDirectory { .. }
        | SidebarAction::OpenFile { .. }
        | SidebarAction::OpenFileInEditor { .. } => return None,
    })
}

pub(super) const CHECKOUT_NOT_LOADED: &str =
    "That checkout hasn't loaded from the device yet. Try again in a moment.";

/// The status bar's device chooser control.
pub(in crate::app) const MENU_CONTROL_ID: &str = "device.menu";
/// The device chooser's width.
pub(in crate::app) const POPOVER_WIDTH: f32 = 304.0;

#[derive(Debug, Clone)]
pub enum Action {
    /// Opens or closes the device chooser, a chrome popup.
    Menu(bool),
    /// Updates cached mail-relay link states read from this computer's daemon.
    RelayStatusesLoaded {
        generation: u64,
        statuses: std::collections::BTreeMap<String, crate::device_trust::RelayState>,
    },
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
        /// What a window that is gone left unsaved of the file read.
        unsaved: Option<Box<unsaved::Recovered>>,
    },
    /// The open file was typed in for a moment, so its unsaved text is
    /// copied to this computer's disk.
    KeepUnsaved,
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
    /// The project of an unanswered Recreate at `path` is due to be listed
    /// again, as `due` arranged.
    RecreationDue {
        path: PathBuf,
        due: uuid::Uuid,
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
    /// Goes on with the switch the banner is about: closes this window for
    /// the one opened, or connects to the device it asked about.
    FinishSwitch,
    /// Does so although changes the background service hasn't taken are lost.
    SwitchAnyway,
    /// Drops the switch the banner asked about before it connected.
    StayOnDevice,
    KeepBothWindows,
    /// The window of `slot` was told that this one is still open, for as long
    /// as `report` is kept.
    HeldWindowReported {
        slot: String,
        report: Option<std::sync::Arc<crate::instance::HeldWindowReport>>,
    },
    /// A switch to this window left the one it says open.
    WindowHeld(crate::instance::HeldWindowNotice),
    /// That window closed, or no longer waits to.
    WindowReleased(crate::instance::HeldWindowNotice),
    /// Brings the window of this slot forward.
    ShowWindow(String),
    WindowShown {
        slot: String,
        result: Result<bool, String>,
    },
    SwitchDestinationChecked {
        slot: String,
        result: Result<bool, String>,
        source_token: Option<String>,
    },
}

/// What the standing [`NoticeKey::DeviceSwitch`] notice says, by what ends it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SwitchRefusal {
    /// This window waits for what this says.
    Blocked(&'static str),
    /// Leaving loses changes, which the banner asks about.
    LosesChanges,
    /// Another device operation is under way.
    Busy,
    /// An earlier switch is neither finished nor given up.
    Undecided,
    /// It was tried and failed.
    Failed,
}

/// The exact window the opener found ready. `origin` is the slot whose device
/// a switch changes, when this window has one.
#[derive(Debug, Clone)]
pub struct OpenedSwitch {
    pub(super) device: String,
    pub(super) slot: String,
    pub(super) origin: Option<String>,
}

#[cfg(test)]
impl OpenedSwitch {
    /// A window found ready on `device`, and its slot.
    pub(in crate::app) fn fixture(device: &str) -> (Self, String) {
        let (_, opened) = Self::target(
            device,
            WindowOrigin {
                name: "primary".into(),
                takes_place: true,
            },
        );
        let slot = opened.slot.clone();
        (opened, slot)
    }
}

/// The name this window shares with its counterparts on other devices, which
/// is how choosing a device finds the one already open there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WindowOrigin {
    pub(super) name: String,
    /// Whether this is that window of this computer, or took its place in a
    /// switch, so that it reopens on the device it switches to. Otherwise the
    /// window of that name is one beside it, which keeps its own.
    pub(super) takes_place: bool,
}

impl WindowOrigin {
    /// For window `slot` of `device`: the window a switch replaced with it,
    /// if `placed`, or the one `beside` it that it was opened from. One opened
    /// on its own has neither and is known by its own slot, so that choosing a
    /// device again finds the window the last choice opened.
    pub(super) fn of_device_window(
        slot: &str,
        placed: Option<String>,
        beside: impl FnOnce() -> Option<String>,
    ) -> Self {
        if let Some(name) = placed {
            return Self {
                name,
                takes_place: true,
            };
        }
        Self {
            name: beside().unwrap_or_else(|| {
                format!("switch-{}", slot.strip_prefix("device-").unwrap_or(slot))
            }),
            takes_place: false,
        }
    }
}

impl OpenedSwitch {
    pub(super) fn target(device: &str, origin: WindowOrigin) -> (String, Self) {
        let WindowOrigin { name, takes_place } = origin;
        let slot = if device == "local" {
            name.clone()
        } else {
            crate::device::scoped_window_slot(device, &name)
        };
        let origin = takes_place.then(|| name.clone());
        (
            name,
            Self {
                device: device.to_owned(),
                slot,
                origin,
            },
        )
    }

    pub(super) fn placement(self) -> Option<SwitchPlacement> {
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
    pub(in crate::app) async fn record(self) {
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
pub(super) const DEFAULT_EXECUTABLE: &str = "~/.local/bin/cagents";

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
#[derive(
    Default, Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum Panel {
    #[default]
    Files,
    Changes,
    Worktrees,
}

impl Panel {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Files => "Files",
            Self::Changes => "Changes",
            Self::Worktrees => "Worktrees",
        }
    }
}

pub(super) struct UnconfirmedFileSave {
    pub(super) root: PathBuf,
    pub(super) path: PathBuf,
    /// What was sent to be saved, the last one last.
    pub(super) submissions: Vec<blake3::Hash>,
}

#[derive(Default)]
pub(super) struct FileList {
    /// Where the list is scrolled, and how tall its view is.
    pub(super) scroll: crate::interaction::ListScroll,
    pub(super) focused: Cell<Option<usize>>,
    /// Rows native Tab traversal can stop on, in directory order.
    pub(super) focus_stops: Vec<usize>,
}

impl FileList {
    pub(super) fn viewport(&self) -> f32 {
        if self.scroll.view() > 0.0 {
            self.scroll.view()
        } else {
            // The scrollable only reports a viewport when its contents overflow.
            FILE_DIALOG_MAX_HEIGHT
        }
    }

    pub(super) fn built(&self, count: usize) -> std::ops::Range<usize> {
        // A resize that makes every row fit stops the scrollable reporting
        // its size. Keep short lists whole even under the previous viewport.
        if file_rows().content(count) <= FILE_DIALOG_MAX_HEIGHT {
            0..count
        } else {
            file_rows().built(self.scroll.offset(), self.viewport(), count)
        }
    }

    pub(super) fn keyboard_rows(&self, busy: bool) -> impl Iterator<Item = usize> {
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

    pub(super) fn reset_view(&mut self) {
        self.scroll.reset();
        self.focused.set(None);
    }
}
