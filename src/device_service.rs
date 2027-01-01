//! Filesystem and Git operations executed by the selected daemon, rather than
//! interpreting a remote path on the computer displaying the window.
#[cfg(feature = "host")]
use crate::{
    worktree_cleanup::WORKTREE_CHANGED,
    worktree_snapshot::{self, KeptCommits},
};
#[cfg(feature = "host")]
use cagents_os::credentials::lines_without_credentials;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const MAX_TEXT_BYTES: u64 = 512 * 1024;

/// Why [`Operation::Read`] refused a regular file as text the device's
/// editor can show. Each is told by the daemon's message, which daemons of
/// every version send unchanged, so a window can offer to open the file in
/// its computer's app instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadRefusal {
    Binary,
    NotUtf8,
    TooLarge,
}

impl ReadRefusal {
    const ALL: [Self; 3] = [Self::Binary, Self::NotUtf8, Self::TooLarge];

    /// What the daemon says, the wire contract a window recognizes.
    pub const fn message(self) -> &'static str {
        match self {
            Self::Binary => "binary files cannot be edited",
            Self::NotUtf8 => "file is not UTF-8 text",
            Self::TooLarge => "text exceeds remote editor limit (512 KiB)",
        }
    }

    /// The refusal a Read's error reports, after whatever the connection
    /// put before the daemon's message.
    pub fn recognize(error: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|refusal| error.ends_with(refusal.message()))
    }
}
/// Leave room for the response envelope without increasing the IPC frame cap.
pub const MAX_DEVICE_IMAGE_BYTES: usize = crate::terminal::ipc::MAX_FRAME_BYTES - 4096;
#[cfg(any(feature = "ui", all(test, feature = "host")))]
pub mod copy_edits;
pub mod editor;
pub mod editor_save;
pub mod file_download;
pub mod file_replace;
pub mod file_upload;
pub mod image_upload;
pub mod project_trust;
#[cfg(feature = "ui")]
pub mod shared_read;
pub mod stored_image;
pub mod worktree_cleanup;
pub mod worktree_removal;
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Operation {
    Home,
    /// Optional cleanup is authorized only by the daemon lifecycle fence.
    RemoveMergedWorktree {
        request: crate::worktree_cleanup::RemovalRequest,
    },
    ProjectNavigation {
        repository: PathBuf,
        kind: crate::model::ProjectKind,
    },
    AccountsRead,
    AccountLifecycle {
        operation: crate::account::remote::Operation,
    },
    AccountsCache {
        #[serde(with = "wire_json")]
        reports: serde_json::Value,
    },
    Skills {
        launch: crate::chat::Launch,
    },
    AccountsUpdate {
        expected_revision: u64,
        #[serde(with = "wire_json")]
        registry: serde_json::Value,
    },
    AccountLogin {
        account: crate::account::Account,
    },
    AccountProbe {
        account: crate::account::Account,
        force: bool,
    },
    Discover {
        path: PathBuf,
    },
    List {
        path: PathBuf,
    },
    Read {
        root: PathBuf,
        path: PathBuf,
    },
    /// Expected bytes make saving optimistic: changed files are never silently
    /// overwritten by another device-window save after the user's read.
    Write {
        root: PathBuf,
        path: PathBuf,
        expected: String,
        content: String,
    },
    Git {
        root: PathBuf,
        operation: GitOperation,
    },
    /// Preference-only intent. The daemon resolves the ID in its current registry.
    AccountDefault {
        expected_revision: u64,
        provider: crate::agent::Provider,
        selection: crate::account::preferences::DefaultSelection,
    },
    /// A concrete image path on this device; relative to the conversation cwd.
    /// Appended to preserve existing Postcard discriminants.
    ReadImage {
        root: PathBuf,
        path: PathBuf,
    },
    /// Resolve immutable image identity in this backend's owned store. The
    /// displaying computer supplies no filesystem path. Appended wire tag.
    ReadImageAsset {
        reference: crate::chat::ImageReference,
    },
    /// Spend one explicitly confirmed reset on a daemon-resolved account.
    AccountReset {
        request: crate::account::resets::ConsumeRequest,
    },
    /// A forced probe after a sign-in changed this home, which first discards
    /// its cached profile metadata. Appended rather than added to
    /// `AccountProbe`, whose fields a carried older CLI still encodes.
    AccountProbeAfterLogin {
        account: crate::account::Account,
    },
    /// A device window's source control: a
    /// [`crate::repository::RepositoryRequest`] as JSON text, answered by the
    /// device's Git with the service a local window uses. Its types keep
    /// Serde forms Postcard cannot read, so it travels as JSON, and as text
    /// so that every build, the CLI's too, has this variant and numbers any
    /// appended after it alike. Appended wire tag.
    Repository(String),
    CloseSessions(SessionCloseScope),
    /// Refresh the owning daemon's provider discovery before reading Accounts.
    AccountsRefresh,
    /// One part of an image a device window sends from the computer
    /// displaying it, staged in this device's image store once whole.
    /// Appended wire tag.
    StageImagePart(image_upload::ImagePart),
    /// A device window's Close asks whether the terminal of a pane it shows is
    /// gone from this device, which only this device's daemon can prove: the
    /// recovery lease, the holders it didn't adopt and the process table are
    /// this computer's. Answered with [`Reply::TerminalCloseProof`] and
    /// changes nothing, except closing a lost agent's own conversation once
    /// every check has let its pane go. Appended wire tag.
    CloseTerminalProof(Box<crate::close_proof::CloseProofRequest>),
    CloseTerminalRetained(Box<crate::close_proof::RetainedCloseRequest>),
    /// Receipt sizes on this backend, with no displaying-machine paths.
    ImageAssetSizes(Vec<crate::chat::ImageReference>),
    /// A device window's Resume conversation: a
    /// `cagents_conversation_history::wire::Request` as JSON text, answered
    /// from this device's provider histories. As text, like
    /// [`Operation::Repository`], so its request can grow without moving the
    /// protocol. Appended wire tag, since
    /// [`crate::terminal_ipc::CONVERSATION_HISTORY_PROTOCOL`].
    ConversationHistory(String),
    /// One part of a file other than an image that a device window sends
    /// from the computer displaying it, kept in this device's upload store
    /// once whole. Appended wire tag.
    StageFilePart(file_upload::FilePart),
    /// One part of a file on this device that a device window opens in the
    /// computer displaying it, answered with [`Reply::FilePart`] from a
    /// snapshot the first part takes. Appended wire tag, since
    /// [`crate::terminal_ipc::FILE_DOWNLOAD_PROTOCOL`].
    ReadFilePart(file_download::PartRequest),
    /// Up to [`LIST_PAGE_ENTRIES`] of a folder's entries in name order,
    /// those after `after`, so a reader can walk a folder too large for
    /// one [`Operation::List`]. Answered with [`Reply::DirectoryPage`].
    /// Appended wire tag, since [`crate::terminal_ipc::DIRECTORY_PAGE_PROTOCOL`].
    ListPage {
        path: PathBuf,
        after: Option<String>,
    },
    /// What identifies the contents of each image file a device window's
    /// transcript shows, so its preview is read again only once the file
    /// changes. Each path resolves as [`Operation::ReadImage`]'s does;
    /// answered with [`Reply::ImageStamps`], at most [`MAX_IMAGE_STAMPS`] at
    /// a time. Appended wire tag, since
    /// [`crate::terminal_ipc::IMAGE_STAMPS_PROTOCOL`].
    ImageStamps {
        root: PathBuf,
        paths: Vec<PathBuf>,
    },
    /// A repository pane's save, sent on one connection. Appended wire tag.
    RepositorySave(editor_save::Request),
}

impl Operation {
    /// Variant name for diagnostic logs without file contents or secrets.
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Home => "Home",
            Self::RemoveMergedWorktree { .. } => "RemoveMergedWorktree",
            Self::ProjectNavigation { .. } => "ProjectNavigation",
            Self::AccountsRead => "AccountsRead",
            Self::AccountLifecycle { .. } => "AccountLifecycle",
            Self::AccountsCache { .. } => "AccountsCache",
            Self::Skills { .. } => "Skills",
            Self::AccountsUpdate { .. } => "AccountsUpdate",
            Self::AccountLogin { .. } => "AccountLogin",
            Self::AccountProbe { .. } => "AccountProbe",
            Self::Discover { .. } => "Discover",
            Self::List { .. } => "List",
            Self::Read { .. } => "Read",
            Self::Write { .. } => "Write",
            Self::Git { .. } => "Git",
            Self::AccountDefault { .. } => "AccountDefault",
            Self::ReadImage { .. } => "ReadImage",
            Self::ReadImageAsset { .. } => "ReadImageAsset",
            Self::AccountReset { .. } => "AccountReset",
            Self::AccountProbeAfterLogin { .. } => "AccountProbeAfterLogin",
            Self::Repository(_) => "Repository",
            Self::CloseSessions(_) => "CloseSessions",
            Self::AccountsRefresh => "AccountsRefresh",
            Self::StageImagePart(_) => "StageImagePart",
            Self::CloseTerminalProof(_) => "CloseTerminalProof",
            Self::CloseTerminalRetained(_) => "CloseTerminalRetained",
            Self::ImageAssetSizes(_) => "ImageAssetSizes",
            Self::ConversationHistory(_) => "ConversationHistory",
            Self::StageFilePart(_) => "StageFilePart",
            Self::ReadFilePart(_) => "ReadFilePart",
            Self::ListPage { .. } => "ListPage",
            Self::ImageStamps { .. } => "ImageStamps",
            Self::RepositorySave(_) => "RepositorySave",
        }
    }
}

/// The most entries one [`Operation::ListPage`] answers with. Names are at
/// most 255 bytes, so a page stays well inside one reply frame.
pub const LIST_PAGE_ENTRIES: usize = 4096;

/// Removing a project preserves independently owned sessions. Deleting a
/// checkout closes all sessions inside the directory that is going away.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SessionCloseScope {
    Project {
        repository: PathBuf,
        kind: crate::model::ProjectKind,
        roots: Vec<PathBuf>,
        ownership: crate::project_sessions::ProjectSessionOwnership,
        /// A sweep after the shared close must stop if the project reopens.
        only_if_closed: bool,
    },
    Worktree {
        path: PathBuf,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum GitOperation {
    Status,
    Worktrees,
    CreateWorktree {
        name: String,
        branch: String,
    },
    RemoveWorktree {
        name: String,
    },
    Diff {
        staged: bool,
    },
    Stage {
        paths: Vec<PathBuf>,
    },
    Unstage {
        paths: Vec<PathBuf>,
    },
    Commit {
        message: String,
    },
    /// Answers whether [`GitOperation::RemoveWorktree`] would remove the
    /// worktree `name`, changing nothing: empty text when it would, its
    /// refusal as the text otherwise. A refusal is an answer, not an error,
    /// so the window can tell it from a device it could not ask. A window
    /// asks before closing the worktree's sessions, so a refusal leaves them
    /// running.
    CheckWorktreeRemoval {
        name: String,
    },
    /// Create a new branch and checkout starting at a named device branch.
    CreateWorktreeFromBranch {
        repository: PathBuf,
        name: String,
        branch: String,
        base: String,
    },
    /// Close the checkout's sessions and remove it under one daemon reservation.
    CloseAndRemoveWorktree {
        name: String,
    },
    /// Check an existing branch out again in a removed worktree's own folder,
    /// as a local window's Recreate worktree does. `path` must be absent and
    /// either directly in the project's `.worktrees` folder or still recorded
    /// by Git. A missing `branch` is read from Git's record of the worktree.
    /// Taking over the worktree's own missing record is the only override:
    /// a branch checked out anywhere else is refused. Answered with
    /// [`Reply::WorktreeCreated`]. Appended wire tag, since
    /// [`crate::terminal_ipc::RECREATE_WORKTREE_PROTOCOL`].
    RecreateWorktree {
        repository: PathBuf,
        path: PathBuf,
        branch: Option<String>,
    },
}

/// The device's refusal of [`GitOperation::RecreateWorktree`] when the
/// worktree's branch no longer exists there.
#[cfg(feature = "host")]
fn recreated_branch_gone_error(branch: &str) -> String {
    format!("The branch {branch} no longer exists.")
}

/// The device's refusal of [`GitOperation::RecreateWorktree`] when Git
/// records the worktree on another branch than the window `asked` for.
#[cfg(feature = "host")]
fn recreated_branch_recorded_error(path: &std::path::Path, record: &str, asked: &str) -> String {
    format!(
        "Git records the worktree at {} on {record}, not {asked}.",
        path.display()
    )
}

/// The branch Git records the worktree on, when the device refused
/// [`GitOperation::RecreateWorktree`] because the window `asked` for another.
pub fn recreated_branch_recorded<'a>(error: &'a str, asked: &str) -> Option<&'a str> {
    let (_, record) = error
        .strip_prefix("Git records the worktree at ")?
        .strip_suffix(&format!(", not {asked}."))?
        .rsplit_once(" on ")?;
    Some(record)
}

/// The branch a device's refusal of [`GitOperation::RecreateWorktree`] says
/// no longer exists there, if that is the refusal.
pub fn recreated_branch_gone(error: &str) -> Option<&str> {
    error
        .strip_prefix("The branch ")?
        .strip_suffix(" no longer exists.")
}

/// The device's refusal of [`GitOperation::RecreateWorktree`] when neither the
/// window nor Git's records name the worktree's branch.
pub const RECREATED_BRANCH_UNKNOWN: &str =
    "Git no longer records which branch this worktree was on.";

/// What a window says when the device's daemon predates
/// [`GitOperation::RecreateWorktree`]. Without a device, the daemon is this
/// computer's, older than this window.
pub fn recreate_outdated(device: Option<&str>) -> String {
    match device {
        Some(device) => format!(
            "{device} runs an older cagents that can't recreate a worktree where it was. Run \
             `cagents device update {device}` and recreate it again, or make it on a new branch \
             below."
        ),
        None => format!(
            "{} You can also make it on a new branch below.",
            device_outdated(None, "can't recreate a worktree where it was")
        ),
    }
}

/// What a window says when the daemon it works with predates what was asked
/// of it. `cannot` follows "runs an older cagents that". Without a device,
/// the daemon is this computer's, older than this window.
pub fn device_outdated(device: Option<&str>, cannot: &str) -> String {
    match device {
        Some(device) => format!(
            "{device} runs an older cagents that {cannot}. Run `cagents device update {device}`."
        ),
        None => older_service(
            None,
            &format!("This computer's cagents service is older than this window and {cannot}."),
        ),
    }
}

/// [`device_outdated`] of the service this process works with.
pub fn selected_outdated(cannot: &str) -> String {
    device_outdated(selected_name(), cannot)
}

fn selected_name() -> Option<&'static str> {
    crate::device::selected().map(|device| device.name.as_str())
}

/// `state`, which says that the background service this process works with is
/// older, and then what updates it.
pub fn selected_older_service(state: &str) -> String {
    older_service(selected_name(), state)
}

/// `state`, which says that this computer's background service is older, and
/// then what updates it, whichever device this process works with.
pub fn local_older_service(state: &str) -> String {
    older_service(None, state)
}

fn older_service(device: Option<&str>, state: &str) -> String {
    match device {
        Some(device) => format!("{state} Run `cagents device update {device}`."),
        None => with_update(state, "in a terminal outside cagents"),
    }
}

/// `state`, which says that this computer's background service is older, and
/// then what updates it, for somebody who reads it on their phone.
pub fn older_service_on_phone(state: &str) -> String {
    with_update(state, "in a terminal on the computer, outside cagents")
}

/// Opening the windows again changes nothing: a service that answers is kept.
fn with_update(state: &str, terminal: &str) -> String {
    // The `cagents` a terminal finds isn't a development build, and has a
    // service of its own.
    if crate::instance::IS_DEVELOPMENT {
        return state.to_owned();
    }
    // Views ask too, and this process stays where it was started from.
    static INSTALLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let installed = *INSTALLED.get_or_init(crate::update::runs_from_installation);
    // Only an installation on Linux can go on to one already installed.
    let update = update_command(cfg!(target_os = "linux") && installed, terminal);
    format!("{state} {update}")
}

fn update_command(upgrades: bool, terminal: &str) -> String {
    if upgrades {
        format!("Run `cagents update` {terminal} to update it.")
    } else {
        // It starts the service that belongs to the command.
        format!(
            "Run `cagents daemon restart` {terminal} to update it. It asks before it ends open \
             chats and terminals."
        )
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    pub directory: bool,
    pub symlink: bool,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Reply {
    Home {
        path: PathBuf,
        shell: String,
        #[serde(serialize_with = "crate::agent::for_older::known_keys")]
        environment: std::collections::BTreeMap<
            crate::agent::Provider,
            std::collections::BTreeMap<String, String>,
        >,
    },
    /// An [`AccountSnapshot`].
    Accounts(
        #[serde(
            serialize_with = "serialize_accounts",
            deserialize_with = "wire_json::deserialize"
        )]
        serde_json::Value,
    ),
    Skills(Vec<crate::chat::Skill>),
    AccountProbe(#[serde(with = "wire_json")] serde_json::Value),
    AccountRegistry(#[serde(with = "wire_json")] serde_json::Value),
    AccountLifecycle(#[serde(with = "wire_json")] serde_json::Value),
    Login(crate::model::LaunchRecipe),
    Project {
        path: PathBuf,
        key: PathBuf,
        kind: crate::model::ProjectKind,
    },
    Directory {
        path: PathBuf,
        entries: Vec<Entry>,
    },
    Text(String),
    Saved,
    MergedWorktreeRemoved(Option<crate::worktree_cleanup::RemovedWorktree>),
    ProjectNavigation(Navigation),
    /// The replacement is published, but its directory entry could not be
    /// synced. Callers must advance their disk baseline and show this warning.
    SavedUnconfirmed {
        error: String,
    },
    Image(Vec<u8>),
    AccountReset(#[serde(with = "wire_json")] serde_json::Value),
    /// A [`crate::repository::RepositoryReply`] as JSON text, encoded where
    /// it was answered so its size is known before it is sent.
    Repository(String),
    SessionsClosed(Option<crate::project_sessions::ProjectSessionClosure>),
    WorktreeCreated {
        path: PathBuf,
    },
    /// The image bytes the device holds of a [`Operation::StageImagePart`]
    /// transfer, and the attachment it staged once the image was whole.
    ImageStaging {
        received: u64,
        attachment: Option<crate::chat::Attachment>,
    },
    /// This device's answer to [`Operation::CloseTerminalProof`]. Appended
    /// wire tag.
    TerminalCloseProof(crate::close_proof::CloseProofReply),
    TerminalRetainedClosed,
    /// One size (or unknown) per requested receipt, in request order.
    ImageAssetSizes(Vec<Option<u64>>),
    /// The answer to [`Operation::ConversationHistory`], as JSON text.
    ConversationHistory(String),
    /// The file bytes the device holds of a [`Operation::StageFilePart`]
    /// transfer, and the attachment it kept once the file was whole.
    /// Appended wire tag.
    FileStaging {
        received: u64,
        attachment: Option<crate::chat::Attachment>,
    },
    /// The answer to [`Operation::ReadFilePart`]. Appended wire tag.
    FilePart(file_download::Part),
    /// This device's answer to [`Operation::ListPage`]: entries in name
    /// order, and whether more follow the last. Appended wire tag.
    DirectoryPage {
        path: PathBuf,
        entries: Vec<Entry>,
        more: bool,
    },
    /// One stamp per path of an [`Operation::ImageStamps`], in request order,
    /// or none for a path that names no regular file the daemon can see.
    /// Appended wire tag.
    ImageStamps(Vec<Option<FileStamp>>),
    /// The save's metadata or part was accepted. Finish returns Repository.
    RepositorySavePending,
}

impl Reply {
    /// Variant name for diagnostic logs without file contents or secrets.
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Home { .. } => "Home",
            Self::Accounts(_) => "Accounts",
            Self::Skills(_) => "Skills",
            Self::AccountProbe(_) => "AccountProbe",
            Self::AccountRegistry(_) => "AccountRegistry",
            Self::AccountLifecycle(_) => "AccountLifecycle",
            Self::Login(_) => "Login",
            Self::Project { .. } => "Project",
            Self::Directory { .. } => "Directory",
            Self::Text(_) => "Text",
            Self::Saved => "Saved",
            Self::MergedWorktreeRemoved(_) => "MergedWorktreeRemoved",
            Self::ProjectNavigation(_) => "ProjectNavigation",
            Self::SavedUnconfirmed { .. } => "SavedUnconfirmed",
            Self::Image(_) => "Image",
            Self::AccountReset(_) => "AccountReset",
            Self::Repository(_) => "Repository",
            Self::SessionsClosed(_) => "SessionsClosed",
            Self::WorktreeCreated { .. } => "WorktreeCreated",
            Self::ImageStaging { .. } => "ImageStaging",
            Self::TerminalCloseProof(_) => "TerminalCloseProof",
            Self::TerminalRetainedClosed => "TerminalRetainedClosed",
            Self::ImageAssetSizes(_) => "ImageAssetSizes",
            Self::ConversationHistory(_) => "ConversationHistory",
            Self::FileStaging { .. } => "FileStaging",
            Self::FilePart(_) => "FilePart",
            Self::DirectoryPage { .. } => "DirectoryPage",
            Self::ImageStamps(_) => "ImageStamps",
            Self::RepositorySavePending => "RepositorySavePending",
        }
    }
}

/// The most paths one [`Operation::ImageStamps`] asks about.
pub const MAX_IMAGE_STAMPS: usize = 256;

/// What identifies the contents of a file without reading it: its length and
/// modification time. A file rewritten in place or replaced changes one or
/// the other, so a reader that kept what it decoded under a stamp reads the
/// file again only once its stamp differs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileStamp {
    pub len: u64,
    /// Since the Unix epoch; none where the filesystem keeps no time.
    pub modified: Option<std::time::Duration>,
}

impl FileStamp {
    pub fn of(metadata: &std::fs::Metadata) -> Self {
        Self {
            len: metadata.len(),
            modified: metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok()),
        }
    }
}

/// The stamp of the image file `path` names, resolved as [`read_image_file`]
/// resolves it, if it is a regular file. Never opens the file, so a FIFO or
/// device node under the name cannot hold the daemon.
#[cfg(feature = "host")]
fn image_stamp(root: &std::path::Path, path: &std::path::Path) -> Option<FileStamp> {
    if !path.is_absolute() && !root.is_absolute() {
        return None;
    }
    let metadata = std::fs::metadata(root.join(path)).ok()?;
    metadata.is_file().then(|| FileStamp::of(&metadata))
}

/// Daemon-resolved directories used for workspace navigation. No displaying
/// client may reinterpret these paths through its own filesystem.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Navigation {
    pub repository: PathBuf,
    pub worktrees: Vec<NavigationWorktree>,
}
impl Navigation {
    /// Whether this answers for the project kept under `folder` with the
    /// repository in that folder's own `.git`.
    pub fn is_of_checkout(&self, folder: &std::path::Path) -> bool {
        crate::project_location::main_checkout_of(&self.repository) == Some(folder)
    }

    /// Whether this answers for a plain folder.
    pub fn is_folder(&self) -> bool {
        matches!(self.worktrees.as_slice(), [only] if *only == NavigationWorktree {
            path: self.repository.clone(),
            ..Default::default()
        })
    }

    /// A primary checkout that differs from the location implied by the key.
    /// The first row can stand for unresolved metadata, or a bare repository.
    pub fn separate_primary_checkout(&self) -> Option<&std::path::Path> {
        self.worktrees.first().and_then(|row| {
            (!row.bare
                && !crate::workspace_model::main_checkout_location(&self.repository, &row.path))
            .then_some(row.path.as_path())
        })
    }
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NavigationWorktree {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub head_oid: Option<String>,
    pub detached: bool,
    pub bare: bool,
    pub locked: bool,
    pub lock_reason: Option<String>,
    /// Why Git would drop its record of the worktree, in Git's words. That may
    /// be a disk that isn't mounted or a broken `.git` file, so where the
    /// device found that the folder itself is gone, it says
    /// [`WORKTREE_FOLDER_GONE`] here instead.
    pub prunable_reason: Option<String>,
}

/// The device's word, in [`NavigationWorktree::prunable_reason`], that a
/// worktree Git still records has no folder left. Older devices never say it,
/// and older windows read it as any other reason.
const WORKTREE_FOLDER_GONE: &str = "cagents: the worktree's folder is gone";

impl NavigationWorktree {
    /// Whether the device looked and found the worktree's folder gone, rather
    /// than only out of Git's reach.
    pub fn folder_gone(&self) -> bool {
        self.prunable_reason.as_deref() == Some(WORKTREE_FOLDER_GONE)
    }

    /// Records that the device found the worktree's folder gone.
    pub fn mark_folder_gone(&mut self) {
        self.prunable_reason = Some(WORKTREE_FOLDER_GONE.into());
    }
}

/// The snapshot, without the providers the client can't read. The reply holds
/// it as JSON, which was written for no client in particular.
fn serialize_accounts<S: serde::Serializer>(
    value: &serde_json::Value,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    #[cfg(any(feature = "ui", feature = "host"))]
    if !crate::agent::for_older::knows_every_provider() {
        let snapshot = <AccountSnapshot as serde::Deserialize>::deserialize(value)
            .and_then(serde_json::to_value)
            .map_err(serde::ser::Error::custom)?;
        return wire_json::serialize(&snapshot, serializer);
    }
    wire_json::serialize(value, serializer)
}

/// JSON's self-describing value visitor cannot run on Postcard. Keep JSON
/// schemas at the service boundary, but frame each value as an ordinary string
/// on the binary IPC wire. Human-readable serializers keep their existing form.
mod wire_json {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(
        value: &serde_json::Value,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            value.serialize(serializer)
        } else {
            serde_json::to_string(value)
                .map_err(serde::ser::Error::custom)?
                .serialize(serializer)
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<serde_json::Value, D::Error> {
        if deserializer.is_human_readable() {
            serde_json::Value::deserialize(deserializer)
        } else {
            let encoded = String::deserialize(deserializer)?;
            serde_json::from_str(&encoded).map_err(serde::de::Error::custom)
        }
    }
}

#[cfg(feature = "host")]
fn listed_entry(name: String, entry: &std::fs::DirEntry) -> Result<Entry, String> {
    let kind = entry.file_type().map_err(|error| error.to_string())?;
    // A link to a folder is a folder to anyone choosing one.
    let directory = kind.is_dir() || (kind.is_symlink() && entry.path().is_dir());
    Ok(Entry {
        name,
        directory,
        symlink: kind.is_symlink(),
    })
}

#[cfg(feature = "host")]
pub fn execute(operation: Operation) -> Result<Reply, String> {
    use crate::fs_safety;
    use std::fs;
    match operation {
        Operation::CloseSessions(_) => Err("Session closure requires daemon admission".into()),
        Operation::CloseTerminalProof(_) | Operation::CloseTerminalRetained(_) => {
            Err("A terminal's absence is proven under daemon admission".into())
        }
        Operation::AccountReset { .. } => Err("Account resets require daemon admission".into()),
        Operation::RemoveMergedWorktree { .. } => {
            Err("Automatic cleanup requires the daemon lifecycle fence".into())
        }
        Operation::ProjectNavigation { repository, kind } => {
            navigation(repository, kind).map(Reply::ProjectNavigation)
        }
        Operation::AccountsRead | Operation::AccountsRefresh => accounts(|| {}),
        // Under the daemon, account preference changes run typed, through
        // [`account_default`] and [`update_accounts`], so a held account list
        // reaches the window as a retryable refusal.
        Operation::AccountDefault { .. } | Operation::AccountsUpdate { .. } => {
            Err("Account preference changes require daemon admission".into())
        }
        Operation::AccountLifecycle { operation } => {
            crate::account::remote::execute(operation).map(Reply::AccountLifecycle)
        }
        Operation::AccountsCache { reports } => {
            use crate::account::{
                Account,
                cache::{Cache, CatalogObservation, Entry},
            };
            let (entries, catalogs): (
                Vec<(Account, Entry)>,
                Vec<(crate::agent::Provider, CatalogObservation)>,
            ) = serde_json::from_value(reports).map_err(|error| error.to_string())?;
            let cache = Cache::installation().ok_or("The device account cache is unavailable")?;
            for (account, entry) in entries {
                cache
                    .store_account(&account, entry)
                    .map_err(|error| error.to_string())?;
            }
            for (provider, catalog) in catalogs {
                cache
                    .store_catalog(provider, catalog)
                    .map_err(|error| error.to_string())?;
            }
            Ok(Reply::Saved)
        }
        Operation::Skills { launch } => Ok(Reply::Skills(crate::chat::skills::discover(&launch))),
        Operation::AccountLogin { account } => account_login(account),
        Operation::AccountProbe { account, force } => probe_account(account, force, false),
        Operation::AccountProbeAfterLogin { account } => probe_account(account, true, true),
        Operation::Repository(_) | Operation::RepositorySave(_) => {
            Err("Repository operations require the daemon's Git service".into())
        }
        Operation::ConversationHistory(_) => {
            Err("Conversation histories are read by the daemon's history service".into())
        }
        Operation::Home => {
            let path = std::env::var_os("HOME")
                .map(PathBuf::from)
                .ok_or("remote HOME is unavailable")?;
            let shell = crate::model::login_shell().map_err(|error| error.to_string())?;
            Ok(Reply::Home {
                path,
                shell,
                environment: crate::agent::Provider::ALL
                    .into_iter()
                    .map(|provider| {
                        (
                            provider,
                            crate::model::agent_recovery::fresh_native_environment(provider, true),
                        )
                    })
                    .collect(),
            })
        }
        Operation::Discover { path } => {
            let path = fs::canonicalize(path).map_err(|error| error.to_string())?;
            let location = crate::project_location::discover(&path)?;
            Ok(Reply::Project {
                path,
                key: location.key,
                kind: location.kind,
            })
        }
        Operation::List { path } => {
            let path = fs::canonicalize(path).map_err(|error| error.to_string())?;
            let mut entries = Vec::new();
            for entry in fs::read_dir(&path)
                .map_err(|error| error.to_string())?
                .take(4097)
            {
                let entry = entry.map_err(|error| error.to_string())?;
                // The reply names entries in UTF-8, so one that has no such
                // name is left out rather than failing the whole folder.
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                entries.push(listed_entry(name, &entry)?);
            }
            if entries.len() > 4096 {
                return Err("directory has more than 4096 entries; open a narrower path".into());
            }
            entries.sort_by(|a, b| {
                b.directory
                    .cmp(&a.directory)
                    .then_with(|| a.name.cmp(&b.name))
            });
            Ok(Reply::Directory { path, entries })
        }
        Operation::ListPage { path, after } => {
            let path = fs::canonicalize(path).map_err(|error| error.to_string())?;
            // The first names after the cursor, held to a bounded buffer so
            // a huge folder costs the device a page's memory, not its own.
            let mut names = Vec::new();
            let mut more = false;
            let mut keep_first = |names: &mut Vec<(String, fs::DirEntry)>| {
                if names.len() > LIST_PAGE_ENTRIES {
                    names.select_nth_unstable_by(LIST_PAGE_ENTRIES, |a, b| a.0.cmp(&b.0));
                    names.truncate(LIST_PAGE_ENTRIES);
                    more = true;
                }
            };
            for entry in fs::read_dir(&path).map_err(|error| error.to_string())? {
                let entry = entry.map_err(|error| error.to_string())?;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if after.as_deref().is_none_or(|after| name.as_str() > after) {
                    names.push((name, entry));
                    if names.len() == 2 * LIST_PAGE_ENTRIES {
                        keep_first(&mut names);
                    }
                }
            }
            keep_first(&mut names);
            // Only the page's own entries are sorted and have their kind read.
            names.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            let entries = names
                .into_iter()
                .map(|(name, entry)| listed_entry(name, &entry))
                .collect::<Result<_, _>>()?;
            Ok(Reply::DirectoryPage {
                path,
                entries,
                more,
            })
        }
        Operation::Read { root, path } => {
            let root = fs_safety::Root::open(&root).map_err(|error| error.to_string())?;
            Ok(Reply::Text(read(&root, &path)?))
        }
        Operation::ReadImage { root, path } => {
            read_image_file(&root, &path, MAX_DEVICE_IMAGE_BYTES).map(Reply::Image)
        }
        // A transfer is its connection's; the daemon passes it the connection.
        Operation::StageImagePart(_) => {
            Err("An image part needs the connection sending it.".into())
        }
        Operation::StageFilePart(_) => Err("A file part needs the connection sending it.".into()),
        Operation::ReadFilePart(_) => Err("A file part needs the connection it is sent on.".into()),
        Operation::ReadImageAsset { reference } => {
            crate::chat::attachment_assets::read(&reference, MAX_DEVICE_IMAGE_BYTES)
                .map(Reply::Image)
                .map_err(String::from)
        }
        Operation::ImageAssetSizes(references) => {
            crate::chat::attachment_assets::sizes(&references).map(Reply::ImageAssetSizes)
        }
        Operation::ImageStamps { root, paths } => {
            if paths.len() > MAX_IMAGE_STAMPS {
                return Err(format!(
                    "ask about at most {MAX_IMAGE_STAMPS} images at a time"
                ));
            }
            Ok(Reply::ImageStamps(
                paths.iter().map(|path| image_stamp(&root, path)).collect(),
            ))
        }
        Operation::Write {
            root,
            path,
            expected,
            content,
        } => write_with_sync(&root, &path, &expected, &content, fs_safety::sync_directory),
        Operation::Git { root, operation } => git(root, operation),
    }
}

/// Read the producer's exact concrete filename on its owning device. Resolve
/// relative names only against the verified conversation cwd; never search
/// directories, expand patterns, or reinterpret a path on the UI computer.
#[cfg(any(feature = "host", feature = "ui"))]
pub fn read_image_file(
    root: &std::path::Path,
    path: &std::path::Path,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let limit = limit.min(crate::chat::MAX_INLINE_IMAGE_BYTES);
    if !path.is_absolute() && !root.is_absolute() {
        return Err("the conversation working directory is unavailable".into());
    }
    // Preserve kernel symlink/.. semantics. Explicit provider image paths can
    // legitimately name /tmp artifacts or a sibling worktree.
    let path = root.join(path);
    let io_error = |error: std::io::Error| format!("{}: {error}", path.display());
    let file = crate::file_read::Reader::open_nonblocking(&path).map_err(io_error)?;
    if !file.info.regular {
        return Err(format!(
            "{}: the image must be a regular file",
            path.display()
        ));
    }
    let too_large = || {
        format!(
            "{}: the image exceeds the {} KiB file preview limit",
            path.display(),
            limit / 1024
        )
    };
    if file.info.bytes > limit as u64 {
        return Err(too_large());
    }
    let bytes = file
        .read_up_to(limit as u64 + 1)
        .map_err(|error| error.to_string())?;
    if bytes.len() > limit {
        return Err(too_large());
    }
    Ok(bytes)
}

#[cfg(feature = "host")]
fn write_with_sync(
    root: &std::path::Path,
    path: &std::path::Path,
    expected: &str,
    content: &str,
    sync_parent: impl FnOnce(&crate::fs_safety::Root) -> std::io::Result<()>,
) -> Result<Reply, String> {
    let saved = write_editor_text(root, path, expected, None, content, sync_parent)?;
    Ok(match saved.durability_error {
        Some(error) => Reply::SavedUnconfirmed { error },
        None => Reply::Saved,
    })
}

/// Picks a retained root and the canonical path used for the save lock.
#[cfg(feature = "host")]
fn editor_write_root(root: &std::path::Path) -> std::io::Result<(crate::fs_safety::Root, PathBuf)> {
    let opened = crate::fs_safety::Root::open(root)?;
    let canonical = root.canonicalize()?;
    Ok((opened, canonical))
}

/// The directory selected by the lock must still have the same name and
/// identity. A symlink used to reach it can move without changing either.
#[cfg(feature = "host")]
fn verify_editor_write_root(
    root: &crate::fs_safety::Root,
    canonical: &std::path::Path,
) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;

    let named = std::fs::metadata(canonical)?;
    let retained = root.metadata()?;
    if (retained.dev(), retained.ino()) != (named.dev(), named.ino())
        || canonical.canonicalize()? != canonical
    {
        return Err(std::io::Error::other(
            "the device folder changed before saving",
        ));
    }
    Ok(())
}

#[cfg(feature = "host")]
fn write_editor_text(
    root: &std::path::Path,
    path: &std::path::Path,
    expected: &str,
    revision: Option<crate::fs_safety::FileRevision>,
    content: &str,
    sync_parent: impl FnOnce(&crate::fs_safety::Root) -> std::io::Result<()>,
) -> Result<editor::Saved, String> {
    let (root, canonical) = editor_write_root(root).map_err(|error| error.to_string())?;
    let lock = mutation_lock(canonical.join(path));
    let _guard = lock.lock().unwrap_or_else(|poison| poison.into_inner());
    if content.len() as u64 > MAX_TEXT_BYTES {
        return Err(ReadRefusal::TooLarge.message().into());
    }
    let verify_root =
        || verify_editor_write_root(&root, &canonical).map_err(|error| error.to_string());
    let verify_file = || verify_editor_text(&root, path, expected, revision);
    verify_root()?;
    verify_file()?;
    let published = crate::repository::editor_file::publish_replacement(
        &root,
        path,
        content.as_bytes(),
        || {
            verify_file()?;
            verify_root()
        },
        sync_parent,
    )?;
    // Rename can change ctime. Report the installed descriptor's revision
    // after publication, while the mutation lock still orders editor saves.
    let revision = revision.and_then(|_| crate::fs_safety::FileRevision::of(&published.file).ok());
    Ok(editor::Saved {
        revision,
        durability_error: published.durability_error,
    })
}
#[cfg(feature = "host")]
fn navigation(directory: PathBuf, kind: crate::model::ProjectKind) -> Result<Navigation, String> {
    use crate::process::{CancellationToken, ProcessExecutor, SystemProcessExecutor};
    use crate::repository::RepositoryService;
    let directory = std::fs::canonicalize(directory).map_err(|error| error.to_string())?;
    // A folder that has become a repository's main checkout is read as one.
    // The answer names the `.git` inside it, which tells the client so.
    // A client also asks this way for a Git project whose `.git` may be gone,
    // which a key that is itself a Git directory never is.
    if kind == crate::model::ProjectKind::Folder
        && !crate::project_location::is_main_checkout(&directory)
        && !matches!(
            crate::project_location::recorded_repository(&directory),
            Ok(Some(repository)) if repository == directory
        )
    {
        if !directory.is_dir() {
            return Err("Project directory is unavailable".into());
        }
        return Ok(Navigation {
            worktrees: vec![NavigationWorktree {
                path: directory.clone(),
                ..Default::default()
            }],
            repository: directory,
        });
    }
    let git = RepositoryService::system("git");
    let cancellation = CancellationToken::new();
    let repository = git
        .common_dir(&directory, &cancellation)
        .map_err(|error| error.to_string())?;
    let mut command = git.worktree_list_command(&repository);
    command.stdout_limit = MAX_TEXT_BYTES as usize;
    command.timeout = Some(std::time::Duration::from_secs(30));
    let output = SystemProcessExecutor
        .execute(&command, &cancellation)
        .map_err(|error| error.to_string())?;
    if !output.success {
        return Err(crate::repository::git_failure(&command, output).to_string());
    }
    let mut worktrees = parse_navigation(&output.stdout)?;
    if let Some(primary) = worktrees.first_mut().filter(|row| !row.bare)
        && let Some(root) =
            crate::project_location::primary_git_checkout(&directory, &repository, &cancellation)
    {
        primary.path = root;
    }
    mark_gone_folders(&repository, &mut worktrees);
    Ok(Navigation {
        repository,
        worktrees,
    })
}

/// Marks the linked worktrees whose folders are gone. Git's record of each
/// stays: it names the branch, and may be all that holds commits made on none.
///
/// Git calls no locked worktree prunable, and locking is how it is told that
/// one's disk comes and goes, so those are left alone.
#[cfg(feature = "host")]
fn mark_gone_folders(repository: &std::path::Path, worktrees: &mut [NavigationWorktree]) {
    let Some((primary, linked)) = worktrees.split_first_mut() else {
        return;
    };
    let project = [repository, primary.path.as_path()]
        .into_iter()
        .filter_map(|folder| folder.canonicalize().ok())
        .collect::<Vec<_>>();
    for row in linked {
        if row.prunable_reason.is_some() && worktree_folder_gone(&row.path, &project) {
            row.mark_folder_gone();
        }
    }
}

/// Whether nothing is at `path` because the folder is gone, not because the
/// disk that holds it isn't mounted.
///
/// A disk that isn't mounted leaves the folder it was mounted on empty, or
/// missing. So the folder above must still hold something, unless what is
/// left of the path is inside one of the `project`'s own folders, which are
/// there. Anything else, such as a folder that can't be read, is no answer.
#[cfg(feature = "host")]
fn worktree_folder_gone(path: &std::path::Path, project: &[PathBuf]) -> bool {
    let missing = |path: &std::path::Path| {
        path.symlink_metadata()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    };
    if !missing(path) {
        return false;
    }
    let beside = path
        .parent()
        .and_then(|parent| std::fs::read_dir(parent).ok())
        .and_then(|mut entries| entries.next());
    if matches!(beside, Some(Ok(_))) {
        return true;
    }
    path.ancestors()
        .find(|folder| !missing(folder))
        .and_then(|folder| folder.canonicalize().ok())
        .is_some_and(|left| project.iter().any(|folder| left.starts_with(folder)))
}

#[cfg(any(feature = "host", test))]
fn parse_navigation(bytes: &[u8]) -> Result<Vec<NavigationWorktree>, String> {
    // -z separates both fields and records without quoting directory names.
    let mut result = Vec::new();
    let mut current: Option<NavigationWorktree> = None;
    for field in bytes.split(|byte| *byte == 0) {
        if field.is_empty() {
            if let Some(record) = current.take() {
                result.push(record);
            }
            continue;
        }
        let field = std::str::from_utf8(field).map_err(|_| "Worktree metadata is not UTF-8")?;
        if let Some(path) = field.strip_prefix("worktree ") {
            if current.is_some() {
                return Err("Malformed worktree record".into());
            }
            let path = PathBuf::from(path);
            if !path.is_absolute() {
                return Err("Worktree directory is not absolute".into());
            }
            current = Some(NavigationWorktree {
                path,
                ..Default::default()
            });
        } else {
            let record = current.as_mut().ok_or("Worktree field has no directory")?;
            if let Some(head) = field.strip_prefix("HEAD ") {
                record.head_oid = Some(head.into());
            } else if let Some(branch) = field.strip_prefix("branch ") {
                record.branch = Some(branch.into());
            } else if field == "detached" {
                record.detached = true;
            } else if field == "bare" {
                record.bare = true;
            } else if field == "locked" || field.starts_with("locked ") {
                record.locked = true;
                record.lock_reason = field.strip_prefix("locked ").map(str::to_owned);
            } else if field == "prunable" || field.starts_with("prunable ") {
                record.prunable_reason = Some(field.strip_prefix("prunable ").unwrap_or("").into());
            }
        }
    }
    if let Some(record) = current {
        result.push(record);
    }
    Ok(result)
}

#[cfg(feature = "host")]
fn read(root: &crate::fs_safety::Root, path: &std::path::Path) -> Result<String, String> {
    let file =
        crate::file_read::Reader::open_beneath(root, path).map_err(|error| error.to_string())?;
    if !file.info.regular {
        return Err("only regular text files can be edited".into());
    }
    let bytes = file
        .read_up_to(MAX_TEXT_BYTES + 1)
        .map_err(|error| error.to_string())?;
    decode_editor_text(bytes)
}

/// The text the device's editor reads `bytes` as, or why it can't edit them.
#[cfg(any(feature = "host", feature = "ui"))]
pub fn decode_editor_text(bytes: Vec<u8>) -> Result<String, String> {
    // First, since no size would make it text.
    if bytes.contains(&0) {
        return Err(ReadRefusal::Binary.message().into());
    }
    if bytes.len() as u64 > MAX_TEXT_BYTES {
        return Err(ReadRefusal::TooLarge.message().into());
    }
    String::from_utf8(bytes).map_err(|_| ReadRefusal::NotUtf8.message().into())
}
#[cfg(feature = "host")]
fn read_editor_text(
    root: &crate::fs_safety::Root,
    path: &std::path::Path,
) -> Result<(String, crate::fs_safety::FileRevision), String> {
    let file =
        crate::file_read::Reader::open_beneath(root, path).map_err(|error| error.to_string())?;
    if !file.info.regular {
        return Err("only regular text files can be edited".into());
    }
    let (bytes, revision) = file.read_versioned(MAX_TEXT_BYTES + 1).map_err(|error| {
        if error.kind() == std::io::ErrorKind::WouldBlock {
            "file changed while it was being read".into()
        } else {
            error.to_string()
        }
    })?;
    Ok((decode_editor_text(bytes)?, revision))
}

#[cfg(feature = "host")]
fn verify_editor_text(
    root: &crate::fs_safety::Root,
    path: &std::path::Path,
    expected: &str,
    revision: Option<crate::fs_safety::FileRevision>,
) -> Result<(), String> {
    let matches = match revision {
        Some(revision) => {
            let (text, current) = read_editor_text(root, path)?;
            text == expected && current == revision
        }
        None => read(root, path)? == expected,
    };
    if !matches {
        return Err("file changed on the device; reload before saving".into());
    }
    Ok(())
}

#[cfg(feature = "host")]
fn git(root: PathBuf, operation: GitOperation) -> Result<Reply, String> {
    use crate::process::{
        CancellationToken, ProcessExecutor, ProcessFailureKind, SystemProcessExecutor,
    };
    // Waiting for another change to the repository counts too.
    let deadline = std::time::Instant::now() + CHECKOUT_BUDGET;
    let root = std::fs::canonicalize(root).map_err(|error| error.to_string())?;
    let lock = match &operation {
        GitOperation::Worktrees
        | GitOperation::CreateWorktree { .. }
        | GitOperation::CreateWorktreeFromBranch { .. }
        | GitOperation::RecreateWorktree { .. }
        | GitOperation::CheckWorktreeRemoval { .. } => worktrees_lock(&root),
        _ => mutation_lock(root.clone()),
    };
    let _guard = lock.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut command = git_command(&root);
    let staging = matches!(&operation, GitOperation::Stage { .. });
    let mut created = None;
    // The folder of a worktree this makes, whose answer is only text.
    let mut made = None;
    command = match operation {
        GitOperation::Status => git_read_command(&root).args(["status", "--short", "--branch"]),
        GitOperation::Worktrees => git_read_command(&root).args(["worktree", "list"]),
        GitOperation::CreateWorktree { name, branch } => {
            made = Some(
                root.join(crate::settings::DEFAULT_MANAGED_WORKTREE_DIRECTORY)
                    .join(&name),
            );
            create_worktree_command(command, &name, &branch, None, deadline)?
        }
        GitOperation::CreateWorktreeFromBranch {
            repository,
            name,
            branch,
            base,
        } => {
            let service = crate::repository::RepositoryService::system("git");
            let actual = service
                .common_dir(&root, &CancellationToken::new())
                .map_err(|error| error.to_string())?;
            if actual != crate::project_location::common_directory(&repository) {
                return Err("The checkout no longer belongs to the selected repository.".into());
            }
            created = Some(
                root.join(crate::settings::DEFAULT_MANAGED_WORKTREE_DIRECTORY)
                    .join(&name),
            );
            create_worktree_command(command, &name, &branch, Some(&base), deadline)?
        }
        GitOperation::RecreateWorktree {
            repository,
            path,
            branch,
        } => {
            let service = crate::repository::RepositoryService::system("git");
            let actual = service
                .common_dir(&root, &CancellationToken::new())
                .map_err(|error| error.to_string())?;
            if actual != crate::project_location::common_directory(&repository) {
                return Err("The checkout no longer belongs to the selected repository.".into());
            }
            let command =
                recreate_worktree_command(command, &service, &repository, &path, branch, deadline)?;
            created = Some(path);
            command
        }
        GitOperation::RemoveWorktree { .. } | GitOperation::CloseAndRemoveWorktree { .. } => {
            return Err("Worktree removal requires daemon admission".into());
        }
        GitOperation::CheckWorktreeRemoval { name } => {
            let root = command
                .current_dir
                .as_ref()
                .ok_or("repository directory unavailable")?;
            return Ok(Reply::Text(
                managed_worktree_path(root, &name)
                    .and_then(|path| check_removable_worktree(root, &path))
                    .err()
                    .unwrap_or_default(),
            ));
        }
        GitOperation::Diff { staged } => {
            let command = git_read_command(&root)
                .arg("diff")
                .args(cagents_repository::git_read::PLAIN_DIFF)
                // `diff.submodule` can ask for a submodule's own patch, which
                // Git makes without the options above.
                .arg("--submodule=short");
            if staged {
                command.arg("--cached")
            } else {
                command
            }
        }
        GitOperation::Stage { paths } | GitOperation::Unstage { paths } => {
            if paths.is_empty()
                || paths.len() > 256
                || paths.iter().any(|path| {
                    path.is_absolute()
                        || path
                            .components()
                            .any(|part| matches!(part, std::path::Component::ParentDir))
                        || path.as_os_str().is_empty()
                })
            {
                return Err("select 1–256 worktree-relative paths".into());
            }
            if staging {
                command
                    .args(["--literal-pathspecs", "add", "--"])
                    .args(paths)
            } else {
                unstage_command(command, paths)?
            }
        }
        GitOperation::Commit { message } => {
            if message.trim().is_empty() || message.len() > 16 * 1024 {
                return Err("commit message must contain 1–16384 bytes".into());
            }
            command.args(["commit", "-m"]).arg(message)
        }
    };
    command.stdout_limit = MAX_TEXT_BYTES as usize;
    let checkout = created.as_deref().or(made.as_deref());
    let written_before = checkout.is_some_and(crate::project_location::files_written);
    let ran = SystemProcessExecutor.execute(&command, &CancellationToken::new());
    // Still under the lock, which whoever asks for the same worktree again
    // waits for before going to work in it.
    let setup = checkout.and_then(|path| {
        let until = deadline + CHECKOUT_CLEANUP;
        set_up_checkout(&root, path, written_before, &ran, until)
    });
    let output = ran.map_err(|error| match checkout {
        Some(path) if error.kind == ProcessFailureKind::TimedOut => stopped_checkout(path),
        _ => error.to_string(),
    })?;
    if !output.success {
        return Err(lines_without_credentials(&String::from_utf8_lossy(
            &output.stderr,
        )));
    }
    if let Some(path) = created {
        return Ok(Reply::WorktreeCreated { path });
    }
    let mut text =
        String::from_utf8(output.stdout).map_err(|_| "Git output is not UTF-8".to_owned())?;
    if let Some(setup) = setup {
        text.push_str(&setup);
        text.push('\n');
    }
    Ok(Reply::Text(text))
}

/// [`copy_setup_files`] for the worktree at `path` if the checkout that `ran`
/// made it. Git fails when a post-checkout hook does or is stopped, with the
/// worktree there, which a phone goes to work in. One that was
/// `written_before` is somebody else's.
#[cfg(feature = "host")]
fn set_up_checkout(
    root: &std::path::Path,
    path: &std::path::Path,
    written_before: bool,
    ran: &Result<crate::process::ProcessOutput, crate::process::ProcessFailure>,
    until: std::time::Instant,
) -> Option<String> {
    let made = ran.as_ref().is_ok_and(|output| output.success)
        || (!written_before && crate::project_location::files_written(path));
    made.then(|| copy_setup_files(root, path, until)).flatten()
}

/// Copies what the project's setup names into the worktree just made at
/// `path`, until `deadline`, and answers what is missing from that setup. The
/// worktree is there whatever becomes of it. Its commands need a terminal to
/// run in, which nobody has here.
#[cfg(feature = "host")]
fn copy_setup_files(
    root: &std::path::Path,
    path: &std::path::Path,
    deadline: std::time::Instant,
) -> Option<String> {
    use crate::process::CancellationToken;
    use crate::worktree_setup::{SetupError, SetupPlan, load, prepare, primary_checkout};
    use std::sync::mpsc;
    let cancel = CancellationToken::new();
    let time_left = deadline.saturating_duration_since(std::time::Instant::now());
    if time_left.is_zero() {
        cancel.cancel();
    }
    let copied = std::thread::scope(|scope| -> Result<Option<SetupPlan>, SetupError> {
        // Dropped with this closure, which ends the wait.
        let (_copying, done) = mpsc::channel::<()>();
        let late = cancel.clone();
        std::thread::Builder::new()
            .name("worktree-setup-limit".into())
            .spawn_scoped(scope, move || {
                if done.recv_timeout(time_left) == Err(mpsc::RecvTimeoutError::Timeout) {
                    late.cancel();
                }
            })
            .map_err(|error| SetupError::Invalid(error.to_string()))?;
        let primary = match primary_checkout(root, &cancel) {
            Ok(primary) => primary,
            Err(_) if cancel.is_cancelled() => return Err(SetupError::Cancelled),
            // A bare repository has no main checkout to set up from.
            Err(error) => {
                tracing::debug!(%error, "found no main checkout to set a worktree up from");
                return Ok(None);
            }
        };
        let Some(plan) = load(&primary)? else {
            return Ok(None);
        };
        prepare(&primary, path, &plan, false, &cancel)?;
        Ok(Some(plan))
    });
    match copied {
        Ok(plan) => plan
            .is_some_and(|plan| !plan.commands.is_empty())
            .then(|| "The project's setup commands weren't run.".into()),
        Err(error) => {
            tracing::warn!(%error, worktree = %path.display(), "could not copy a worktree's setup files");
            Some(if cancel.is_cancelled() {
                "Copying the project's setup files took too long, so some are missing.".into()
            } else {
                format!("The project's setup files weren't all copied. {error}")
            })
        }
    }
}

#[cfg(feature = "host")]
fn create_worktree_command(
    command: crate::process::CommandSpec,
    name: &str,
    branch: &str,
    base: Option<&str>,
    deadline: std::time::Instant,
) -> Result<crate::process::CommandSpec, String> {
    worktree_name(name)?;
    let root = command
        .current_dir
        .clone()
        .ok_or("repository directory unavailable")?;
    // The short name is passed to -b. Reject checkout shorthand before Git
    // can expand it while checking a new branch name.
    if !valid_branch_name(&command, &root, branch)? {
        return Err("Enter a valid name for the new branch.".into());
    }
    let start = if let Some(base) = base {
        if base.len() > 256 || !ref_format(&command, &root, &[&format!("refs/heads/{base}")])? {
            return Err("The starting branch name is invalid.".into());
        }
        Some(branch_oid(&command, &root, base)?.ok_or_else(|| {
            format!("The starting branch {base} no longer exists on this device.")
        })?)
    } else {
        None
    };
    let directory = root.join(crate::settings::DEFAULT_MANAGED_WORKTREE_DIRECTORY);
    prepare_managed_directory(&root, &directory)?;
    // A checkout that was stopped keeps the branch it made. Asking for the
    // same again means that branch; Git refuses one another worktree has. One
    // at another commit may be anybody's, with older files.
    let kept = branch_oid(&command, &root, branch)?;
    if let Some(kept) = &kept {
        let start = match &start {
            Some(start) => Some(start.clone()),
            None => reference_oid(&command, &root, "HEAD")?,
        };
        if start.as_ref() != Some(kept) {
            return Err(format!(
                "The branch {branch} already exists at another commit, so the worktree wasn't \
                 made. Choose another name, or delete that branch if you don't need it."
            ));
        }
    }
    let mut command = checking_out(command, deadline)?.args(["worktree", "add"]);
    if kept.is_some() {
        return Ok(command.arg("--").arg(directory.join(name)).arg(branch));
    }
    if start.is_some() {
        command = command.arg("--no-track");
    }
    command = command
        .arg("-b")
        .arg(branch)
        .arg("--")
        .arg(directory.join(name));
    if let Some(start) = start {
        command = command.arg(start);
    }
    Ok(command)
}

/// `git worktree add` of an existing branch at a removed worktree's own
/// folder: see [`GitOperation::RecreateWorktree`] for what it allows.
#[cfg(feature = "host")]
fn recreate_worktree_command(
    command: crate::process::CommandSpec,
    service: &crate::repository::RepositoryService,
    repository: &std::path::Path,
    path: &std::path::Path,
    branch: Option<String>,
    deadline: std::time::Instant,
) -> Result<crate::process::CommandSpec, String> {
    use crate::process::{CancellationToken, ProcessExecutor, SystemProcessExecutor};
    use std::path::Component;
    let root = command
        .current_dir
        .clone()
        .ok_or("repository directory unavailable")?;
    if path
        .components()
        .any(|part| matches!(part, Component::ParentDir))
    {
        return Err("The worktree's folder can't contain `..`.".into());
    }
    if !path.is_absolute() {
        return Err("The worktree's folder must be an absolute path.".into());
    }
    let (Some(parent), Some(_)) = (path.parent(), path.file_name()) else {
        return Err("The worktree's folder is not a folder path.".into());
    };
    let mut list = service.worktree_list_command(repository);
    list.stdout_limit = MAX_TEXT_BYTES as usize;
    list.timeout = command.timeout;
    let output = SystemProcessExecutor
        .execute(&list, &CancellationToken::new())
        .map_err(|error| error.to_string())?;
    if !output.success {
        return Err(crate::repository::git_failure(&list, output).to_string());
    }
    let listed = parse_navigation(&output.stdout)?;
    let recorded = listed.iter().find(|worktree| worktree.path == path);
    let managed = root.join(crate::settings::DEFAULT_MANAGED_WORKTREE_DIRECTORY);
    if parent == managed {
        prepare_managed_directory(&root, &managed)?;
    } else if recorded.is_none() {
        // Anywhere else, Git's own record is what says a worktree was there.
        return Err(
            "Only a worktree in the project's .worktrees folder, or one Git still records, can be \
             recreated where it was."
                .into(),
        );
    }
    crate::secure_file::reject_symlink_components(parent).map_err(|error| error.to_string())?;
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => {
            return Err(format!(
                "Something is already at {}, so the worktree can't be made there.",
                path.display()
            ));
        }
        Err(error) => return Err(error.to_string()),
    }
    // The folder is gone, so a record of it is a missing one, which the
    // recreated worktree takes over. A locked record is kept as Git keeps it.
    if recorded.is_some_and(|worktree| worktree.locked) {
        return Err(format!(
            "Git keeps a locked record of a worktree at {}. Unlock it with `git -C {} worktree \
             unlock -- {}`, then recreate it again.",
            path.display(),
            crate::process::shell_quote(&root.to_string_lossy()),
            crate::process::shell_quote(&path.to_string_lossy())
        ));
    }
    let replaces_missing = recorded.is_some_and(|worktree| !worktree.bare);
    // The record listed above is Git's own word on the worktree's branch,
    // read in this same operation, so it stands over the window's memory.
    let record_branch = recorded
        .and_then(|worktree| worktree.branch.as_deref())
        .map(|reference| reference.strip_prefix("refs/heads/").unwrap_or(reference));
    let branch = match (branch, record_branch) {
        (Some(branch), Some(record)) if branch != record => {
            return Err(recreated_branch_recorded_error(path, record, &branch));
        }
        (Some(branch), _) => branch,
        (None, Some(record)) => record.to_owned(),
        (None, None) => return Err(RECREATED_BRANCH_UNKNOWN.into()),
    };
    if !valid_branch_name(&command, &root, &branch)? {
        return Err(format!("{branch} is not a valid branch name."));
    }
    if branch_oid(&command, &root, &branch)?.is_none() {
        return Err(recreated_branch_gone_error(&branch));
    }
    let reference = format!("refs/heads/{branch}");
    if let Some(elsewhere) = listed.iter().find(|worktree| {
        worktree.path != path && worktree.branch.as_deref() == Some(reference.as_str())
    }) {
        return Err(format!(
            "{branch} is already checked out at {}; use that worktree or switch its branch first.",
            elsewhere.path.display()
        ));
    }
    let kept = if replaces_missing {
        Some(keep_missing(service, &root, repository, path)?)
    } else {
        None
    };
    // Before the record goes, which nothing would replace if this refused, and
    // after what it held was saved, which may have used up the time.
    let add = checking_out(command.clone(), deadline).map_err(|error| match &kept {
        Some(kept) => kept.after_failure(error),
        None => error,
    })?;
    // The worktree's own missing record goes first, so the add needs no
    // --force, which would also pass over Git's own checks of the branch,
    // such as another worktree rebasing it. Without --force, Git keeps a
    // folder that has appeared there since.
    if let Some(kept) = kept {
        let mut remove = command.args(["worktree", "remove", "--"]).arg(path);
        remove.stdout_limit = MAX_TEXT_BYTES as usize;
        let output = SystemProcessExecutor
            .execute(&remove, &CancellationToken::new())
            .map_err(|error| kept.after_failure(error.to_string()))?;
        if !output.success {
            let error = lines_without_credentials(String::from_utf8_lossy(&output.stderr).trim());
            return Err(kept.after_failure(error));
        }
        kept.after_removal(path);
    }
    // What the record's removal took is no longer there for the checkout.
    let time_left = deadline.saturating_duration_since(std::time::Instant::now());
    Ok(add
        .timeout(time_left)
        .args(["worktree", "add", "--"])
        .arg(path)
        .arg(branch))
}

/// Saves the commits that go with the record of the missing worktree at
/// `path`, or refuses while it holds what can't be saved.
#[cfg(feature = "host")]
fn keep_missing(
    service: &crate::repository::RepositoryService,
    root: &std::path::Path,
    common: &std::path::Path,
    path: &std::path::Path,
) -> Result<KeptCommits, String> {
    let cancellation = crate::process::CancellationToken::new();
    let records = service
        .list_worktrees(root, &cancellation)
        .map_err(|error| error.to_string())?;
    let record = records
        .iter()
        .find(|record| record.path == path)
        .ok_or("Git no longer records a worktree there. Try again.")?;
    crate::repository::MissingWorktree::check(
        service,
        root,
        common,
        record,
        "To leave it as it is, make the new worktree in a folder with another name.",
        &cancellation,
    )?
    .save()
}

/// Why a worktree stays whose abandoned commits can't be kept, and the way out.
#[cfg(feature = "host")]
fn unkept(error: worktree_snapshot::ContentError) -> String {
    format!("{error}. To discard them, run git worktree remove in a terminal on the device.")
}

/// `command`, a checkout, which takes as long as its files, filters and hooks
/// do, with what is left until `deadline`. Nobody can cancel it here, and
/// nobody hears of one that ends after whoever asked has stopped waiting. It
/// is over when Git is, not when what a hook left running in the background
/// is.
#[cfg(feature = "host")]
fn checking_out(
    command: crate::process::CommandSpec,
    deadline: std::time::Instant,
) -> Result<crate::process::CommandSpec, String> {
    let time_left = deadline.saturating_duration_since(std::time::Instant::now());
    if time_left < DEVICE_GIT_TIMEOUT {
        return Err(
            "Another change to this repository took too long, so the worktree wasn't started. \
             Try again."
                .into(),
        );
    }
    Ok(command
        .timeout(time_left)
        .termination_grace(CHECKOUT_CLEANUP)
        .keep_output_ends())
}

/// What became of the worktree at `path`, whose checkout ran out of time. Git
/// takes back a folder it was still filling, but not one a hook was setting
/// up.
#[cfg(feature = "host")]
fn stopped_checkout(path: &std::path::Path) -> String {
    if crate::project_location::files_written(path) {
        "The worktree was made with all its files, but a hook that sets it up took too long and \
         was stopped, so what it sets up may be missing."
            .into()
    } else {
        "Writing the worktree's files took too long, so Git was stopped before the worktree was \
         made."
            .into()
    }
}

/// Whether `branch` is a branch name Git accepts and no checkout shorthand
/// (`-…`, `@{…}`) it would expand.
#[cfg(feature = "host")]
fn valid_branch_name(
    command: &crate::process::CommandSpec,
    root: &std::path::Path,
    branch: &str,
) -> Result<bool, String> {
    Ok(!branch.starts_with('-')
        && !branch.contains("@{")
        && branch.len() <= 256
        && ref_format(command, root, &["--branch", branch])?)
}

/// `git check-ref-format ARGS` in `root`, within `command`'s timeout.
#[cfg(feature = "host")]
fn ref_format(
    command: &crate::process::CommandSpec,
    root: &std::path::Path,
    args: &[&str],
) -> Result<bool, String> {
    use crate::process::{CancellationToken, ProcessExecutor, SystemProcessExecutor};
    let mut check = git_read_command(root)
        .args(["check-ref-format"])
        .args(args.iter().copied());
    check.timeout = command.timeout;
    SystemProcessExecutor
        .execute(&check, &CancellationToken::new())
        .map(|output| output.success)
        .map_err(|error| error.to_string())
}

/// The commit local branch `branch` names in `root`, or `None` when there is
/// no such branch.
#[cfg(feature = "host")]
fn branch_oid(
    command: &crate::process::CommandSpec,
    root: &std::path::Path,
    branch: &str,
) -> Result<Option<String>, String> {
    reference_oid(command, root, &format!("refs/heads/{branch}"))
}

/// The object `reference`, a full name or `HEAD`, names in `root`, or `None`
/// when there is no such reference.
#[cfg(feature = "host")]
fn reference_oid(
    command: &crate::process::CommandSpec,
    root: &std::path::Path,
    reference: &str,
) -> Result<Option<String>, String> {
    use crate::process::{CancellationToken, ProcessExecutor, SystemProcessExecutor};
    let mut find = git_read_command(root)
        .args(["show-ref", "--hash", "--verify", "--"])
        .arg(reference);
    find.timeout = command.timeout;
    let output = SystemProcessExecutor
        .execute(&find, &CancellationToken::new())
        .map_err(|error| error.to_string())?;
    Ok(output
        .success
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned()))
}

/// Makes the project's `.worktrees` folder, ignored by Git, for a worktree
/// to go in.
#[cfg(feature = "host")]
fn prepare_managed_directory(
    root: &std::path::Path,
    directory: &std::path::Path,
) -> Result<(), String> {
    use crate::process::CancellationToken;
    let service = crate::repository::RepositoryService::system("git");
    service
        .ensure_managed_directory_ignored(root, directory, &CancellationToken::new())
        .map_err(|error| error.to_string())?;
    service
        .ignore_legacy_managed_worktrees(root, &CancellationToken::new())
        .map_err(|error| error.to_string())?;
    crate::secure_file::reject_symlink_components(directory).map_err(|error| error.to_string())?;
    match std::fs::create_dir(directory) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && directory.is_dir() => {
            Ok(())
        }
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(feature = "host")]
const REMOVAL_TOO_LATE: &str = "The worktree removal took too long to start. Retry to remove it.";

#[cfg(feature = "host")]
const DEVICE_GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long a checkout told to stop may take to remove the folder it began,
/// which Git does itself. What is left of it goes to copying the setup files
/// of a worktree that was made all the same.
#[cfg(feature = "host")]
const CHECKOUT_CLEANUP: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a request for a worktree may take before its checkout is told to
/// stop. With [`CHECKOUT_CLEANUP`] and the answer, that stays within
/// [`crate::control::DEVICE_OPERATION_DEADLINE`], which windows and phones
/// wait.
#[cfg(feature = "host")]
const CHECKOUT_BUDGET: std::time::Duration = std::time::Duration::from_secs(105);

#[cfg(feature = "host")]
fn git_command(root: &std::path::Path) -> crate::process::CommandSpec {
    crate::process::CommandSpec::new("git")
        .cwd(root)
        .args(["--no-pager", "-c", "color.ui=false"])
        .timeout(DEVICE_GIT_TIMEOUT)
}

/// [`git_command`] for one that only reads the repository.
#[cfg(feature = "host")]
fn git_read_command(root: &std::path::Path) -> crate::process::CommandSpec {
    crate::repository::RepositoryService::system("git")
        .git_read(root, ["--no-pager", "-c", "color.ui=false"])
        .timeout(DEVICE_GIT_TIMEOUT)
}

#[cfg(feature = "host")]
fn managed_worktree_path(root: &std::path::Path, name: &str) -> Result<PathBuf, String> {
    worktree_name(name)?;
    Ok(root
        .join(crate::settings::DEFAULT_MANAGED_WORKTREE_DIRECTORY)
        .join(name))
}

/// Check without changing anything, both before closing sessions and again
/// before removing the checkout.
///
/// The removal runs without `--force`, so this refuses what Git would, and
/// more: Git's own check follows `status.showUntrackedFiles`, which can hide
/// untracked files it would then delete, while this counts every one. It also
/// finds the commits that a removal has to save first.
#[cfg(feature = "host")]
fn check_removable_worktree(
    root: &std::path::Path,
    destination: &std::path::Path,
) -> Result<RemovableWorktree, String> {
    use crate::process::CancellationToken;
    crate::secure_file::reject_symlink_components(destination)
        .map_err(|error| error.to_string())?;
    let service = crate::repository::RepositoryService::system("git");
    let cancellation = CancellationToken::new();
    let records = service
        .list_worktrees(root, &cancellation)
        .map_err(|error| error.to_string())?;
    let record = records
        .iter()
        .skip(1) // The first record is the primary worktree.
        .find(|record| record.path == destination && !record.bare)
        .ok_or(WORKTREE_CHANGED)?;
    if record.lock.locked {
        return Err("the worktree is locked; unlock it in Git on the device first".into());
    }
    // Git marks a registration whose checkout is gone. Preserve it so the
    // user can recover a moved checkout or its detached commits.
    if record.prunable_reason.is_some() {
        return Err(
            "Git can no longer find the worktree folder on the device. Restore the folder \
             or repair its Git registration before trying again."
                .into(),
        );
    }
    crate::repository::refuse_nested_worktrees(destination, &records)?;
    // Git refuses a dirty worktree itself, but not one whose detached HEAD is
    // the only thing holding its commits.
    service.refuse_losing_detached_commits(root, record, &cancellation)?;
    if crate::worktree_cleanup::has_checked_out_submodule(&service, destination)? {
        return Err(
            "it has checked-out submodules, which Git removes only with --force. Use \
             git worktree remove --force in a terminal on the device."
                .into(),
        );
    }
    if service
        .status_for_removal(destination, &cancellation)
        .map_err(|error| error.to_string())?
        .dirty
        .is_dirty()
    {
        return Err(
            "it has uncommitted or untracked changes. Commit or remove them on the \
             device first, or use git worktree remove --force in a terminal there."
                .into(),
        );
    }
    if let Some(file) = worktree_snapshot::hidden_edit(destination, &cancellation)
        .map_err(|error| error.to_string())?
    {
        return Err(format!(
            "{file} was edited, though Git is told to ignore changes to it. Copy what you need \
             from it, then put the file back as it was, or use git worktree remove in a terminal \
             on the device."
        ));
    }
    let git = crate::project_location::git_directories(destination).ok_or(WORKTREE_CHANGED)?;
    // No removal here takes the branch along.
    let abandoned =
        worktree_snapshot::abandoned(root, &git.common, &git.private, true, &cancellation)
            .map_err(unkept)?;
    Ok(RemovableWorktree {
        record: record.clone(),
        abandoned,
    })
}

/// What [`check_removable_worktree`] allows to go.
#[cfg(feature = "host")]
#[derive(Debug)]
struct RemovableWorktree {
    record: crate::repository::WorktreeRecord,
    /// Commits that only the worktree's own log still reaches.
    abandoned: Vec<String>,
}

/// The checkout and administrative directory inspected before any session
/// was closed. Their descriptors keep either inode from being reused.
#[cfg(feature = "host")]
pub struct PreparedWorktreeRemoval {
    root: PathBuf,
    checkout: crate::fs_safety::Root,
    common: crate::fs_safety::Root,
    admin: crate::fs_safety::Root,
    identity: worktree_removal::CheckoutIdentity,
    /// Whether this preparation was bound to an explicit preflight identity,
    /// requiring full gitfile/gitdir revision checks at every step.
    bound: bool,
}

#[cfg(feature = "host")]
impl PreparedWorktreeRemoval {
    /// Identifies the worktree the user confirmed removing. Anything but a
    /// worktree directory at its path, or at its project's, refuses with
    /// [`WORKTREE_CHANGED`]: what is there now was never confirmed.
    pub fn prepare(root: PathBuf, name: &str) -> Result<Self, String> {
        Self::prepare_expected(root, name, None)
    }

    /// Identifies the worktree the user confirmed removing, requiring its
    /// checkout and Git registration to match `expected` when bound by
    /// preflight.
    pub fn prepare_expected(
        root: PathBuf,
        name: &str,
        expected: Option<&worktree_removal::CheckoutIdentity>,
    ) -> Result<Self, String> {
        let root = root.canonicalize().map_err(worktree_path_error)?;
        let path = managed_worktree_path(&root, name)?;
        let lock = worktrees_lock(&root);
        let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        Self::prepare_locked(root, &path, expected)
    }

    fn prepare_locked(
        root: PathBuf,
        path: &std::path::Path,
        expected: Option<&worktree_removal::CheckoutIdentity>,
    ) -> Result<Self, String> {
        // An earlier try may have been cut short.
        crate::worktree_cleanup::recover_now(&root);
        // Its own refusal, carrying no OS error, names a symbolic link.
        crate::secure_file::reject_symlink_components(path).map_err(|error| {
            if error.raw_os_error().is_none() {
                WORKTREE_CHANGED.to_owned()
            } else {
                worktree_path_error(error)
            }
        })?;
        let checkout = crate::fs_safety::Root::open(path).map_err(worktree_path_error)?;
        let gitfile = regular_file_revision(&checkout, std::path::Path::new(".git"))?;
        let service = crate::repository::RepositoryService::system("git");
        let cancellation = crate::process::CancellationToken::new();
        let common_dir = service.common_dir(&root, &cancellation).map_err(|error| {
            tracing::debug!(%error, root = %root.display(), "could not verify repository common directory");
            WORKTREE_CHANGED.to_owned()
        })?;
        let checkout_common_dir = service.common_dir(path, &cancellation).map_err(|error| {
            tracing::debug!(%error, worktree = %path.display(), "could not verify worktree common directory");
            WORKTREE_CHANGED.to_owned()
        })?;
        if checkout_common_dir != common_dir {
            return Err(WORKTREE_CHANGED.into());
        }
        let common = crate::fs_safety::Root::open(&common_dir).map_err(worktree_path_error)?;
        let admin_dir = worktree_admin_dir(path)?;
        if admin_dir.parent() != Some(&common_dir.join("worktrees")) {
            return Err(WORKTREE_CHANGED.into());
        }
        let admin = crate::fs_safety::Root::open(&admin_dir).map_err(worktree_path_error)?;
        let admin_gitdir = verify_admin_gitdir(&admin, &checkout, gitfile)?;
        let (checkout_device, checkout_inode) = directory_identity(&checkout)?;
        let (common_device, common_inode) = directory_identity(&common)?;
        let (admin_device, admin_inode) = directory_identity(&admin)?;
        let identity = worktree_removal::CheckoutIdentity {
            checkout_path: checkout.path().to_owned(),
            checkout_device,
            checkout_inode,
            gitfile,
            common_dir,
            common_device,
            common_inode,
            admin_dir,
            admin_device,
            admin_inode,
            admin_gitdir,
        };
        let removal = Self {
            root,
            checkout,
            common,
            admin,
            identity,
            bound: expected.is_some(),
        };
        removal.ensure_current()?;
        removal.ensure_identity_current()?;
        if expected.is_some_and(|expected| *expected != removal.identity) {
            return Err(WORKTREE_CHANGED.into());
        }
        Ok(removal)
    }

    pub fn checkout(&self) -> &crate::fs_safety::Root {
        &self.checkout
    }

    pub fn identity(&self) -> &worktree_removal::CheckoutIdentity {
        &self.identity
    }

    /// Check the content after the daemon reserves the checkout and before
    /// it closes any sessions. `deadline` is that of the removal.
    pub fn ensure_removable(&self, deadline: std::time::Instant) -> Result<(), String> {
        let path = self.checkout.path();
        {
            let lock = worktrees_lock(&self.root);
            let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            let result = check_removable_worktree(&self.root, path);
            self.ensure_current()?;
            result?;
        }
        // The removal reads all of it once more, so a folder that takes more
        // than half of the time is refused while its sessions still run.
        let started = std::time::Instant::now();
        let budget = deadline
            .saturating_duration_since(started)
            .saturating_sub(DEVICE_GIT_TIMEOUT)
            / 2;
        ensure_deletable(path, || started.elapsed() < budget)
    }

    /// Cheap identity check before acting on a captured session.
    pub fn ensure_directories_current(&self) -> Result<(), String> {
        if self.admin.is_current() && self.checkout.is_current() && self.common.is_current() {
            if self.bound {
                self.ensure_identity_current()?;
            }
            return Ok(());
        }
        Err(WORKTREE_CHANGED.into())
    }

    fn ensure_current(&self) -> Result<(), String> {
        self.ensure_directories_current()?;
        if worktree_admin_dir(self.checkout.path())? != self.admin.path()
            || self.admin.path().parent() != Some(&self.common.path().join("worktrees"))
        {
            return Err(WORKTREE_CHANGED.into());
        }
        let gitfile = regular_file_revision(&self.checkout, std::path::Path::new(".git"))?;
        let admin_gitdir = verify_admin_gitdir(&self.admin, &self.checkout, gitfile)?;
        if self.bound
            && (gitfile != self.identity.gitfile || admin_gitdir != self.identity.admin_gitdir)
        {
            return Err(WORKTREE_CHANGED.into());
        }
        Ok(())
    }

    fn ensure_identity_current(&self) -> Result<(), String> {
        if !self.common.is_current() {
            return Err(WORKTREE_CHANGED.into());
        }
        let gitfile = regular_file_revision(&self.checkout, std::path::Path::new(".git"))?;
        let admin_gitdir = verify_admin_gitdir(&self.admin, &self.checkout, gitfile)?;
        if gitfile == self.identity.gitfile && admin_gitdir == self.identity.admin_gitdir {
            return Ok(());
        }
        Err(WORKTREE_CHANGED.into())
    }

    /// The caller retains the daemon's worktree reservation through this call.
    pub fn remove(
        self,
        deadline: std::time::Instant,
        check_occupancy: impl FnOnce() -> Result<(), String>,
    ) -> Result<Reply, String> {
        self.remove_with(
            deadline,
            check_occupancy,
            &crate::repository::RepositoryService::system("git"),
        )
    }

    fn remove_with(
        self,
        deadline: std::time::Instant,
        check_occupancy: impl FnOnce() -> Result<(), String>,
        service: &crate::repository::RepositoryService<impl crate::process::ProcessExecutor>,
    ) -> Result<Reply, String> {
        use crate::process::CancellationToken;
        let path = self.checkout.path();
        // Creating and deleting worktrees takes the project's lock for them.
        // Source control writes, including detached commits, take the
        // checkout's own.
        let root_lock = worktrees_lock(&self.root);
        let checkout_lock = mutation_lock(path.to_owned());
        let _root_guard = root_lock.lock().unwrap_or_else(|p| p.into_inner());
        let _checkout_guard = checkout_lock.lock().unwrap_or_else(|p| p.into_inner());
        // The device locks serialize its requests. Git in another shell can
        // still update detached HEAD, which Git's own clean-worktree check
        // would not protect. Fence that ref before counting unique commits.
        self.ensure_directories_current()?;
        let cancellation = CancellationToken::new();
        let prepared = service
            .lock_worktree_head(path, &self.admin, &cancellation)
            .and_then(|head| check_removable_worktree(&self.root, path).map(|found| (head, found)));
        if prepared.is_err() {
            self.ensure_current()?;
        }
        let (mut head, removable) = prepared?;
        let time_left = || deadline.saturating_duration_since(std::time::Instant::now());
        self.ensure_current()?;
        head.check()?;
        if removable.record.detached
            && let Some(oid) = &removable.record.head_oid
        {
            let budget = time_left().saturating_sub(DEVICE_GIT_TIMEOUT);
            if budget.is_zero() {
                return Err(REMOVAL_TOO_LATE.into());
            }
            service.preserve_detached_removal_head(
                &self.root,
                oid,
                budget.min(DEVICE_GIT_TIMEOUT),
                &cancellation,
            )?;
        }
        // HEAD's lock keeps its log as the check read it.
        let kept = KeptCommits::save(
            &self.root,
            self.admin.path(),
            &removable.record,
            &removable.abandoned,
        )?;
        (|| -> Result<_, String> {
            check_occupancy()?;
            self.ensure_current()?;
            head.check()?;
            let records = service
                .list_worktrees(&self.root, &cancellation)
                .map_err(|error| error.to_string())?;
            crate::repository::refuse_nested_worktrees(path, &records)?;
            // Its files go after this has answered, so what can't be deleted
            // is said now. Nothing that ran in there writes any more.
            let in_time = || time_left() >= DEVICE_GIT_TIMEOUT;
            ensure_deletable(path, in_time)?;
            // Recheck after reading Git's registrations, which can still point
            // to the same admin dir after a checkout swap.
            self.ensure_directories_current()?;
            if !in_time() {
                return Err(REMOVAL_TOO_LATE.into());
            }
            crate::worktree_cleanup::remove_clean_checkout(
                service,
                &self.root,
                self.common.path(),
                &self.checkout,
                &self.admin,
                head.file(),
                deadline,
            )
        })()
        .map_err(|error| kept.after_failure(error))?;
        head.retired_with_directory();
        Ok(Reply::Text(kept.after_removal(path).unwrap_or_default()))
    }
}

/// Refuses the worktree at `path` if not all of its files could be deleted, or
/// if that can't be told while there is still time.
#[cfg(feature = "host")]
fn ensure_deletable(path: &std::path::Path, in_time: impl Fn() -> bool) -> Result<(), String> {
    crate::worktree_cleanup::survey_while(path, std::time::SystemTime::now(), || {
        if in_time() {
            Ok(())
        } else {
            Err(REMOVAL_TOO_LATE.into())
        }
    })
    .map(drop)
}

#[cfg(feature = "host")]
fn directory_identity(root: &crate::fs_safety::Root) -> Result<(u64, u64), String> {
    use std::os::unix::fs::MetadataExt as _;

    let metadata = root.metadata().map_err(worktree_path_error)?;
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(feature = "host")]
fn regular_file_revision(
    root: &crate::fs_safety::Root,
    relative: &std::path::Path,
) -> Result<crate::fs_safety::FileRevision, String> {
    use crate::fs_safety::{FileRevision, ResolveError, open_beneath};

    let file = open_beneath(root, relative).map_err(|error| match error {
        ResolveError::Escaped { .. }
        | ResolveError::Io {
            not_found: true, ..
        } => WORKTREE_CHANGED.to_owned(),
        error => error.to_string(),
    })?;
    let metadata = file.metadata().map_err(worktree_path_error)?;
    if !metadata.is_file() {
        return Err(WORKTREE_CHANGED.into());
    }
    Ok(FileRevision::from_metadata(&metadata))
}

/// Opens `<admin>/gitdir` without following symlinks, verifies it names
/// `<checkout>/.git` (supporting both absolute and Git 2.48+ relative paths),
/// and returns its exact [`crate::fs_safety::FileRevision`].
#[cfg(feature = "host")]
fn verify_admin_gitdir(
    admin: &crate::fs_safety::Root,
    checkout: &crate::fs_safety::Root,
    expected_gitfile: crate::fs_safety::FileRevision,
) -> Result<crate::fs_safety::FileRevision, String> {
    use crate::fs_safety::{FileRevision, ResolveError, open_beneath};
    use std::io::Read as _;
    use std::os::unix::ffi::OsStrExt as _;

    const MAX_GITDIR_BYTES: u64 = 64 * 1024;
    let file =
        open_beneath(admin, std::path::Path::new("gitdir")).map_err(|error| match error {
            ResolveError::Escaped { .. }
            | ResolveError::Io {
                not_found: true, ..
            } => WORKTREE_CHANGED.to_owned(),
            error => error.to_string(),
        })?;
    let metadata = file.metadata().map_err(worktree_path_error)?;
    if !metadata.is_file() || metadata.len() > MAX_GITDIR_BYTES {
        return Err(WORKTREE_CHANGED.into());
    }
    let revision = FileRevision::from_metadata(&metadata);
    let mut bytes = Vec::new();
    file.take(MAX_GITDIR_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(worktree_path_error)?;
    if bytes.len() as u64 > MAX_GITDIR_BYTES {
        return Err(WORKTREE_CHANGED.into());
    }
    while matches!(bytes.last(), Some(b'\n' | b'\r')) {
        bytes.pop();
    }
    if bytes.is_empty() || bytes.contains(&0) {
        return Err(WORKTREE_CHANGED.into());
    }
    let recorded = std::path::Path::new(std::ffi::OsStr::from_bytes(&bytes));
    let resolved = if recorded.is_absolute() {
        recorded.to_path_buf()
    } else {
        admin.path().join(recorded)
    };
    let canonical = std::fs::canonicalize(&resolved).map_err(worktree_path_error)?;
    if canonical != checkout.path().join(".git") {
        return Err(WORKTREE_CHANGED.into());
    }
    let target_meta = std::fs::symlink_metadata(&canonical).map_err(worktree_path_error)?;
    if !target_meta.is_file() || FileRevision::from_metadata(&target_meta) != expected_gitfile {
        return Err(WORKTREE_CHANGED.into());
    }
    Ok(revision)
}

/// Inspects whether `name` under `root` can be removed without changing
/// anything, returning the checkout and Git registration identity to bind to
/// the user's confirmation.
#[cfg(feature = "host")]
pub fn check_worktree_removal(
    root: PathBuf,
    name: &str,
) -> Result<worktree_removal::CheckOutcome, String> {
    let root = std::fs::canonicalize(root).map_err(|error| error.to_string())?;
    let path = match managed_worktree_path(&root, name) {
        Ok(path) => path,
        Err(refusal) => return Ok(worktree_removal::CheckOutcome::Refused(refusal)),
    };
    let lock = worktrees_lock(&root);
    let _guard = lock.lock().unwrap_or_else(|poison| poison.into_inner());
    let removal = match PreparedWorktreeRemoval::prepare_locked(root.clone(), &path, None) {
        Ok(removal) => removal,
        Err(error) => {
            // Preserve specific Git refusals (such as a missing/prunable
            // folder) only when nothing exists at `path`; a plain directory
            // without a `.git` file would otherwise make Git inspect `root`.
            let refusal = match std::fs::symlink_metadata(&path) {
                Err(io) if io.kind() == std::io::ErrorKind::NotFound => {
                    check_removable_worktree(&root, &path)
                        .err()
                        .unwrap_or(error)
                }
                _ => error,
            };
            return Ok(worktree_removal::CheckOutcome::Refused(refusal));
        }
    };
    if let Err(refusal) = check_removable_worktree(&removal.root, removal.checkout.path()) {
        return Ok(worktree_removal::CheckOutcome::Refused(refusal));
    }
    if let Err(refusal) = removal
        .ensure_current()
        .and_then(|()| removal.ensure_identity_current())
    {
        return Ok(worktree_removal::CheckOutcome::Refused(refusal));
    }
    Ok(worktree_removal::CheckOutcome::Removable(removal.identity))
}

#[cfg(feature = "host")]
fn worktree_path_error(error: std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::NotFound || crate::fs_safety::names_no_directory(&error)
    {
        WORKTREE_CHANGED.to_owned()
    } else {
        error.to_string()
    }
}

#[cfg(feature = "host")]
fn worktree_admin_dir(path: &std::path::Path) -> Result<PathBuf, String> {
    // Without its gitfile, Git can read an ordinary directory as part of the
    // main checkout around it.
    let gitfile = std::fs::symlink_metadata(path.join(".git")).map_err(worktree_path_error)?;
    if !gitfile.is_file() {
        return Err(WORKTREE_CHANGED.into());
    }
    crate::repository::RepositoryService::system("git")
        .git_dir(path, &crate::process::CancellationToken::new())
        .map_err(|error| {
            tracing::debug!(%error, worktree = %path.display(), "could not verify worktree registration");
            WORKTREE_CHANGED.to_owned()
        })
}
/// Existing commits use the original restore operation. An unborn branch
/// instead removes selected index entries, leaving even edited files intact.
#[cfg(feature = "host")]
fn unstage_command(
    command: crate::process::CommandSpec,
    paths: Vec<PathBuf>,
) -> Result<crate::process::CommandSpec, String> {
    use crate::process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor};
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    let run = |command: CommandSpec| {
        SystemProcessExecutor
            .execute(&command, &CancellationToken::new())
            .map_err(|error| error.to_string())
    };
    let restore = || {
        command
            .clone()
            .args(["--literal-pathspecs", "restore", "--staged", "--"])
            .args(paths.clone())
    };
    let head = run(command
        .clone()
        .args(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]))?;
    if head.success {
        return Ok(restore());
    }
    if head.exit_code != Some(1) {
        return Err("Cannot determine HEAD; refusing to change the index".into());
    }
    // A failed revision lookup alone is not proof of an unborn branch: an
    // existing ref can contain an invalid object ID or be unreadable.
    let symbolic = run(command.clone().args(["symbolic-ref", "--quiet", "HEAD"]))?;
    let branch = symbolic.stdout.strip_suffix(b"\n");
    let Some(branch) = branch.filter(|branch| {
        symbolic.success && branch.starts_with(b"refs/heads/") && branch.len() > 11
    }) else {
        return Err(
            "HEAD is neither a valid commit nor an unborn branch; the index was left unchanged"
                .into(),
        );
    };
    let reference = run(command
        .clone()
        .args(["show-ref", "--verify", "--quiet", "--"])
        .arg(OsString::from_vec(branch.to_vec())))?;
    if reference.success {
        // Preserve existing-HEAD behavior even when the ref cannot be peeled
        // to a commit; restore itself must accept or refuse that revision.
        return Ok(restore());
    }
    if reference.exit_code != Some(1) || !reference.stderr.is_empty() {
        return Err(
            "The current branch reference is unavailable; the index was left unchanged".into(),
        );
    }
    let indexed = run(command
        .clone()
        .args(["--literal-pathspecs", "ls-files", "--cached", "-z", "--"])
        .args(paths))?;
    if !indexed.success {
        return Err(lines_without_credentials(&String::from_utf8_lossy(
            &indexed.stderr,
        )));
    }
    if !indexed.stdout.is_empty() && !indexed.stdout.ends_with(b"\0") {
        return Err(
            "Git returned an invalid indexed-path list; the index was left unchanged".into(),
        );
    }
    // NUL-delimited exact indexed names also handle directory selections,
    // arbitrary filename bytes, option-like names and an empty selection.
    Ok(command
        .args([
            "--literal-pathspecs",
            "update-index",
            "--force-remove",
            "-z",
            "--stdin",
        ])
        .stdin(indexed.stdout))
}

#[cfg(all(test, feature = "host"))]
mod tests;

/// Convenience boundary for background UI/CLI tasks; all paths are interpreted
/// by the daemon selected for this process.
pub fn request(operation: Operation) -> Result<Reply, String> {
    request_with(
        operation,
        crate::agent_execution::Authority::from_environment(),
    )
}

/// [`request`] for a caller that has settled whose authority it acts with.
pub fn request_with(
    operation: Operation,
    authority: crate::agent_execution::Authority,
) -> Result<Reply, String> {
    request_as(
        operation,
        authority,
        crate::control::daemon_autostart_disabled(),
        || crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string()),
        ready_client,
    )
}

/// Read routing evidence for the home the conversation will use.
#[cfg(feature = "ui")]
pub fn refresh_routing_usage(
    account: crate::account::Account,
) -> Result<crate::account::probe::Outcome, String> {
    use crate::account::{AccountHome, cache::Cache, probe};

    if !crate::device::is_remote() && matches!(account.home, AccountHome::System) {
        // The local conversation binds System using the window's environment.
        // Its daemon may have inherited a different provider home. Use the
        // shared usage cache and probe lock from the same environment as the
        // binding, also preserving Claude's implicit home semantics.
        let cache = Cache::installation().ok_or("The account cache is unavailable")?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        return Ok(runtime.block_on(probe::run_for_routing(account, cache)));
    }

    let mut client = connect_described(
        crate::agent_execution::Authority::from_environment(),
        crate::control::daemon_autostart_disabled(),
        || crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string()),
        ready_client,
        reader_message,
    )?;
    let outcome = client
        .device_routing_usage(crate::terminal_ipc::named::RoutingUsage {
            id: account.id(),
            home: match &account.home {
                AccountHome::System => None,
                _ => account.resolved_home(),
            },
        })
        .map_err(reader_message)?
        .ok_or("Update cagents on the device to check alternate account usage.")?;
    serde_json::from_str(&outcome).map_err(|error| error.to_string())
}

/// Reads or changes whether a Codex account on the selected device has
/// settings of its own. `Ok(None)` from a device that can't say.
#[cfg(feature = "ui")]
pub fn account_own_settings(
    request: crate::terminal_ipc::named::AccountOwnSettings,
) -> Result<Option<crate::account::home::OwnSettings>, String> {
    let mut client = connect_described(
        crate::agent_execution::Authority::from_environment(),
        crate::control::daemon_autostart_disabled(),
        || crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string()),
        ready_client,
        reader_message,
    )?;
    client.account_own_settings(request).map_err(reader_message)
}

/// Checks `account` on the selected device. A daemon that predates saying
/// whether a sign-in finished is told only that the login may have changed,
/// and leaves a disagreement about whose login it is standing.
#[cfg(feature = "ui")]
pub fn check_account(
    account: crate::account::Account,
    force: bool,
    sign_in: crate::terminal_ipc::named::SignIn,
) -> Result<crate::account::probe::Outcome, String> {
    use crate::{
        account::AccountHome,
        terminal_ipc::named::{AccountCheck, SignIn},
    };

    let mut client = connect_described(
        crate::agent_execution::Authority::from_environment(),
        crate::control::daemon_autostart_disabled(),
        || crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string()),
        ready_client,
        reader_message,
    )?;
    let checked = client
        .account_check(AccountCheck {
            id: account.id(),
            home: match &account.home {
                AccountHome::System => None,
                _ => account.resolved_home(),
            },
            force,
            sign_in,
        })
        .map_err(reader_message)?;
    if let Some(checked) = checked {
        return Ok(checked.into_outcome());
    }
    let operation = if sign_in == SignIn::Unknown {
        Operation::AccountProbe { account, force }
    } else {
        Operation::AccountProbeAfterLogin { account }
    };
    match client.device_operation(operation).map_err(reader_message)? {
        Reply::AccountProbe(value) => {
            serde_json::from_value(value).map_err(|error| error.to_string())
        }
        _ => Err("The device did not return account usage".into()),
    }
}

/// Reads recorded account usage history from the selected device's daemon.
/// Returns `Ok(None)` when the remote daemon does not advertise
/// `AccountsHistory`.
#[cfg(feature = "ui")]
pub fn request_accounts_history() -> Result<Option<crate::account::history::UsageHistory>, String> {
    let mut client = connect_described(
        crate::agent_execution::Authority::from_environment(),
        crate::control::daemon_autostart_disabled(),
        || crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string()),
        ready_client,
        reader_message,
    )?;
    client.device_accounts_history().map_err(reader_message)
}

/// Reads the models `account` can choose from on the selected device. `None`
/// when its daemon can't say, or predates the question; its account snapshot
/// then says what it last listed.
#[cfg(feature = "ui")]
pub fn request_account_models(
    account: &crate::account::AccountId,
) -> Result<Option<crate::account::cache::CatalogObservation>, String> {
    let mut client = connect_described(
        crate::agent_execution::Authority::from_environment(),
        crate::control::daemon_autostart_disabled(),
        || crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string()),
        ready_client,
        reader_message,
    )?;
    Ok(client
        .account_models(vec![account.clone()])
        .map_err(reader_message)?
        .and_then(|mut listed| listed.remove(account)))
}

#[cfg(all(test, feature = "ui", target_os = "linux"))]
mod routing_usage_tests;

/// Whether a failed file save could still have published.
#[cfg(feature = "ui")]
#[derive(Debug, Clone)]
pub struct FileSaveFailure {
    pub message: String,
    pub outcome_unknown: bool,
}

/// Reads the selected device's editor text. Older peers can still open the
/// file. A later edit requires a revision from a daemon that can fence saves.
#[cfg(feature = "ui")]
pub fn request_editor_read(root: PathBuf, path: PathBuf) -> Result<editor::Loaded, String> {
    editor_read_on(&mut editor_client()?, root, path)
}

#[cfg(feature = "ui")]
const UNEXPECTED_EDITOR_READ_REPLY: &str = "Couldn't read the file because the other computer sent an unreadable reply. Try again, or update cagents there.";

#[cfg(feature = "ui")]
const UNEXPECTED_EDITOR_SAVE_REPLY: &str = "Couldn't confirm whether the file was saved because the other computer sent an unreadable reply. Reload the file to check, or update cagents there.";

#[cfg(feature = "ui")]
fn editor_read_on(
    client: &mut crate::control::ControlClient,
    root: PathBuf,
    path: PathBuf,
) -> Result<editor::Loaded, String> {
    let reply = client
        .device_editor_operation(editor::Request::Read {
            root: root.clone(),
            path: path.clone(),
        })
        .map_err(reader_message)?;
    match reply {
        Some(editor::Reply::Read(loaded)) => Ok(loaded),
        Some(editor::Reply::Saved(_)) => {
            tracing::warn!("unexpected device editor reply: received Saved for Read");
            Err(UNEXPECTED_EDITOR_READ_REPLY.into())
        }
        None => match client
            .device_operation(Operation::Read { root, path })
            .map_err(reader_message)?
        {
            Reply::Text(text) => Ok(editor::Loaded {
                text,
                revision: None,
            }),
            other => {
                tracing::warn!(
                    reply = other.kind_name(),
                    "unexpected device reply for editor read"
                );
                Err(UNEXPECTED_EDITOR_READ_REPLY.into())
            }
        },
    }
}

/// What the selected device's file holds now, with the revision a save of a
/// copy of it is fenced on: as the device's editor reads it, or, for
/// anything the editor doesn't, by its digest.
#[cfg(feature = "ui")]
pub fn request_observed(
    root: &std::path::Path,
    path: &std::path::Path,
) -> Result<copy_edits::Observed, copy_edits::ReadOnly> {
    request_observed_unless(root, path, &crate::process::CancellationToken::new())
}

/// [`request_observed`] that `cancel` ends, however long the device needs to
/// read the file.
#[cfg(feature = "ui")]
pub fn request_observed_unless(
    root: &std::path::Path,
    path: &std::path::Path,
    cancel: &crate::process::CancellationToken,
) -> Result<copy_edits::Observed, copy_edits::ReadOnly> {
    use copy_edits::{Content, Observed, ReadOnly};
    let read = connect_unless(cancel, reader_message).and_then(|(mut client, _hang_up)| {
        editor_read_on(&mut client, root.to_owned(), path.to_owned())
    });
    let unread = match read {
        Ok(loaded) => return Ok(loaded.into()),
        Err(unread) if ReadRefusal::recognize(&unread).is_none() => {
            return Err(ReadOnly::Unreadable(unread));
        }
        Err(unread) => unread,
    };
    tracing::debug!(%unread, "looking at a device file its editor doesn't read");
    match file_replace::request_look(root.to_owned(), path.to_owned(), cancel) {
        Ok(looked) => Ok(Observed {
            content: Content::File(looked.sha256),
            revision: Some(looked.revision),
        }),
        Err(file_replace::Failure::Outdated) => Err(ReadOnly::NotText),
        Err(
            file_replace::Failure::Failed(message) | file_replace::Failure::Unanswered(message),
        ) => Err(ReadOnly::Unreadable(message)),
    }
}

/// Saves a repository pane's buffer on one connection to its device.
#[cfg(feature = "ui")]
pub fn request_editor_save(
    request: crate::repository::editor_file::FileWriteRequest,
) -> Result<crate::repository::editor_file::FileWriteOutcome, FileSaveFailure> {
    let mut client = editor_client().map_err(|message| FileSaveFailure {
        message,
        outcome_unknown: false,
    })?;
    let multipart =
        client.supports(crate::terminal_ipc::capabilities::Capability::DeviceRepositorySaveParts);
    editor_save::send(request, multipart, |operation| {
        client.device_operation(operation)
    })
}

/// Sends a fenced editor write on the selected connection. A transport
/// error can follow publication, so the window retains the submission.
#[cfg(feature = "ui")]
pub fn request_versioned_editor_save(
    operation: Operation,
    revision: Option<crate::fs_safety::FileRevision>,
) -> Result<editor::Saved, FileSaveFailure> {
    let Operation::Write {
        root,
        path,
        expected,
        content,
    } = operation
    else {
        return Err(FileSaveFailure {
            message: "This request is not a device file save.".into(),
            outcome_unknown: false,
        });
    };
    let revision = revision.ok_or_else(|| FileSaveFailure {
        message: "Reload this file from the device before saving.".into(),
        outcome_unknown: false,
    })?;
    let saved = request_editor_write(editor::Request::Write {
        root,
        path,
        expected,
        revision,
        content,
    })?;
    if saved.revision.is_some() {
        Ok(saved)
    } else {
        Err(FileSaveFailure {
            message: saved.durability_error.unwrap_or_else(|| {
                "Could not confirm the revision after saving on the device.".into()
            }),
            outcome_unknown: true,
        })
    }
}

/// A publication can be confirmed even if its response cannot name the
/// resulting revision. Write-back reads it again and keeps any sync warning.
#[cfg(feature = "ui")]
pub fn request_editor_write(request: editor::Request) -> Result<editor::Saved, FileSaveFailure> {
    use crate::terminal_ipc::capabilities::Capability;

    let unasked = |message: String| FileSaveFailure {
        message,
        outcome_unknown: false,
    };
    let mut client = editor_client().map_err(unasked)?;
    if !client.supports(Capability::DeviceEditorFile) {
        return Err(unasked(
            "Update the selected device's cagents daemon before saving this file.".into(),
        ));
    }
    match client.device_editor_operation(request) {
        Ok(Some(editor::Reply::Saved(saved))) => Ok(saved),
        Ok(None) => Err(unasked(
            "This device does not support versioned file saves.".into(),
        )),
        Ok(Some(_)) => {
            tracing::warn!("unexpected device editor reply: received Read for Write");
            Err(FileSaveFailure {
                message: UNEXPECTED_EDITOR_SAVE_REPLY.into(),
                outcome_unknown: true,
            })
        }
        Err(error) => Err(editor_save_failure(error)),
    }
}

#[cfg(feature = "ui")]
fn editor_save_failure(error: crate::control::ControlError) -> FileSaveFailure {
    use crate::{control::ControlError, terminal_ipc::ProtocolErrorCode};

    let outcome_unknown = match &error {
        // The named editor handler can report Internal after writing, for
        // example when it fails to encode the completed receipt. Its other
        // refusals are before publication.
        ControlError::Remote { code, .. } => *code == ProtocolErrorCode::Internal,
        ControlError::DeviceAccess(_) => false,
        _ => true,
    };
    FileSaveFailure {
        message: reader_message(error),
        outcome_unknown,
    }
}

#[cfg(feature = "ui")]
fn cancelled_connect() -> crate::control::ControlError {
    crate::control::ControlError::Connect(std::io::Error::new(
        std::io::ErrorKind::Interrupted,
        "daemon socket connection cancelled",
    ))
}

/// An authenticated connection to the selected daemon that closes when
/// `cancel` is cancelled, for as long as the waker is held. Nothing is dialled
/// once `cancel` is cancelled; a device is given up while it is still being
/// reached, whereas starting this computer's own daemon isn't cut short.
#[cfg(feature = "ui")]
fn connect_unless<'token, E: From<String>>(
    cancel: &'token crate::process::CancellationToken,
    describe: impl FnMut(crate::control::ControlError) -> E,
) -> Result<
    (
        crate::control::ControlClient,
        crate::process::CancellationWaker<'token>,
    ),
    E,
> {
    connect_unless_at(
        cancel,
        || crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string()),
        ready_client,
        describe,
    )
}

/// [`connect_unless`] on `socket`, or through `ready_client` where this
/// computer's own daemon may have to start.
#[cfg(feature = "ui")]
fn connect_unless_at<'token, E: From<String>>(
    cancel: &'token crate::process::CancellationToken,
    socket: impl FnOnce() -> Result<PathBuf, String>,
    ready_client: impl FnOnce() -> Result<crate::control::ControlClient, ReadyError>,
    mut describe: impl FnMut(crate::control::ControlError) -> E,
) -> Result<
    (
        crate::control::ControlClient,
        crate::process::CancellationWaker<'token>,
    ),
    E,
> {
    if cancel.is_cancelled() {
        return Err(describe(cancelled_connect()));
    }
    let authority = crate::agent_execution::Authority::from_environment();
    let no_start = crate::control::daemon_autostart_disabled();
    let (client, hang_up) = if crate::device::is_remote() || authority.token().is_some() || no_start
    {
        let (mut client, hang_up) =
            crate::control::ControlClient::connect_unless(&socket()?, cancel)
                .map_err(&mut describe)?;
        authenticate_if_scoped(&mut client, authority).map_err(&mut describe)?;
        (client, hang_up)
    } else {
        let mut client =
            connect_described(authority, no_start, socket, ready_client, &mut describe)?;
        let hang_up = client.hang_up_on(cancel).map_err(&mut describe)?;
        (client, hang_up)
    };
    if cancel.is_cancelled() {
        return Err(describe(cancelled_connect()));
    }
    Ok((client, hang_up))
}

#[cfg(feature = "ui")]
fn editor_client() -> Result<crate::control::ControlClient, String> {
    connect_described(
        crate::agent_execution::Authority::from_environment(),
        crate::control::daemon_autostart_disabled(),
        || crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string()),
        ready_client,
        reader_message,
    )
}

/// Why a worktree review, deletion or restore gave no answer.
#[cfg(feature = "ui")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeDeletionError {
    /// The daemon's own refusal, worded for the person who asked.
    Refused(String),
    /// The daemon could not be reached, so nothing was asked.
    Unreachable(String),
    /// The answer was lost, so what was asked may have gone ahead.
    Unanswered(String),
}

/// Reviews or deletes a worktree of the computer this window shows. `None`
/// from a daemon that predates [`crate::worktree_deletion`].
#[cfg(feature = "ui")]
pub fn request_worktree_deletion(
    request: crate::worktree_deletion::Request,
) -> Result<Option<crate::worktree_deletion::Reply>, WorktreeDeletionError> {
    editor_client()
        .map_err(WorktreeDeletionError::Unreachable)?
        .worktree_deletion(request)
        .map_err(WorktreeDeletionError::after_asking)
}

/// The open candidates on the computer this window shows, newest first.
#[cfg(feature = "ui")]
pub fn request_open_candidates() -> Result<Vec<crate::candidates::Candidate>, String> {
    editor_client()?
        .open_candidates()
        .map_err(reader_message)?
        .ok_or_else(|| "cagents' background service is too old to say".into())
}

/// [`request_open_candidates`] for a review, which changes nothing, so
/// `cancel` ends the wait for it at any time.
#[cfg(feature = "ui")]
pub fn request_open_candidates_unless(
    cancel: &crate::process::CancellationToken,
) -> Result<Vec<crate::candidates::Candidate>, String> {
    let (mut client, _hang_up) = connect_unless(cancel, reader_message)?;
    client
        .open_candidates()
        .map_err(reader_message)?
        .ok_or_else(|| "cagents' background service is too old to say".into())
}

/// [`request_worktree_deletion`] for a review, which changes nothing, so
/// `cancel` ends the wait for it at any time.
#[cfg(feature = "ui")]
pub fn request_worktree_deletion_unless(
    request: crate::worktree_deletion::Request,
    cancel: &crate::process::CancellationToken,
) -> Result<Option<crate::worktree_deletion::Reply>, WorktreeDeletionError> {
    let (mut client, _hang_up) =
        connect_unless(cancel, reader_message).map_err(WorktreeDeletionError::Unreachable)?;
    client
        .worktree_deletion(request)
        .map_err(WorktreeDeletionError::after_asking)
}
#[cfg(feature = "ui")]
impl WorktreeDeletionError {
    /// For a daemon that was reached and asked.
    fn after_asking(error: crate::control::ControlError) -> Self {
        match error {
            crate::control::ControlError::Remote { message, .. } => Self::Refused(message),
            error => Self::Unanswered(error.to_string()),
        }
    }
}

/// Makes a removed worktree of the computer this window shows again. `None`
/// from a daemon that can't.
#[cfg(feature = "ui")]
pub fn request_worktree_restore(
    request: crate::work::Restore,
) -> Result<Option<crate::work::Restored>, WorktreeDeletionError> {
    editor_client()
        .map_err(WorktreeDeletionError::Unreachable)?
        .restore_worktree(request)
        .map_err(WorktreeDeletionError::after_asking)
}

/// Asks the selected device whether its worktree `name` under `root` can be
/// removed without changing anything. Daemons that support bound confirmation
/// return the inspected checkout and Git registration identity; older daemons
/// fall back to [`GitOperation::CheckWorktreeRemoval`] with no identity.
/// `cancel` ends the wait.
#[cfg(feature = "ui")]
pub fn request_worktree_removal_check(
    root: PathBuf,
    name: String,
    cancel: &crate::process::CancellationToken,
) -> Result<worktree_removal::CheckResult, String> {
    let (mut client, _hang_up) = connect_unless(cancel, reader_message)?;
    request_worktree_removal_check_on(&mut client, root, name)
}

#[cfg(any(feature = "ui", test, feature = "test-support"))]
#[doc(hidden)]
pub fn request_worktree_removal_check_on(
    client: &mut crate::control::ControlClient,
    root: PathBuf,
    name: String,
) -> Result<worktree_removal::CheckResult, String> {
    use worktree_removal::{CheckOutcome, CheckResult, Reply as RemovalReply, Request};

    match client
        .device_worktree_removal(Request::Check {
            root: root.clone(),
            name: name.clone(),
        })
        .map_err(reader_message)?
    {
        Some(RemovalReply::Checked(CheckOutcome::Removable(identity))) => {
            Ok(CheckResult::Removable(Some(identity)))
        }
        Some(RemovalReply::Checked(CheckOutcome::Refused(refusal))) => {
            Ok(CheckResult::Refused(refusal))
        }
        Some(RemovalReply::Removed) => Err("the device gave an unexpected answer".into()),
        None => match client
            .device_operation(Operation::Git {
                root,
                operation: GitOperation::CheckWorktreeRemoval { name },
            })
            .map_err(reader_message)?
        {
            Reply::Text(refusal) if refusal.is_empty() => Ok(CheckResult::Removable(None)),
            Reply::Text(refusal) => Ok(CheckResult::Refused(refusal)),
            _ => Err("the device gave an unexpected answer".into()),
        },
    }
}

/// Removes the selected device's worktree `name` under `root`. When `expected`
/// was returned by preflight, the removal requires the bound capability and
/// never falls back to an unbound removal.
#[cfg(feature = "ui")]
pub fn request_worktree_removal(
    root: PathBuf,
    name: String,
    expected: Option<worktree_removal::CheckoutIdentity>,
    close_sessions: bool,
) -> Result<(), String> {
    let mut client = editor_client()?;
    request_worktree_removal_on(&mut client, root, name, expected, close_sessions)
}

#[cfg(any(feature = "ui", test, feature = "test-support"))]
#[doc(hidden)]
pub fn request_worktree_removal_on(
    client: &mut crate::control::ControlClient,
    root: PathBuf,
    name: String,
    expected: Option<worktree_removal::CheckoutIdentity>,
    close_sessions: bool,
) -> Result<(), String> {
    use worktree_removal::{Reply as RemovalReply, Request};

    match expected {
        Some(expected) => match client
            .device_worktree_removal(Request::Remove {
                root,
                name,
                expected,
                close_sessions,
            })
            .map_err(reader_message)?
        {
            Some(RemovalReply::Removed) => Ok(()),
            Some(RemovalReply::Checked(_)) => Err("Unexpected worktree removal reply".into()),
            // Preflight received a bound checkout identity, so an older or
            // downgraded daemon cannot verify that the checkout still matches.
            None => Err(crate::worktree_cleanup::WORKTREE_CHANGED.into()),
        },
        None => {
            let operation = if close_sessions {
                GitOperation::CloseAndRemoveWorktree { name }
            } else {
                GitOperation::RemoveWorktree { name }
            };
            match client
                .device_operation(Operation::Git { root, operation })
                .map_err(reader_message)?
            {
                Reply::Text(_) => Ok(()),
                _ => Err("Unexpected worktree removal reply".into()),
            }
        }
    }
}

/// Why a reader's device operation returned no reply, keeping transport and
/// daemon-lifecycle interruptions distinct from the device's own answer.
#[cfg(feature = "ui")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReaderError {
    /// The connection to the daemon or remote device dropped, timed out, or
    /// reached a daemon that is stopping or updating before answering.
    TransportDrop(String),
    /// The device answered with an error, predates the request, or failed in a
    /// way reconnecting alone won't resolve.
    Other(String),
}

#[cfg(feature = "ui")]
impl ReaderError {
    pub fn from_control(error: crate::control::ControlError) -> Self {
        if error.is_transport_loss() {
            Self::TransportDrop(reader_message(error))
        } else {
            Self::Other(reader_message(error))
        }
    }
}

#[cfg(feature = "ui")]
impl From<String> for ReaderError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

/// [`request_for_reader`] preserving whether a failure was a lost daemon or
/// device connection rather than the device's answer.
#[cfg(feature = "ui")]
pub fn request_for_reader_typed(operation: Operation) -> Result<Reply, ReaderError> {
    let authority = crate::agent_execution::Authority::from_environment();
    request_for_reader_typed_with(
        operation,
        authority,
        crate::control::daemon_autostart_disabled(),
        crate::terminal::ipc::daemon_socket_path,
        ready_client,
    )
}

#[cfg(feature = "ui")]
fn request_for_reader_typed_with(
    operation: Operation,
    authority: crate::agent_execution::Authority,
    no_start: bool,
    selected_socket: impl FnOnce() -> std::io::Result<PathBuf>,
    ready_client: impl FnOnce() -> Result<crate::control::ControlClient, ReadyError>,
) -> Result<Reply, ReaderError> {
    let mut client = if authority.token().is_some() || no_start {
        let socket = selected_socket()
            .map_err(crate::control::ControlError::Connect)
            .map_err(ReaderError::from_control)?;
        crate::control::ControlClient::connect(&socket).map_err(ReaderError::from_control)?
    } else {
        ready_client().map_err(|error| match error {
            ReadyError::Control(error) => ReaderError::from_control(error),
            ReadyError::Transport(message) => ReaderError::TransportDrop(message),
            ReadyError::Other(message) => ReaderError::Other(message),
        })?
    };
    authenticate_if_scoped(&mut client, authority).map_err(ReaderError::from_control)?;
    client
        .device_operation(operation)
        .map_err(ReaderError::from_control)
}

/// [`request`] for an operation whose refusal is shown to the person who
/// asked for it in place of its result. The daemon words its own refusals for
/// them; the protocol code it attaches is for programs, so only a transport
/// failure keeps the client's framing.
#[cfg(feature = "ui")]
pub fn request_for_reader(operation: Operation) -> Result<Reply, String> {
    let authority = crate::agent_execution::Authority::from_environment();
    request_described(
        operation,
        authority,
        crate::control::daemon_autostart_disabled(),
        || crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string()),
        ready_client,
        reader_message,
    )
}

/// [`request_for_reader`] for a read whose answer the caller can give up.
/// Cancellation closes just this connection, even during the handshake.
#[cfg(feature = "ui")]
pub fn request_for_reader_unless(
    operation: Operation,
    cancel: &crate::process::CancellationToken,
) -> Result<Reply, String> {
    let (mut client, _hang_up) = connect_unless(cancel, reader_message)?;
    client.device_operation(operation).map_err(reader_message)
}

/// Reads from the selected device using one deadline for connection,
/// authentication, and the reply. The connection closes before returning.
#[cfg(feature = "ui")]
pub fn request_read_until(
    operation: Operation,
    deadline: std::time::Instant,
) -> Result<Reply, crate::control::ControlError> {
    let socket =
        crate::terminal_ipc::daemon_socket_path().map_err(crate::control::ControlError::Connect)?;
    request_read_on_socket_until(
        &socket,
        crate::agent_execution::Authority::from_environment(),
        operation,
        deadline,
    )
}

#[cfg(feature = "ui")]
fn request_read_on_socket_until(
    socket: &std::path::Path,
    authority: crate::agent_execution::Authority,
    operation: Operation,
    deadline: std::time::Instant,
) -> Result<Reply, crate::control::ControlError> {
    let mut client = connect_read_socket_until(socket, deadline)?;
    authenticate_if_scoped_for_device_read(&mut client, authority, deadline)?;
    client.device_read_until(operation, deadline)
}

#[cfg(feature = "ui")]
fn connect_read_socket_until(
    socket: &std::path::Path,
    deadline: std::time::Instant,
) -> Result<crate::control::ControlClient, crate::control::ControlError> {
    use crate::control::{ControlClient, ControlError};
    use crate::terminal_ipc::client_session::connect_until;

    let stream = connect_until(socket, deadline, || false).map_err(|error| {
        if error.kind() == std::io::ErrorKind::TimedOut {
            ControlError::DeviceReadTimeout
        } else {
            ControlError::Connect(error)
        }
    })?;
    ControlClient::from_stream_with_deadline(stream, deadline).map_err(|error| {
        if crate::control::is_timeout_error(&error) {
            ControlError::DeviceReadTimeout
        } else {
            error
        }
    })
}

/// Asks the selected device's daemon whether the terminal of a pane is gone
/// from that device, so Close can retire the pane (see [`crate::close_proof`]).
/// `Err` is the sentence for the person: the question got no answer, and the
/// pane stays.
#[cfg(feature = "ui")]
pub fn prove_terminal_gone(
    request: crate::close_proof::CloseProofRequest,
) -> Result<crate::close_proof::CloseProofReply, String> {
    match terminal_close_operation(Operation::CloseTerminalProof(Box::new(request)))? {
        Reply::TerminalCloseProof(reply) => Ok(reply),
        _ => Err(unexpected_close_reply()),
    }
}

#[cfg(feature = "ui")]
pub fn close_retained_terminal(
    request: crate::close_proof::RetainedCloseRequest,
) -> Result<(), String> {
    match terminal_close_operation(Operation::CloseTerminalRetained(Box::new(request)))? {
        Reply::TerminalRetainedClosed => Ok(()),
        _ => Err(unexpected_close_reply()),
    }
}

#[cfg(feature = "ui")]
fn unexpected_close_reply() -> String {
    proof_failure_text(
        crate::device::selected().map(|device| device.name.as_str()),
        "it answered with something else",
    )
}

#[cfg(feature = "ui")]
fn terminal_close_operation(operation: Operation) -> Result<Reply, String> {
    let device = crate::device::selected().map(|device| device.name.clone());
    let authority = crate::agent_execution::Authority::from_environment();
    let failed = |error| proof_failure(device.as_deref(), error);
    let socket = crate::terminal::existing_daemon_socket_path()
        .map_err(|error| proof_failure_text(device.as_deref(), &error.to_string()))?;
    let mut client = crate::control::ControlClient::connect(&socket).map_err(failed)?;
    authenticate_if_scoped(&mut client, authority).map_err(failed)?;
    client.device_operation(operation).map_err(failed)
}

/// Why no proof came back from the device, which keeps the pane. A device on
/// another protocol cannot take the question at all, and says which side
/// updates.
#[cfg(feature = "ui")]
fn proof_failure(device: Option<&str>, error: crate::control::ControlError) -> String {
    use crate::control::ControlError;
    match (&error, device) {
        (ControlError::UnsupportedVersion { actual }, Some(device)) => format!(
            "The pane was kept because {device} can't be asked whether the terminal is still running. {}",
            crate::device::Incompatible {
                device: device.to_owned(),
                actual: *actual,
            }
        ),
        // The device words its own refusal for the person.
        (ControlError::Remote { message, .. }, _) => message.clone(),
        _ => proof_failure_text(device, &error.to_string()),
    }
}

#[cfg(feature = "ui")]
fn proof_failure_text(device: Option<&str>, detail: &str) -> String {
    let device = device.unwrap_or("This computer's daemon");
    tracing::warn!(%detail, "a terminal's absence could not be asked of its daemon");
    format!(
        "Cagents couldn't ask {device} whether the terminal is still running, so the pane was kept. Close it again once {device} is back."
    )
}

/// Why a read sent to the selected daemon brought back no answer.
#[cfg(feature = "ui")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadFailure {
    /// The device gave no answer before the connection ended or the read
    /// reached its deadline. A new connection may be able to read it.
    Disconnected {
        device: String,
        /// What the transport reported, for a log rather than a person.
        detail: String,
    },
    /// The daemon's answer, or a failure that sending again would repeat.
    Failed(String),
}

#[cfg(feature = "ui")]
impl std::fmt::Display for ReadFailure {
    /// Lower case, to follow a colon, as Git's and the filesystem's do.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disconnected { device, .. } => {
                write!(formatter, "lost the connection to {device}")
            }
            Self::Failed(message) => formatter.write_str(message),
        }
    }
}

#[cfg(feature = "ui")]
impl From<String> for ReadFailure {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

/// Whether the read reached no answer and another connection may succeed.
#[cfg(feature = "ui")]
fn connection_lost(error: &crate::control::ControlError) -> bool {
    error.is_connection_closed()
        || matches!(
            error,
            crate::control::ControlError::Connect(_)
                | crate::control::ControlError::DeviceReadTimeout
        )
}

#[cfg(feature = "ui")]
fn read_failure(error: crate::control::ControlError) -> ReadFailure {
    read_failure_from(
        crate::device::selected().map(|device| device.name.as_str()),
        crate::device::newest_stream_diagnostic,
        error,
    )
}

/// A lost connection is only a lost device connection in a device window;
/// this computer's own daemon keeps its own words. The details add what SSH
/// said, which names the cause, such as a refused connection or SSH that
/// could not start, where the client saw only its connection close.
#[cfg(feature = "ui")]
fn read_failure_from(
    device: Option<&str>,
    diagnostic: impl FnOnce() -> Option<String>,
    error: crate::control::ControlError,
) -> ReadFailure {
    match device {
        Some(device) if connection_lost(&error) => ReadFailure::Disconnected {
            device: device.to_owned(),
            detail: match diagnostic() {
                Some(diagnostic) => format!("{error}\n{diagnostic}"),
                None => error.to_string(),
            },
        },
        _ => ReadFailure::Failed(reader_message(error)),
    }
}

/// [`request_for_reader`] that tells a lost device connection from the
/// device's answer, so a read can be sent again and the loss said plainly.
#[cfg(feature = "ui")]
pub fn request_read(operation: Operation) -> Result<Reply, ReadFailure> {
    request_described(
        operation,
        crate::agent_execution::Authority::from_environment(),
        crate::control::daemon_autostart_disabled(),
        || crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string()),
        ready_client,
        read_failure,
    )
}

/// A connection that sends several reads in turn, as a listing read page by
/// page does, to a daemon that answers operations appended at protocol
/// `since`. An older daemon is refused before anything is sent, in the
/// words `outdated` gives it for the device's name, or for none when it is
/// this computer's, since it could not decode the operation.
#[cfg(feature = "ui")]
pub struct ReadConnection {
    client: crate::control::ControlClient,
    deadline: Option<std::time::Instant>,
}

#[cfg(feature = "ui")]
impl ReadConnection {
    pub fn open(
        since: u16,
        outdated: impl FnOnce(Option<&str>) -> String,
    ) -> Result<Self, ReadFailure> {
        let client = connect_described(
            crate::agent_execution::Authority::from_environment(),
            crate::control::daemon_autostart_disabled(),
            || crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string()),
            ready_client,
            read_failure,
        )?;
        Self::after_handshake(client, since, outdated, None)
    }

    /// Reads from the selected daemon within one I/O budget, including the
    /// initial handshake, session authentication and every request.
    pub fn open_until(
        since: u16,
        outdated: impl FnOnce(Option<&str>) -> String,
        deadline: std::time::Instant,
    ) -> Result<Self, ReadFailure> {
        let authority = crate::agent_execution::Authority::from_environment();
        let socket = crate::terminal_ipc::daemon_socket_path()
            .map_err(|error| read_failure(crate::control::ControlError::Connect(error)))?;
        Self::open_socket_until(&socket, authority, since, outdated, deadline)
    }

    fn open_socket_until(
        socket: &std::path::Path,
        authority: crate::agent_execution::Authority,
        since: u16,
        outdated: impl FnOnce(Option<&str>) -> String,
        deadline: std::time::Instant,
    ) -> Result<Self, ReadFailure> {
        let client = connect_read_socket_until(socket, deadline).map_err(read_failure)?;
        let mut read = Self::after_handshake(client, since, outdated, Some(deadline))?;
        authenticate_if_scoped_for_device_read(&mut read.client, authority, deadline)
            .map_err(read_failure)?;
        Ok(read)
    }

    fn after_handshake(
        client: crate::control::ControlClient,
        since: u16,
        outdated: impl FnOnce(Option<&str>) -> String,
        deadline: Option<std::time::Instant>,
    ) -> Result<Self, ReadFailure> {
        if client.protocol() < since {
            let device = crate::device::selected().map(|device| device.name.as_str());
            return Err(ReadFailure::Failed(outdated(device)));
        }
        Ok(Self { client, deadline })
    }

    pub fn request(&mut self, operation: Operation) -> Result<Reply, ReadFailure> {
        match self.deadline {
            Some(deadline) => self.client.device_read_until(operation, deadline),
            None => self.client.device_operation(operation),
        }
        .map_err(read_failure)
    }

    /// [`Self::open`] for reads the caller may stop wanting; see
    /// [`connect_unless`].
    fn open_unless<'token>(
        since: u16,
        outdated: impl FnOnce(Option<&str>) -> String,
        cancel: &'token crate::process::CancellationToken,
    ) -> Result<(Self, crate::process::CancellationWaker<'token>), ReadFailure> {
        let (client, hang_up) = connect_unless(cancel, read_failure)?;
        Ok((
            Self::after_handshake(client, since, outdated, None)?,
            hang_up,
        ))
    }

    /// The protocol of the daemon answering, for a reader that asks an
    /// older one in the form it understands.
    pub fn protocol(&self) -> u16 {
        self.client.protocol()
    }
}

/// Why [`request_since`] has no reply.
#[cfg(feature = "ui")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unanswered {
    /// The daemon predates the operation, so it wasn't asked, in what the
    /// caller's `outdated` says.
    Outdated(String),
    /// The daemon refused the operation, or carried it out and it failed, in
    /// its own words. Asking again gets the same answer.
    Refused(String),
    /// The daemon wasn't reached, or didn't take the operation up, as when it
    /// is busy; asking again may do.
    Unreached(String),
}

#[cfg(feature = "ui")]
impl From<Unanswered> for String {
    fn from(error: Unanswered) -> Self {
        let (Unanswered::Outdated(message)
        | Unanswered::Refused(message)
        | Unanswered::Unreached(message)) = error;
        message
    }
}

#[cfg(feature = "ui")]
impl std::fmt::Display for Unanswered {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Outdated(message) | Self::Refused(message) | Self::Unreached(message)) = self;
        formatter.write_str(message)
    }
}

/// Asks the selected daemon for a named operation on a connection of its own,
/// which `cancel` closes. `cannot` is what a daemon without the operation
/// can't do, as [`device_outdated`] says it.
#[cfg(feature = "ui")]
#[doc(hidden)]
pub fn request_named<R: crate::terminal_ipc::named::Operation>(
    request: R,
    within: std::time::Duration,
    cancel: &crate::process::CancellationToken,
    cannot: &str,
) -> Result<R::Reply, Unanswered> {
    // A device on a slow or silent line is given up while it is reached too.
    let (mut client, _hang_up) = connect_unless(cancel, read_failure)
        .map_err(|error| Unanswered::Unreached(error.to_string()))?;
    match client.request_named_unless(request, std::time::Instant::now() + within, cancel) {
        Ok(Some(reply)) => Ok(reply),
        Ok(None) => Err(Unanswered::Outdated(selected_outdated(cannot))),
        Err(crate::control::ControlError::Remote {
            code:
                crate::terminal_ipc::ProtocolErrorCode::InvalidRequest
                | crate::terminal_ipc::ProtocolErrorCode::PermissionDenied,
            message,
            ..
        }) => Err(Unanswered::Refused(message)),
        Err(error) => Err(Unanswered::Unreached(read_failure(error).to_string())),
    }
}

/// Asks a specific saved device's running daemon for a named operation without
/// starting a stopped daemon. `cancel` closes the connection.
#[cfg(feature = "ui")]
#[doc(hidden)]
pub fn request_named_endpoint<R: crate::terminal_ipc::named::Operation>(
    endpoint: crate::device::DeviceEndpoint,
    device_name: &str,
    request: R,
    within: std::time::Duration,
    cancel: &crate::process::CancellationToken,
    cannot: &str,
) -> Result<R::Reply, Unanswered> {
    let describe = |error| read_failure_from(Some(device_name), || None, error).to_string();
    if cancel.is_cancelled() {
        return Err(Unanswered::Unreached(describe(cancelled_connect())));
    }
    let socket = endpoint
        .existing_socket_path()
        .map_err(|error| Unanswered::Unreached(error.to_string()))?;
    let (mut client, _hang_up) = crate::control::ControlClient::connect_unless(&socket, cancel)
        .map_err(|error| Unanswered::Unreached(describe(error)))?;
    let authority = crate::agent_execution::Authority::from_environment();
    client
        .authenticate(authority)
        .map_err(|error| Unanswered::Unreached(describe(error)))?;
    if cancel.is_cancelled() {
        return Err(Unanswered::Unreached(describe(cancelled_connect())));
    }
    match client.request_named_unless(request, std::time::Instant::now() + within, cancel) {
        Ok(Some(reply)) => Ok(reply),
        Ok(None) => Err(Unanswered::Outdated(device_outdated(
            Some(device_name),
            cannot,
        ))),
        Err(crate::control::ControlError::Remote {
            code:
                crate::terminal_ipc::ProtocolErrorCode::InvalidRequest
                | crate::terminal_ipc::ProtocolErrorCode::PermissionDenied,
            message,
            ..
        }) => Err(Unanswered::Refused(message)),
        Err(error) => Err(Unanswered::Unreached(describe(error))),
    }
}

/// [`request_for_reader`] for an operation appended at protocol `since`. An
/// older daemon could not decode it, so it is not sent, and the error is
/// what `outdated` says for the device's name, or for none when the daemon
/// is this computer's.
#[cfg(feature = "ui")]
pub fn request_since(
    operation: Operation,
    since: u16,
    outdated: impl FnOnce(Option<&str>) -> String,
) -> Result<Reply, Unanswered> {
    let mut client = connect_described(
        crate::agent_execution::Authority::from_environment(),
        crate::control::daemon_autostart_disabled(),
        || crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string()),
        ready_client,
        reader_message,
    )
    .map_err(Unanswered::Unreached)?;
    if client.protocol() < since {
        return Err(Unanswered::Outdated(outdated(
            crate::device::selected().map(|device| device.name.as_str()),
        )));
    }
    client
        .device_operation(operation)
        .map_err(|error| match error {
            // What the operation itself returned: the daemon answers every
            // failure of a device operation it carried out so.
            crate::control::ControlError::Remote {
                code: crate::terminal_ipc::ProtocolErrorCode::InvalidRequest,
                message,
                ..
            } => Unanswered::Refused(message),
            error => Unanswered::Unreached(reader_message(error)),
        })
}

/// [`request`] for a caller that leaves its state as it was, and says so,
/// when the daemon was too busy to admit the operation.
#[cfg(feature = "ui")]
pub fn request_unless_busy(operation: Operation) -> Result<Reply, crate::control::RequestError> {
    let authority = crate::agent_execution::Authority::from_environment();
    let mut client = connect_described(
        authority,
        crate::control::daemon_autostart_disabled(),
        || crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string()),
        ready_client,
        crate::control::RequestError::before_send,
    )?;
    client
        .device_operation(operation)
        .map_err(crate::control::RequestError::from)
}

/// A User connection to the daemon, started if need be, on the connection
/// whose handshake proved it ready, together with its socket path.
fn ready_daemon() -> Result<crate::terminal::ReadyDaemon, ReadyError> {
    crate::terminal::connect_ready_daemon()
        .map_err(|error| ready_error(error, crate::device::is_remote()))
}

/// A User connection to the daemon, started if need be, on the connection
/// whose handshake proved it ready.
fn ready_client() -> Result<crate::control::ControlClient, ReadyError> {
    ready_daemon().map(|ready| ready.client)
}

/// [`ready_client`] for an action a person asked for, on the selected
/// device's explicit-action transport.
#[cfg(feature = "ui")]
fn ready_client_for_explicit_action() -> Result<crate::control::ControlClient, ReadyError> {
    crate::terminal::connect_ready_daemon_for_explicit_action()
        .map(|ready| ready.client)
        .map_err(|error| ready_error(error, crate::device::is_remote()))
}

/// A device's connection failure stays typed, so a caller can say which
/// side to update or that the connection was lost. This computer's own
/// daemon keeps its rebuild guidance.
fn ready_error(error: crate::terminal::HostedTerminalStartError, remote: bool) -> ReadyError {
    use crate::terminal::HostedTerminalStartError;
    match error {
        // Transparent, so a caller that only words the error sees the same.
        HostedTerminalStartError::Connect(error)
        | HostedTerminalStartError::HostProtocol(
            error @ crate::control::ControlError::DeviceIdentity(_),
        ) => ReadyError::Control(error),
        HostedTerminalStartError::HostIncompatible { actual } if remote => {
            ReadyError::Control(crate::control::ControlError::UnsupportedVersion { actual })
        }
        error if error.is_transport_loss() => ReadyError::Transport(error.to_string()),
        error => ReadyError::Other(error.to_string()),
    }
}

/// Why no ready connection was made. Keep the control error when a caller may
/// need to distinguish a device connection loss or say which side is older.
enum ReadyError {
    Control(crate::control::ControlError),
    Transport(String),
    Other(String),
}

impl From<String> for ReadyError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

#[cfg(any(feature = "ui", test, feature = "test-support"))]
fn reader_message(error: crate::control::ControlError) -> String {
    match error {
        crate::control::ControlError::Remote { message, .. } => message,
        error => error.to_string(),
    }
}

fn request_as(
    operation: Operation,
    authority: crate::agent_execution::Authority,
    no_start: bool,
    selected_socket: impl FnOnce() -> Result<PathBuf, String>,
    ready_client: impl FnOnce() -> Result<crate::control::ControlClient, ReadyError>,
) -> Result<Reply, String> {
    request_described(
        operation,
        authority,
        no_start,
        selected_socket,
        ready_client,
        |error| error.to_string(),
    )
}

fn request_described<E: From<String>>(
    operation: Operation,
    authority: crate::agent_execution::Authority,
    no_start: bool,
    selected_socket: impl FnOnce() -> Result<PathBuf, String>,
    ready_client: impl FnOnce() -> Result<crate::control::ControlClient, ReadyError>,
    mut describe: impl FnMut(crate::control::ControlError) -> E,
) -> Result<Reply, E> {
    connect_described(
        authority,
        no_start,
        selected_socket,
        ready_client,
        &mut describe,
    )?
    .device_operation(operation)
    .map_err(describe)
}

/// What a new chat at `place`, on the device this process works on,
/// offers before it starts, or `None` where the device is too old to say.
#[cfg(feature = "ui")]
pub fn draft_commands(
    place: crate::chat::draft_commands::Place,
) -> Result<Option<crate::chat::draft_commands::Offered>, String> {
    connect_described(
        crate::agent_execution::Authority::from_environment(),
        crate::control::daemon_autostart_disabled(),
        || crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string()),
        ready_client,
        reader_message,
    )?
    .draft_commands(place)
    .map_err(reader_message)
}

/// Binds a session's authority to `client` when the caller carries one.
/// A fresh daemon connection already acts for the user, and the daemon enforces
/// hosted-peer session authority on every non-open request, so an ordinary User
/// request skips the `Authenticate` round trip. Any present capability —
/// including an empty or invalid one — still authenticates before any
/// operation.
fn authenticate_if_scoped(
    client: &mut crate::control::ControlClient,
    authority: crate::agent_execution::Authority,
) -> Result<(), crate::control::ControlError> {
    if authority.token().is_some() {
        client.authenticate(authority)?;
    }
    Ok(())
}

/// [`authenticate_if_scoped`] using `deadline` for a bounded device read.
#[cfg(feature = "ui")]
fn authenticate_if_scoped_for_device_read(
    client: &mut crate::control::ControlClient,
    authority: crate::agent_execution::Authority,
    deadline: std::time::Instant,
) -> Result<(), crate::control::ControlError> {
    if authority.token().is_some() {
        client.authenticate_for_device_read(authority, deadline)?;
    }
    Ok(())
}

/// A connection to the selected daemon, authenticated when the caller carries a
/// session authority, for a caller that sends it several device operations in
/// turn.
fn connect_described<E: From<String>>(
    authority: crate::agent_execution::Authority,
    no_start: bool,
    selected_socket: impl FnOnce() -> Result<PathBuf, String>,
    ready_client: impl FnOnce() -> Result<crate::control::ControlClient, ReadyError>,
    mut describe: impl FnMut(crate::control::ControlError) -> E,
) -> Result<crate::control::ControlClient, E> {
    // A session's capability proves its lineage to the device as the
    // connection authenticates (`ControlClient::for_device`); the device then
    // admits only the path lookups a session needs, and refuses the rest.
    // Presence, including an empty/invalid capability, must never become User
    // startup or scope. Use the same captured authority after resolving a socket.
    let mut client = if authority.token().is_some() || no_start {
        crate::control::ControlClient::connect(&selected_socket()?).map_err(&mut describe)?
    } else {
        ready_client().map_err(|error| match error {
            ReadyError::Control(error) => describe(error),
            ReadyError::Transport(message) | ReadyError::Other(message) => E::from(message),
        })?
    };
    authenticate_if_scoped(&mut client, authority).map_err(describe)?;
    Ok(client)
}

/// Why a device operation failed: refused to the caller, or not carried out.
#[derive(Debug)]
pub(crate) enum Failure {
    /// This computer or the device refused it, for the reason given.
    Refused(String),
    /// The device's daemon speaks this other protocol.
    Incompatible(u16),
    Failed(String),
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

/// An authenticated connection to the selected daemon, together with the
/// socket path it connected to, for a caller that reuses the connection.
fn connect_described_with_socket<E: From<String>>(
    authority: crate::agent_execution::Authority,
    no_start: bool,
    selected_socket: impl FnOnce() -> Result<PathBuf, String>,
    ready_daemon: impl FnOnce() -> Result<crate::terminal::ReadyDaemon, ReadyError>,
    mut describe: impl FnMut(crate::control::ControlError) -> E,
) -> Result<(PathBuf, crate::control::ControlClient), E> {
    // A session's capability proves its lineage to the device as the
    // connection authenticates (`ControlClient::for_device`); the device then
    // admits only the path lookups a session needs, and refuses the rest.
    // Presence, including an empty/invalid capability, must never become User
    // startup or scope. Use the same captured authority after resolving a socket.
    let (socket, mut client) = if authority.token().is_some() || no_start {
        let socket = selected_socket()?;
        let client = crate::control::ControlClient::connect(&socket).map_err(&mut describe)?;
        (socket, client)
    } else {
        let ready = ready_daemon().map_err(|error| match error {
            ReadyError::Control(error) => describe(error),
            ReadyError::Transport(message) | ReadyError::Other(message) => E::from(message),
        })?;
        (ready.socket, ready.client)
    };
    authenticate_if_scoped(&mut client, authority).map_err(describe)?;
    Ok((socket, client))
}

/// [`request_with`] that tells a refusal from a failure to reach the device,
/// returning the authenticated client and socket path so the caller can reuse
/// the connection for its next request.
pub(crate) fn request_refusable_client(
    operation: Operation,
    authority: crate::agent_execution::Authority,
) -> Result<(Reply, PathBuf, crate::control::ControlClient), Failure> {
    let mut describe = refusable;
    let (socket, mut client) = connect_described_with_socket(
        authority,
        crate::control::daemon_autostart_disabled(),
        || crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string()),
        ready_daemon,
        &mut describe,
    )?;
    let reply = client.device_operation(operation).map_err(describe)?;
    Ok((reply, socket, client))
}

fn refusable(error: crate::control::ControlError) -> Failure {
    match error {
        crate::control::ControlError::DeviceIdentity(error) => Failure::Refused(error.to_string()),
        crate::control::ControlError::DeviceAccess(message)
        | crate::control::ControlError::Remote {
            code: crate::terminal_ipc::ProtocolErrorCode::PermissionDenied,
            message,
            ..
        } => Failure::Refused(message),
        crate::control::ControlError::UnsupportedVersion { actual } => {
            Failure::Incompatible(actual)
        }
        error => Failure::Failed(error.to_string()),
    }
}

#[cfg(test)]
mod no_start_entry_tests;
#[cfg(test)]
mod request_tests;

#[cfg(any(feature = "ui", feature = "host"))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountSnapshot {
    pub registry: crate::account::registry::Registry,
    pub homes: Option<crate::account::home::Homes>,
    #[serde(serialize_with = "crate::agent::for_older::known_keys")]
    pub system_homes: std::collections::BTreeMap<crate::agent::Provider, PathBuf>,
    pub entries: std::collections::BTreeMap<String, crate::account::cache::Entry>,
    /// Canonical cache keys must be resolved by this daemon, never the UI's filesystem.
    #[serde(default)]
    pub cache_keys: std::collections::BTreeMap<crate::account::AccountId, String>,
    #[serde(serialize_with = "crate::agent::for_older::known_keys")]
    pub catalogs: std::collections::BTreeMap<
        crate::agent::Provider,
        crate::account::cache::CatalogObservation,
    >,
    /// The list each account's own CLI gave, by cache key. An older device
    /// sends none, and its provider's list stands in.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub account_catalogs:
        std::collections::BTreeMap<String, crate::account::cache::CatalogObservation>,
    #[serde(serialize_with = "crate::agent::for_older::known_keys")]
    pub installed: std::collections::BTreeMap<crate::agent::Provider, bool>,
    /// Device accounts whose settings grant bypass for new Antigravity chats.
    /// An older device leaves this empty, so its unnamed drafts ask.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub antigravity_bypass_accounts: std::collections::BTreeSet<crate::account::AccountId>,
    /// This daemon enforces Antigravity review policy for saved conversations
    /// and terminal conversions.
    #[serde(default)]
    pub supports_antigravity_resume_policy: bool,
    /// What this computer's new agents start with, which a window of the
    /// device starts its agents with (#7755). An older daemon, or one that
    /// can't read its settings, sends none, and a window reads choices it
    /// can't make sense of as none rather than losing the device's accounts.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::new_agents::or_default"
    )]
    pub new_agents: Option<crate::new_agents::Defaults>,
    /// The harnesses whose every account needs signing in again, which a
    /// new agent doesn't start on while another harness can
    /// ([`crate::new_agents::signed_out`]).
    /// A harness this build doesn't know is left out.
    #[serde(
        default,
        skip_serializing_if = "std::collections::BTreeSet::is_empty",
        serialize_with = "crate::agent::for_older::known_entries",
        deserialize_with = "known_providers"
    )]
    pub signed_out: std::collections::BTreeSet<crate::agent::Provider>,
    /// The harnesses turned off in this computer's Settings, which it starts
    /// no new agent on.
    #[serde(
        default,
        skip_serializing_if = "std::collections::BTreeSet::is_empty",
        serialize_with = "crate::agent::for_older::known_entries",
        deserialize_with = "known_providers"
    )]
    pub turned_off: std::collections::BTreeSet<crate::agent::Provider>,
    /// The harnesses with an account last seen able to work, which a new
    /// agent prefers where no harness was chosen
    /// ([`crate::new_agents::Standing::Proven`]).
    #[serde(
        default,
        skip_serializing_if = "std::collections::BTreeSet::is_empty",
        serialize_with = "crate::agent::for_older::known_entries",
        deserialize_with = "known_providers"
    )]
    pub proven: std::collections::BTreeSet<crate::agent::Provider>,
}
#[cfg(any(feature = "ui", feature = "host"))]
fn known_providers<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<std::collections::BTreeSet<crate::agent::Provider>, D::Error> {
    use serde::Deserialize;
    let listed =
        Vec::<crate::new_agents::Lenient<crate::agent::Provider>>::deserialize(deserializer)?;
    Ok(listed
        .into_iter()
        .filter_map(|provider| provider.0)
        .collect())
}
#[cfg(feature = "host")]
fn antigravity_draft_bypass(account: &crate::account::Account) -> bool {
    use crate::agent::Provider;

    if account.provider != Provider::Antigravity {
        return false;
    }
    let mut recipe = crate::model::LaunchRecipe {
        program: Provider::Antigravity.executable().into(),
        arguments: Vec::new(),
        working_directory: PathBuf::new(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    account.bind_home(&mut recipe).is_ok() && crate::chat::antigravity_configured_bypass(&recipe)
}

/// Whether `account`'s last reading shows it can work: signed in, whether or
/// not it has usage left, or set up and answering without saying who is
/// signed in, as Codex does with a model provider of its own.
#[cfg(feature = "host")]
fn proven(account: &crate::account::Account, entry: &crate::account::cache::Entry) -> bool {
    use crate::account::UsageStatus;
    match entry.snapshot.status {
        UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited => true,
        UsageStatus::NeedsLogin => false,
        UsageStatus::Unavailable => {
            entry.identity.is_some() || account.resolved_home().is_some_and(|home| home.is_dir())
        }
    }
}

/// The harnesses among `accounts` that are signed out, and those shown able
/// to work, by each account's last reading.
#[cfg(feature = "host")]
fn logins(
    accounts: &[crate::account::Account],
    cache_keys: &std::collections::BTreeMap<crate::account::AccountId, String>,
    entries: &std::collections::BTreeMap<String, crate::account::cache::Entry>,
) -> (
    std::collections::BTreeSet<crate::agent::Provider>,
    std::collections::BTreeSet<crate::agent::Provider>,
) {
    let read = || {
        accounts.iter().map(move |account| {
            let entry = cache_keys
                .get(&account.id())
                .and_then(|key| entries.get(key));
            (account, entry)
        })
    };
    let signed_out = crate::new_agents::signed_out(
        read().map(|(account, entry)| (account.provider, entry.map(|entry| entry.snapshot.status))),
    );
    let proven = read()
        .filter(|(account, entry)| entry.is_some_and(|entry| proven(account, entry)))
        .map(|(account, _)| account.provider)
        .collect();
    (signed_out, proven)
}

/// Who can start an agent on this computer, as [`accounts`] tells the
/// others, for the daemon's own new agents.
#[cfg(feature = "host")]
pub fn computer(settings: &crate::settings::AppSettings) -> crate::new_agents::Computer {
    use crate::account::{cache::Cache, home::Homes, probe, registry::Store};
    let homes = Homes::installation();
    // Accounts that can't be read rule nothing out.
    let accounts = Store::installation()
        .and_then(|store| store.load().ok())
        .map(|registry| registry.accounts(homes.as_ref()))
        .unwrap_or_default();
    let cache_keys = accounts
        .iter()
        .filter_map(|account| account.cache_key().map(|key| (account.id(), key)))
        .collect();
    let entries = Cache::installation()
        .map(|cache| cache.load(crate::chat::now_ms().unwrap_or_default()))
        .unwrap_or_default();
    let (signed_out, proven) = logins(&accounts, &cache_keys, &entries);
    crate::new_agents::Computer {
        installed: probe::provider_installations(probe::current_search_path().as_deref()),
        turned_off: turned_off(settings),
        signed_out,
        proven,
    }
}

/// The harnesses `settings` turn off.
#[cfg(feature = "host")]
fn turned_off(
    settings: &crate::settings::AppSettings,
) -> std::collections::BTreeSet<crate::agent::Provider> {
    crate::agent::Provider::ALL
        .into_iter()
        .filter(|provider| !settings.uses_provider(*provider))
        .collect()
}

/// Keep the interrupted-removal sweep under admission. Permission previews
/// read settings only after the caller has released its admission guard.
#[cfg(feature = "host")]
pub fn accounts(release_admission: impl FnOnce()) -> Result<Reply, String> {
    use crate::account::{cache::Cache, home::Homes, probe, registry::Store};
    let homes = Homes::installation();
    let registry = match (Store::installation(), homes.as_ref()) {
        (Some(store), Some(homes)) => store.load_and_sweep(homes),
        (Some(store), None) => store.load(),
        _ => Ok(Default::default()),
    }
    .map_err(|error| error.to_string())?;
    let now = crate::chat::now_ms().unwrap_or_default();
    let cache = Cache::installation();
    let search_path = probe::current_search_path();
    let installed = probe::provider_installations(search_path.as_deref());
    let accounts = registry.accounts(homes.as_ref());
    let cache_keys = accounts
        .iter()
        .filter_map(|account| account.cache_key().map(|key| (account.id(), key)))
        .collect();
    let mut snapshot = AccountSnapshot {
        cache_keys,
        registry,
        homes,
        system_homes: crate::account::Account::PROVIDERS
            .into_iter()
            .filter_map(|provider| {
                crate::account::Account::system(provider)
                    .resolved_home()
                    .map(|home| (provider, home))
            })
            .collect(),
        entries: cache
            .as_ref()
            .map(|cache| cache.load(now))
            .unwrap_or_default(),
        catalogs: cache
            .as_ref()
            .map(|cache| cache.catalog_observations(now))
            .unwrap_or_default(),
        account_catalogs: cache
            .as_ref()
            .map(|cache| cache.account_catalogs(now))
            .unwrap_or_default(),
        installed,
        antigravity_bypass_accounts: Default::default(),
        supports_antigravity_resume_policy: true,
        new_agents: None,
        signed_out: Default::default(),
        turned_off: Default::default(),
        proven: Default::default(),
    };
    (snapshot.signed_out, snapshot.proven) =
        logins(&accounts, &snapshot.cache_keys, &snapshot.entries);
    release_admission();
    if let Some(settings) =
        crate::instance::settings_path().and_then(|path| crate::settings::load(path).ok())
    {
        snapshot.turned_off = turned_off(&settings);
        snapshot.new_agents = Some(crate::new_agents::Defaults::elsewhere(&settings));
    }
    snapshot.antigravity_bypass_accounts = accounts
        .iter()
        .filter(|account| antigravity_draft_bypass(account))
        .map(crate::account::Account::id)
        .collect();
    serde_json::to_value(snapshot)
        .map(Reply::Accounts)
        .map_err(|error| error.to_string())
}

/// Chooses the default account for `provider`, as
/// [`Operation::AccountDefault`] asks, under the daemon's shared admission.
#[cfg(feature = "host")]
pub fn account_default(
    expected_revision: u64,
    provider: crate::agent::Provider,
    selection: &crate::account::preferences::DefaultSelection,
) -> Result<Reply, crate::account::remote::LifecycleError> {
    let store = crate::account::registry::Store::installation()
        .ok_or("remote account registry is unavailable")?;
    let homes = crate::account::home::Homes::installation();
    let now = crate::chat::now_ms().unwrap_or_default();
    let cached = crate::account::cache::Cache::installation()
        .map(|cache| cache.load(now))
        .unwrap_or_default();
    let registry = crate::account::preferences::set_default(
        &store,
        homes.as_ref(),
        &cached,
        expected_revision,
        provider,
        selection,
    )?;
    Ok(registry_reply(registry)?)
}

/// Saves the account preferences `proposal` changes, as
/// [`Operation::AccountsUpdate`] asks, under the daemon's shared admission:
/// a held account list refuses at once rather than wait, retryably.
#[cfg(feature = "host")]
pub fn update_accounts(
    expected_revision: u64,
    proposal: serde_json::Value,
) -> Result<Reply, crate::account::remote::LifecycleError> {
    use crate::account::registry::{Registry, Store};
    let proposed: Registry = serde_json::from_value(proposal).map_err(|error| error.to_string())?;
    let store = Store::installation().ok_or("remote account registry is unavailable")?;
    update_accounts_in(&store, expected_revision, proposed)
}

#[cfg(feature = "host")]
fn update_accounts_in(
    store: &crate::account::registry::Store,
    expected_revision: u64,
    proposed: crate::account::registry::Registry,
) -> Result<Reply, crate::account::remote::LifecycleError> {
    use crate::account::registry::Registry;
    let (registry, result) = store.try_update(|current| {
        if current.revision() != expected_revision {
            return Err("accounts changed on the device; reload before saving".to_owned());
        }
        // This endpoint edits preferences. Credential-home ownership and
        // pending create/remove transactions cannot be replaced by a client.
        let strip_preferences = |registry: &Registry| -> Result<serde_json::Value, String> {
            let mut value = serde_json::to_value(registry).map_err(|error| error.to_string())?;
            let document = value.as_object_mut().ok_or("invalid account registry")?;
            for key in ["defaults", "project_defaults", "system_labels", "archived"] {
                document.remove(key);
            }
            for table in ["account", "antigravity_account"] {
                let Some(accounts) = document
                    .get_mut(table)
                    .and_then(serde_json::Value::as_array_mut)
                else {
                    continue;
                };
                for account in accounts {
                    if let Some(account) = account.as_object_mut() {
                        for key in ["label", "email", "organization"] {
                            account.remove(key);
                        }
                    }
                }
            }
            Ok(value)
        };
        if strip_preferences(current)? != strip_preferences(&proposed)? {
            return Err(
                "remote preference update cannot add, remove or redirect account homes".into(),
            );
        }
        *current = proposed;
        Ok(())
    })?;
    result.map_err(crate::account::remote::LifecycleError::Failed)?;
    Ok(registry_reply(registry)?)
}

#[cfg(feature = "host")]
fn registry_reply(registry: crate::account::registry::Registry) -> Result<Reply, String> {
    serde_json::to_value(registry)
        .map(Reply::AccountRegistry)
        .map_err(|error| error.to_string())
}
/// `account` as this device's own windows name it. A window of another
/// computer names the system login by the home it was told, which would hide
/// that a second record of the login disagrees about who it is.
#[cfg(feature = "host")]
fn own_account(account: crate::account::Account) -> crate::account::Account {
    let own = crate::account::Account::system(account.provider);
    if account.is_system() && account.resolved_home() == own.resolved_home() {
        own
    } else {
        account
    }
}

/// Prepares the check of `account` after what is known of a sign-in to it. A
/// Claude home's cached profile metadata belongs to the previous login and is
/// discarded; only a finished sign-in settles whose login it is.
#[cfg(feature = "host")]
pub fn prepare_check(
    account: &crate::account::Account,
    cache: Option<&crate::account::cache::Cache>,
    sign_in: crate::terminal_ipc::named::SignIn,
) -> Result<(), String> {
    use crate::terminal_ipc::named::SignIn;
    if sign_in == SignIn::Unknown || account.provider != crate::agent::Provider::Claude {
        return Ok(());
    }
    let Some((cache, key)) = cache.zip(account.cache_key()) else {
        return Ok(());
    };
    cache
        .invalidate_plan(&key)
        .map_err(|error| error.to_string())?;
    if sign_in == SignIn::Finished
        && let Err(error) = crate::account::probe::record_sign_in(account, cache)
    {
        tracing::debug!(%error, "cannot record the finished sign-in");
    }
    Ok(())
}

/// Probe a home's usage for a window that can't say whether a sign-in
/// finished.
#[cfg(feature = "host")]
fn probe_account(
    account: crate::account::Account,
    force: bool,
    login_changed: bool,
) -> Result<Reply, String> {
    use crate::terminal_ipc::named::SignIn;
    let account = own_account(account);
    let cache = crate::account::cache::Cache::installation();
    let sign_in = if login_changed {
        SignIn::Possible
    } else {
        SignIn::Unknown
    };
    prepare_check(&account, cache.as_ref(), sign_in)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let outcome = if force && login_changed {
        runtime.block_on(crate::account::probe::run_after_sign_in(account, cache))
    } else {
        runtime.block_on(crate::account::probe::run(account, cache, force))
    };
    serde_json::to_value(outcome)
        .map(Reply::AccountProbe)
        .map_err(|error| error.to_string())
}

#[cfg(feature = "host")]
fn account_login(account: crate::account::Account) -> Result<Reply, String> {
    use crate::account::{home::Homes, probe, registry::Store};
    use crate::agent::Provider;
    let homes = Homes::installation();
    let registry = Store::installation()
        .map(|store| store.load())
        .transpose()
        .map_err(|error| error.to_string())?
        .unwrap_or_default();
    let account = registry
        .all_accounts(homes.as_ref())
        .into_iter()
        .find(|registered| {
            registered.id() == account.id() && registered.resolved_home() == account.resolved_home()
        })
        .ok_or("account is not registered on this device")?;
    if account.provider == Provider::Omp {
        return Err("open an Omp terminal on this device and use /login".into());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let search_path = runtime.block_on(probe::search_path());
    let program = probe::find_executable(account.provider.executable(), search_path.as_deref())
        .ok_or_else(|| {
            format!(
                "{} is not installed on this device",
                account.provider.label()
            )
        })?;
    if account.provider == Provider::Antigravity && !account.is_system() {
        runtime.block_on(probe::require_antigravity_account_home(
            &program,
            search_path.as_deref(),
        ))?;
    }
    // The sign-in this device's own Accounts pane runs, so one made from
    // another device, such as Antigravity's on a headless machine, is the
    // same.
    let recipe =
        crate::account::remote::login_recipe_with_path(&account, program, search_path.as_deref())?;
    if account.provider == Provider::Claude
        && let (Some(cache), Some(key)) = (
            crate::account::cache::Cache::installation(),
            account.cache_key(),
        )
    {
        cache
            .invalidate_plan(&key)
            .map_err(|error| error.to_string())?;
    }
    Ok(Reply::Login(recipe))
}

#[cfg(feature = "host")]
#[doc(hidden)]
pub fn mutation_lock(path: PathBuf) -> std::sync::Arc<std::sync::Mutex<()>> {
    static LOCKS: std::sync::OnceLock<
        std::sync::Mutex<
            std::collections::BTreeMap<PathBuf, std::sync::Weak<std::sync::Mutex<()>>>,
        >,
    > = std::sync::OnceLock::new();
    let mut locks = LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    locks.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = locks.get(&path).and_then(|lock| lock.upgrade()) {
        return lock;
    }
    let lock = std::sync::Arc::new(std::sync::Mutex::new(()));
    locks.insert(path, std::sync::Arc::downgrade(&lock));
    lock
}

/// Orders what makes, lists and removes the worktrees of the main checkout
/// `root`. It is not the lock of that checkout's own files, whose status,
/// staging and commits must not wait minutes for another worktree's files.
#[cfg(feature = "host")]
fn worktrees_lock(root: &std::path::Path) -> std::sync::Arc<std::sync::Mutex<()>> {
    mutation_lock(root.join(".git/worktrees"))
}

/// Checks a worktree name the device creates or removes under `.worktrees`.
/// A device window applies it before asking, so it builds without `host`.
pub fn worktree_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > 80
        || name == "."
        || name == ".."
        || name.starts_with('-')
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || [b'-', b'_', b'.'].contains(&byte))
    {
        return Err(
            "worktree name must contain 1–80 letters, digits, dots, hyphens or underscores".into(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod wire_tests {
    use super::*;
    use crate::{
        account::{Account, AccountHome},
        agent::Provider,
    };

    fn roundtrip<T>(value: &T)
    where
        T: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let bytes = postcard::to_allocvec(value).expect("serialize binary device frame");
        let decoded: T = postcard::from_bytes(&bytes).expect("deserialize binary device frame");
        assert_eq!(&decoded, value);
        let json = serde_json::to_value(value).unwrap();
        assert_eq!(serde_json::from_value::<T>(json).unwrap(), *value);
    }

    #[test]
    fn image_parts_and_staging_replies_roundtrip_on_binary_and_json_wires() {
        let part = Operation::StageImagePart(image_upload::ImagePart {
            upload: uuid::Uuid::new_v4(),
            provider: Provider::Omp,
            name: "Screenshot · 2026.png".into(),
            total: 3 * 1024 * 1024,
            sha256: "a".repeat(64),
            offset: 1024 * 1024,
            bytes: vec![0, 1, 2, 255],
        });
        roundtrip(&part);
        roundtrip(&Reply::ImageStaging {
            received: 1024,
            attachment: None,
        });
        roundtrip(&Reply::ImageStaging {
            received: 4,
            attachment: Some(crate::chat::Attachment {
                path: "/device/chat-image-assets/image.png".into(),
                reference: Some(crate::chat::ImageReference {
                    id: uuid::Uuid::new_v4(),
                    number: 3,
                    device: uuid::Uuid::new_v4(),
                    name: "Screenshot · 2026.png".into(),
                    sha256: "b".repeat(64),
                    extension: "png".into(),
                }),
            }),
        });
        // One full part stays within the frame the device reads from a client.
        let mut full = postcard::to_allocvec(&Operation::StageImagePart(image_upload::ImagePart {
            upload: uuid::Uuid::new_v4(),
            provider: Provider::Codex,
            name: "n".repeat(256),
            total: u64::MAX,
            sha256: "c".repeat(64),
            offset: u64::MAX,
            bytes: vec![0; image_upload::PART_BYTES],
        }))
        .unwrap();
        full.extend_from_slice(&[0; 1024]);
        assert!(full.len() < crate::terminal::ipc::MAX_CLIENT_FRAME_BYTES);
    }

    #[test]
    fn published_save_outcomes_roundtrip_on_binary_and_json_wires() {
        roundtrip(&Reply::Saved);
        roundtrip(&Reply::SavedUnconfirmed {
            error: "directory sync failed".into(),
        });
    }

    #[test]
    fn worktree_removal_preserves_the_removal_only_wire_tag() {
        for (operation, tag) in [
            (
                GitOperation::RemoveWorktree {
                    name: "feature".into(),
                },
                3,
            ),
            (
                GitOperation::CloseAndRemoveWorktree {
                    name: "feature".into(),
                },
                10,
            ),
        ] {
            assert_eq!(postcard::to_allocvec(&operation).unwrap()[0], tag);
            roundtrip(&Operation::Git {
                root: "/project".into(),
                operation,
            });
        }
    }

    #[test]
    fn account_device_frames_roundtrip_postcard_and_keep_json_objects() {
        let json = serde_json::json!({
            "registry": {"revision": 3, "accounts": []},
            "identity": {"email": "fixture@example.invalid", "organization": null},
            "usage": [true, false, 0, -3, 0.125, {"status": "limited"}],
            "unicode": "plan · α", "empty": {}
        });
        for reply in [
            Reply::Accounts(json.clone()),
            Reply::AccountProbe(json.clone()),
            Reply::AccountRegistry(json.clone()),
            Reply::AccountLifecycle(json.clone()),
        ] {
            roundtrip(&reply);
            let diagnostic = serde_json::to_value(&reply).unwrap();
            assert!(
                diagnostic
                    .as_object()
                    .unwrap()
                    .values()
                    .all(serde_json::Value::is_object)
            );
        }
        for request in [
            Operation::AccountsRead,
            Operation::AccountsRefresh,
            Operation::AccountDefault {
                expected_revision: 3,
                provider: crate::agent::Provider::Claude,
                selection: crate::account::preferences::DefaultSelection::Automatic,
            },
            Operation::AccountDefault {
                expected_revision: 3,
                provider: crate::agent::Provider::Codex,
                selection: crate::account::preferences::DefaultSelection::Account(
                    "codex/system".parse().unwrap(),
                ),
            },
            Operation::AccountsCache {
                reports: json.clone(),
            },
            Operation::AccountsUpdate {
                expected_revision: 3,
                registry: json,
            },
        ] {
            roundtrip(&request);
        }
        let key = uuid::Uuid::new_v4();
        for home in [
            AccountHome::System,
            AccountHome::SystemAt {
                path: "/remote/system".into(),
            },
            AccountHome::Managed {
                key,
                path: "/remote/managed".into(),
            },
            AccountHome::Linked {
                key,
                path: "/remote/linked".into(),
            },
            AccountHome::Brokered {
                service: "fixture".into(),
                key: "fixture".into(),
            },
        ] {
            let account = Account {
                provider: Provider::Codex,
                home,
            };
            roundtrip(&Operation::AccountLogin {
                account: account.clone(),
            });
            roundtrip(&Operation::AccountProbe {
                account: account.clone(),
                force: true,
            });
            roundtrip(&Operation::AccountProbeAfterLogin { account });
        }
        use crate::account::remote::Operation as Lifecycle;
        for operation in [
            Lifecycle::Create {
                provider: Provider::Codex,
                copy_codex_config: true,
            },
            Lifecycle::Link {
                provider: Provider::Claude,
                key,
                path: "/remote/linked".into(),
            },
            Lifecycle::Register {
                provider: Provider::Codex,
                key,
            },
            Lifecycle::Abandon {
                provider: Provider::Codex,
                key,
            },
            Lifecycle::Remove {
                id: Account::system(Provider::Codex).id(),
            },
        ] {
            roundtrip(&Operation::AccountLifecycle { operation });
        }
        roundtrip(&Reply::Login(crate::model::LaunchRecipe {
            program: "/remote/bin/codex".into(),
            arguments: vec!["login".into(), "--device-auth".into()],
            working_directory: "/remote".into(),
            environment: [("CODEX_HOME".into(), "/remote/managed".into())].into(),
            unset_environment: ["OPENAI_API_KEY".into()].into(),
        }));
    }
}

#[cfg(test)]
mod navigation_contract_tests {
    use super::*;
    #[test]
    fn nul_worktree_metadata_preserves_paths_and_flags() {
        let rows = parse_navigation(b"worktree /repo with\nnewline\0HEAD 0000000000000000000000000000000000000000\0branch refs/heads/main\0\0worktree /linked\0detached\0locked reason with spaces\0prunable missing directory\0\0").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].path, PathBuf::from("/repo with\nnewline"));
        assert_eq!(rows[0].branch.as_deref(), Some("refs/heads/main"));
        assert!(rows[1].detached && rows[1].locked);
        assert_eq!(rows[1].lock_reason.as_deref(), Some("reason with spaces"));
        assert!(parse_navigation(b"branch refs/heads/main\0").is_err());
        assert!(parse_navigation(b"worktree relative\0\0").is_err());
    }
    #[test]
    fn navigation_round_trips_on_binary_wire() {
        let operation = Operation::ProjectNavigation {
            repository: "/repo/.git".into(),
            kind: crate::model::ProjectKind::Git,
        };
        let encoded = postcard::to_allocvec(&operation).unwrap();
        assert_eq!(
            postcard::from_bytes::<Operation>(&encoded).unwrap(),
            operation
        );
        let reply = Reply::ProjectNavigation(Navigation {
            repository: "/repo/.git".into(),
            worktrees: vec![NavigationWorktree {
                path: "/repo".into(),
                ..Default::default()
            }],
        });
        let encoded = postcard::to_allocvec(&reply).unwrap();
        assert_eq!(postcard::from_bytes::<Reply>(&encoded).unwrap(), reply);
    }
    #[cfg(feature = "host")]
    #[test]
    fn unborn_git_and_folder_navigation_are_resolved_on_daemon() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        assert!(
            std::process::Command::new("git")
                .arg("init")
                .arg("--initial-branch=main")
                .arg(&repo)
                .status()
                .unwrap()
                .success()
        );
        let result = navigation(repo.join(".git"), crate::model::ProjectKind::Git).unwrap();
        assert_eq!(result.worktrees.len(), 1);
        assert_eq!(result.worktrees[0].path, repo.canonicalize().unwrap());
        assert_eq!(
            result.worktrees[0].branch.as_deref(),
            Some("refs/heads/main")
        );
        let result = navigation(root.path().into(), crate::model::ProjectKind::Folder).unwrap();
        assert_eq!(
            result.worktrees[0].path,
            root.path().canonicalize().unwrap()
        );
        assert!(result.is_folder());

        // Asked as a folder, one with a repository of its own answers with it
        // for as long as it has it, and a Git directory always with itself.
        let folder = repo.canonicalize().unwrap();
        let ask = || navigation(repo.clone(), crate::model::ProjectKind::Folder).unwrap();
        assert!(ask().is_of_checkout(&folder));
        let metadata = folder.join(".git");
        let result = navigation(metadata.clone(), crate::model::ProjectKind::Folder).unwrap();
        assert_eq!(result.repository, metadata);
        assert!(!result.is_folder());
        std::fs::remove_dir_all(metadata).unwrap();
        assert!(ask().is_folder());
    }
}
