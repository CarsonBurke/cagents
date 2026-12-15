//! Filesystem and Git operations executed by the selected daemon, rather than
//! interpreting a remote path on the computer displaying the window.
#[cfg(feature = "host")]
use crate::worktree_cleanup::WORKTREE_CHANGED;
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
pub mod file_upload;
pub mod image_upload;
pub mod stored_image;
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
        None => "This computer's cagents service is older than this window. Restart cagents \
                 and recreate the worktree again, or make it on a new branch below."
            .to_owned(),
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
        environment: std::collections::BTreeMap<
            crate::agent::Provider,
            std::collections::BTreeMap<String, String>,
        >,
    },
    Accounts(#[serde(with = "wire_json")] serde_json::Value),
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
    pub prunable_reason: Option<String>,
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
    if kind == crate::model::ProjectKind::Folder {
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
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    let mut worktrees = parse_navigation(&output.stdout)?;
    if let Some(primary) = worktrees.first_mut().filter(|row| !row.bare)
        && let Some(root) =
            crate::project_location::primary_git_checkout(&directory, &repository, &cancellation)
    {
        primary.path = root;
    }
    Ok(Navigation {
        repository,
        worktrees,
    })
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
    if bytes.len() as u64 > MAX_TEXT_BYTES {
        return Err(ReadRefusal::TooLarge.message().into());
    }
    if bytes.contains(&0) {
        return Err(ReadRefusal::Binary.message().into());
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
    use crate::process::{CancellationToken, ProcessExecutor, SystemProcessExecutor};
    let root = std::fs::canonicalize(root).map_err(|error| error.to_string())?;
    let lock = mutation_lock(root.clone());
    let _guard = lock.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut command = git_command(&root);
    command.stdout_limit = MAX_TEXT_BYTES as usize;
    let staging = matches!(&operation, GitOperation::Stage { .. });
    let mut created = None;
    command = match operation {
        GitOperation::Status => command.args(["status", "--short", "--branch"]),
        GitOperation::Worktrees => command.args(["worktree", "list"]),
        GitOperation::CreateWorktree { name, branch } => {
            create_worktree_command(command, &name, &branch, None)?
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
            if actual != repository {
                return Err("The checkout no longer belongs to the selected repository.".into());
            }
            created = Some(
                root.join(crate::settings::DEFAULT_MANAGED_WORKTREE_DIRECTORY)
                    .join(&name),
            );
            create_worktree_command(command, &name, &branch, Some(&base))?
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
            if actual != repository {
                return Err("The checkout no longer belongs to the selected repository.".into());
            }
            let command = recreate_worktree_command(command, &service, &repository, &path, branch)?;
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
            let command = command.args(["diff", "--no-ext-diff", "--no-textconv"]);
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
    let output = SystemProcessExecutor
        .execute(&command, &CancellationToken::new())
        .map_err(|error| error.to_string())?;
    if !output.success {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    if let Some(path) = created {
        return Ok(Reply::WorktreeCreated { path });
    }
    String::from_utf8(output.stdout)
        .map(Reply::Text)
        .map_err(|_| "Git output is not UTF-8".into())
}
#[cfg(feature = "host")]
fn create_worktree_command(
    command: crate::process::CommandSpec,
    name: &str,
    branch: &str,
    base: Option<&str>,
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
    let mut command = command.args(["worktree", "add"]);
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
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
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
            "Git keeps a locked record of a worktree at {path}. Unlock it with `git worktree \
             unlock {path}`, then recreate it again.",
            path = path.display()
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
    // The worktree's own missing record goes first, so the add needs no
    // --force, which would also pass over Git's own checks of the branch,
    // such as another worktree rebasing it. Without --force, Git keeps a
    // folder that has appeared there since.
    if replaces_missing {
        let mut remove = command.clone().args(["worktree", "remove", "--"]).arg(path);
        remove.stdout_limit = MAX_TEXT_BYTES as usize;
        let output = SystemProcessExecutor
            .execute(&remove, &CancellationToken::new())
            .map_err(|error| error.to_string())?;
        if !output.success {
            return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
        }
    }
    Ok(command
        .args(["worktree", "add", "--"])
        .arg(path)
        .arg(branch))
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
    use crate::process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor};
    let mut check = CommandSpec::new("git")
        .cwd(root)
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
    use crate::process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor};
    let mut find = CommandSpec::new("git")
        .cwd(root)
        .args(["show-ref", "--hash", "--verify", "--"])
        .arg(format!("refs/heads/{branch}"));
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
const DEVICE_GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

#[cfg(feature = "host")]
fn git_command(root: &std::path::Path) -> crate::process::CommandSpec {
    crate::process::CommandSpec::new("git")
        .cwd(root)
        .args(["--no-pager", "-c", "color.ui=false"])
        .timeout(DEVICE_GIT_TIMEOUT)
}

#[cfg(feature = "host")]
fn remove_worktree_command(
    root: &std::path::Path,
    destination: &std::path::Path,
) -> crate::process::CommandSpec {
    // Git checks again before removing the checkout. Count files created
    // after our own check even when the repository hides untracked files.
    git_command(root)
        .args([
            "-c",
            "status.showUntrackedFiles=all",
            "worktree",
            "remove",
            "--",
        ])
        .arg(destination)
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
/// untracked files it would then delete, while this counts every one.
#[cfg(feature = "host")]
fn check_removable_worktree(
    root: &std::path::Path,
    destination: &std::path::Path,
) -> Result<Option<String>, String> {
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
    // Git refuses a worktree with a checked-out submodule, one whose
    // directory holds a `.git`; a submodule never checked out there is
    // removed like any directory. Only a gitlink can hold one: every other
    // index entry is a file.
    let index = service
        .index_paths(destination, &cancellation)
        .map_err(|error| error.to_string())?;
    if index.gitlinks
        && index.paths.iter().any(|path| {
            // A tracked symlink is a file entry, even when it points at
            // a directory holding a `.git`.
            let entry = destination.join(path.as_os_str());
            std::fs::symlink_metadata(&entry).is_ok_and(|metadata| metadata.is_dir())
                && entry.join(".git").exists()
        })
    {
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
    Ok(if record.detached {
        record.head_oid.clone()
    } else {
        None
    })
}

/// The checkout and administrative directory inspected before any session
/// was closed. Their descriptors keep either inode from being reused.
#[cfg(feature = "host")]
pub struct PreparedWorktreeRemoval {
    root: PathBuf,
    checkout: crate::fs_safety::Root,
    admin: crate::fs_safety::Root,
}

#[cfg(feature = "host")]
impl PreparedWorktreeRemoval {
    /// Identifies the worktree the user confirmed removing. Anything but a
    /// worktree directory at its path, or at its project's, refuses with
    /// [`WORKTREE_CHANGED`]: what is there now was never confirmed.
    pub fn prepare(root: PathBuf, name: &str) -> Result<Self, String> {
        let root = root.canonicalize().map_err(worktree_path_error)?;
        let path = managed_worktree_path(&root, name)?;
        let lock = mutation_lock(root.clone());
        let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        // Its own refusal, carrying no OS error, names a symbolic link.
        crate::secure_file::reject_symlink_components(&path).map_err(|error| {
            if error.raw_os_error().is_none() {
                WORKTREE_CHANGED.to_owned()
            } else {
                worktree_path_error(error)
            }
        })?;
        let checkout = crate::fs_safety::Root::open(&path).map_err(worktree_path_error)?;
        let admin = crate::fs_safety::Root::open(&worktree_admin_dir(&path)?)
            .map_err(worktree_path_error)?;
        let removal = Self {
            root,
            checkout,
            admin,
        };
        removal.ensure_current()?;
        Ok(removal)
    }

    pub fn checkout(&self) -> &crate::fs_safety::Root {
        &self.checkout
    }

    /// Check the content after the daemon reserves the checkout and before
    /// it closes any sessions.
    pub fn ensure_removable(&self) -> Result<(), String> {
        let lock = mutation_lock(self.root.clone());
        let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        let result = check_removable_worktree(&self.root, self.checkout.path());
        self.ensure_current()?;
        result.map(|_| ())
    }

    /// Cheap identity check before acting on a captured session.
    pub fn ensure_directories_current(&self) -> Result<(), String> {
        if self.admin.is_current() && self.checkout.is_current() {
            return Ok(());
        }
        Err(WORKTREE_CHANGED.into())
    }

    fn ensure_current(&self) -> Result<(), String> {
        self.ensure_directories_current()?;
        if worktree_admin_dir(self.checkout.path())? == self.admin.path() {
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
        use crate::process::{CancellationToken, ProcessExecutor, SystemProcessExecutor};
        let path = self.checkout.path();
        // Worktree creation and deletion address the main checkout. Source
        // control writes, including detached commits, address the linked one.
        let root_lock = mutation_lock(self.root.clone());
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
            .and_then(|head| check_removable_worktree(&self.root, path).map(|tip| (head, tip)));
        if prepared.is_err() {
            self.ensure_current()?;
        }
        let (mut head, detached_head) = prepared?;
        let time_left = || deadline.saturating_duration_since(std::time::Instant::now());
        let too_late = "The worktree removal took too long to start. Retry to remove it.";
        let run = |command: crate::process::CommandSpec| {
            SystemProcessExecutor
                .execute(&command, &cancellation)
                .and_then(|output| output.require_success(&command.program))
                .map_err(|error| error.reported_detail())
        };
        if let Some(oid) = detached_head {
            self.ensure_current()?;
            head.check()?;
            let budget = time_left().saturating_sub(DEVICE_GIT_TIMEOUT);
            if budget.is_zero() {
                return Err(too_late.into());
            }
            service.preserve_detached_removal_head(
                &self.root,
                &oid,
                budget.min(DEVICE_GIT_TIMEOUT),
                &cancellation,
            )?;
        }
        check_occupancy()?;
        self.ensure_current()?;
        head.check()?;
        let records = service
            .list_worktrees(&self.root, &cancellation)
            .map_err(|error| error.to_string())?;
        crate::repository::refuse_nested_worktrees(path, &records)?;
        let command = remove_worktree_command(&self.root, path);
        // Git will remove by path. Recheck after reading its registrations,
        // which can still point to the same admin dir after a checkout swap.
        self.ensure_directories_current()?;
        if time_left() < DEVICE_GIT_TIMEOUT {
            return Err(too_late.into());
        }
        let output = run(command)?;
        head.retired_with_directory();
        String::from_utf8(output.stdout)
            .map(Reply::Text)
            .map_err(|_| "Git output is not UTF-8".into())
    }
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
        return Err(String::from_utf8_lossy(&indexed.stderr).into_owned());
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
mod tests {
    use super::*;
    use std::path::Path;

    /// Postcard numbers an enum's variants by position, so the CLI, a window
    /// and a daemon of one protocol version agree on a variant only while
    /// every build has every variant in the same place.
    #[test]
    fn a_repository_request_keeps_its_appended_wire_tag() {
        assert_eq!(
            postcard::to_allocvec(&Operation::Repository(String::new())).unwrap(),
            [20, 0]
        );
    }

    /// A device that asks another's daemon to prove a terminal gone depends on
    /// both ends numbering the appended variants alike, and on the question and
    /// its answer surviving the wire whole.
    #[test]
    fn a_terminal_close_proof_keeps_its_appended_wire_tags_and_round_trips() {
        use crate::{
            close_proof::{CloseProofReply, CloseProofRequest, KeptPane},
            model::{LaunchRecipe, TerminalContinuity, TerminalExit, TerminalId, TerminalSession},
            workspace_model::removal::TerminalCleanupAuthority,
        };
        let request = CloseProofRequest {
            session: TerminalSession {
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                id: TerminalId::new(),
                launch: LaunchRecipe::shell(PathBuf::from("/")).unwrap(),
                transcript_path: None,
                resume_hint: None,
                continuity: TerminalContinuity::Exited {
                    last_exit: TerminalExit {
                        code: Some(0),
                        signal: None,
                        occurred_at_unix_ms: 1,
                    },
                },
            },
            leave: Vec::new(),
            authority: TerminalCleanupAuthority::Local,
        };
        let operation = Operation::CloseTerminalProof(Box::new(request));
        let encoded = postcard::to_allocvec(&operation).unwrap();
        assert_eq!(encoded[0], 24, "after StageImagePart");
        assert_eq!(
            postcard::from_bytes::<Operation>(&encoded).unwrap(),
            operation
        );
        let staging = Reply::ImageStaging {
            received: 0,
            attachment: None,
        };
        let reply = Reply::TerminalCloseProof(CloseProofReply::Kept(KeptPane::from("kept")));
        let encoded_reply = postcard::to_allocvec(&reply).unwrap();
        assert_eq!(
            encoded_reply[0],
            postcard::to_allocvec(&staging).unwrap()[0] + 1,
            "after ImageStaging"
        );
        assert_eq!(
            postcard::from_bytes::<Reply>(&encoded_reply).unwrap(),
            reply
        );
    }

    /// A project chooser shows folders, and a link to one is a folder too.
    #[test]
    fn listing_counts_a_link_to_a_folder_as_a_folder() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("code")).unwrap();
        std::fs::write(root.path().join("notes"), "").unwrap();
        std::os::unix::fs::symlink(root.path().join("code"), root.path().join("linked")).unwrap();
        std::os::unix::fs::symlink(root.path().join("notes"), root.path().join("note-link"))
            .unwrap();
        std::os::unix::fs::symlink(root.path().join("gone"), root.path().join("dangling")).unwrap();
        let Reply::Directory { entries, .. } = execute(Operation::List {
            path: root.path().to_owned(),
        })
        .unwrap() else {
            panic!("a listing replies with a directory");
        };
        let kind = |name: &str| {
            let entry = entries.iter().find(|entry| entry.name == name).unwrap();
            (entry.directory, entry.symlink)
        };
        assert_eq!(kind("code"), (true, false));
        assert_eq!(kind("linked"), (true, true));
        assert_eq!(kind("notes"), (false, false));
        assert_eq!(kind("note-link"), (false, true));
        assert_eq!(kind("dangling"), (false, true));
    }

    /// One name the reply can't spell leaves that entry out, not the folder.
    #[test]
    fn listing_leaves_out_a_name_that_is_not_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("readable"), "").unwrap();
        std::fs::write(
            root.path().join(std::ffi::OsStr::from_bytes(b"latin-\xe9")),
            "",
        )
        .unwrap();
        let Reply::Directory { entries, .. } = execute(Operation::List {
            path: root.path().to_owned(),
        })
        .unwrap() else {
            panic!("a listing replies with a directory");
        };
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            ["readable"]
        );
    }

    /// A folder larger than one page is read whole, in name order, a page
    /// after the last name at a time.
    #[test]
    fn a_large_folder_is_listed_a_page_at_a_time() {
        let root = tempfile::tempdir().unwrap();
        // Past twice a page, so the device also trims its buffer mid-read.
        let count = 2 * LIST_PAGE_ENTRIES + 5;
        for index in 0..count {
            std::fs::write(root.path().join(format!("{index:05}")), "").unwrap();
        }
        std::fs::create_dir(root.path().join("zz-folder")).unwrap();
        let mut names = Vec::new();
        let mut after = None;
        let mut pages = 0;
        loop {
            let Reply::DirectoryPage { entries, more, .. } = execute(Operation::ListPage {
                path: root.path().to_owned(),
                after: after.clone(),
            })
            .unwrap() else {
                panic!("a page replies with a directory page");
            };
            pages += 1;
            assert!(entries.len() <= LIST_PAGE_ENTRIES);
            after = entries.last().map(|entry| entry.name.clone());
            names.extend(entries);
            if !more {
                break;
            }
        }
        assert_eq!(pages, 3);
        assert_eq!(names.len(), count + 1);
        assert!(names.windows(2).all(|pair| pair[0].name < pair[1].name));
        assert!(names.last().is_some_and(|entry| entry.directory));
    }

    /// Another window saving the account list refuses a preference change,
    /// such as a rename, at once, in its own words and
    /// retryably; the same change is saved once the list is free.
    #[test]
    fn a_held_account_list_refuses_a_preference_change_retryably_and_changes_nothing() {
        use crate::account::{
            Account,
            registry::Store,
            remote::{LifecycleError, ListHeld},
        };
        let system = Account::system(crate::agent::Provider::Claude);
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path());
        let (current, ()) = store
            .update(|registry| registry.set_label(&system, Some("Home".into())))
            .unwrap();
        let file = directory.path().join("accounts.toml");
        let before = std::fs::read(&file).unwrap();
        let mut proposed = current.clone();
        proposed.set_label(&system, Some("Work".into()));
        let held = store.lock().unwrap();
        assert_eq!(
            update_accounts_in(&store, current.revision(), proposed.clone()).unwrap_err(),
            LifecycleError::ListHeld(ListHeld::Registry)
        );
        assert_eq!(std::fs::read(&file).unwrap(), before);
        drop(held);
        let Reply::AccountRegistry(saved) =
            update_accounts_in(&store, current.revision(), proposed).unwrap()
        else {
            panic!("a preference change replies with the registry");
        };
        let saved: crate::account::registry::Registry = serde_json::from_value(saved).unwrap();
        assert_eq!(saved.label(&system), Some("Work"));
    }
    #[test]
    fn remote_antigravity_preferences_cannot_redirect_a_home() {
        use crate::account::{Account, registry::Store};
        use crate::agent::Provider;

        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path());
        let provider = Provider::Antigravity;
        let key = uuid::Uuid::new_v4();
        let home = directory.path().join("linked");
        let account = Account::linked(provider, key, home.clone());
        let (current, _) = store
            .update(|registry| registry.link(provider, key, home, None, None, 0))
            .unwrap();
        let mut next = current.clone();
        next.set_label(&account, Some("Work".into()));
        let Reply::AccountRegistry(saved) =
            update_accounts_in(&store, current.revision(), next).unwrap()
        else {
            panic!("expected the updated account registry");
        };
        let current: crate::account::registry::Registry =
            serde_json::from_value(saved.clone()).unwrap();
        assert_eq!(current.label(&account), Some("Work"));
        let mut forged = saved;
        forged["antigravity_account"][0]["linked_home"] = serde_json::json!("/other/home");
        let forged = serde_json::from_value(forged).unwrap();
        assert!(update_accounts_in(&store, current.revision(), forged).is_err());
    }

    #[test]
    fn image_asset_sizes_only_use_receipts_on_this_backend() {
        crate::chat::attachment_assets::with_test_image(|image| {
            let size = std::fs::metadata(&image.path).unwrap().len();
            let reference = image.reference.unwrap();
            let mut missing = reference.clone();
            missing.id = uuid::Uuid::new_v4();
            let mut foreign = reference.clone();
            foreign.device = uuid::Uuid::new_v4();
            let request = Operation::ImageAssetSizes(vec![missing, reference.clone(), foreign]);
            let encoded = postcard::to_allocvec(&request).unwrap();
            let request = postcard::from_bytes(&encoded).unwrap();
            let reply = execute(request).unwrap();
            assert_eq!(reply, Reply::ImageAssetSizes(vec![None, Some(size), None]));
            let encoded = postcard::to_allocvec(&reply).unwrap();
            assert_eq!(postcard::from_bytes::<Reply>(&encoded).unwrap(), reply);
        });
    }

    #[test]
    fn image_asset_operation_reads_backend_receipts_and_refuses_foreign_or_missing_identity() {
        crate::chat::attachment_assets::with_test_image(|backend| {
            let reference = backend.reference.as_ref().unwrap();
            let expected = std::fs::read(&backend.path).unwrap();
            assert_eq!(
                execute(Operation::ReadImageAsset {
                    reference: reference.clone()
                })
                .unwrap(),
                Reply::Image(expected)
            );
            let mut missing = reference.clone();
            missing.id = uuid::Uuid::new_v4();
            assert!(
                execute(Operation::ReadImageAsset { reference: missing })
                    .unwrap_err()
                    .contains("unavailable")
            );
            crate::chat::attachment_assets::with_test_image(|other| {
                assert_ne!(reference.device, other.reference.as_ref().unwrap().device);
                assert!(
                    execute(Operation::ReadImageAsset {
                        reference: reference.clone()
                    })
                    .unwrap_err()
                    .contains("another device")
                );
            });
            let operation = Operation::ReadImageAsset {
                reference: reference.clone(),
            };
            let encoded = postcard::to_allocvec(&operation).unwrap();
            assert_eq!(
                encoded[0], 17,
                "new operation appends after ReadImage's existing tag16"
            );
            assert_eq!(
                postcard::from_bytes::<Operation>(&encoded).unwrap(),
                operation
            );
            assert_eq!(
                postcard::to_allocvec(&Operation::ReadImage {
                    root: "/backend".into(),
                    path: "image.png".into()
                })
                .unwrap()[0],
                16
            );
            let envelope = crate::terminal::ipc::ServerEnvelope {
                version: crate::terminal::ipc::PROTOCOL_VERSION,
                request_id: Some(u64::MAX),
                proof: crate::model::HostSessionProof {
                    host_session_id: crate::model::HostSessionId::new(
                        uuid::Uuid::new_v4().to_string(),
                    ),
                    boot_id: crate::model::BootId::new(uuid::Uuid::new_v4().to_string()),
                    host_incarnation: crate::model::HostIncarnation::new(
                        uuid::Uuid::new_v4().to_string(),
                    ),
                },
                message: crate::terminal::ipc::ServerMessage::Response {
                    response: crate::terminal::ipc::ServerResponse::DeviceOperation {
                        reply: Reply::Image(vec![0; MAX_DEVICE_IMAGE_BYTES]),
                    },
                },
            };
            let mut frame = Vec::new();
            crate::terminal::ipc::write_frame(&mut frame, &envelope).unwrap();
            assert!(frame.len() <= crate::terminal::ipc::MAX_FRAME_BYTES);
            assert_eq!(
                crate::terminal::ipc::read_frame::<crate::terminal::ipc::ServerEnvelope>(
                    &mut std::io::Cursor::new(frame)
                )
                .unwrap()
                .unwrap(),
                envelope
            );
        });
    }

    #[test]
    fn image_read_returns_literal_binary_files_on_the_selected_device() {
        let device = tempfile::tempdir().unwrap();
        let path = PathBuf::from(".worktrees/review/docs/tree-fixture-dark-expanded.png");
        std::fs::create_dir_all(device.path().join(path.parent().unwrap())).unwrap();
        let expected = b"\x89PNG\0device bytes";
        std::fs::write(device.path().join(&path), expected).unwrap();
        for path in [path.clone(), device.path().join(&path)] {
            assert_eq!(
                execute(Operation::ReadImage {
                    root: device.path().into(),
                    path
                })
                .unwrap(),
                Reply::Image(expected.to_vec())
            );
        }
        for path in [
            PathBuf::from(".worktrees/review/docs/tree-fixture-dark-{collapsed,expanded}.png"),
            PathBuf::from(".worktrees/review/docs/tree-real-*.png"),
            PathBuf::from(".worktrees/review/docs/missing.png"),
        ] {
            assert!(
                execute(Operation::ReadImage {
                    root: device.path().into(),
                    path
                })
                .is_err()
            );
        }
    }

    #[test]
    fn image_read_preserves_explicit_paths_and_rejects_special_files_and_oversize() {
        use std::os::unix::fs::symlink;
        let device = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.png"), b"outside").unwrap();
        symlink(outside.path(), device.path().join("linked")).unwrap();
        assert_eq!(
            read_image_file(device.path(), Path::new("linked/secret.png"), 32).unwrap(),
            b"outside"
        );
        assert_eq!(
            read_image_file(device.path(), &outside.path().join("secret.png"), 32).unwrap(),
            b"outside"
        );
        assert!(read_image_file(device.path(), Path::new("."), 32).is_err());
        let fifo = device.path().join("pipe.png");
        let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let (sender, receiver) = std::sync::mpsc::channel();
        let root = device.path().to_path_buf();
        let task = std::thread::spawn(move || {
            sender
                .send(read_image_file(&root, Path::new("pipe.png"), 32))
                .unwrap();
        });
        assert!(
            receiver
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap()
                .is_err()
        );
        task.join().unwrap();
        std::fs::write(device.path().join("image.png"), vec![0; 32]).unwrap();
        assert_eq!(
            read_image_file(device.path(), Path::new("image.png"), 32)
                .unwrap()
                .len(),
            32
        );
        std::fs::write(device.path().join("image.png"), vec![0; 33]).unwrap();
        assert!(
            read_image_file(device.path(), Path::new("image.png"), 32)
                .unwrap_err()
                .contains("limit")
        );
        std::fs::File::create(device.path().join("large.png"))
            .unwrap()
            .set_len(MAX_DEVICE_IMAGE_BYTES as u64 + 1)
            .unwrap();
        assert!(
            execute(Operation::ReadImage {
                root: device.path().into(),
                path: "large.png".into()
            })
            .unwrap_err()
            .contains("limit")
        );
    }

    #[test]
    fn image_read_preserves_kernel_parent_components_in_symlink_paths() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("selected");
        let actual = directory.path().join("actual");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(actual.join("nested")).unwrap();
        std::fs::write(cwd.join("image.png"), b"wrong image").unwrap();
        std::fs::write(actual.join("image.png"), b"correct image").unwrap();
        symlink(actual.join("nested"), cwd.join("link")).unwrap();
        assert_eq!(
            read_image_file(&cwd, Path::new("link/../image.png"), 32).unwrap(),
            b"correct image"
        );
        assert_eq!(
            read_image_file(&cwd, Path::new("../actual/image.png"), 32).unwrap(),
            b"correct image"
        );
    }

    /// A transcript's images are checked together, each resolved as reading
    /// it would be, without opening any of them.
    #[test]
    fn image_stamps_identify_each_regular_file_without_reading_it() {
        let device = tempfile::tempdir().unwrap();
        std::fs::write(device.path().join("mockup.png"), b"first").unwrap();
        std::fs::create_dir(device.path().join("folder")).unwrap();
        let fifo = device.path().join("pipe.png");
        let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let stamps = |root: &Path, paths: Vec<PathBuf>| match execute(Operation::ImageStamps {
            root: root.into(),
            paths,
        }) {
            Ok(Reply::ImageStamps(stamps)) => stamps,
            reply => panic!("unexpected reply {reply:?}"),
        };
        let asked = vec![
            "mockup.png".into(),
            device.path().join("mockup.png"),
            "missing.png".into(),
            "folder".into(),
            "pipe.png".into(),
        ];
        let first = stamps(device.path(), asked.clone());
        let stamp = first[0].expect("a regular file has a stamp");
        assert_eq!(stamp.len, 5);
        assert!(stamp.modified.is_some());
        assert_eq!(first, vec![Some(stamp), Some(stamp), None, None, None]);
        // A relative name has nothing to resolve against without a root.
        assert_eq!(
            stamps(Path::new("relative"), vec!["mockup.png".into()]),
            vec![None]
        );

        std::fs::write(device.path().join("mockup.png"), b"rewritten").unwrap();
        assert_ne!(stamps(device.path(), asked)[0], Some(stamp));

        assert!(
            execute(Operation::ImageStamps {
                root: device.path().into(),
                paths: vec!["mockup.png".into(); MAX_IMAGE_STAMPS + 1],
            })
            .is_err()
        );
    }

    #[test]
    fn appended_image_wire_variants_preserve_existing_tags_and_fit_frame_budget() {
        assert_eq!(postcard::to_allocvec(&Operation::Home).unwrap(), vec![0]);
        let previous_tail = Operation::AccountDefault {
            expected_revision: 0,
            provider: crate::agent::Provider::Claude,
            selection: crate::account::preferences::DefaultSelection::Automatic,
        };
        assert_eq!(postcard::to_allocvec(&previous_tail).unwrap()[0], 15);
        assert_eq!(postcard::to_allocvec(&Reply::Saved).unwrap(), vec![10]);
        assert_eq!(
            postcard::to_allocvec(&Reply::SavedUnconfirmed {
                error: String::new()
            })
            .unwrap(),
            vec![13, 0]
        );
        let operation = Operation::ReadImage {
            root: "/device/project".into(),
            path: "image.png".into(),
        };
        let encoded = postcard::to_allocvec(&operation).unwrap();
        assert_eq!(encoded[0], 16);
        assert_eq!(
            postcard::from_bytes::<Operation>(&encoded).unwrap(),
            operation
        );
        let reply = Reply::Image(vec![0; MAX_DEVICE_IMAGE_BYTES]);
        let encoded = postcard::to_allocvec(&reply).unwrap();
        assert_eq!(encoded[0], 14);
        assert!(encoded.len() < crate::terminal::ipc::MAX_FRAME_BYTES - 4000);
        assert_eq!(postcard::from_bytes::<Reply>(&encoded).unwrap(), reply);
    }

    fn git_output(root: &std::path::Path, arguments: &[&str]) -> Vec<u8> {
        let output = std::process::Command::new("git")
            .current_dir(root)
            .args(arguments)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    #[test]
    fn device_navigation_resolves_a_separate_primary_checkout() {
        let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
            module_path!(),
            "::device_navigation_resolves_a_separate_primary_checkout"
        )) else {
            return;
        };
        let fixture = crate::repository::retained_managed_fixture_directory();
        let root = fixture.path().canonicalize().unwrap();
        let main = root.join("checkout");
        let metadata = root.join("metadata");
        let linked = root.join("linked");
        git_output(
            &root,
            &[
                "init",
                "-b",
                "main",
                "--separate-git-dir",
                "metadata",
                "checkout",
            ],
        );
        git_output(
            &main,
            &[
                "-c",
                "user.name=Cagents",
                "-c",
                "user.email=cagents@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "initial",
            ],
        );
        git_output(&main, &["worktree", "add", "-b", "linked", "../linked"]);
        let nested = main.join("nested");
        std::fs::create_dir(&nested).unwrap();
        let raw = parse_navigation(&git_output(
            &main,
            &["worktree", "list", "--porcelain", "-z"],
        ))
        .unwrap();
        assert_eq!(raw[0].path, metadata);
        assert_eq!(raw[1].path, linked);
        let mut expected = raw.clone();
        expected[0].path = main.clone();
        let read = |directory: &std::path::Path| {
            let Reply::ProjectNavigation(result) = execute(Operation::ProjectNavigation {
                repository: directory.to_owned(),
                kind: crate::model::ProjectKind::Git,
            })
            .unwrap() else {
                panic!("expected navigation reply");
            };
            assert_eq!(result.repository, metadata);
            let name = crate::workspace_model::repository_display_name(
                &result.repository,
                result.separate_primary_checkout(),
            );
            (result.worktrees, name)
        };
        assert_eq!(read(&nested), (expected.clone(), "checkout".into()));
        // A metadata key alone has no backlink, and a linked invocation
        // cannot identify the primary. Preserve both Git records in that case.
        assert_eq!(read(&metadata), (raw.clone(), "metadata".into()));
        assert_eq!(read(&linked), (raw, "metadata".into()));

        git_output(&main, &["config", "core.worktree", "../checkout"]);
        assert_eq!(read(&metadata), (expected.clone(), "checkout".into()));
        assert_eq!(read(&linked), (expected, "checkout".into()));
    }

    #[test]
    fn remote_editor_never_saves_a_truncated_prefix_of_an_oversized_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = PathBuf::from("large.txt");
        let mut original = "x".repeat(2 * 1024 * 1024);
        original.push_str("unseen trailing content\n");
        std::fs::write(directory.path().join(&path), &original).unwrap();
        let read = execute(Operation::Read {
            root: directory.path().into(),
            path: path.clone(),
        });
        let expected = match read {
            Ok(Reply::Text(text)) => text,
            Err(error) => {
                assert!(error.contains("512 KiB"));
                // A window opened before the daemon was fixed can retain this old
                // truncated baseline. The save recheck must reject it as well.
                original[..MAX_TEXT_BYTES as usize + 1].to_owned()
            }
            other => panic!("unexpected remote read reply: {other:?}"),
        };
        let content = expected[..MAX_TEXT_BYTES as usize].to_owned();
        let saved = execute(Operation::Write {
            root: directory.path().into(),
            path: path.clone(),
            expected,
            content,
        });
        assert!(saved.unwrap_err().contains("512 KiB"));
        assert_eq!(
            std::fs::read_to_string(directory.path().join(path)).unwrap(),
            original
        );
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn remote_editor_enforces_encoded_byte_limit_at_read_and_save_boundaries() {
        let directory = tempfile::tempdir().unwrap();
        let path = PathBuf::from("boundary.txt");
        let load = || {
            execute(Operation::Read {
                root: directory.path().into(),
                path: path.clone(),
            })
        };
        let exact = "x".repeat(MAX_TEXT_BYTES as usize);
        std::fs::write(directory.path().join(&path), &exact).unwrap();
        assert!(matches!(load(), Ok(Reply::Text(text)) if text == exact));
        let replacement = "y".repeat(MAX_TEXT_BYTES as usize);
        assert!(matches!(
            execute(Operation::Write {
                root: directory.path().into(),
                path: path.clone(),
                expected: exact.clone(),
                content: replacement.clone()
            }),
            Ok(Reply::Saved)
        ));
        assert_eq!(
            std::fs::read_to_string(directory.path().join(&path)).unwrap(),
            replacement
        );
        let too_large = format!("{exact}z");
        std::fs::write(directory.path().join(&path), &too_large).unwrap();
        assert!(load().unwrap_err().contains("512 KiB"));
        let utf8 = "é".repeat(MAX_TEXT_BYTES as usize / 2);
        assert_eq!(utf8.len() as u64, MAX_TEXT_BYTES);
        std::fs::write(directory.path().join(&path), &utf8).unwrap();
        assert!(matches!(load(), Ok(Reply::Text(text)) if text == utf8));
        std::fs::write(directory.path().join(&path), format!("{utf8}é")).unwrap();
        // The sentinel byte cuts a multibyte character; size must be checked before UTF-8 decode.
        assert!(load().unwrap_err().contains("512 KiB"));
        std::fs::write(directory.path().join(&path), b"binary\0text").unwrap();
        assert!(load().unwrap_err().contains("binary"));
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    /// A window tells which refusals another app can open from the daemon's
    /// message, whatever the connection puts before it; other failures,
    /// such as a missing file, are not among them.
    #[test]
    fn read_refusals_are_recognized_from_the_daemons_message() {
        let directory = tempfile::tempdir().unwrap();
        let load = |name: &str, bytes: &[u8]| {
            std::fs::write(directory.path().join(name), bytes).unwrap();
            let error = execute(Operation::Read {
                root: directory.path().into(),
                path: name.into(),
            })
            .unwrap_err();
            // As the window receives it: the daemon's refusal, rendered as
            // the control connection reports it.
            ReadRefusal::recognize(
                &crate::control::ControlError::Remote {
                    code: crate::terminal_ipc::ProtocolErrorCode::InvalidRequest,
                    message: error,
                    retryable: false,
                }
                .to_string(),
            )
        };
        assert_eq!(load("report.pdf", b"%PDF-1.7\0"), Some(ReadRefusal::Binary));
        assert_eq!(load("latin1.txt", b"caf\xe9"), Some(ReadRefusal::NotUtf8));
        assert_eq!(
            load("large.log", &vec![b'x'; MAX_TEXT_BYTES as usize + 1]),
            Some(ReadRefusal::TooLarge)
        );
        let missing = execute(Operation::Read {
            root: directory.path().into(),
            path: "missing".into(),
        })
        .unwrap_err();
        assert_eq!(ReadRefusal::recognize(&missing), None);
    }

    #[test]
    fn remote_editor_refuses_save_after_file_grows_beyond_read_limit() {
        let directory = tempfile::tempdir().unwrap();
        let path = PathBuf::from("growing.txt");
        std::fs::write(directory.path().join(&path), "loaded text").unwrap();
        let Ok(Reply::Text(expected)) = execute(Operation::Read {
            root: directory.path().into(),
            path: path.clone(),
        }) else {
            panic!("small file must load")
        };
        let grown = format!("{}unseen trailing content", "x".repeat(2 * 1024 * 1024));
        std::fs::write(directory.path().join(&path), &grown).unwrap();
        let error = execute(Operation::Write {
            root: directory.path().into(),
            path: path.clone(),
            expected,
            content: "edited text".into(),
        })
        .unwrap_err();
        assert!(error.contains("512 KiB"));
        assert_eq!(
            std::fs::read_to_string(directory.path().join(path)).unwrap(),
            grown
        );
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn remote_unstage_before_first_commit_preserves_edits_and_unselected_paths() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        git_output(root, &["init", "-q", "-b", "main"]);
        std::fs::create_dir(root.join("selected dir")).unwrap();
        let selected = [
            "-option",
            "selected dir/literal[1].txt",
            "selected dir/second.txt",
        ];
        for name in selected.into_iter().chain(["keep.txt"]) {
            std::fs::write(root.join(name), "staged version\n").unwrap();
        }
        let invoke = |operation| {
            execute(Operation::Git {
                root: root.into(),
                operation,
            })
        };
        invoke(GitOperation::Stage {
            paths: vec!["-option".into(), "selected dir".into(), "keep.txt".into()],
        })
        .unwrap();
        for name in selected {
            std::fs::write(root.join(name), "edited after staging\n").unwrap();
        }
        invoke(GitOperation::Unstage {
            paths: vec!["-option".into(), "selected dir".into()],
        })
        .unwrap();
        assert_eq!(git_output(root, &["ls-files", "-z"]), b"keep.txt\0");
        for name in selected {
            assert_eq!(
                std::fs::read(root.join(name)).unwrap(),
                b"edited after staging\n"
            );
        }
        assert_eq!(
            std::fs::read(root.join("keep.txt")).unwrap(),
            b"staged version\n"
        );
        // An unmatched selection is a harmless no-op, not an index-wide clear.
        invoke(GitOperation::Unstage {
            paths: vec!["absent.txt".into()],
        })
        .unwrap();
        assert_eq!(git_output(root, &["ls-files", "-z"]), b"keep.txt\0");
    }

    #[test]
    fn remote_unstage_preserves_existing_head_restore_behavior() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        git_output(root, &["init", "-q", "-b", "main"]);
        git_output(root, &["config", "user.name", "Test"]);
        git_output(root, &["config", "user.email", "test@example.invalid"]);
        for name in ["selected.txt", "keep.txt"] {
            std::fs::write(root.join(name), "committed version\n").unwrap();
        }
        git_output(root, &["add", "--", "selected.txt", "keep.txt"]);
        git_output(root, &["commit", "-q", "-m", "initial"]);
        let head = git_output(root, &["rev-parse", "HEAD"]);
        for name in ["selected.txt", "keep.txt"] {
            std::fs::write(root.join(name), "new staged version\n").unwrap();
        }
        git_output(root, &["add", "--", "selected.txt", "keep.txt"]);
        std::fs::write(root.join("selected.txt"), "edited after staging\n").unwrap();
        execute(Operation::Git {
            root: root.into(),
            operation: GitOperation::Unstage {
                paths: vec!["selected.txt".into()],
            },
        })
        .unwrap();
        assert_eq!(git_output(root, &["rev-parse", "HEAD"]), head);
        assert_eq!(
            git_output(root, &["diff", "--cached", "--name-only", "-z"]),
            b"keep.txt\0"
        );
        assert_eq!(
            git_output(root, &["show", ":selected.txt"]),
            b"committed version\n"
        );
        assert_eq!(
            std::fs::read(root.join("selected.txt")).unwrap(),
            b"edited after staging\n"
        );
    }

    #[test]
    fn remote_unstage_refuses_damaged_head_without_changing_the_index() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        git_output(root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("selected.txt"), "working bytes\n").unwrap();
        git_output(root, &["add", "--", "selected.txt"]);
        let tree = git_output(root, &["write-tree"]);
        let valid_commit = git_output(
            root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit-tree",
                std::str::from_utf8(&tree).unwrap().trim(),
                "-m",
                "fixture",
            ],
        );
        let index = root.join(".git/index");
        let before = std::fs::read(&index).unwrap();
        let reference = root.join(".git/refs/heads/main");
        let invoke = || {
            execute(Operation::Git {
                root: root.into(),
                operation: GitOperation::Unstage {
                    paths: vec!["selected.txt".into()],
                },
            })
        };
        for content in [
            "broken reference\n",
            "1111111111111111111111111111111111111111\n",
        ] {
            std::fs::write(&reference, content).unwrap();
            assert!(invoke().is_err());
            assert_eq!(std::fs::read(&index).unwrap(), before);
        }
        // An unreadable ref must not become an unborn-branch fallback. Root
        // bypasses ordinary file permissions, so this assertion is non-root.
        if unsafe { libc::geteuid() } != 0 {
            std::fs::write(&reference, valid_commit).unwrap();
            std::fs::set_permissions(&reference, std::fs::Permissions::from_mode(0o000)).unwrap();
            let outcome = invoke();
            std::fs::set_permissions(&reference, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert!(outcome.is_err());
            assert_eq!(std::fs::read(&index).unwrap(), before);
        }
        std::fs::remove_file(reference).unwrap();
        std::fs::write(root.join(".git/HEAD"), "damaged HEAD\n").unwrap();
        assert!(invoke().is_err());
        assert_eq!(std::fs::read(&index).unwrap(), before);
        assert_eq!(
            std::fs::read(root.join("selected.txt")).unwrap(),
            b"working bytes\n"
        );
    }

    #[test]
    fn worktree_creation_uses_the_exact_device_branch_tip() {
        let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
            module_path!(),
            "::worktree_creation_uses_the_exact_device_branch_tip"
        )) else {
            return;
        };
        let directory = crate::repository::retained_managed_fixture_directory();
        let root = directory.path().to_owned();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .current_dir(&root)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["commit", "--allow-empty", "-m", "main"]);
        git(&["switch", "-c", "feature/start"]);
        git(&["commit", "--allow-empty", "-m", "branch-only commit"]);
        git(&["switch", "main"]);
        // A tag of the same name must not influence the start point.
        git(&["tag", "feature/start", "main"]);
        let create = |repository: PathBuf, name: &str, base: &str| {
            execute(Operation::Git {
                root: root.clone(),
                operation: GitOperation::CreateWorktreeFromBranch {
                    repository,
                    name: name.into(),
                    branch: name.into(),
                    base: base.into(),
                },
            })
        };
        let repository = root.canonicalize().unwrap().join(".git");
        git(&["tag", "missing", "main"]);
        assert!(
            create(repository.clone(), "refused", "missing")
                .unwrap_err()
                .contains("no longer exists")
        );
        assert!(
            create(root.join("wrong.git"), "refused", "feature/start")
                .unwrap_err()
                .contains("selected repository")
        );
        assert!(!root.join(".worktrees").exists());

        assert_eq!(
            create(repository, "derived", "feature/start").unwrap(),
            Reply::WorktreeCreated {
                path: root.canonicalize().unwrap().join(".worktrees/derived")
            },
        );
        assert_eq!(
            git(&["-C", ".worktrees/derived", "rev-parse", "HEAD"]),
            git(&["rev-parse", "refs/heads/feature/start"]),
        );
        assert_eq!(
            git(&["-C", ".worktrees/derived", "branch", "--show-current"]),
            "derived\n"
        );
        assert_eq!(git(&["branch", "--show-current"]), "main\n");
    }

    /// Recreate checks a removed worktree's own branch out again where it
    /// was: taking over only that worktree's missing record, reading the
    /// branch from it, and refusing a branch the record doesn't name, a
    /// branch checked out or held by a missing record elsewhere, a gone
    /// branch, a locked record, an occupied folder, a symlinked `.worktrees`
    /// and a folder outside it that Git doesn't record.
    #[test]
    fn a_removed_worktree_is_recreated_on_its_own_branch_where_it_was() {
        let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
            module_path!(),
            "::a_removed_worktree_is_recreated_on_its_own_branch_where_it_was"
        )) else {
            return;
        };
        let directory = crate::repository::retained_managed_fixture_directory();
        let root = directory.path().canonicalize().unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .current_dir(&root)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["commit", "--allow-empty", "-m", "main"]);
        git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            "feat/report",
            ".worktrees/report",
        ]);
        git(&[
            "-C",
            ".worktrees/report",
            "commit",
            "--allow-empty",
            "-m",
            "report work",
        ]);
        let tip = git(&["rev-parse", "refs/heads/feat/report"]);
        let repository = root.join(".git");
        let path = root.join(".worktrees/report");
        let recreate = |path: &std::path::Path, branch: Option<&str>| {
            execute(Operation::Git {
                root: root.clone(),
                operation: GitOperation::RecreateWorktree {
                    repository: repository.clone(),
                    path: path.to_path_buf(),
                    branch: branch.map(str::to_owned),
                },
            })
        };
        let created = Ok(Reply::WorktreeCreated { path: path.clone() });
        let checked_out = || {
            (
                git(&["-C", ".worktrees/report", "branch", "--show-current"]),
                git(&["-C", ".worktrees/report", "rev-parse", "HEAD"]),
            )
        };

        // Deleted without Git: its record still names the branch, and is
        // taken over.
        assert!(
            recreate(&path, None)
                .unwrap_err()
                .starts_with("Something is already at")
        );
        std::fs::remove_dir_all(&path).unwrap();
        let other_branch = recreate(&path, Some("main")).unwrap_err();
        assert_eq!(
            other_branch,
            format!(
                "Git records the worktree at {} on feat/report, not main.",
                path.display()
            )
        );
        assert_eq!(
            recreated_branch_recorded(&other_branch, "main"),
            Some("feat/report")
        );
        assert_eq!(recreate(&path, None), created);
        assert_eq!(checked_out(), ("feat/report\n".into(), tip.clone()));

        // Removed by Git: no record, so the window's branch is the one.
        git(&["worktree", "remove", ".worktrees/report"]);
        assert_eq!(recreate(&path, None).unwrap_err(), RECREATED_BRANCH_UNKNOWN);
        assert!(
            recreate(&path, Some("main"))
                .unwrap_err()
                .starts_with("main is already checked out at")
        );
        assert_eq!(recreate(&path, Some("feat/report")), created);
        assert_eq!(checked_out(), ("feat/report\n".into(), tip));

        // The branch is checked out there now, so nowhere else gets it.
        let other = root.join(".worktrees/other");
        assert!(
            recreate(&other, Some("feat/report"))
                .unwrap_err()
                .starts_with("feat/report is already checked out at")
        );
        git(&["worktree", "remove", ".worktrees/report"]);
        git(&["branch", "-D", "feat/report"]);
        let gone = recreate(&path, Some("feat/report")).unwrap_err();
        assert_eq!(recreated_branch_gone(&gone), Some("feat/report"), "{gone}");
        assert!(
            recreate(&path, Some("-b"))
                .unwrap_err()
                .contains("not a valid branch name")
        );

        // Outside .worktrees, only a folder Git still records.
        git(&["branch", "side"]);
        let outside = root.join("outside");
        assert!(
            recreate(&outside, Some("side"))
                .unwrap_err()
                .starts_with("Only a worktree in the project's .worktrees folder")
        );
        git(&["worktree", "add", "-q", "outside", "side"]);
        std::fs::remove_dir_all(&outside).unwrap();
        assert_eq!(
            recreate(&outside, None),
            Ok(Reply::WorktreeCreated {
                path: outside.clone()
            })
        );
        for escape in [".worktrees/../escape", ".worktrees/report/.."] {
            assert_eq!(
                recreate(&root.join(escape), Some("side")).unwrap_err(),
                "The worktree's folder can't contain `..`."
            );
        }
        assert!(
            recreate(std::path::Path::new(".worktrees/report"), Some("side"))
                .unwrap_err()
                .contains("absolute path")
        );

        // A branch another worktree's missing record holds stays its own.
        git(&["worktree", "add", "-q", "-b", "held", ".worktrees/held"]);
        std::fs::remove_dir_all(root.join(".worktrees/held")).unwrap();
        assert!(
            recreate(&root.join(".worktrees/fresh"), Some("held"))
                .unwrap_err()
                .starts_with("held is already checked out at")
        );

        // A locked record is kept as Git keeps it.
        git(&[
            "worktree",
            "add",
            "-q",
            "--lock",
            "-b",
            "locked",
            ".worktrees/locked",
        ]);
        let locked = root.join(".worktrees/locked");
        std::fs::remove_dir_all(&locked).unwrap();
        assert!(
            recreate(&locked, None)
                .unwrap_err()
                .starts_with("Git keeps a locked record of a worktree at")
        );
        assert!(!locked.exists());

        // The project's .worktrees is never followed out of it.
        std::fs::rename(root.join(".worktrees"), root.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere"), root.join(".worktrees")).unwrap();
        let linked = recreate(&root.join(".worktrees/fresh"), Some("feat/fresh")).unwrap_err();
        assert!(
            linked.contains("symbolic links are not allowed"),
            "{linked}"
        );
        assert!(!root.join("elsewhere/fresh").exists());
        assert!(
            execute(Operation::Git {
                root: root.clone(),
                operation: GitOperation::RecreateWorktree {
                    repository: root.join("wrong.git"),
                    path: path.clone(),
                    branch: Some("main".into()),
                },
            })
            .unwrap_err()
            .contains("selected repository")
        );
        assert_eq!(git(&["branch", "--show-current"]), "main\n");
    }

    #[test]
    fn final_device_worktree_removal_preserves_a_new_untracked_file() {
        use crate::process::{CancellationToken, ProcessExecutor, SystemProcessExecutor};

        let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
            module_path!(),
            "::final_device_worktree_removal_preserves_a_new_untracked_file"
        )) else {
            return;
        };
        let directory = crate::repository::retained_managed_fixture_directory();
        let root = directory.path();
        git_output(root, &["init", "-q", "-b", "main"]);
        git_output(root, &["config", "user.name", "Test"]);
        git_output(root, &["config", "user.email", "test@example.invalid"]);
        git_output(root, &["commit", "--allow-empty", "-m", "initial"]);
        git_output(
            root,
            &["worktree", "add", "-b", "feature", ".worktrees/feature"],
        );
        git_output(root, &["config", "status.showUntrackedFiles", "no"]);

        let path = managed_worktree_path(root, "feature").unwrap();
        check_removable_worktree(root, &path).unwrap();
        let command = remove_worktree_command(root, &path);
        let draft = root.join(".worktrees/feature/notes.txt");
        // An editor can save new work after the preflight census.
        std::fs::write(&draft, "unsaved in Git\n").unwrap();
        let output = SystemProcessExecutor
            .execute(&command, &CancellationToken::new())
            .unwrap();
        assert!(!output.success);
        assert_eq!(std::fs::read_to_string(&draft).unwrap(), "unsaved in Git\n");
        assert_eq!(
            git_output(root, &["config", "--get", "status.showUntrackedFiles"]),
            b"no\n"
        );
        std::fs::remove_file(draft).unwrap();
        assert!(
            SystemProcessExecutor
                .execute(&command, &CancellationToken::new())
                .unwrap()
                .success
        );
    }

    #[test]
    fn device_removal_preserves_an_ignored_nested_worktree() {
        use std::time::{Duration, Instant};

        let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
            module_path!(),
            "::device_removal_preserves_an_ignored_nested_worktree"
        )) else {
            return;
        };
        let directory = crate::repository::retained_managed_fixture_directory();
        let root = directory.path();
        git_output(root, &["init", "-q", "-b", "main"]);
        git_output(root, &["config", "user.name", "Test"]);
        git_output(root, &["config", "user.email", "test@example.invalid"]);
        git_output(root, &["commit", "--allow-empty", "-m", "initial"]);
        std::fs::create_dir_all(root.join(".git/info")).unwrap();
        std::fs::write(root.join(".git/info/exclude"), ".worktrees/\n").unwrap();
        let parent = ".worktrees/parent";
        let nested = ".worktrees/parent/.worktrees/nested";
        git_output(root, &["worktree", "add", "-b", "parent", parent]);
        let removal = PreparedWorktreeRemoval::prepare(root.to_owned(), "parent").unwrap();
        removal.ensure_removable().unwrap();

        let draft = root.join(nested).join("draft.txt");
        let failure = removal
            .remove(Instant::now() + Duration::from_secs(60), || {
                git_output(root, &["worktree", "add", "-b", "nested", nested]);
                std::fs::write(&draft, "uncommitted work\n").unwrap();
                Ok(())
            })
            .unwrap_err();
        assert!(failure.contains("another registered worktree"), "{failure}");
        assert_eq!(
            std::fs::read_to_string(&draft).unwrap(),
            "uncommitted work\n"
        );

        let failure = check_removable_worktree(root, &root.join(parent)).unwrap_err();
        assert!(failure.contains("another registered worktree"), "{failure}");
    }

    #[test]
    fn final_device_worktree_removal_preserves_a_replacement_checkout() {
        use std::time::{Duration, Instant};

        let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
            module_path!(),
            "::final_device_worktree_removal_preserves_a_replacement_checkout"
        )) else {
            return;
        };
        let directory = crate::repository::retained_managed_fixture_directory();
        let root = directory.path();
        git_output(root, &["init", "-q", "-b", "main"]);
        git_output(root, &["config", "user.name", "Test"]);
        git_output(root, &["config", "user.email", "test@example.invalid"]);
        git_output(root, &["commit", "--allow-empty", "-m", "initial"]);
        git_output(
            root,
            &["worktree", "add", "-b", "feature", ".worktrees/feature"],
        );

        let prepare = || PreparedWorktreeRemoval::prepare(root.into(), "feature").unwrap();
        let error = prepare().remove(Instant::now(), || Ok(())).unwrap_err();
        assert!(error.contains("too long to start"), "{error}");
        assert!(root.join(".worktrees/feature").is_dir());

        let error = prepare()
            .remove(Instant::now() + Duration::from_secs(60), || {
                git_output(
                    root,
                    &["worktree", "move", ".worktrees/feature", ".worktrees/moved"],
                );
                git_output(
                    root,
                    &["worktree", "add", "-b", "replacement", ".worktrees/feature"],
                );
                Ok(())
            })
            .unwrap_err();
        assert_eq!(error, WORKTREE_CHANGED);
        assert!(root.join(".worktrees/moved").is_dir());
        assert!(root.join(".worktrees/feature").is_dir());
    }

    /// A removal that cannot identify the confirmed checkout refuses as a
    /// changed worktree, which a window confirms again, rather than with an
    /// operating-system error.
    #[test]
    fn device_worktree_removal_refuses_a_missing_or_swapped_checkout_as_changed() {
        let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
            module_path!(),
            "::device_worktree_removal_refuses_a_missing_or_swapped_checkout_as_changed"
        )) else {
            return;
        };
        let directory = crate::repository::retained_managed_fixture_directory();
        let root = directory.path();
        git_output(root, &["init", "-q", "-b", "main"]);
        git_output(root, &["config", "user.name", "Test"]);
        git_output(root, &["config", "user.email", "test@example.invalid"]);
        git_output(root, &["commit", "--allow-empty", "-m", "initial"]);
        std::fs::create_dir_all(root.join(".git/info")).unwrap();
        std::fs::write(root.join(".git/info/exclude"), ".worktrees/\n").unwrap();
        git_output(
            root,
            &["worktree", "add", "-b", "feature", ".worktrees/feature"],
        );
        let checkout = root.join(".worktrees/feature");
        let moved = root.join("moved");
        let refusal = || {
            PreparedWorktreeRemoval::prepare(root.to_owned(), "feature")
                .err()
                .expect("the confirmed checkout is not there")
        };

        std::fs::rename(&checkout, &moved).unwrap();
        assert_eq!(refusal(), WORKTREE_CHANGED, "missing");
        // Its window asks again, and the device then says why it refuses.
        let check = check_removable_worktree(root, &checkout).unwrap_err();
        assert!(check.contains("repair its Git registration"), "{check}");

        std::os::unix::fs::symlink(&moved, &checkout).unwrap();
        assert_eq!(refusal(), WORKTREE_CHANGED, "symbolic link");
        std::fs::remove_file(&checkout).unwrap();

        std::fs::write(&checkout, "a file").unwrap();
        assert_eq!(refusal(), WORKTREE_CHANGED, "file");
        std::fs::remove_file(&checkout).unwrap();

        // Git would read a plain directory as part of the main checkout.
        std::fs::create_dir(&checkout).unwrap();
        assert_eq!(refusal(), WORKTREE_CHANGED, "plain directory");
        std::fs::remove_dir(&checkout).unwrap();

        std::fs::rename(&moved, &checkout).unwrap();
        let removal = PreparedWorktreeRemoval::prepare(root.to_owned(), "feature").unwrap();
        let admin = removal.admin.path().to_owned();
        let moved_admin = root.join("moved-admin");
        std::fs::rename(&admin, &moved_admin).unwrap();
        assert_eq!(
            refusal(),
            WORKTREE_CHANGED,
            "missing administrative directory"
        );
        assert_eq!(removal.ensure_current().unwrap_err(), WORKTREE_CHANGED);
        std::fs::rename(&moved_admin, &admin).unwrap();

        let gitfile = checkout.join(".git");
        let original = std::fs::read(&gitfile).unwrap();
        std::fs::write(&gitfile, "invalid gitfile").unwrap();
        assert_eq!(refusal(), WORKTREE_CHANGED, "invalid gitfile");
        assert_eq!(removal.ensure_removable().unwrap_err(), WORKTREE_CHANGED);
        std::fs::write(&gitfile, original).unwrap();
        removal.ensure_removable().unwrap();
    }

    #[test]
    fn final_device_worktree_removal_rechecks_checkout_after_registration_read() {
        use crate::process::{
            CancellationToken, CommandSpec, ProcessExecutor, ProcessFailure, ProcessOutput,
            SystemProcessExecutor,
        };
        use crate::repository::RepositoryService;
        use std::{
            sync::Arc,
            time::{Duration, Instant},
        };

        struct ReplaceCheckout(PathBuf);

        impl ProcessExecutor for ReplaceCheckout {
            fn execute(
                &self,
                command: &CommandSpec,
                token: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                let output = SystemProcessExecutor.execute(command, token)?;
                if command
                    .arguments
                    .ends_with(&["worktree", "list", "--porcelain", "-z"].map(Into::into))
                {
                    assert!(output.success);
                    let moved = self.0.with_file_name("moved");
                    std::fs::rename(&self.0, &moved).unwrap();
                    std::fs::create_dir(&self.0).unwrap();
                    // Keep the original registration valid and the replacement clean.
                    std::fs::copy(moved.join(".git"), self.0.join(".git")).unwrap();
                    std::fs::write(self.0.join("notes.txt"), "replacement work").unwrap();
                }
                Ok(output)
            }
        }

        let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
            module_path!(),
            "::final_device_worktree_removal_rechecks_checkout_after_registration_read"
        )) else {
            return;
        };
        let directory = crate::repository::retained_managed_fixture_directory();
        let root = directory.path();
        git_output(root, &["init", "-q", "-b", "main"]);
        git_output(root, &["config", "user.name", "Test"]);
        git_output(root, &["config", "user.email", "test@example.invalid"]);
        git_output(root, &["commit", "--allow-empty", "-m", "initial"]);
        std::fs::create_dir_all(root.join(".git/info")).unwrap();
        std::fs::write(root.join(".git/info/exclude"), "notes.txt\n").unwrap();
        git_output(
            root,
            &["worktree", "add", "-b", "feature", ".worktrees/feature"],
        );
        let checkout = root.join(".worktrees/feature");
        let service = RepositoryService::new("git", Arc::new(ReplaceCheckout(checkout.clone())));
        let failure = PreparedWorktreeRemoval::prepare(root.to_owned(), "feature")
            .unwrap()
            .remove_with(
                Instant::now() + Duration::from_secs(60),
                || Ok(()),
                &service,
            )
            .unwrap_err();

        assert_eq!(failure, WORKTREE_CHANGED);
        assert!(checkout.with_file_name("moved").join(".git").is_file());
        assert_eq!(
            std::fs::read_to_string(checkout.join("notes.txt")).unwrap(),
            "replacement work"
        );
        assert!(root.join(".git/worktrees/feature/gitdir").is_file());
    }

    #[test]
    fn final_device_worktree_removal_fences_detached_head() {
        use std::time::{Duration, Instant};

        let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
            module_path!(),
            "::final_device_worktree_removal_fences_detached_head"
        )) else {
            return;
        };
        for format in ["files", "reftable"] {
            let directory = crate::repository::retained_managed_fixture_directory();
            let root = directory.path();
            let init = std::process::Command::new("git")
                .current_dir(root)
                .env_remove("GIT_DEFAULT_REF_FORMAT")
                .args([
                    "-c",
                    &format!("init.defaultRefFormat={format}"),
                    "init",
                    "-q",
                    "-b",
                    "main",
                ])
                .output()
                .unwrap();
            assert!(
                init.status.success(),
                "{}",
                String::from_utf8_lossy(&init.stderr)
            );
            let service = crate::repository::RepositoryService::system("git");
            let files = service
                .uses_files_ref_storage(root, &crate::process::CancellationToken::new())
                .unwrap();
            if format == "reftable" && files {
                // Git versions predating reftable ignore init.defaultRefFormat.
                continue;
            }
            assert_eq!(files, format == "files");

            git_output(root, &["config", "user.name", "Test"]);
            git_output(root, &["config", "user.email", "test@example.invalid"]);
            git_output(root, &["commit", "--allow-empty", "-m", "initial"]);
            git_output(root, &["worktree", "add", "--detach", ".worktrees/feature"]);
            let checkout = root.join(".worktrees/feature");
            let head = git_output(&checkout, &["rev-parse", "HEAD"]);
            PreparedWorktreeRemoval::prepare(root.into(), "feature")
                .unwrap()
                .remove(Instant::now() + Duration::from_secs(60), || {
                    let attempt = std::process::Command::new("git")
                        .current_dir(&checkout)
                        .args(["commit", "--allow-empty", "-m", "detached commit"])
                        .output()
                        .unwrap();
                    assert!(!attempt.status.success(), "{format}: detached HEAD moved");
                    assert_eq!(git_output(&checkout, &["rev-parse", "HEAD"]), head);
                    Ok(())
                })
                .unwrap();
            assert!(!checkout.exists());

            git_output(root, &["worktree", "add", "--detach", ".worktrees/feature"]);
            git_output(
                &checkout,
                &["commit", "--allow-empty", "-m", "detached tip"],
            );
            let tip = git_output(&checkout, &["rev-parse", "HEAD"]);
            let oid = std::str::from_utf8(&tip).unwrap().trim_end();
            git_output(root, &["branch", "holds-detached-tip", oid]);

            PreparedWorktreeRemoval::prepare(root.into(), "feature")
                .unwrap()
                .remove(Instant::now() + Duration::from_secs(60), || {
                    // Git in a different checkout can delete the last branch
                    // after the reachability check, even with HEAD locked.
                    git_output(root, &["branch", "-D", "holds-detached-tip"]);
                    assert_eq!(git_output(&checkout, &["rev-parse", "HEAD"]), tip);
                    Ok(())
                })
                .unwrap();
            assert!(!checkout.exists());
            assert_eq!(
                git_output(
                    root,
                    &[
                        "rev-parse",
                        &format!("{}{oid}", crate::repository::REMOVED_WORKTREE_HEADS)
                    ]
                ),
                tip,
                "{format}: detached tip must be reachable from a shared ref"
            );
        }
    }

    #[test]
    fn git_operations_and_worktrees_target_the_daemon_directory() {
        let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
            module_path!(),
            "::git_operations_and_worktrees_target_the_daemon_directory"
        )) else {
            return;
        };
        let directory = crate::repository::retained_managed_fixture_directory();
        let root = directory.path().to_owned();
        let run = |arguments: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(&root)
                .args(arguments)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        run(&["init", "-q"]);
        run(&["config", "user.name", "Test"]);
        run(&["config", "user.email", "test@example.invalid"]);
        std::fs::write(root.join("-option"), "initial\n").unwrap();
        let invoke = |operation| match operation {
            GitOperation::RemoveWorktree { ref name } => {
                assert!(
                    execute(Operation::Git {
                        root: root.clone(),
                        operation: operation.clone(),
                    })
                    .unwrap_err()
                    .contains("requires daemon admission")
                );
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
                PreparedWorktreeRemoval::prepare(root.clone(), name)?.remove(deadline, || Ok(()))
            }
            operation => execute(Operation::Git {
                root: root.clone(),
                operation,
            }),
        };
        invoke(GitOperation::Stage {
            paths: vec!["-option".into()],
        })
        .unwrap();
        invoke(GitOperation::Commit {
            message: "initial".into(),
        })
        .unwrap();
        std::fs::write(root.join("-option"), "changed\n").unwrap();
        assert!(
            matches!(invoke(GitOperation::Diff {staged:false}).unwrap(),Reply::Text(text) if text.contains("+changed"))
        );
        std::fs::write(root.join(".gitignore"), "!/.worktrees/\n").unwrap();
        assert!(
            invoke(GitOperation::CreateWorktree {
                name: "conflict".into(),
                branch: "feature/conflict".into(),
            })
            .is_err()
        );
        assert!(!root.join(".worktrees/conflict").exists());
        assert_eq!(
            std::fs::read(root.join(".gitignore")).unwrap(),
            b"!/.worktrees/\n"
        );
        std::fs::remove_file(root.join(".gitignore")).unwrap();
        invoke(GitOperation::CreateWorktree {
            name: "dev".into(),
            branch: "feature/dev".into(),
        })
        .unwrap();
        assert!(root.join(".worktrees/dev/-option").exists());
        assert_eq!(
            std::fs::read_to_string(root.join(".git/info/exclude"))
                .unwrap()
                .lines()
                .filter(|line| *line == "/.worktrees/")
                .count(),
            1,
        );
        assert!(
            !std::fs::read_to_string(root.join(".gitignore"))
                .unwrap_or_default()
                .contains(".worktrees")
        );
        std::fs::write(root.join(".worktrees/dev/untracked"), "keep").unwrap();
        let check =
            |name: &str| match invoke(GitOperation::CheckWorktreeRemoval { name: name.into() }) {
                Ok(Reply::Text(refusal)) => refusal,
                other => panic!("{other:?}"),
            };
        let refusal = check("dev");
        assert!(refusal.contains("uncommitted or untracked"), "{refusal}");
        // Hiding untracked files from status hides them from Git's own check,
        // which would then delete them; the device still counts them.
        run(&["config", "status.showUntrackedFiles", "no"]);
        assert!(!check("dev").is_empty());
        assert!(invoke(GitOperation::RemoveWorktree { name: "dev".into() }).is_err());
        assert!(root.join(".worktrees/dev/untracked").exists());
        run(&["config", "--unset", "status.showUntrackedFiles"]);
        std::fs::remove_file(root.join(".worktrees/dev/untracked")).unwrap();
        // The check changes nothing.
        assert_eq!(check("dev"), "");
        assert!(root.join(".worktrees/dev").is_dir());
        assert_eq!(check("missing"), WORKTREE_CHANGED);
        invoke(GitOperation::RemoveWorktree { name: "dev".into() }).unwrap();
        assert!(!root.join(".worktrees/dev").exists());
        // A detached worktree whose HEAD alone holds a commit is kept; once
        // a branch holds that commit it is removed.
        invoke(GitOperation::CreateWorktree {
            name: "detached".into(),
            branch: "feature/detached".into(),
        })
        .unwrap();
        let detached = root.join(".worktrees/detached");
        let run_in = |arguments: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(&detached)
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(arguments)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        run_in(&["switch", "--detach"]);
        run_in(&["commit", "--allow-empty", "-m", "detached only"]);
        let refusal = check("detached");
        assert!(refusal.contains("1 commit on no branch"), "{refusal}");
        let refusal = invoke(GitOperation::RemoveWorktree {
            name: "detached".into(),
        })
        .unwrap_err();
        assert!(refusal.contains("1 commit on no branch"), "{refusal}");
        assert!(detached.is_dir());
        run_in(&["branch", "rescue"]);
        invoke(GitOperation::RemoveWorktree {
            name: "detached".into(),
        })
        .unwrap();
        assert!(!detached.exists());
        // Git removes a worktree with a checked-out submodule only with
        // --force, so the device says so before anything closes; one never
        // checked out there is removed as Git would remove it.
        invoke(GitOperation::CreateWorktree {
            name: "modules".into(),
            branch: "feature/modules".into(),
        })
        .unwrap();
        let modules = root.join(".worktrees/modules");
        let head = String::from_utf8(git_output(&modules, &["rev-parse", "HEAD"])).unwrap();
        git_output(
            &modules,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{},vendored", head.trim()),
            ],
        );
        std::fs::write(
            modules.join(".gitmodules"),
            "[submodule \"vendored\"]\n\tpath = vendored\n\turl = ./vendored\n",
        )
        .unwrap();
        git_output(&modules, &["add", ".gitmodules"]);
        git_output(
            &modules,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-q",
                "-m",
                "gitlink",
            ],
        );
        // Checking out a worktree leaves a submodule's directory empty.
        std::fs::create_dir(modules.join("vendored")).unwrap();
        assert_eq!(check("modules"), "");
        git_output(&modules.join("vendored"), &["init", "-q"]);
        let refusal = check("modules");
        assert!(refusal.contains("checked-out submodules"), "{refusal}");
        assert!(
            invoke(GitOperation::RemoveWorktree {
                name: "modules".into()
            })
            .is_err()
        );
        assert!(modules.join("vendored/.git").is_dir());
        std::fs::remove_dir_all(modules.join("vendored/.git")).unwrap();
        invoke(GitOperation::RemoveWorktree {
            name: "modules".into(),
        })
        .unwrap();
        assert!(!modules.exists());
        // The remote project can itself be an external linked checkout.
        // Remove the prior rule so this exercises its real policy write.
        let linked_directory = crate::repository::retained_managed_fixture_directory();
        let linked = linked_directory.path().join("checkout");
        run(&[
            "worktree",
            "add",
            "--detach",
            linked.to_str().unwrap(),
            "HEAD",
        ]);
        std::fs::write(root.join(".git/info/exclude"), b"").unwrap();
        execute(Operation::Git {
            root: linked.clone(),
            operation: GitOperation::CreateWorktree {
                name: "nested".into(),
                branch: "feature/nested".into(),
            },
        })
        .unwrap();
        assert!(linked.join(".worktrees/nested/-option").exists());
        assert_eq!(
            std::fs::read(root.join(".git/info/exclude")).unwrap(),
            b"/.worktrees/\n"
        );
        assert!(
            matches!(execute(Operation::Git { root: linked, operation: GitOperation::Status }).unwrap(), Reply::Text(text) if !text.contains(".worktrees"))
        );
        assert!(
            invoke(GitOperation::CreateWorktree {
                name: "../escape".into(),
                branch: "escape".into()
            })
            .is_err()
        );
    }
    #[test]
    fn remote_save_preserves_shared_file_ownership_and_access_mode() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("shared.txt");
        std::fs::write(&path, "before\n").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let Some(group) = crate::fs_safety::acl_fixture::shared_group(&file) else {
            return;
        };
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o660)).unwrap();
        let before = file.metadata().unwrap();
        let reply = execute(Operation::Write {
            root: directory.path().into(),
            path: "shared.txt".into(),
            expected: "before\n".into(),
            content: "after\n".into(),
        })
        .unwrap();
        assert!(matches!(reply, Reply::Saved));
        let after = std::fs::metadata(&path).unwrap();
        assert_eq!((after.uid(), after.gid()), (before.uid(), group));
        assert_eq!(after.mode() & 0o777, before.mode() & 0o777);
        assert_eq!(std::fs::read(&path).unwrap(), b"after\n");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn concurrent_device_saves_conflict_instead_of_overwriting() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("file"), "old").unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let threads = ["first", "second"].map(|content| {
            let barrier = barrier.clone();
            let root = directory.path().to_owned();
            std::thread::spawn(move || {
                barrier.wait();
                execute(Operation::Write {
                    root,
                    path: "file".into(),
                    expected: "old".into(),
                    content: content.into(),
                })
            })
        });
        barrier.wait();
        assert_eq!(
            threads
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .filter(Result::is_ok)
                .count(),
            1
        );
    }
    #[test]
    fn device_save_preserves_permissions_under_restrictive_umask() {
        const CHILD: &str = "CAGENTS_TEST_REMOTE_SAVE_UMASK";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "device_service::tests::device_save_preserves_permissions_under_restrictive_umask",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "isolated save test failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        // umask is process-wide: change it only in this isolated test process.
        unsafe { libc::umask(0o077) };
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("file");
        for mode in [0o755, 0o664, 0o4755, 0o2755] {
            std::fs::write(&path, "before").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            let original_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
            #[cfg(target_os = "linux")]
            assert_eq!(original_mode, mode);
            #[cfg(target_os = "macos")]
            assert_eq!(original_mode & 0o777, mode & 0o777);
            execute(Operation::Write {
                root: directory.path().to_owned(),
                path: "file".into(),
                expected: "before".into(),
                content: "after".into(),
            })
            .unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "after");
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
                original_mode
            );
        }
    }

    // The fixture writes Linux's POSIX ACL extended attribute.
    #[cfg(target_os = "linux")]
    #[test]
    fn device_save_preserves_access_acl() {
        use std::os::fd::AsRawFd;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("file");
        std::fs::write(&path, "before").unwrap();
        let original = std::fs::File::open(&path).unwrap();
        // Linux POSIX ACL xattr v2: a named user can read, while the
        // owning group cannot. Mode bits alone cannot express these rules.
        let mut acl = 2_u32.to_le_bytes().to_vec();
        for (tag, permissions, id) in [
            (0x01_u16, 6_u16, u32::MAX),
            (0x02, 4, 12_345),
            (0x04, 0, u32::MAX),
            (0x10, 4, u32::MAX),
            (0x20, 0, u32::MAX),
        ] {
            acl.extend_from_slice(&tag.to_le_bytes());
            acl.extend_from_slice(&permissions.to_le_bytes());
            acl.extend_from_slice(&id.to_le_bytes());
        }
        let attribute = c"system.posix_acl_access";
        let result = unsafe {
            libc::fsetxattr(
                original.as_raw_fd(),
                attribute.as_ptr(),
                acl.as_ptr().cast(),
                acl.len(),
                0,
            )
        };
        if result == -1 {
            let error = std::io::Error::last_os_error();
            if matches!(error.raw_os_error(), Some(libc::EOPNOTSUPP | libc::EINVAL)) {
                return; // The fixture filesystem does not support POSIX ACLs.
            }
            panic!("could not set fixture access ACL: {error}");
        }
        execute(Operation::Write {
            root: directory.path().to_owned(),
            path: "file".into(),
            expected: "before".into(),
            content: "after".into(),
        })
        .unwrap();
        let replacement = std::fs::File::open(&path).unwrap();
        let mut restored = vec![0_u8; acl.len()];
        let length = unsafe {
            libc::fgetxattr(
                replacement.as_raw_fd(),
                attribute.as_ptr(),
                restored.as_mut_ptr().cast(),
                restored.len(),
            )
        };
        assert_eq!(length, acl.len() as libc::ssize_t);
        assert_eq!(restored, acl);
    }

    #[test]
    fn a_device_save_retains_the_folder_selected_for_its_lock() {
        use std::os::unix::fs::symlink;
        use std::path::Path;

        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("original/project");
        let elsewhere = directory.path().join("elsewhere/project");
        for (root, text) in [(&original, "first"), (&elsewhere, "second")] {
            std::fs::create_dir_all(root).unwrap();
            std::fs::write(root.join("draft.txt"), text).unwrap();
        }
        let alias = directory.path().join("alias");
        symlink("original", &alias).unwrap();
        let path = Path::new("draft.txt");
        assert!(
            editor_write_root(&alias).is_err(),
            "a final symlink is refused"
        );
        let (selected, canonical) = editor_write_root(&alias.join("project")).unwrap();
        let (_, direct) = editor_write_root(&original).unwrap();
        assert_eq!(canonical, direct, "both callers use the same save lock");

        std::fs::remove_file(&alias).unwrap();
        symlink("elsewhere", &alias).unwrap();
        let lock = mutation_lock(canonical.join(path));
        let _guard = lock.lock().unwrap();
        verify_editor_write_root(&selected, &canonical).unwrap();
        let (_, revision) = read_editor_text(&selected, path).unwrap();
        crate::repository::editor_file::publish_replacement(
            &selected,
            path,
            b"saved",
            || verify_editor_text(&selected, path, "first", Some(revision)),
            crate::fs_safety::sync_directory,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(original.join(path)).unwrap(),
            "saved"
        );
        assert_eq!(
            std::fs::read_to_string(elsewhere.join(path)).unwrap(),
            "second"
        );
    }

    #[test]
    fn a_save_refuses_a_root_moved_outside_its_lock_path() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("original");
        let moved = directory.path().join("moved");
        std::fs::create_dir(&original).unwrap();
        let (selected, canonical) = editor_write_root(&original).unwrap();
        std::fs::rename(&original, &moved).unwrap();
        // Even an alias to the same directory now names a different lock.
        symlink(&moved, &original).unwrap();
        assert!(verify_editor_write_root(&selected, &canonical).is_err());
    }

    #[test]
    fn published_save_reports_unconfirmed_durability_and_accepts_the_new_baseline() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("file");
        std::fs::write(&path, "before").unwrap();
        let reply = write_with_sync(
            directory.path(),
            std::path::Path::new("file"),
            "before",
            "after",
            |_| {
                assert_eq!(std::fs::read_to_string(&path).unwrap(), "after");
                Err(std::io::Error::other("injected directory sync failure"))
            },
        )
        .unwrap();
        assert_eq!(
            reply,
            Reply::SavedUnconfirmed {
                error: "injected directory sync failure".into(),
            }
        );
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
        assert_eq!(
            execute(Operation::Write {
                root: directory.path().to_owned(),
                path: "file".into(),
                expected: "after".into(),
                content: "next edit".into(),
            })
            .unwrap(),
            Reply::Saved,
        );
    }

    #[test]
    fn conflicting_save_does_not_publish_or_sync_the_directory() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("file");
        std::fs::write(&path, "current").unwrap();
        assert!(
            write_with_sync(
                directory.path(),
                std::path::Path::new("file"),
                "stale",
                "overwrite",
                |_| panic!("a refused save must not reach the directory sync"),
            )
            .is_err()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "current");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn writes_remote_file_and_refuses_conflicts_and_escape() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_owned();
        std::fs::write(root.join("file"), "before").unwrap();
        assert_eq!(
            execute(Operation::Write {
                root: root.clone(),
                path: "file".into(),
                expected: "before".into(),
                content: "after".into()
            })
            .unwrap(),
            Reply::Saved
        );
        assert_eq!(std::fs::read_to_string(root.join("file")).unwrap(), "after");
        assert!(
            execute(Operation::Write {
                root: root.clone(),
                path: "file".into(),
                expected: "before".into(),
                content: "stale".into()
            })
            .is_err()
        );
        assert!(
            execute(Operation::Read {
                root: root.clone(),
                path: "../file".into()
            })
            .is_err()
        );
        std::os::unix::fs::symlink("/etc/passwd", root.join("link")).unwrap();
        assert!(
            execute(Operation::Read {
                root,
                path: "link".into()
            })
            .is_err()
        );
    }
}

/// Convenience boundary for background UI/CLI tasks; all paths are interpreted
/// by the daemon selected for this process.
pub fn request(operation: Operation) -> Result<Reply, String> {
    let authority = crate::agent_execution::Authority::from_environment();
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
    let mut client = editor_client()?;
    let reply = client
        .device_editor_operation(editor::Request::Read {
            root: root.clone(),
            path: path.clone(),
        })
        .map_err(reader_message)?;
    match reply {
        Some(editor::Reply::Read(loaded)) => Ok(loaded),
        Some(editor::Reply::Saved(_)) => Err("Unexpected device editor reply".into()),
        None => match client
            .device_operation(Operation::Read { root, path })
            .map_err(reader_message)?
        {
            Reply::Text(text) => Ok(editor::Loaded {
                text,
                revision: None,
            }),
            _ => Err("Unexpected device editor reply".into()),
        },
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
        Ok(Some(_)) => Err(FileSaveFailure {
            message: "Unexpected device editor reply".into(),
            outcome_unknown: true,
        }),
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
fn editor_client() -> Result<crate::control::ControlClient, String> {
    connect_described(
        crate::agent_execution::Authority::from_environment(),
        crate::control::daemon_autostart_disabled(),
        || crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string()),
        ready_client,
        reader_message,
    )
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
    client.authenticate_for_device_read(authority, deadline)?;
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
    client.authenticate(authority).map_err(failed)?;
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
        read.client
            .authenticate_for_device_read(authority, deadline)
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
    /// The daemon carried the operation out and refused it, in its own words.
    Refused(String),
    /// The daemon wasn't reached, or didn't take the operation up, as when it
    /// is busy; asking again may do.
    Unreached(String),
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
    request_described(
        operation,
        authority,
        crate::control::daemon_autostart_disabled(),
        || crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string()),
        ready_client,
        crate::control::RequestError::from,
    )
}

/// A User connection to the daemon, started if need be, on the connection
/// whose handshake proved it ready.
fn ready_client() -> Result<crate::control::ControlClient, ReadyError> {
    crate::terminal::connect_ready_daemon()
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
        error => ReadyError::Other(error.to_string()),
    }
}

/// Why no ready connection was made. Keep the control error when a caller may
/// need to distinguish a device connection loss or say which side is older.
enum ReadyError {
    Control(crate::control::ControlError),
    Other(String),
}

impl From<String> for ReadyError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

#[cfg(any(feature = "ui", test))]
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

/// An authenticated connection to the selected daemon, for a caller that
/// sends it several device operations in turn.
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
            ReadyError::Other(message) => E::from(message),
        })?
    };
    client.authenticate(authority).map_err(describe)?;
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

/// [`request`] that tells a refusal from a failure to reach the device.
pub(crate) fn request_refusable(operation: Operation) -> Result<Reply, Failure> {
    request_described(
        operation,
        crate::agent_execution::Authority::from_environment(),
        crate::control::daemon_autostart_disabled(),
        || crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string()),
        ready_client,
        refusable,
    )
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
    pub system_homes: std::collections::BTreeMap<crate::agent::Provider, PathBuf>,
    pub entries: std::collections::BTreeMap<String, crate::account::cache::Entry>,
    /// Canonical cache keys must be resolved by this daemon, never the UI's filesystem.
    #[serde(default)]
    pub cache_keys: std::collections::BTreeMap<crate::account::AccountId, String>,
    pub catalogs: std::collections::BTreeMap<
        crate::agent::Provider,
        crate::account::cache::CatalogObservation,
    >,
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
        deserialize_with = "known_providers"
    )]
    pub signed_out: std::collections::BTreeSet<crate::agent::Provider>,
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
        installed,
        antigravity_bypass_accounts: Default::default(),
        supports_antigravity_resume_policy: true,
        new_agents: None,
        signed_out: Default::default(),
    };
    snapshot.signed_out = crate::new_agents::signed_out(accounts.iter().map(|account| {
        (
            account.provider,
            snapshot
                .cache_keys
                .get(&account.id())
                .and_then(|key| snapshot.entries.get(key))
                .map(|entry| entry.snapshot.status),
        )
    }));
    release_admission();
    snapshot.new_agents = crate::instance::settings_path()
        .and_then(|path| crate::settings::load(path).ok())
        .map(|settings| crate::new_agents::Defaults::of(&settings));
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
/// Probe a home's usage. After a sign-in, a Claude home's cached profile
/// metadata belongs to the previous login and is discarded first.
#[cfg(feature = "host")]
fn probe_account(
    account: crate::account::Account,
    force: bool,
    login_changed: bool,
) -> Result<Reply, String> {
    let cache = crate::account::cache::Cache::installation();
    if login_changed
        && account.provider == crate::agent::Provider::Claude
        && let (Some(cache), Some(key)) = (&cache, account.cache_key())
    {
        cache
            .invalidate_plan(&key)
            .map_err(|error| error.to_string())?;
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let outcome = runtime.block_on(crate::account::probe::run(account, cache, force));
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
    }
}
