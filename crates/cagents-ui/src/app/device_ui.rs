//! Native tools for remote files and source control. They never resolve a
//! selected device's path through the local filesystem.
use super::worktree_dialog::{error_note, error_text, field};
use super::*;
use crate::device_service::{FileSaveFailure, GitOperation, Operation, ReadFailure, Reply, editor};
use crate::editor::unsaved::{self, UnsavedCopy};
use crate::fs_safety::FileRevision;
use crate::revision::SharedRevisioned;
use cosmic::widget::text_editor;
use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};

mod diagnostics_and_launch;
mod kept;
mod types;
use diagnostics_and_launch::*;
pub(super) use diagnostics_and_launch::{cli_json, diagnose, open_counterpart};
use types::*;
pub use types::{Action, OpenFailure, OpenedSwitch, Panel, SwitchPlacement};
pub(super) use types::{MENU_CONTROL_ID, POPOVER_WIDTH, SidebarRoute, sidebar_route};
const FILE_LIST_SCROLL: &str = "device.files.scroll";
/// Shown until the open file is edited again.
const SAVED_ON_DEVICE: &str = "Saved on device";
/// Shown when the other computer answers an operation with a mismatched reply.
const UNEXPECTED_DEVICE_REPLY: &str = "Couldn't read the reply from that computer. Try again, or update cagents if the two computers run different versions.";
/// Why a device isn't asked for something else.
const WAIT_FOR_OPERATION: &str = "Wait for the current device operation to finish, then try again.";
/// Over unsaved edits a window that is gone left, for as long as the file is
/// another version than what they were made to. It can be the older one: a
/// power cut takes back a save the device's disk didn't confirm.
const OTHER_ON_DEVICE: &str = "The file on the device isn't the version these unsaved edits were made to. Saving replaces it; discarding the edits shows it.";
/// How long the open file is typed in before its text is read out to keep a
/// copy of it, so a long file isn't read out on every key.
const COPY_DELAY: Duration = Duration::from_millis(100);
/// Beside the open file's Save while its text is on its way.
const SAVING: &str = "Saving…";
const FILE_ROW_PADDING_Y: f32 = 6.0;
const FILE_DIALOG_MAX_HEIGHT: f32 = 820.0;

fn file_rows() -> crate::interaction::UniformRows {
    crate::interaction::UniformRows {
        // A single body line next to a 16 px file icon, with the button's padding.
        height: design::line_body() + 2.0 * FILE_ROW_PADDING_Y,
        gap: space::XXS,
        padding: 0.0,
        rail_in_padding: false,
    }
}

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

/// How a device is named to the person: this computer is just that, a saved
/// one goes by its own name.
pub(super) fn device_label(name: &str) -> &str {
    if name == "local" {
        "This computer"
    } else {
        name
    }
}

/// The name of the device this window is on, or `None` for this computer.
fn selected_device() -> Option<String> {
    crate::device::selected().map(|device| device.name.clone())
}

/// Which file `path` on this window's device is, for the copy of its unsaved
/// text. An editor pane of the same file finds the same copy.
fn device_place(path: PathBuf) -> unsaved::Place {
    unsaved::Place::new(selected_device(), path)
}

/// What a read of `place` answers, with the edits of it that a window that is
/// gone left unsaved.
fn editor_loaded(
    generation: u64,
    place: &unsaved::Place,
    read: Result<editor::Loaded, String>,
) -> Action {
    let unsaved = read
        .as_ref()
        .ok()
        .and_then(|read| unsaved::find_other_than(&read.text, None, place))
        .map(Box::new);
    Action::EditorLoaded {
        generation,
        result: read.map(editor::Reply::Read),
        unsaved,
    }
}

pub(super) fn file_editor_id() -> widget::Id {
    widget::Id::new("device-file-editor")
}

/// The rendered Markdown shown in the editor's place.
fn file_preview_id() -> widget::Id {
    widget::Id::new("device-file-preview")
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
    /// The version of the file `content` is an edit of, where the device holds
    /// another one.
    edited_other: Option<blake3::Hash>,
    /// Counts what `content` and `original` have been.
    content_revision: u64,
    /// The copy of the open file's unsaved text on this computer.
    unsaved_copy: UnsavedCopy,
    /// The `content_revision` last handed to `unsaved_copy`.
    copied_revision: u64,
    /// Whether an [`Action::KeepUnsaved`] is on its way.
    copy_due: bool,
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
    /// Those the device was asked for and didn't answer, as when the
    /// connection was lost, by the worktree's path: the next listing of its
    /// project says whether it was made.
    unanswered_recreations: BTreeMap<PathBuf, UnansweredRecreation>,
    commit_message: String,
    commit_message_edited: bool,
    /// The folder `commit_message` was typed for.
    commit_directory: PathBuf,
    /// Commit messages this window saved for folders not opened since.
    saved_commits: Vec<crate::model::UnsentDeviceCommit>,
    busy: bool,
    /// The device this window is switching to, until the switch settles.
    switching: Option<String>,
    /// The device chosen for this window while leaving loses changes. The
    /// banner asks about them before anything connects.
    asked_switch: Option<String>,
    pub(super) ready_switch: Option<OpenedSwitch>,
    /// Keeps the notice in `ready_switch`'s window that this one is still open.
    held_report: Option<std::sync::Arc<crate::instance::HeldWindowReport>>,
    /// Why the last switch or opening asked for didn't go ahead.
    switch_refusal: Option<SwitchRefusal>,
    /// The windows that switches to this one left open, by slot.
    held_windows: BTreeMap<String, crate::instance::HeldWindowNotice>,
    /// How loaded this window's device is, for the status bar.
    pub load: super::device_load_ui::SharedDeviceLoad,
    pub(super) load_watch: Option<super::device_load_ui::LoadWatch>,
    /// Whether this window wants a device-load watch again once the daemon is
    /// available (an active watch was paused for an outage, or the status bar
    /// became visible during one).
    pub(super) load_watch_suspended: bool,
    pub(super) disk_notice: super::device_load_ui::DiskNotice,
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
    /// The linked file is one the window's last process had open, so the
    /// keyboard isn't for it unless it was in it.
    linked_again: bool,
    /// A folder being opened to show where a file in it is, and that file,
    /// whose row takes the keyboard once the folder is listed.
    shown_file: Option<(PathBuf, String)>,
    pub(super) notice: Option<String>,
    pub devices: Vec<String>,
    device_hosts: BTreeMap<String, String>,
    /// The new chat a device is being added for, which goes there once it is.
    pub(super) connecting_for: Option<chat_ui::Target>,
    /// Current mail-relay state for linked remote devices, refreshed from this
    /// computer's daemon when the device menu opens.
    relay_statuses: BTreeMap<String, crate::device_trust::RelayState>,
    relay_status_generation: u64,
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
    pub(super) statuses: super::device_statuses::State,
    /// What the device has said about the worktrees it is creating.
    pub(super) creations: worktree_operations::DeviceCreations,
}

impl State {
    /// Takes back what the dialog said about waiting for a device, which is
    /// done.
    pub(super) fn withdraw_wait(&mut self) {
        self.notice
            .take_if(|notice| notice.as_str() == WAIT_FOR_OPERATION);
    }

    /// The commit messages typed in this window and not committed.
    pub(super) fn unsent_commits(&self) -> Vec<crate::model::UnsentDeviceCommit> {
        let typed = (!self.commit_message.is_empty()).then(|| crate::model::UnsentDeviceCommit {
            device: selected_device(),
            directory: self.commit_directory.clone(),
            message: self.commit_message.clone(),
        });
        self.saved_commits.iter().cloned().chain(typed).collect()
    }

    /// Takes the commit messages this window saved, as it starts. Each is put
    /// back once its folder is open; see [`Self::restore_commit_here`].
    pub(super) fn restore_unsent_commits(&mut self, saved: Vec<crate::model::UnsentDeviceCommit>) {
        self.saved_commits = saved;
    }

    /// Drops the commit messages saved for folders of the worktree at `path`,
    /// which was deleted from the device this window is on.
    pub(super) fn forget_saved_commits(&mut self, path: &Path) {
        let device = selected_device();
        self.saved_commits
            .retain(|saved| saved.device != device || !saved.directory.starts_with(path));
    }

    /// Puts back the commit message saved for the open folder, unless another
    /// is being written.
    fn restore_commit_here(&mut self) {
        if !self.commit_message.is_empty() {
            return;
        }
        let device = selected_device();
        if let Some(index) = self
            .saved_commits
            .iter()
            .rposition(|saved| saved.device == device && saved.directory == self.directory)
        {
            let saved = self.saved_commits.remove(index);
            self.commit_directory = saved.directory;
            self.commit_message = saved.message;
            self.commit_message_edited = true;
        }
    }

    /// What the Connect dialog still needs before it can connect.
    fn connection_missing(&self) -> Option<&'static str> {
        let host = self.config_host.trim();
        if host.is_empty() {
            Some("Enter the SSH address first")
        } else if host.starts_with('-') || host.contains(char::is_whitespace) {
            Some("Enter only the address. A port or other option goes in ~/.ssh/config")
        } else if self.config_name.trim().is_empty() {
            Some("Give the device a name first")
        } else if self.config_executable.trim().is_empty() {
            Some("Enter where cagents is on that device")
        } else {
            self.connection_name_problem()
        }
    }

    /// Why the typed name can't be used.
    fn connection_name_problem(&self) -> Option<&'static str> {
        match self.config_name.trim() {
            "" => None,
            "local" => Some("“local” is this computer. Choose another name."),
            name if crate::device::validate_name(name).is_err() => {
                Some("Use up to 16 letters, digits, - or _.")
            }
            _ => None,
        }
    }

    /// Clears per-project disconnection and probe-backoff tracking when a
    /// project leaves the window.
    pub(super) fn forget_project(&mut self, project: ProjectId) {
        self.disconnected.remove(&project);
        self.probe.forget(project);
        self.probe.retain(&self.disconnected);
        self.statuses.forget(project);
    }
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
        self.reading.retain(|project, _| lost.contains(project));
        if self.last.is_some_and(|project| !lost.contains(&project)) {
            self.last = None;
        }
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
    /// Asked to be deleted by a name the window did not list yet.
    DeletedWorktree,
}

impl ProjectEntryKind {
    /// Whether it is one worktree's own path rather than a folder in one.
    const fn is_worktree(self) -> bool {
        matches!(self, Self::CreatedWorktree | Self::DeletedWorktree)
    }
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
    /// The device made it, or didn't answer; the project is being read again
    /// to show it.
    reloading: bool,
}

impl Recreating {
    fn name(&self) -> String {
        self.path
            .file_name()
            .map_or_else(
                || self.path.to_string_lossy(),
                |name| name.to_string_lossy(),
            )
            .into_owned()
    }

    fn made_notice(&self) -> TransientNotice {
        let name = self.name();
        TransientNotice::success(
            Raised::Asked,
            match &self.branch {
                Some(branch) => format!("Recreated the {name} worktree on {branch}."),
                None => format!("Recreated the {name} worktree."),
            },
        )
    }
}

/// A Recreate whose answer was lost, until a listing of its project shows the
/// worktree made.
struct UnansweredRecreation {
    recreating: Recreating,
    /// When a listing first found the worktree locked, which Git keeps it
    /// while it makes it.
    unfinished_since: Option<Instant>,
    /// It stayed locked for so long that the window said so, and lists its
    /// project for it no more.
    gave_up: bool,
    /// A listing didn't have it, so the window said it wasn't made. Git may
    /// only not have come to it yet.
    denied: bool,
    /// The listing that is yet to be asked for; one at a time, however often
    /// the project is listed meanwhile.
    due: Option<uuid::Uuid>,
}

impl UnansweredRecreation {
    fn new(recreating: Recreating) -> Self {
        Self {
            recreating,
            unfinished_since: None,
            gave_up: false,
            denied: false,
            due: None,
        }
    }

    /// Has the project listed again after `wait`, unless that is to come.
    fn list_again(&mut self, wait: Duration) -> Task<Message> {
        if self.due.is_some() {
            return Task::none();
        }
        let due = uuid::Uuid::new_v4();
        self.due = Some(due);
        let path = self.recreating.path.clone();
        cosmic::task::future(async move {
            tokio::time::sleep(wait).await;
            Message::Device(Action::RecreationDue { path, due })
        })
    }
}

/// How a listing that has an unanswered Recreate's worktree shows it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RecreationLock {
    /// Git's own, in the words it has in English.
    Initializing,
    /// For another reason, which may be Git's own in another language.
    Other,
}

/// How long an unanswered Recreate's worktree may stay locked before the
/// window says that it wasn't finished: longer than the 30 seconds the device
/// gives Git.
const UNFINISHED_RECREATION_LIMIT: Duration = Duration::from_secs(35);

/// How long until the project of an unanswered Recreate found locked for
/// `waited` is listed again: soon at first, then less often. `None` once Git
/// has had all the time it gets.
fn unfinished_recreation_read(waited: Duration) -> Option<Duration> {
    (waited < UNFINISHED_RECREATION_LIMIT)
        .then(|| waited.clamp(Duration::from_secs(2), Duration::from_secs(8)))
}

/// How long after a listing without an unanswered Recreate's worktree its
/// project is listed once more, in case Git had yet to begin.
const DENIED_RECREATION_READ: Duration = Duration::from_secs(4);

/// Why Git locks a worktree while it is making it, and leaves it locked if it
/// is stopped partway. Git says it in its own language.
const GIT_INITIALIZING: &str = "initializing";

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
            edited_other: None,
            content_revision: 0,
            unsaved_copy: UnsavedCopy::default(),
            copied_revision: 0,
            copy_due: false,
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
            unanswered_recreations: BTreeMap::new(),
            commit_message: String::new(),
            commit_message_edited: false,
            commit_directory: PathBuf::new(),
            saved_commits: Vec::new(),
            busy: false,
            switching: None,
            asked_switch: None,
            ready_switch: None,
            held_report: None,
            switch_refusal: None,
            held_windows: BTreeMap::new(),
            load: Default::default(),
            load_watch: None,
            load_watch_suspended: false,
            disk_notice: Default::default(),
            generation: 0,
            pending: None,
            directory_read: None,
            image: None,
            viewed_entry: None,
            comparison: None,
            linked_file: None,
            linked_again: false,
            shown_file: None,
            linked_fragment: None,
            notice: None,
            devices: std::iter::once("local".to_owned())
                .chain(devices.iter().map(|device| device.name.clone()))
                .collect(),
            connecting_for: None,
            device_hosts: devices
                .into_iter()
                .map(|device| (device.name, device.host))
                .collect(),
            relay_statuses: BTreeMap::new(),
            relay_status_generation: 0,
            choosing: false,
            entering: None,
            held_project_discovery: None,
            pending_project_pick: None,
            project_discovery: None,
            repositories_read: HashSet::new(),
            disconnected: HashSet::new(),
            probe: LostProbe::default(),
            statuses: super::device_statuses::State::default(),
            creations: worktree_operations::DeviceCreations::default(),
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
    read_with_retry(cancellation, LOST_READ_FIRST_RETRY, budget, || async {
        let read = read_device_checkouts(
            &repository,
            checkout_hint.as_deref(),
            &saved_checkouts,
            |directory| request_navigation(directory, kind),
        )
        .await;
        if kind == ProjectKind::Git && lost_own_repository(&repository, &read) {
            request_navigation(repository.clone(), ProjectKind::Folder).await
        } else {
            read
        }
    })
    .await
}

async fn request_navigation(
    directory: PathBuf,
    kind: ProjectKind,
) -> Result<crate::device_service::Navigation, ReadFailure> {
    let operation = Operation::ProjectNavigation {
        repository: directory,
        kind,
    };
    match tokio::task::spawn_blocking(move || crate::device_service::request_read(operation))
        .await
        .map_err(|error| ReadFailure::Failed(error.to_string()))??
    {
        Reply::ProjectNavigation(navigation) => Ok(navigation),
        _ => Err(ReadFailure::Failed(
            "Unexpected project navigation reply".into(),
        )),
    }
}

/// Whether a device's answer means that the folder a Git project is kept under
/// has no repository of its own any more: Git found none there, or one that
/// isn't this project's.
fn lost_own_repository(
    key: &Path,
    read: &Result<crate::device_service::Navigation, ReadFailure>,
) -> bool {
    crate::project_location::main_checkout_of(key).is_none()
        && match read {
            Ok(navigation) => navigation.repository != key && !navigation.is_of_checkout(key),
            Err(ReadFailure::Failed(reason)) => reason.contains("not a git repository"),
            Err(ReadFailure::Disconnected { .. }) => false,
        }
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
        let generation = self.repository_load.next_generation(project_id);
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
        let generation = self.repository_load.next_generation(id);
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
            .filter(|entry| entry.repository == repository && !entry.kind.is_worktree())
            .map(|entry| &entry.path)
            .or_else(|| project.and_then(|project| project.primary.as_ref()))
            .filter(|path| kind == ProjectKind::Git && **path != repository)
            .cloned();
        let saved_checkouts = project
            .filter(|_| kind == ProjectKind::Git)
            .map(|project| {
                if let Some(path) = &project.primary {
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
        if self.repository_load.generations.get(&project_id) != Some(&generation) {
            return Task::none();
        }
        self.refresh_ui.projects.remove(&project_id);
        self.device_project_reread(project_id);
        let stale = self.device_ui.probe.predates_return(project_id);
        // Git lists a worktree before it has checked its files out.
        let locked = result.as_ref().ok().map(|navigation| {
            navigation
                .worktrees
                .iter()
                .filter(|row| row.locked)
                .map(|row| {
                    let lock = if row.lock_reason.as_deref() == Some(GIT_INITIALIZING) {
                        RecreationLock::Initializing
                    } else {
                        RecreationLock::Other
                    };
                    (row.path.clone(), lock)
                })
                .collect::<HashMap<_, _>>()
        });
        let settled = self.device_project_read_settled(project_id, result);
        let recreations = locked.map_or_else(Task::none, |locked| {
            self.settle_unanswered_recreations(project_id, &locked, Instant::now())
        });
        let task = Task::batch([settled, recreations]);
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
        let mut waiting = Vec::new();
        for project in self.sidebar_model.projects.iter_mut() {
            if newly(project) {
                project.awaiting = Some(device.clone());
                waiting.push(project.id);
            }
        }
        // A notice the read raised before the banner came says what the
        // banner and the row now say.
        for project in waiting {
            self.resolve_notice(NoticeKey::ProjectLost(project));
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
        let mut navigation = match result.and_then(|navigation| {
            if navigation.repository == project.repository
                || navigation.is_of_checkout(&project.repository)
            {
                Ok(navigation)
            } else {
                Err(ReadFailure::Failed(
                    "The device answered for a different project".into(),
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
                let mut was_disconnected = false;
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
                            TransientNotice::warning(
                                Raised::Background,
                                format!("Couldn’t read project {}: {reason}", project.name),
                            )
                            .with_details(detail.clone())
                            .with_key(NoticeKey::ProjectLost(project_id))
                        })
                    }
                    ReadFailure::Failed(_) => {
                        was_disconnected = self.device_ui.disconnected.remove(&project_id);
                        if was_disconnected {
                            self.device_ui.statuses.reconnected(project_id);
                        }
                        self.device_ui.probe.forget(project_id);
                        Some(TransientNotice::warning(Raised::Background, reason.clone()))
                    }
                };
                let unreachable_detail = match &failure {
                    ReadFailure::Disconnected { detail, .. } => Some(detail.clone()),
                    ReadFailure::Failed(_) => None,
                };
                project.unreachable = Some(reason);
                project.unreachable_detail = unreachable_detail;
                project.reloading = false;
                self.refresh_ui.finished(project_id, false);
                if notice.is_some() {
                    self.status = notice;
                }
                // The device answered, if not about this project, so it can
                // say how the creations it was lost during went.
                return if matches!(failure, ReadFailure::Failed(_)) {
                    self.catch_up_device_creations(was_disconnected)
                } else {
                    Task::none()
                };
            }
        };
        let own_git = navigation.is_of_checkout(&project.repository);
        let becomes_git = own_git
            && project.kind == ProjectKind::Folder
            && self
                .workspace_model
                .project(&navigation.repository)
                .is_none();
        let becomes_folder = project.kind == ProjectKind::Git && navigation.is_folder();
        if becomes_git {
            project.kind = ProjectKind::Git;
        } else if becomes_folder {
            project.kind = ProjectKind::Folder;
        } else if project.kind == ProjectKind::Folder {
            // Its repository is open as a project of its own, which lists them.
            navigation.worktrees.truncate(1);
        }
        project.primary = navigation.worktrees.first().map(|row| row.path.clone());
        // An unresolved read must leave a previously learned name in place.
        let name = navigation
            .separate_primary_checkout()
            .filter(|_| project.kind == ProjectKind::Git)
            .map(|primary| {
                crate::workspace_model::repository_display_name(&project.repository, Some(primary))
            })
            .filter(|name| {
                name != &project.name && !self.project_ui.given_names.contains(&project.repository)
            });
        // A worktree whose folder the device found gone is as removed as one
        // Git no longer lists, and its channel offers to recreate it. The
        // record Git keeps says which branch it was on.
        let (gone, listed) = navigation
            .worktrees
            .into_iter()
            .partition::<Vec<_>, _>(crate::device_service::NavigationWorktree::folder_gone);
        let records = listed
            .into_iter()
            // A non-bare main row still naming the common directory means
            // Git had no checkout location to report. Keep its place in
            // `primary` so a linked row cannot take over as main.
            .filter(|row| {
                project.kind == ProjectKind::Folder
                    || own_git
                    || row.bare
                    || row.path != project.repository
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
        // A row keeps the changes and commits last read for it until they
        // are read again.
        let mut shown = SharedRevisioned::into_inner(std::mem::take(&mut project.worktrees))
            .into_iter()
            .filter(|_| !becomes_folder)
            .map(|row| (row.id, row))
            .collect::<HashMap<_, _>>();
        // One that appeared or changed branch is read while the others rest.
        let mut unread = Vec::new();
        project.worktrees = records
            .iter()
            .map(|record| {
                let Some(mut row) = shown.remove(&record.id) else {
                    unread.push(record.path.clone());
                    return SidebarWorktree::from_repository(record, None);
                };
                let was_on = row.branch.clone();
                row.apply_repository(record, None, None);
                if row.branch != was_on {
                    unread.push(record.path.clone());
                }
                row
            })
            .collect();
        project.unreachable = None;
        project.unreachable_detail = None;
        self.sidebar_state.clear_project_error_details(project_id);
        let asked = std::mem::take(&mut project.reloading);
        if name.is_some() || becomes_git || becomes_folder {
            if let Some(name) = name {
                project.set_name(name);
            }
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
                && shared.project(&project.repository).is_none_or(|held| {
                    held.name != project.name
                        || held.kind == ProjectKind::Folder && project.kind == ProjectKind::Git
                })
            {
                self.publish_loaded_workspace_project(project_id);
            }
        }
        let was_disconnected = self.device_ui.disconnected.remove(&project_id);
        if was_disconnected {
            self.device_ui.statuses.reconnected(project_id);
        }
        // The device answered: any project still lost is read now.
        self.device_ui.probe.recovered(project_id, Instant::now());
        self.refresh_ui.finished(project_id, true);
        // The branch each worktree is on, for its channel's Recreate once it
        // is removed: the device's Git records, not this computer's, say.
        self.remember_worktree_branches(project_id);
        let left_github = if becomes_folder {
            self.leave_device_github(project_id)
        } else {
            Task::none()
        };
        if !becomes_folder {
            for row in gone {
                if let Some(branch) = row.branch {
                    let branch = branch.strip_prefix("refs/heads/").unwrap_or(&branch);
                    self.channel_ui
                        .known_branches
                        .insert(row.path, branch.to_owned());
                }
            }
        }
        let unwritten = records
            .iter()
            .filter(|record| record.lock.reason.as_deref() == Some(GIT_INITIALIZING))
            .map(|record| record.path.clone())
            .collect();
        let github = self.device_checkouts_listed(project_id, records, asked);
        self.device_ui
            .statuses
            .listed(project_id, unread, unwritten);
        let statuses = self.read_device_statuses(project_id, asked);
        let pull_requests = if was_disconnected {
            // Reconnecting lifts transient transport backoff for this device
            // without touching any active GitHub rate-limit cooldown.
            if let Some(host) = self.device_github_host(project_id) {
                let scope = Self::device_polling_scope();
                crate::github::polling::with_scope(&scope, || {
                    crate::github::polling::succeeded(&host);
                });
            }
            self.catch_up_pull_requests(Some(project_id))
        } else {
            Task::none()
        };
        self.refresh_sidebar_channels();
        let reconciled = self.reconcile_shared_views();
        let creations = self.catch_up_device_creations(was_disconnected);
        Task::batch([
            reconciled,
            creations,
            left_github,
            github,
            statuses,
            pull_requests,
            self.enter_chosen_device_project(),
        ])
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
            let deleting = entry.kind == ProjectEntryKind::DeletedWorktree;
            self.device_ui.entering = None;
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                if deleting {
                    "Your projects changed meanwhile. Delete the worktree again."
                } else {
                    "Your projects changed meanwhile. Open the project again."
                },
            ));
            return Task::none();
        }
        let Some(project) = self.sidebar_model.projects.iter().find(|project| {
            project.repository == entry.repository
                && !project.reloading
                && (entry.kind.is_worktree() || project.primary.is_some())
        }) else {
            return Task::none();
        };
        let project_id = project.id;
        let checkout = project
            .worktrees
            .iter()
            .find(|worktree| {
                if entry.kind.is_worktree() {
                    worktree.path == entry.path
                } else {
                    entry.path.starts_with(&worktree.path)
                }
            })
            .map(|worktree| worktree.id);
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
        let Some(checkout) = checkout else {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                match entry.kind {
                    ProjectEntryKind::CreatedWorktree => {
                        "The device no longer lists this worktree."
                    }
                    ProjectEntryKind::DeletedWorktree => {
                        "The device lists no worktree with this name in the project."
                    }
                    ProjectEntryKind::Choose | ProjectEntryKind::Browse => {
                        "The device could not find a checkout for the selected folder."
                    }
                },
            ));
            return Task::none();
        };
        if self.refuse_in_deleting_worktree(&entry.path) {
            return Task::none();
        }
        if entry.kind == ProjectEntryKind::DeletedWorktree {
            return self.handle_project_action(project_ui::Action::Command {
                project_id,
                worktree_id: Some(checkout),
                command: sidebar::ProjectCommand::Delete,
            });
        }
        if entry.kind == ProjectEntryKind::CreatedWorktree {
            return self
                .open_checkout(entry.path, true, DurableChange::Content)
                .1;
        }
        self.open_chosen_project(entry.path)
    }

    /// Opens a worktree the creation dialog made on the device.
    pub(super) fn enter_created_device_worktree(
        &mut self,
        project_id: ProjectId,
        path: PathBuf,
        warnings: &[crate::process::ProcessFailure],
    ) -> Task<Message> {
        self.status = Some(worktree_operations::created_worktree_notice(
            &path, warnings,
        ));
        self.enter_device_worktree(project_id, path, ProjectEntryKind::CreatedWorktree)
    }

    /// Opens a pull request's existing checkout on the device, reading the
    /// project again first when its listing predates the checkout.
    pub(super) fn open_device_pull_request_checkout(
        &mut self,
        project_id: ProjectId,
        path: PathBuf,
    ) -> Task<Message> {
        let listed = self
            .sidebar_model
            .project(project_id)
            .is_some_and(|project| project.worktrees.iter().any(|row| row.path == path));
        if listed {
            self.open_checkout(path, false, DurableChange::Navigation).1
        } else {
            self.enter_device_worktree(project_id, path, ProjectEntryKind::CreatedWorktree)
        }
    }

    /// Reads the project again and, once the device lists its worktree at
    /// `path`, opens it or asks about deleting it.
    fn enter_device_worktree(
        &mut self,
        project_id: ProjectId,
        path: PathBuf,
        kind: ProjectEntryKind,
    ) -> Task<Message> {
        let held_registry = self
            .workspace_write_held()
            .then_some(self.workspace_model.identity);
        let Some(project) = self
            .sidebar_model
            .projects
            .iter_mut()
            .find(|project| project.id == project_id)
        else {
            return Task::none();
        };
        // Its listing predates the worktree: the entry waits for the read
        // below, not for one already on its way.
        project.reloading = true;
        let repository = project.repository.clone();
        self.device_ui.entering = Some(ProjectEntry {
            repository: repository.clone(),
            path,
            kind,
            held_registry,
        });
        self.repository_load_task(repository, Some(project_id), false)
    }

    /// The creation dialog can't be carried out by a device this old. Its own
    /// tools still create a worktree there, so they open with what was typed
    /// and say what an update adds.
    pub(super) fn open_outdated_device_worktrees(
        &mut self,
        project_id: ProjectId,
        draft: &WorktreeDraft,
        notice: String,
    ) -> Task<Message> {
        let from = draft.base.strip_prefix("refs/heads/").and_then(|branch| {
            self.sidebar_model
                .project(project_id)?
                .worktrees
                .iter()
                .find(|worktree| worktree.branch.as_deref() == Some(branch))
                .map(|worktree| worktree.id)
        });
        let opened = self.open_device_worktrees(project_id, from);
        if let Some(source) = &mut self.device_ui.worktree_source {
            draft.requested_branch().clone_into(&mut source.branch);
        }
        self.device_ui.notice = Some(notice);
        opened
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
                Err("Your projects changed meanwhile. Open the project again.".into())
            };
            return self.update_device(Action::Loaded {
                generation: held.generation,
                result,
            });
        }
        self.enter_chosen_device_project()
    }

    /// Asks about deleting the worktree Device worktrees names `name`, in the
    /// dialog its row's Delete opens, which says what would be lost and closes
    /// its panes and sessions with it. One the window doesn't list yet is read
    /// from the device first.
    fn delete_named_device_worktree(&mut self, name: &str) -> Task<Message> {
        if self.refuse_workspace_write() {
            return Task::none();
        }
        if self.device_ui.dirty() {
            self.device_ui.notice =
                Some("Save or discard the open file before deleting a worktree.".into());
            return Task::none();
        }
        let name = name.trim();
        if let Err(error) = crate::device_service::worktree_name(name) {
            self.device_ui.notice = Some(error);
            return Task::none();
        }
        let main = &self.device_ui.directory;
        let Some(project) = self.sidebar_model.projects.iter().find(|project| {
            project.kind != ProjectKind::Folder
                && worktree_ui::project_main_checkout(project) == *main
        }) else {
            self.device_ui.notice = Some(
                "To delete a worktree, first open its repository's main folder as a project. \
                 cagents can then show what deleting it would lose."
                    .into(),
            );
            return Task::none();
        };
        let project_id = project.id;
        let path = main.join(".worktrees").join(name);
        let listed = project
            .worktrees
            .iter()
            .find(|worktree| worktree.path == path)
            .map(|worktree| worktree.id);
        drop(self.update_device(Action::Close));
        match listed {
            Some(worktree_id) => self.handle_project_action(project_ui::Action::Command {
                project_id,
                worktree_id: Some(worktree_id),
                command: sidebar::ProjectCommand::Delete,
            }),
            None => self.enter_device_worktree(project_id, path, ProjectEntryKind::DeletedWorktree),
        }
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
        if self.device_operation_pending() {
            self.report_wait(
                Wait::DeviceOperation,
                TransientNotice::warning(Raised::Asked, WAIT_FOR_OPERATION),
            );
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
        let recreating = Recreating {
            project_id: project.id,
            branch: missing.branch,
            path: missing.path,
            reloading: false,
        };
        self.device_ui
            .unanswered_recreations
            .remove(&recreating.path);
        self.resolve_notice(NoticeKey::DeviceRecreate(recreating.path.clone()));
        self.device_ui.recreating = Some(recreating);
        self.start_device_operation(operation, DirectoryRead::default())
    }

    /// Whether a device is at work for this window. A worktree it made a
    /// moment ago is still being read back.
    pub(super) fn device_operation_pending(&self) -> bool {
        self.device_ui.busy
            || self
                .device_ui
                .recreating
                .as_ref()
                .is_some_and(|recreating| self.recreating_device_worktree(&recreating.path))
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
                            .repository_load
                            .generations
                            .contains_key(&recreating.project_id))
            })
    }

    /// What the device made of a channel's Recreate worktree. One made is
    /// still being recreated until the project's reload lists it, so the
    /// channel doesn't offer Recreate again in between. A worktree the device
    /// refused to check out where it was can still be made on a new branch
    /// in the project's managed folder, so that dialog opens, saying why. A
    /// device that didn't answer may have made it all the same, and Recreate
    /// would then find its folder in the way, so its project is read again to
    /// tell, now or once the device is back.
    fn device_worktree_recreated(
        &mut self,
        mut recreating: Recreating,
        result: Result<Reply, crate::device_service::Unanswered>,
    ) -> Task<Message> {
        use crate::device_service::Unanswered;
        let name = recreating.name();
        let device = crate::device::selected().map(|device| device.name.as_str());
        let error = match result {
            Ok(Reply::WorktreeCreated { .. }) => {
                self.status = Some(recreating.made_notice());
                let Some(project) = self.sidebar_model.project(recreating.project_id) else {
                    return Task::none();
                };
                let (repository, project_id) = (project.repository.clone(), project.id);
                recreating.reloading = true;
                self.device_ui.recreating = Some(recreating);
                return self.repository_load_task(repository, Some(project_id), false);
            }
            Ok(_) => {
                self.status = Some(TransientNotice::warning(
                    Raised::Asked,
                    format!(
                        "{} gave an unexpected answer to recreating {name}. Try again.",
                        device.unwrap_or("The device")
                    ),
                ));
                return Task::none();
            }
            Err(Unanswered::Unreached(error)) => {
                self.status = Some(
                    TransientNotice::warning(
                        Raised::Asked,
                        format!(
                            "{} didn't say whether it recreated {name}. This updates once it \
                             answers.",
                            device.unwrap_or("The device")
                        ),
                    )
                    .with_details(error.trim())
                    .with_key(NoticeKey::DeviceRecreate(recreating.path.clone())),
                );
                let Some(project) = self.sidebar_model.project(recreating.project_id) else {
                    return Task::none();
                };
                let (repository, project_id) = (project.repository.clone(), project.id);
                recreating.reloading = true;
                self.device_ui.unanswered_recreations.insert(
                    recreating.path.clone(),
                    UnansweredRecreation::new(recreating.clone()),
                );
                self.device_ui.recreating = Some(recreating);
                return self.repository_load_task(repository, Some(project_id), false);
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

    /// Says how the Recreates the device didn't answer went, once it has
    /// listed the project's worktrees again, `locked` those that are. One
    /// listing can answer several, each with a notice of its own. The
    /// device makes no worktree whose record was locked before, and Git
    /// leaves no lock on one it finished, so a lock soon afterwards means
    /// that Git is still making it, whatever language it says so in.
    fn settle_unanswered_recreations(
        &mut self,
        project_id: ProjectId,
        locked: &HashMap<PathBuf, RecreationLock>,
        now: Instant,
    ) -> Task<Message> {
        let paths = self
            .device_ui
            .unanswered_recreations
            .iter()
            .filter(|(_, asked)| asked.recreating.project_id == project_id)
            .map(|(path, _)| path.clone())
            .collect::<Vec<_>>();
        Task::batch(
            paths
                .into_iter()
                .map(|path| self.settle_unanswered_recreation(path, locked, now)),
        )
    }

    fn settle_unanswered_recreation(
        &mut self,
        path: PathBuf,
        locked: &HashMap<PathBuf, RecreationLock>,
        now: Instant,
    ) -> Task<Message> {
        let Some(asked) = self.device_ui.unanswered_recreations.get_mut(&path) else {
            return Task::none();
        };
        // A project that couldn't be read leaves it open.
        let Some(project) = self
            .sidebar_model
            .project(asked.recreating.project_id)
            .filter(|project| project.unreachable.is_none())
        else {
            return Task::none();
        };
        let listed = worktree_ui::listed_worktree(project, &self.known_worktree_roots, &path)
            .map(|listed| locked.get(listed).copied());
        let device = crate::device::selected().map_or("The device", |device| device.name.as_str());
        let name = asked.recreating.name();
        let (notice, again) = match listed {
            Some(Some(lock)) => {
                asked.denied = false;
                let first = asked.unfinished_since.is_none();
                let since = *asked.unfinished_since.get_or_insert(now);
                match unfinished_recreation_read(now.saturating_duration_since(since)) {
                    Some(wait) => (
                        first.then(|| {
                            format!(
                                "{device} is still recreating {name}. This updates once it's done."
                            )
                        }),
                        asked.list_again(wait),
                    ),
                    None if std::mem::replace(&mut asked.gave_up, true) => (None, Task::none()),
                    None => (
                        Some(match lock {
                            RecreationLock::Initializing => format!(
                                "{device} hasn't finished recreating {name}, so files may be \
                                 missing from it. If it stays that way, run \
                                 `git worktree remove -f -f {}` in a terminal in the project's \
                                 main checkout on {device}. This deletes that folder and \
                                 everything in it, including anything added since. Then recreate \
                                 it.",
                                crate::process::shell_quote(&path.to_string_lossy())
                            ),
                            RecreationLock::Other => format!(
                                "The {name} worktree on {device} is still locked, so it may be \
                                 incomplete. Check its files before you use it."
                            ),
                        }),
                        Task::none(),
                    ),
                }
            }
            None if !asked.denied && !asked.gave_up => {
                asked.denied = true;
                asked.unfinished_since = None;
                // Git may have been about to list it.
                (
                    Some(format!("{device} didn't recreate {name}. Try again.")),
                    asked.list_again(DENIED_RECREATION_READ),
                )
            }
            None if asked.denied => (None, Task::none()),
            // Finished, or removed since the window said that it wasn't.
            Some(None) | None => {
                let made = (listed.is_some() && !asked.denied && !asked.gave_up)
                    .then(|| asked.recreating.made_notice());
                self.device_ui.unanswered_recreations.remove(&path);
                let key = NoticeKey::DeviceRecreate(path);
                match made {
                    Some(made) => self.report_notice(made.with_key(key)),
                    // It takes back what the window said.
                    None => self.resolve_notice(key),
                }
                return Task::none();
            }
        };
        if let Some(notice) = notice {
            self.report_notice(
                TransientNotice::warning(Raised::Asked, notice)
                    .with_key(NoticeKey::DeviceRecreate(path)),
            );
        }
        again
    }

    /// Lists the project of the unanswered Recreate at `path` again, unless
    /// it was settled or asked for anew since `due` was set.
    fn unanswered_recreation_due(&mut self, path: &Path, due: uuid::Uuid) -> Task<Message> {
        let Some(asked) = self
            .device_ui
            .unanswered_recreations
            .get_mut(path)
            .filter(|asked| asked.due == Some(due))
        else {
            return Task::none();
        };
        asked.due = None;
        let Some(project) = self
            .sidebar_model
            .project(asked.recreating.project_id)
            // One that can't be read is tried again by itself.
            .filter(|project| project.unreachable.is_none())
        else {
            return Task::none();
        };
        let (repository, project_id) = (project.repository.clone(), project.id);
        self.repository_load_task(repository, Some(project_id), false)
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
                self.status = Some(TransientNotice::warning(
                    Raised::Asked,
                    match reason {
                        Some(reason) => format!("{reason} {lacking}"),
                        None => lacking.to_owned(),
                    },
                ));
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

    /// The device's own worktree tools, which stand in for the creation
    /// dialog on a device too old for it: its list, or a new branch started
    /// from the worktree `from`.
    fn open_device_worktrees(
        &mut self,
        project_id: ProjectId,
        from: Option<crate::model::WorktreeId>,
    ) -> Task<Message> {
        let Some(project) = self.sidebar_model.project(project_id) else {
            return Task::none();
        };
        if project.kind == ProjectKind::Folder {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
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
            self.status = Some(TransientNotice::warning(Raised::Asked, CHECKOUT_NOT_LOADED));
            return Task::none();
        };
        let Some(branch) = checkout.branch.clone() else {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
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

    /// [`Self::browse_device_folder`], with the keyboard on file `name` in it.
    pub(super) fn browse_device_file(&mut self, folder: PathBuf, name: String) -> Task<Message> {
        let task = self.browse_device_folder(folder.clone());
        // Files stays as it is while it holds unsaved edits or is busy.
        let pending = matches!(&self.device_ui.pending,
            Some(Operation::List { path }) if *path == folder);
        let queued = self
            .device_ui
            .directory_read
            .as_ref()
            .is_some_and(|read| read.queued_browse.as_ref() == Some(&folder));
        self.device_ui.shown_file = (pending || queued).then_some((folder, name));
        task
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
                            self.status =
                                Some(TransientNotice::warning(Raised::Asked, CHECKOUT_NOT_LOADED));
                            return Task::none();
                        }
                    },
                    None => worktree_ui::project_main_checkout(project),
                };
                self.browse_device_folder(path)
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
                    self.status =
                        Some(TransientNotice::warning(Raised::Asked, CHECKOUT_NOT_LOADED));
                    return Task::none();
                };
                match row.pull_request() {
                    Some(pr) => {
                        let (number, url) = (pr.number, pr.url.clone());
                        self.dispatch(Message::Sidebar(SidebarAction::OpenPullRequest {
                            project_id,
                            number,
                            url,
                        }))
                    }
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
        }
    }

    fn device_switch_blocker(&self) -> Option<&'static str> {
        // Whether to close it all the same is asked first: a switch would
        // close it without an answer.
        if self.dialogs.close_save_error.is_some() {
            return Some("The window you are leaving couldn't be saved.");
        }
        self.window_close_transient_blocker().or_else(|| {
            self.cards
                .values()
                .any(CardRuntime::blocks_navigation)
                .then_some("Finish saving or resolve your editor changes.")
        })
    }

    /// What [`Action::SwitchAnyway`] lets go of.
    fn changes_lost_by_switch(&self) -> Option<String> {
        self.unsent_changes_lost_by(LeavingBy::SwitchDevice)
    }

    pub(super) fn switch_activation_token(
        window: Option<window::Id>,
    ) -> iced::Task<Option<String>> {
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

    /// Closes this window for the one a switch opened, unless something here
    /// still has to be finished or answered first.
    fn leave_for_opened_window(
        &mut self,
        opened: OpenedSwitch,
        source_token: Option<String>,
    ) -> Task<Message> {
        let reason = self.device_switch_blocker().or_else(|| {
            self.changes_lost_by_switch().map(|_| {
                if self.loses_only_deletions(LeavingBy::SwitchDevice) {
                    "Choose there whether to switch before everything is deleted."
                } else {
                    "Choose there whether to switch before your changes are saved."
                }
            })
        });
        match reason {
            // The banner says what it waits for.
            Some(reason) => self.hold_device_switch(opened, reason, source_token),
            None => self.commit_application_exit(opened.placement()),
        }
    }

    /// Keeps the switch to `opened` for the person to finish or give up, and
    /// has its window say that this one is still open, and why.
    fn hold_device_switch(
        &mut self,
        opened: OpenedSwitch,
        reason: &'static str,
        source_token: Option<String>,
    ) -> Task<Message> {
        self.device_ui.ready_switch = Some(opened);
        let kept = self.keep_unsent_changes(LeavingBy::SwitchDevice);
        let back = self.return_to_switch_source(source_token);
        let Some((slot, held)) = self.held_window(reason) else {
            return Task::batch([kept, back]);
        };
        let report = cosmic::task::future(async move {
            let destination = slot.clone();
            let report = tokio::task::spawn_blocking(move || {
                crate::instance::report_held_window(&destination, &held)
            })
            .await
            .unwrap_or_else(|error| Err(std::io::Error::other(error)))
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "could not tell the opened window that this one is still open");
                None
            })
            .map(std::sync::Arc::new);
            Message::Device(Action::HeldWindowReported { slot, report })
        });
        Task::batch([kept, back, report])
    }

    /// What the window that a switch opened is told while this one waits for
    /// `reason`, with that window's slot. It is told once: what this one waits
    /// for next is on the banner here.
    fn held_window(&self, reason: &str) -> Option<(String, crate::instance::HeldWindow)> {
        let opened = self.device_ui.ready_switch.as_ref()?;
        self.device_ui.held_report.is_none().then(|| {
            (
                opened.slot.clone(),
                crate::instance::HeldWindow {
                    slot: crate::instance::window_slot().to_owned(),
                    device: selected_device(),
                    reason: reason.to_owned(),
                },
            )
        })
    }

    /// Says that a switch to this window left another open.
    fn window_held(&mut self, held: crate::instance::HeldWindowNotice) -> Task<Message> {
        let window = &held.window;
        self.status = Some(
            TransientNotice::warning(
                Raised::Asked,
                format!(
                    "Your window on {} is still open: {}",
                    window.device.as_deref().unwrap_or("this computer"),
                    window.reason,
                ),
            )
            .with_key(NoticeKey::WindowStillOpen(window.slot.clone())),
        );
        (self.device_ui.held_windows).insert(window.slot.clone(), held.clone());
        cosmic::task::future(async move {
            held.settled().await;
            Message::Device(Action::WindowReleased(held))
        })
    }

    fn show_window(&self, slot: String) -> Task<Message> {
        Self::switch_activation_token(self.core.main_window_id()).then(move |token| {
            let slot = slot.clone();
            cosmic::task::future(async move {
                let shown = slot.clone();
                let result = tokio::task::spawn_blocking(move || {
                    crate::instance::activate_window_with_token(&shown, token.as_deref())
                        .map_err(|error| error.to_string())
                })
                .await
                .unwrap_or_else(|error| Err(error.to_string()));
                Message::Device(Action::WindowShown { slot, result })
            })
        })
    }

    /// Says why this window can't leave for another device yet, where the
    /// person who just asked it to sees it.
    fn refuse_device_switch(
        &mut self,
        reason: impl Into<String>,
        refusal: SwitchRefusal,
    ) -> Task<Message> {
        self.report_switch_refusal(
            TransientNotice::warning(Raised::Asked, "This window can't switch devices yet")
                .with_details(reason),
            refusal,
        );
        self.open_chrome_popup(chrome_ui::Popup::Notices)
    }

    /// Reports `notice` until what `refusal` names is over.
    fn report_switch_refusal(&mut self, notice: TransientNotice, refusal: SwitchRefusal) {
        self.status = Some(notice.with_key(NoticeKey::DeviceSwitch));
        self.report_status_notice();
        self.device_ui.switch_refusal = Some(refusal);
    }

    /// The person tries again, or what the last refusal said is over.
    fn withdraw_switch_refusal(&mut self) {
        if self.device_ui.switch_refusal.take().is_some() {
            self.resolve_notice(NoticeKey::DeviceSwitch);
        }
    }

    /// Run after every update: withdraws what no longer holds of a switch,
    /// here and in the window it opened.
    pub(super) fn settle_device_switch(&mut self) {
        if self.device_ui.ready_switch.is_none() || self.window_exit.exit.is_some() {
            self.device_ui.held_report = None;
        }
        let stands = match self.device_ui.switch_refusal {
            Some(SwitchRefusal::Blocked(reason)) => self.device_switch_blocker() == Some(reason),
            Some(SwitchRefusal::LosesChanges) => self.changes_lost_by_switch().is_some(),
            Some(SwitchRefusal::Busy) => self.device_ui.busy,
            Some(SwitchRefusal::Undecided) => self.device_ui.ready_switch.is_some(),
            Some(SwitchRefusal::Failed) | None => true,
        };
        if !stands {
            self.withdraw_switch_refusal();
        }
    }

    fn finish_device_switch(&mut self) -> Task<Message> {
        let Some(opened) = &self.device_ui.ready_switch else {
            return self.start_asked_switch();
        };
        if let Some(reason) = self.device_switch_blocker() {
            return self.refuse_device_switch(reason, SwitchRefusal::Blocked(reason));
        }
        if let Some(lost) = self.changes_lost_by_switch() {
            return self.refuse_device_switch(lost, SwitchRefusal::LosesChanges);
        }
        let slot = opened.slot.clone();
        self.withdraw_switch_refusal();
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

    /// Connects to the device the banner asked about.
    fn start_asked_switch(&mut self) -> Task<Message> {
        let Some(asked) = &self.device_ui.asked_switch else {
            return Task::none();
        };
        if let Some(index) = self.device_ui.devices.iter().position(|name| name == asked) {
            let switched = self.update_device(Action::Device(index));
            if self.device_ui.asked_switch.is_some() {
                return switched;
            }
            return Task::batch([switched, self.leave_device_banner()]);
        }
        self.status = Some(TransientNotice::warning(
            Raised::Asked,
            format!("{} is no longer in the device list.", device_label(asked)),
        ));
        self.device_ui.asked_switch = None;
        Task::batch([
            self.keep_unsent_changes(LeavingBy::SwitchDevice),
            self.leave_device_banner(),
        ])
    }

    pub(super) fn update_device(&mut self, action: Action) -> Task<Message> {
        if matches!(action, Action::KeepUnsaved) {
            return self.device_ui.keep_unsaved();
        }
        let task = self.handle_device_action(action);
        match self.device_ui.schedule_unsaved_copy() {
            Some(copy) => Task::batch([task, copy]),
            None => task,
        }
    }

    fn handle_device_action(&mut self, action: Action) -> Task<Message> {
        if let Action::FilesScrolled { offset, height } = action {
            self.device_ui.file_list.scroll.reported(offset, height);
            return Task::none();
        }
        if matches!(action, Action::OpenProject) && self.refuse_workspace_write() {
            return Task::none();
        }
        if let Action::RelayStatusesLoaded {
            generation,
            statuses,
        } = action
        {
            if generation == self.device_ui.relay_status_generation {
                self.device_ui.relay_statuses = statuses;
            }
            return Task::none();
        }
        if let Action::RecreationDue { path, due } = action {
            return self.unanswered_recreation_due(&path, due);
        }
        let action = match action {
            Action::HeldWindowReported { slot, report } => {
                // Dropped, it is withdrawn there: the switch was settled first.
                if (self.device_ui.ready_switch.as_ref()).is_some_and(|opened| opened.slot == slot)
                {
                    self.device_ui.held_report = report;
                }
                return Task::none();
            }
            Action::WindowHeld(held) => return self.window_held(held),
            Action::WindowReleased(held) => {
                let slot = &held.window.slot;
                if (self.device_ui.held_windows.get(slot)).is_some_and(|last| last.is(&held)) {
                    self.device_ui.held_windows.remove(slot);
                    self.resolve_notice(NoticeKey::WindowStillOpen(slot.clone()));
                }
                return Task::none();
            }
            Action::ShowWindow(slot) => return self.show_window(slot),
            Action::WindowShown { slot, result } => {
                match result {
                    Ok(true) => {}
                    Ok(false) => {
                        self.device_ui.held_windows.remove(&slot);
                        self.resolve_notice(NoticeKey::WindowStillOpen(slot));
                    }
                    Err(error) => {
                        self.status = Some(TransientNotice::failure(
                            Raised::Asked,
                            "Couldn't show the other window.",
                            error,
                        ));
                    }
                }
                return Task::none();
            }
            action => action,
        };
        if let Action::Menu(open) = action {
            if !(open && self.settings.show_status_bar && !self.modal_is_open()) {
                let left = !open && self.device_menu_open();
                self.chrome_ui.close_popup(chrome_ui::Popup::Device);
                if left {
                    return self.leave_popup(None, chrome_ui::Popup::Device.opener());
                }
                return Task::none();
            }
            self.dismiss_chat_picker();
            match crate::device::list() {
                Ok(devices) => {
                    self.device_ui.set_devices(devices);
                    // Another process may have saved or removed one since.
                    self.device_mirrors.relist();
                }
                Err(error) => {
                    self.status = Some(
                        TransientNotice::warning(
                            Raised::Asked,
                            "Couldn't read your saved devices, so the list may be out of date.",
                        )
                        .with_cause(error),
                    )
                }
            }
            self.device_ui.relay_status_generation =
                self.device_ui.relay_status_generation.wrapping_add(1);
            let open_task = self.open_chrome_popup(chrome_ui::Popup::Device);
            let relay_task = load_local_relay_statuses(self.device_ui.relay_status_generation);
            return Task::batch([open_task, relay_task]);
        }
        self.chrome_ui.close_popup(chrome_ui::Popup::Device);
        if self.device_ui.busy
            && matches!(
                action,
                Action::Device(_)
                    | Action::OpenDeviceWindow(_)
                    | Action::FinishSwitch
                    | Action::SwitchAnyway
            )
        {
            if self.device_ui.open {
                self.device_ui.notice = Some(WAIT_FOR_OPERATION.into());
            }
            self.report_switch_refusal(
                TransientNotice::warning(Raised::Asked, WAIT_FOR_OPERATION),
                SwitchRefusal::Busy,
            );
            // An open dialog says it itself.
            return if self.modal_is_open() {
                Task::none()
            } else {
                self.open_chrome_popup(chrome_ui::Popup::Notices)
            };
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
        let opens =
            matches!(action, Action::Open | Action::OpenFile { .. }) && !self.device_ui.open;
        let operation = match action {
            Action::Menu(_) | Action::RelayStatusesLoaded { .. } => {
                unreachable!("device menu handled above")
            }
            Action::FilesScrolled { .. } => unreachable!("file viewport handled above"),
            Action::RecreationDue { .. } => unreachable!("recreation handled above"),
            Action::KeepUnsaved => unreachable!("handled by update_device"),
            Action::HeldWindowReported { .. }
            | Action::WindowHeld(_)
            | Action::WindowReleased(_)
            | Action::ShowWindow(_)
            | Action::WindowShown { .. } => unreachable!("held windows handled above"),
            Action::FinishSwitch => return self.finish_device_switch(),
            Action::SwitchAnyway => {
                let asked =
                    self.device_ui.ready_switch.is_some() || self.device_ui.asked_switch.is_some();
                if asked && self.device_switch_blocker().is_none() {
                    self.give_up_unsent_changes(LeavingBy::SwitchDevice);
                }
                return self.finish_device_switch();
            }
            Action::StayOnDevice => {
                self.device_ui.asked_switch = None;
                return Task::batch([
                    self.keep_unsent_changes(LeavingBy::SwitchDevice),
                    self.leave_device_banner(),
                ]);
            }
            Action::KeepBothWindows => {
                self.device_ui.ready_switch = None;
                self.withdraw_switch_refusal();
                return Task::batch([
                    self.keep_unsent_changes(LeavingBy::SwitchDevice),
                    self.leave_device_banner(),
                ]);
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
                let kept = match result {
                    Ok(true) => {
                        return self.leave_for_opened_window(opened, source_token);
                    }
                    Ok(false) => {
                        let kept = self.keep_unsent_changes(LeavingBy::SwitchDevice);
                        self.report_switch_refusal(
                            TransientNotice::warning(
                                Raised::Asked,
                                format!(
                                    "The window on {} closed. Choose the device to start a new switch.",
                                    device_label(&opened.device),
                                ),
                            ),
                            SwitchRefusal::Failed,
                        );
                        kept
                    }
                    Err(error) => {
                        self.device_ui.ready_switch = Some(opened);
                        let kept = self.keep_unsent_changes(LeavingBy::SwitchDevice);
                        self.report_switch_refusal(
                            TransientNotice::warning(
                                Raised::Asked,
                                "Could not reach the open device window",
                            )
                            .with_details(error),
                            SwitchRefusal::Failed,
                        );
                        kept
                    }
                };
                return Task::batch([kept, self.open_chrome_popup(chrome_ui::Popup::Notices)]);
            }
            Action::Configure => {
                self.device_ui.connecting_for = None;
                self.device_ui.open = true;
                self.device_ui.configure = true;
                self.device_ui.notice = None;
                self.device_ui.config_name.clear();
                self.device_ui.config_host.clear();
                self.device_ui.config_executable = DEFAULT_EXECUTABLE.into();
                return iced::widget::operation::focus(self.device_dialog_focus())
                    .map(cosmic::Action::App);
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
                if self.device_ui.busy || self.device_ui.connection_missing().is_some() {
                    return Task::none();
                }
                // A pasted address often brings spaces with it.
                for value in [
                    &mut self.device_ui.config_name,
                    &mut self.device_ui.config_host,
                    &mut self.device_ui.config_executable,
                ] {
                    *value = value.trim().to_owned();
                }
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
                        if let Some(chat) = self.device_ui.connecting_for.take() {
                            let device = self.device_ui.config_name.clone();
                            return self.place_new_chat_on_device(chat, device);
                        }
                        let focus = self.focus_after_dialog();
                        if let Some(index) = self
                            .device_ui
                            .devices
                            .iter()
                            .position(|name| name == &self.device_ui.config_name)
                        {
                            return Task::batch([focus, self.update_device(Action::Device(index))]);
                        }
                        return focus;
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
                let kept = if replace && !matches!(result, Ok(Some(_))) {
                    self.keep_unsent_changes(LeavingBy::SwitchDevice)
                } else {
                    Task::none()
                };
                match result {
                    Ok(Some(opened)) => {
                        return self.leave_for_opened_window(opened, source_token);
                    }
                    Ok(None) => {}
                    Err(OpenFailure::Needs { need, blocked }) => {
                        return Task::batch([
                            kept,
                            self.update_device_update(device_update_ui::Action::Offer {
                                device,
                                need,
                                blocked,
                                replace,
                            }),
                        ]);
                    }
                    Err(OpenFailure::Other(error)) => {
                        self.report_switch_refusal(
                            TransientNotice::warning(Raised::Asked, error),
                            SwitchRefusal::Failed,
                        );
                        // It comes seconds after the press, so it leaves the
                        // keyboard where it is.
                        self.open_chrome_popup_by_itself(chrome_ui::Popup::Notices);
                    }
                }
                return kept;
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
                    self.report_switch_refusal(
                        TransientNotice::warning(
                            Raised::Asked,
                            "Finish switching or keep both windows before choosing another device.",
                        ),
                        SwitchRefusal::Undecided,
                    );
                    return self.open_chrome_popup(chrome_ui::Popup::Notices);
                }
                if replace {
                    if let Some(reason) = self.device_switch_blocker() {
                        return self.refuse_device_switch(reason, SwitchRefusal::Blocked(reason));
                    }
                    self.device_ui.asked_switch =
                        self.changes_lost_by_switch().map(|_| name.clone());
                    if self.device_ui.asked_switch.is_some() {
                        self.withdraw_switch_refusal();
                        return Task::none();
                    }
                }
                let source = (name
                    == crate::device::selected()
                        .map(|device| device.name.as_str())
                        .unwrap_or("local"))
                .then(|| crate::instance::window_slot().to_owned());
                self.withdraw_switch_refusal();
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
                        Raised::Asked,
                        "That link doesn't lead to a file on the device.",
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
                self.device_ui.linked_again = false;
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
                self.device_ui.panel = Panel::Files;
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
                return self.copy_device_file_to_system(path, dialog);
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
                return self.copy_device_file_to_system(path, dialog);
            }
            Action::Close => {
                let was_open = self.device_ui.open;
                self.device_ui.choosing = false;
                self.chat_ui.awaiting_folder = None;
                self.device_ui.connecting_for = None;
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
                    self.device_ui.shown_file = None;
                    // Nor does the file a link was opening.
                    self.device_ui.linked_file = None;
                    self.device_ui.linked_fragment = None;
                }
                if !self.device_ui.busy {
                    self.device_ui.worktree_source = None;
                    self.device_ui.open = false;
                    self.device_ui.file_list.reset_view();
                    if was_open {
                        return self.focus_after_dialog();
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
                // One typed while a folder is on its way is for that folder.
                self.device_ui.commit_directory = match &self.device_ui.pending {
                    Some(Operation::List { path }) => path.clone(),
                    _ => self.device_ui.directory.clone(),
                };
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
                        // What was saved is no longer what the editor holds.
                        // A save the device couldn't confirm still warns.
                        if self.device_ui.notice.as_deref() == Some(SAVED_ON_DEVICE) {
                            self.device_ui.notice = None;
                        }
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
                    return iced::widget::operation::focus(file_preview_id())
                        .map(cosmic::Action::App);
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
            Action::Git(GitOperation::RemoveWorktree { name }) => {
                return self.delete_named_device_worktree(&name);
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
                            submissions: Vec::new(),
                        }
                    });
                    let submitted = blake3::hash(content.as_bytes());
                    save.submissions.retain(|earlier| *earlier != submitted);
                    save.submissions.push(submitted);
                }
                self.device_ui.notice = Some(failure.message);
                return Task::none();
            }
            Action::SaveVerified { generation, result } => {
                return self.finish_device_save_verification(generation, result);
            }
            loaded @ (Action::Loaded { .. } | Action::EditorLoaded { .. }) => {
                let mut left_unsaved = None;
                let (generation, result, file_revision) = match loaded {
                    Action::Loaded { generation, result } => (generation, result, None),
                    Action::EditorLoaded {
                        generation,
                        result,
                        unsaved,
                    } => match result {
                        Ok(editor::Reply::Read(loaded)) => {
                            // A device that takes no saves leaves them for one
                            // that does.
                            left_unsaved = unsaved.filter(|_| loaded.revision.is_some());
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
                        Err("Your projects changed meanwhile. Open the project again.".into())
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
                    self.device_ui
                        .shown_file
                        .take_if(|(folder, _)| *folder != path);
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
                        self.device_ui.shown_file = None;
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
                        let shown_file = self
                            .device_ui
                            .shown_file
                            .take_if(|(folder, _)| {
                                matches!(&pending, Some(Operation::List { path: asked })
                                    if asked == folder)
                            })
                            // Someone typing another folder keeps the keyboard.
                            .filter(|_| !read.path_edited)
                            .map(|(_, name)| name);
                        if !read.path_edited {
                            self.device_ui.path = path.display().to_string();
                        }
                        if self.device_ui.directory != path && !read.pathspec_edited {
                            self.device_ui.pathspec.clear();
                            self.device_ui.pathspec_auto = true;
                        }
                        // The device may name the folder asked for otherwise.
                        if matches!(&pending, Some(Operation::List { path: asked })
                            if *asked == self.device_ui.commit_directory)
                        {
                            self.device_ui.commit_directory = path.clone();
                        }
                        self.device_ui.replace_file_entries(path, entries);
                        self.device_ui.restore_commit_here();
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
                        if let Some(focus) =
                            shown_file.and_then(|name| self.focus_listed_file(&name))
                        {
                            return focus;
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
                        let linked = self.device_ui.linked_file.take().is_some()
                            && !self.device_ui.linked_again;
                        let fragment = self.device_ui.linked_fragment.take();
                        // Markdown opens rendered, as in a repository pane,
                        // unless a link asked for a place in it, which only
                        // the text can show.
                        self.device_ui.preview = (self.device_ui.markdown() && fragment.is_none())
                            .then(|| {
                                let shown = left_unsaved.as_ref().map_or(&text, |left| &left.text);
                                Preview::of(shown, self.settings.syntax_theme())
                            });
                        self.device_ui.load_file_content(text);
                        if let Some(left) = left_unsaved {
                            self.device_ui.recover_unsaved(*left);
                        }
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
                        let focus = self.focus_after_dialog();
                        self.status = Some(TransientNotice::success(
                            Raised::Asked,
                            "Worktree created on the device.",
                        ));
                        let enter = self.enter_device_worktree(
                            source.project_id,
                            path,
                            ProjectEntryKind::CreatedWorktree,
                        );
                        return Task::batch([focus, enter]);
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
                                    | GitOperation::CreateWorktree { .. },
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
                            tracing::warn!(
                                pending = pending.as_ref().map(Operation::kind_name),
                                reply = reply.kind_name(),
                                "unexpected device save reply without a pending write"
                            );
                            self.device_ui.notice = Some(UNEXPECTED_DEVICE_REPLY.into());
                            return Task::none();
                        };
                        self.device_ui.unconfirmed_save = None;
                        self.device_ui.set_original(content);
                        self.device_ui.file_revision = file_revision;
                        self.device_ui.notice = match reply {
                            Reply::SavedUnconfirmed { error } => Some(format!(
                                "Saved on the device, but it might not survive a power cut there, because its disk didn't confirm it: {error}"
                            )),
                            // Edits made while it was saving are unsaved.
                            _ => (!self.device_ui.dirty()).then(|| SAVED_ON_DEVICE.to_owned()),
                        };
                    }
                    // It would wait behind the change that waits for space.
                    Ok(Reply::Project { .. }) if self.shared_views.disk_full => {
                        read.queued_browse = queued_browse;
                        return self.device_project_pick_refused(
                            read,
                            crate::terminal_ipc::DISK_FULL.into(),
                        );
                    }
                    Ok(Reply::Project { path, key, kind }) => {
                        // The project may be open under its checkout's path. A
                        // folder there becomes a Git project once it is read.
                        let standing = crate::project_location::main_checkout_of(&key)
                            .filter(|_| self.workspace_model.project(&key).is_none())
                            .and_then(|folder| self.workspace_model.project(folder))
                            .filter(|open| open.kind == ProjectKind::Git || open.repository == path)
                            .map(|open| (open.repository.clone(), open.kind));
                        let (key, kind) = standing.unwrap_or((key, kind));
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
                    Ok(other) => {
                        tracing::warn!(
                            pending = pending.as_ref().map(Operation::kind_name),
                            reply = other.kind_name(),
                            "unexpected device operation reply"
                        );
                        self.device_ui.notice = Some(UNEXPECTED_DEVICE_REPLY.into());
                    }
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
                // The Cancel the keyboard was on went with the wait.
                return self.focus_after_dialog();
            }
        };
        let Some(operation) = operation else {
            return Task::none();
        };
        let started = if self.device_ui.busy {
            Task::none()
        } else {
            self.start_device_operation(operation, DirectoryRead::default())
        };
        if opens {
            Task::batch([self.focus_after_dialog(), started])
        } else {
            started
        }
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
        self.fail_device_project_pick(
            "Your projects changed meanwhile. Open the project again.".into(),
        )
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
            Err("Your projects changed meanwhile. Open the project again.".into())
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
                    && (project.primary.is_none()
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
            return Task::batch([self.focus_after_dialog(), loaded]);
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
                GitOperation::Worktrees | GitOperation::CreateWorktree { .. } => Panel::Worktrees,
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
                            unsaved: None,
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
                        let place = device_place(root.join(&path));
                        let read = crate::device_service::request_editor_read(root, path);
                        if checking_save {
                            return Action::SaveVerified {
                                generation,
                                result: read,
                            };
                        }
                        editor_loaded(generation, &place, read)
                    })
                    .await
                    .unwrap_or_else(|error| {
                        let error = error.to_string();
                        if checking_save {
                            Action::SaveVerified {
                                generation,
                                result: Err(error),
                            }
                        } else {
                            Action::EditorLoaded {
                                generation,
                                result: Err(error),
                                unsaved: None,
                            }
                        }
                    })
                },
                move |action| cosmic::Action::App(Message::Device(action)),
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
                self.device_ui.notice = Some("Saved on the device".into());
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
            && let Some(focus) = self.focus_listed_file(name)
        {
            self.device_ui.open = true;
            return focus;
        }
        self.focus_after_dialog()
    }

    /// Scrolls the listed file `name` into view and gives it the keyboard.
    /// `None` when it isn't listed.
    fn focus_listed_file(&mut self, name: &str) -> Option<Task<Message>> {
        let entries = &self.device_ui.entries;
        let index = entries.iter().position(|listed| listed.name == name)?;
        let count = entries.len();
        let list = &mut self.device_ui.file_list;
        list.focused.set(Some(index));
        let offset = file_rows().reveal(index, list.viewport(), count, list.scroll.current());
        list.scroll.scroll_to(offset);
        // The list may just have entered the widget tree. Mount the row and
        // restore its scroll position before giving it the keyboard.
        Some(
            scroll_file_list(offset).chain(
                iced::widget::operation::focus(entry_id(name))
                    .chain(crate::interaction::reveal_start(entry_row_id(name)))
                    .map(cosmic::Action::App),
            ),
        )
    }

    /// Reads the device image at `path` to show over the window, chosen
    /// from the listed file `entry` or, with none, from a link.
    fn open_device_image(&mut self, path: PathBuf, entry: Option<PathBuf>) -> Task<Message> {
        if !path.is_absolute() {
            self.status = Some(TransientNotice::error(
                Raised::Asked,
                "That isn't the image's full path on the device, so it can't be opened.",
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
        Task::batch([
            iced::widget::operation::focus(self.device_dialog_focus()).map(cosmic::Action::App),
            task,
        ])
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

    /// The heading of the banner for a switch that waits on this window, or
    /// that asks before anything connects.
    fn device_switch_heading(&self) -> Option<String> {
        match (&self.device_ui.ready_switch, &self.device_ui.asked_switch) {
            (Some(opened), _) => Some(format!(
                "{} is open in another window",
                device_label(&opened.device)
            )),
            (None, Some(asked)) => Some(format!("Switch to {}?", device_label(asked))),
            (None, None) => None,
        }
    }

    /// What holds the switch the banner is for, for as long as it does. A
    /// switch finishing is itself a device operation, which isn't the
    /// person's to resolve.
    fn device_switch_held(&self) -> Option<&'static str> {
        if self.device_ui.busy {
            Some("Wait for the device operation to finish.")
        } else {
            self.device_switch_blocker()
        }
    }

    /// What the banner says under its heading.
    fn device_switch_advice(&self) -> Cow<'static, str> {
        if let Some(held) = self.device_switch_held() {
            return Cow::Borrowed(held);
        }
        match self.changes_lost_by_switch() {
            Some(lost) => Cow::Owned(lost),
            None if self.device_ui.ready_switch.is_some() => {
                Cow::Borrowed("Finish switching to close this window.")
            }
            None => Cow::Borrowed("Nothing is in the way now. You can go on with the switch."),
        }
    }

    /// What [`Self::device_switch_banner`] tells a screen reader as it comes
    /// over the status bar with the keyboard still where it was: its heading,
    /// and what it asks for, which changes under the same heading.
    pub(super) fn device_switch_said(&self) -> (Option<String>, Option<String>) {
        self.device_switch_heading()
            .map(|heading| (heading, self.device_switch_advice().into_owned()))
            .unzip()
    }

    /// The keyboard once a banner over the status bar goes along with the
    /// control it was on: the focused pane's, unless it is elsewhere by now.
    pub(super) fn leave_device_banner(&mut self) -> Task<Message> {
        if crate::interaction::pointer_pressed_last() {
            return Task::none();
        }
        if let Some(card) = self.workspace.focused() {
            self.rest_after_answer_key(card);
        }
        self.focus_pane_keyboard_on_activation()
    }

    pub(super) fn device_switch_banner(&self) -> Element<'_, Message> {
        let Some(heading) = self.device_switch_heading() else {
            return iced::widget::Space::new().height(Length::Shrink).into();
        };
        let opened = self.device_ui.ready_switch.is_some();
        let enabled = !self.device_ui.busy && !self.modal_is_open();
        let held = self.device_switch_held().is_some();
        let loses = !held && self.changes_lost_by_switch().is_some();
        let description = widget::column::with_children(vec![
            design::heading(heading).into(),
            design::body(self.device_switch_advice())
                .wrapping(iced::widget::text::Wrapping::Word)
                .into(),
        ])
        .spacing(space::XXS)
        .width(Length::Fill);
        let controls = widget::row::with_children(vec![
            if opened {
                crate::ui_controls::button::secondary("Keep both windows")
                    .on_press_maybe(enabled.then_some(Message::Device(Action::KeepBothWindows)))
                    .into()
            } else {
                crate::ui_controls::button::secondary("Don't switch yet")
                    .on_press_maybe(enabled.then_some(Message::Device(Action::StayOnDevice)))
                    .into()
            },
            if loses {
                crate::ui_controls::button::destructive("Switch anyway")
                    .on_press_maybe(enabled.then_some(Message::Device(Action::SwitchAnyway)))
                    .into()
            } else {
                crate::ui_controls::button::primary(if opened {
                    "Finish switching"
                } else {
                    "Switch"
                })
                .on_press_maybe((enabled && !held).then_some(Message::Device(Action::FinishSwitch)))
                .into()
            },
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
                let local = name == "local";
                let icon = Icon::computer(local);
                let (detail, relay_note, relay_tip) = if local {
                    (None, None, None)
                } else {
                    // A device named after its host is not told so twice.
                    let host = self
                        .device_ui
                        .host(name)
                        .or(Some("SSH device"))
                        .filter(|host| *host != label);
                    let relay_state = self.device_ui.relay_statuses.get(name);
                    let relay_note = relay_state.map(relay_state_caption);
                    let relay_tip = relay_state.and_then(relay_state_detail);
                    // Place relay state before the SSH host so long hostnames
                    // fade on the right without clipping the live link state.
                    let detail = match (relay_note, host) {
                        (Some(note), Some(host)) => Some(format!("{note} · {host}")),
                        (Some(only), None) | (None, Some(only)) => Some(only.to_owned()),
                        (None, None) => None,
                    };
                    (detail, relay_note, relay_tip)
                };
                // A menu's row: filled where the keyboard is, and marked
                // current by its check.
                let row_name = match (current, relay_note) {
                    (true, Some(note)) => format!("{label}, open in this window, {note}"),
                    (true, None) => format!("{label}, open in this window"),
                    (false, Some(note)) => format!("Switch this window to {label}, {note}"),
                    (false, None) => format!("Switch this window to {label}"),
                };
                let mut row = crate::ui_controls::list_row(Some(icon), label);
                if let Some(detail) = detail {
                    row = row.caption(detail);
                }
                let mut row = row
                    .menu()
                    .selected(current)
                    .name(row_name)
                    .description_maybe(relay_tip.clone())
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
                let row_element: Element<'_, Message> = match relay_tip {
                    Some(tip) => crate::interaction::tooltip(row, tip),
                    None => row.into(),
                };
                let pop_out = crate::ui_controls::icon_button(
                    Icon::PopOut,
                    format!("Open {label} in a new window"),
                )
                .on_press_maybe(enabled.then(|| Message::Device(Action::OpenDeviceWindow(index))));
                widget::row::with_children(vec![row_element, pop_out.into()])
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
        // How loaded the one this window works on is, where a narrow
        // window's status bar has room only for a figure that is high.
        rows.extend(self.device_load_figures());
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
                design::floating_fill,
            ))
            .max_height(280)
            .into(),
            design::horizontal_rule(),
            crate::ui_controls::list_row(Some(Icon::Plus), "Connect to a device")
                .dense()
                .menu()
                .on_press_maybe(enabled.then_some(Message::Device(Action::Configure)))
                .into(),
        ]);
        if crate::device::is_remote() {
            rows.push(
                crate::ui_controls::list_row(Some(Icon::Folder), "Browse device files")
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
            (self.window_geometry.width - padding).max(1.0),
            (self.window_geometry.height - padding).max(1.0),
        ))
    }

    /// Where the keyboard starts in the open device dialog, whichever page
    /// of it shows, in the order [`Self::device_dialog_layout`] picks one.
    pub(super) fn device_dialog_focus(&self) -> widget::Id {
        let state = &self.device_ui;
        if state.worktree_source.is_some() {
            widget::Id::new(WORKTREE_BRANCH_ID)
        } else if self.device_copy_comparison_shown() {
            super::device_copy::comparison_focus()
        } else if state.image.is_some() {
            widget::Id::new(IMAGE_CANCEL_ID)
        } else if state.configure {
            widget::Id::new(CONNECT_ADDRESS_ID)
        } else if state.choosing {
            widget::Id::new(CHOOSER_FOLDER_ID)
        } else {
            widget::Id::new(DIRECTORY_ID)
        }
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
                    design::caption(image.device.as_deref().unwrap_or("This computer")).into(),
                ])
                .spacing(space::M),
                dialog_ui::closing_actions(
                    None,
                    [crate::ui_controls::button::secondary("Cancel")
                        .id(widget::Id::new(IMAGE_CANCEL_ID))
                        .on_press(Message::Device(Action::Close))
                        .into()],
                ),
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
            let missing = state.connection_missing();
            let submit = || {
                (!state.busy && missing.is_none()).then_some(Message::Device(Action::ConfigSave))
            };
            let note = |text: &'static str| -> Element<'_, Message> {
                design::caption(text)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into()
            };
            let name_problem = state.connection_name_problem();
            let mut rows = vec![
                design::title("Connect to a device").into(),
                design::body(
                    "Work on another computer from this window. Agents run there, with its files and its sign-ins.",
                )
                .into(),
                design::body(
                    "Before the first connection, run ssh with that computer's address in a terminal. It has to connect without asking anything: accept the host key, and use a key instead of a password. If cagents isn't on the device yet, you'll be asked to install it.",
                )
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into(),
                field(
                    "SSH address",
                    crate::ui_controls::field::text("you@192.168.1.20", &state.config_host)
                        .id(widget::Id::new(CONNECT_ADDRESS_ID))
                        .name("SSH address")
                        .on_input(|value| Message::Device(Action::ConfigHost(value)))
                        .on_submit_maybe(submit().map(|submit| move |_| submit.clone())),
                    Some(note(
                        "What you'd type after ssh in a terminal: user@host, or a name from ~/.ssh/config.",
                    )),
                ),
                field(
                    "Name",
                    crate::ui_controls::field::text("build-box", &state.config_name)
                        .name("Name")
                        .on_input(|value| Message::Device(Action::ConfigName(value)))
                        .on_submit_maybe(submit().map(|submit| move |_| submit.clone())),
                    Some(
                        widget::column::with_children(vec![
                            match name_problem {
                                Some(problem) => Element::from(error_text(problem)),
                                None => note(
                                    "How cagents lists it. Up to 16 letters, digits, - or _.",
                                ),
                            },
                            // Once typing pauses, rather than at each key
                            // that brings or takes the problem.
                            crate::interaction::said_on_change(
                                widget::Id::new("dialog.device.name.problem"),
                                name_problem.map(str::to_owned),
                            ),
                        ])
                        .into(),
                    ),
                ),
                field(
                    "Location of cagents on that device",
                    crate::ui_controls::field::text(DEFAULT_EXECUTABLE, &state.config_executable)
                        .name("Location of cagents on that device")
                        .on_input(|value| Message::Device(Action::ConfigExecutable(value)))
                        .on_submit_maybe(submit().map(|submit| move |_| submit.clone())),
                    Some(note(
                        "Leave this as it is unless you installed it somewhere else.",
                    )),
                ),
            ];
            // What went wrong with saving it sits above the actions it is
            // about; a long one scrolls with the fields.
            if let Some(notice) = &state.notice {
                rows.push(error_note(notice));
            }
            let connect = crate::ui_controls::button::primary("Connect")
                .disabled_reason(missing.unwrap_or("Connecting…"))
                .on_press_maybe(submit());
            return dialog_ui::scrolling_surface_with_actions(
                widget::column::with_children(rows).spacing(space::M),
                dialog_ui::confirmation_actions(button("Cancel", Action::Close), connect),
                560.0,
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
        } else if state.busy && !state.saving() {
            // A save says so beside the open file's Save.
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
                        "Delete worktree",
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
            let rows = file_rows().keyed_column(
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
            file_rows().report_scroll(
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
        .height(file_rows().height)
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
        } else if state.saving() {
            header.push(design::caption(SAVING).into());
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
        let unavailable = if state.saving() {
            Some(SAVING)
        } else if state.busy {
            Some("Waiting for the device")
        } else if !dirty {
            Some("No unsaved changes")
        } else {
            None
        };
        let file_action =
            |glyph: Icon, label: &'static str, value: Action| -> Element<'_, Message> {
                let discard = matches!(value, Action::DiscardChanges);
                let unavailable = if !discard && !editable {
                    Some("Update cagents on the device to edit")
                } else {
                    unavailable
                };
                let mut control = crate::ui_controls::icon_button(glyph, label)
                    .selected(!discard && dirty)
                    .on_press_maybe(unavailable.is_none().then(|| action(value)));
                if let Some(reason) = unavailable {
                    control = control.disabled_reason(reason);
                }
                if discard {
                    control = control.tone(design::Tone::Themed(design::destructive_color));
                }
                control.into()
            };
        header.push(crate::ui_controls::toolbar_actions(vec![
            file_action(
                Icon::RevertFile,
                "Discard unsaved changes",
                Action::DiscardChanges,
            ),
            file_action(
                Icon::Save,
                if state.edited_other.is_some() {
                    "Replace the version on the device"
                } else {
                    "Save on device"
                },
                Action::Save,
            ),
            crate::ui_controls::icon_button(Icon::PopOut, "Open in this computer's app")
                .disabled_reason("Waiting for the device")
                .on_press_maybe((!state.busy).then(|| action(Action::OpenInSystemApp)))
                .into(),
        ]));
        let content: Element<'_, Message> = match &state.preview {
            Some(preview) => {
                // Rendered at the editor's size, as a repository pane's
                // preview is, so switching modes doesn't resize the text.
                let settings = design::markdown_settings(
                    &cosmic::theme::active(),
                    self.settings.editor_font_size(),
                );
                let page = widget::scrollable(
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
                .height(Length::Fill);
                widget::container(crate::ui_controls::keyboard_scroll::keyboard_scroll(
                    page,
                    file_preview_id(),
                ))
                .class(design::surface(None, [design::RADIUS_S; 4], true))
                .width(Length::Fill)
                .height(Length::Fill)
                .into()
            }
            None => crate::ui_controls::field::editor(name, &state.content)
                .on_surface(crate::design::dialog_base)
                .font(cagents_ui_terminal::monospace_font(
                    self.settings.editor_font_family(),
                ))
                .size(self.settings.editor_font_size())
                .id(file_editor_id())
                .on_action(|value| Message::Device(Action::Edit(value)))
                .height(Length::Fill)
                .into(),
        };
        // The warning goes with the header, so the text keeps its place, and
        // the keyboard, when it goes away.
        let mut above: Vec<Element<'_, Message>> = vec![
            widget::row::with_children(header)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into(),
        ];
        if state.edited_other.is_some() {
            above.push(error_note(OTHER_ON_DEVICE));
        }
        widget::column::with_children(vec![
            widget::column::with_children(above)
                .spacing(space::S)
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
                crate::interaction::tooltip(
                    crate::ui_controls::FadeText::heading(name.clone())
                        .edge(crate::ui_controls::FadeEdge::for_file(&name)),
                    self.device_ui
                        .directory
                        .join(&refused.name)
                        .display()
                        .to_string(),
                ),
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
            dialog_ui::confirmation_actions(cancel, create),
            600.0,
            dialog_ui::MAX_HEIGHT,
        )
    }
}

/// The first field of the Connect dialog, focused when it opens.
const CONNECT_ADDRESS_ID: &str = "device.connect.address";
const WORKTREE_BRANCH_ID: &str = "device.worktree.branch";
/// The focus identity of the field naming the directory the dialog lists.
pub(super) const DIRECTORY_ID: &str = "device.directory";
const IMAGE_CANCEL_ID: &str = "device.image.cancel";
const CHOOSER_FOLDER_ID: &str = "device.project-chooser.folder";

fn relay_state_caption(state: &crate::device_trust::RelayState) -> &'static str {
    use crate::device_trust::RelayState;
    match state {
        RelayState::Connecting => "Relay connecting…",
        RelayState::Connected => "Relay connected",
        RelayState::BackingOff { .. } => "Relay retrying",
        RelayState::NeedsUpdate => "Device needs update",
    }
}

fn relay_state_detail(state: &crate::device_trust::RelayState) -> Option<String> {
    use crate::device_trust::RelayState;
    match state {
        RelayState::BackingOff { reason } if !reason.trim().is_empty() => {
            Some(format!("Relay failed: {}", reason.trim()))
        }
        RelayState::NeedsUpdate => Some("Update cagents on this device to relay agent mail".into()),
        _ => None,
    }
}

/// Reads current mail-relay link states from this computer's local daemon
/// (even when this window is viewing a remote device) off the UI thread.
fn load_local_relay_statuses(generation: u64) -> Task<Message> {
    Task::perform(
        async move {
            tokio::task::spawn_blocking(move || {
                let Ok(socket) = crate::device::DeviceEndpoint::LOCAL.existing_socket_path() else {
                    return BTreeMap::new();
                };
                let deadline = Instant::now() + Duration::from_secs(2);
                let Ok(mut client) =
                    crate::control::ControlClient::connect_before(&socket, deadline)
                else {
                    return BTreeMap::new();
                };
                client
                    .device_relay_statuses_before(deadline)
                    .ok()
                    .flatten()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|entry| (entry.device, entry.state))
                    .collect::<BTreeMap<_, _>>()
            })
            .await
            .unwrap_or_default()
        },
        move |statuses| {
            cosmic::Action::App(Message::Device(Action::RelayStatusesLoaded {
                generation,
                statuses,
            }))
        },
    )
}

#[cfg(test)]
mod change_pane_integration;
#[cfg(all(test, target_os = "linux"))]
mod restore_read_integration;

#[cfg(test)]
mod tests;
