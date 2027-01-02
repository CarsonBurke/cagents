//! Trusted, shared preparation for worktree setup terminals.
//!
//! Creation remains successful if preparation or the terminal fails. Callers
//! retain the created checkout, display the error, and own terminal cancellation.
//! This module never executes repository-supplied shell commands itself.

use crate::digest::sha256_hex;
use crate::{
    fs_safety,
    git_lock::{self, GitFileLock},
    model::LaunchRecipe,
    process::{CancellationToken, ProcessExecutor, SystemProcessExecutor},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashSet},
    ffi::OsString,
    fs,
    io::{Read, Write},
    os::unix::{
        ffi::OsStringExt,
        fs::{MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::Arc,
};

const CONFIG_PATH: &str = ".cagents/worktree.toml";
const CONFIG_LIMIT: u64 = 64 * 1024;
const FILE_LIMIT: u64 = 64 * 1024 * 1024;
const SCAN_LIMIT: usize = 100_000;
const SCAN_DEPTH_LIMIT: usize = 64;
const COPY_LIMIT: usize = 10_000;
const TRUST_KEY: &str = "cagents.worktreeSetupTrust";

#[derive(Debug, thiserror::Error)]
pub enum SetupError {
    #[error("Worktree setup: {0}")]
    Filesystem(#[from] fs_safety::ResolveError),
    #[error("Worktree setup: {0}")]
    Invalid(String),
    #[error("Trust this project's setup commands before running setup")]
    TrustRequired,
    #[error("Worktree setup configuration changed; review it again")]
    ConfigChanged,
    #[error("Worktree setup cancelled; the created worktree was kept")]
    Cancelled,
}

fn error(error: impl std::fmt::Display) -> SetupError {
    SetupError::Invalid(error.to_string())
}

struct CopyPermissions {
    metadata: fs::Metadata,
    acl: fs_safety::AccessAcl,
}

#[derive(PartialEq, Eq)]
struct SourceFingerprint {
    device: u64,
    inode: u64,
    mode: u32,
    owner: u32,
    group: u32,
    length: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

fn source_fingerprint(metadata: &fs::Metadata) -> SourceFingerprint {
    SourceFingerprint {
        device: metadata.dev(),
        inode: metadata.ino(),
        mode: metadata.mode(),
        owner: metadata.uid(),
        group: metadata.gid(),
        length: metadata.len(),
        modified: (metadata.mtime(), metadata.mtime_nsec()),
        changed: (metadata.ctime(), metadata.ctime_nsec()),
    }
}

impl CopyPermissions {
    fn capture(source: &fs::File) -> Result<Self, SetupError> {
        let metadata = source.metadata().map_err(error)?;
        let acl = fs_safety::AccessAcl::capture(source).map_err(error)?;
        let snapshot = Self { metadata, acl };
        snapshot.check(source)?;
        Ok(snapshot)
    }

    fn check(&self, source: &fs::File) -> Result<(), SetupError> {
        if source_fingerprint(&source.metadata().map_err(error)?)
            != source_fingerprint(&self.metadata)
        {
            return Err(error(
                "source changed during setup copy; the worktree was kept",
            ));
        }
        Ok(())
    }

    fn apply(&self, source: &fs::File, destination: &fs::File) -> Result<(), SetupError> {
        // The access ACL itself can widen permissions. Refuse a changed source
        // before applying any captured access rights to the private temporary.
        self.check(source)?;
        fs_safety::preserve_group(self.metadata.gid(), destination).map_err(error)?;
        self.acl.apply(destination).map_err(error)?;
        destination
            .set_permissions(fs::Permissions::from_mode(self.metadata.mode() & 0o777))
            .map_err(error)
    }
}

/// Bind the index census to the exact checkout and admin directories used by
/// the copy. Git discovery by pathname must not follow a subsequently retargeted
/// `.git` file and prove a different repository's tracked-file set.
struct SetupCheckout {
    target: fs_safety::Root,
    admin: fs_safety::Root,
    common: fs_safety::Root,
    gitfile: SetupGitFile,
    commondir: SetupGitFile,
    backlink: SetupGitFile,
}

struct SetupGitFile {
    file: fs::File,
    fingerprint: SourceFingerprint,
    bytes: Vec<u8>,
}

impl SetupGitFile {
    fn capture(root: &fs_safety::Root, name: &Path) -> Result<Self, SetupError> {
        let mut file = fs_safety::open_beneath(root, name)?;
        let metadata = file.metadata().map_err(error)?;
        if !metadata.is_file() {
            return Err(error(
                "setup requires a linked checkout with regular Git identity files",
            ));
        }
        let fingerprint = source_fingerprint(&metadata);
        let bytes = fs_safety::read_bounded(&mut file, CONFIG_LIMIT).map_err(error)?;
        if bytes.len() as u64 > CONFIG_LIMIT {
            return Err(error("Git identity file exceeds 64 KiB"));
        }
        let result = Self {
            file,
            fingerprint,
            bytes,
        };
        result.check(root, name)?;
        Ok(result)
    }

    fn check(&self, root: &fs_safety::Root, name: &Path) -> Result<(), SetupError> {
        if source_fingerprint(&self.file.metadata().map_err(error)?) != self.fingerprint
            || source_fingerprint(&fs_safety::metadata_beneath(root, name)?) != self.fingerprint
        {
            return Err(error(
                "checkout Git identity changed during setup; the worktree was kept",
            ));
        }
        Ok(())
    }

    fn path(&self, prefix: &[u8]) -> Result<PathBuf, SetupError> {
        let value = self
            .bytes
            .strip_prefix(prefix)
            .ok_or_else(|| error("invalid Git identity file"))?;
        let value = value.strip_suffix(b"\n").unwrap_or(value);
        if value.is_empty() || value.contains(&0) || value.contains(&b'\n') {
            return Err(error("invalid Git identity path"));
        }
        Ok(PathBuf::from(OsString::from_vec(value.to_vec())))
    }
}

impl SetupCheckout {
    fn capture(destination: &Path, expected_common: &Path) -> Result<Self, SetupError> {
        let target = fs_safety::Root::open(destination).map_err(error)?;
        let gitfile = SetupGitFile::capture(&target, Path::new(".git"))?;
        let admin_path =
            fs::canonicalize(destination.join(gitfile.path(b"gitdir: ")?)).map_err(error)?;
        let admin = fs_safety::Root::open(&admin_path).map_err(error)?;
        let commondir = SetupGitFile::capture(&admin, Path::new("commondir"))?;
        let common_path =
            fs::canonicalize(admin.path().join(commondir.path(b"")?)).map_err(error)?;
        let common = fs_safety::Root::open(&common_path).map_err(error)?;
        let expected = fs_safety::Root::open(expected_common).map_err(error)?;
        if !same_directory(
            &common.metadata().map_err(error)?,
            &expected.metadata().map_err(error)?,
        ) {
            return Err(error(
                "setup source and destination must be checkouts of the same repository",
            ));
        }
        let backlink = SetupGitFile::capture(&admin, Path::new("gitdir"))?;
        let backlink_path = backlink.path(b"")?;
        if !backlink_path.is_absolute()
            || backlink_path.file_name() != Some(std::ffi::OsStr::new(".git"))
        {
            return Err(error("invalid linked checkout backlink"));
        }
        let backlink_parent = fs_safety::Root::open(
            &fs::canonicalize(backlink_path.parent().expect("absolute backlink")).map_err(error)?,
        )
        .map_err(error)?;
        if !same_directory(
            &target.metadata().map_err(error)?,
            &backlink_parent.metadata().map_err(error)?,
        ) || source_fingerprint(&fs::symlink_metadata(&backlink_path).map_err(error)?)
            != gitfile.fingerprint
        {
            return Err(error(
                "Git admin backlink does not identify the setup checkout",
            ));
        }
        let result = Self {
            target,
            admin,
            common,
            gitfile,
            commondir,
            backlink,
        };
        result.check()?;
        Ok(result)
    }

    fn check(&self) -> Result<(), SetupError> {
        for root in [&self.target, &self.admin, &self.common] {
            if !same_directory(
                &root.metadata().map_err(error)?,
                &fs::symlink_metadata(root.path()).map_err(error)?,
            ) {
                return Err(error(
                    "checkout directory changed during setup; the worktree was kept",
                ));
            }
        }
        self.gitfile.check(&self.target, Path::new(".git"))?;
        self.commondir.check(&self.admin, Path::new("commondir"))?;
        self.backlink.check(&self.admin, Path::new("gitdir"))
    }

    fn tracked(
        &self,
        index: &SetupIndex,
        args: Vec<OsString>,
        cancel: &CancellationToken,
    ) -> Result<crate::process::ProcessOutput, SetupError> {
        self.check()?;
        index.check(&self.admin)?;
        check_cancel(cancel)?;
        let spec = self
            .git(index)?
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(args);
        let result = SystemProcessExecutor
            .execute(&spec, cancel)
            .map_err(error)?;
        self.check()?;
        index.check(&self.admin)?;
        Ok(result)
    }

    #[cfg(target_os = "linux")]
    #[allow(clippy::unnecessary_wraps)] // The Darwin backend prepares retained descriptors.
    fn git(&self, index: &SetupIndex) -> Result<crate::process::CommandSpec, SetupError> {
        let target = self.target.process_path();
        Ok(git_lock::git_base("git", &target, true)
            .arg(format!("--git-dir={}", self.admin.process_path().display()))
            .arg(format!("--work-tree={}", target.display()))
            .env("GIT_COMMON_DIR", self.common.process_path())
            .env("GIT_INDEX_FILE", index.child_path()))
    }

    /// Start Git in the retained worktree and give it the open index. Darwin
    /// cannot traverse a directory through /dev/fd, so Git still reaches the
    /// admin and common directories, including shared index files, by path.
    /// Check these paths before and after Git runs and disable subprocesses
    /// that repository configuration could otherwise choose.
    #[cfg(target_os = "macos")]
    fn git(&self, index: &SetupIndex) -> Result<crate::process::CommandSpec, SetupError> {
        use std::os::fd::AsRawFd;
        let mut git_dir = OsString::from("--git-dir=");
        git_dir.push(self.admin.path());
        let directory = Arc::new(self.target.retained_directory().map_err(error)?);
        // Resolve lookup in the parent's cwd. A relative PATH entry after
        // fchdir would let a checkout supply the Git that inspects it.
        let executable = git_lock::resolved_git_executable(Path::new("git")).map_err(error)?;
        git_lock::git_base(executable, Path::new("."), true)
            .cwd_held(directory)
            .map_err(error)?
            .arg(git_dir)
            .arg("--work-tree=.")
            .env("GIT_COMMON_DIR", self.common.path())
            .env(
                "GIT_INDEX_FILE",
                format!("/dev/fd/{}", index.file.as_raw_fd()),
            )
            .env("GIT_NO_LAZY_FETCH", "1")
            .inherit_file(Arc::clone(&index.file))
            .map_err(error)
    }
}

struct SetupIndex {
    file: Arc<fs::File>,
    fingerprint: SourceFingerprint,
}

impl SetupIndex {
    fn capture(admin: &fs_safety::Root) -> Result<Self, SetupError> {
        let file = fs_safety::open_beneath(admin, Path::new("index"))?;
        let metadata = file.metadata().map_err(error)?;
        if !metadata.is_file() {
            return Err(error("setup index must be a regular file"));
        }
        let result = Self {
            file: Arc::new(file),
            fingerprint: source_fingerprint(&metadata),
        };
        result.check(admin)?;
        Ok(result)
    }

    /// How Git, run while this index is held, names it.
    #[cfg(target_os = "linux")]
    fn child_path(&self) -> PathBuf {
        use std::os::fd::AsRawFd;
        PathBuf::from(format!(
            "/proc/{}/fd/{}",
            std::process::id(),
            self.file.as_raw_fd()
        ))
    }

    fn check(&self, admin: &fs_safety::Root) -> Result<(), SetupError> {
        if source_fingerprint(&self.file.metadata().map_err(error)?) != self.fingerprint
            || source_fingerprint(&fs_safety::metadata_beneath(admin, Path::new("index"))?)
                != self.fingerprint
        {
            return Err(error(
                "checkout index changed during setup; the worktree was kept",
            ));
        }
        Ok(())
    }
}

fn same_directory(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    left.is_dir() && right.is_dir() && (left.dev(), left.ino()) == (right.dev(), right.ino())
}

fn check_cancel(cancel: &CancellationToken) -> Result<(), SetupError> {
    if cancel.is_cancelled() {
        Err(SetupError::Cancelled)
    } else {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
enum Commands {
    One(String),
    Many(Vec<String>),
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Config {
    copy: Vec<String>,
    setup: Option<Commands>,
}

/// Exact configuration reviewed for one creation. Execution still reloads and
/// verifies this snapshot through `worktree_setup` before preparing commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupPlan {
    pub copy: Vec<String>,
    pub commands: Vec<String>,
    pub fingerprint: String,
}

impl SetupPlan {
    pub fn requires_trust(&self) -> bool {
        !self.commands.is_empty()
    }

    /// The commands as one shell command that stops at the first failure.
    pub fn command(&self) -> Option<String> {
        self.requires_trust().then(|| {
            self.commands
                .iter()
                .map(|command| format!("/bin/sh -c '{}'", command.replace('\'', "'\\''")))
                .collect::<Vec<_>>()
                .join(" && ")
        })
    }
}

/// A change to a project's recorded approval that an agent's command asks the
/// daemon for. It is the part of `worktree_creation::Request` that the command
/// line, which builds without that module, can send, in the same encoding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TrustRequest {
    Trust { primary: PathBuf, plan: SetupPlan },
    Untrust { primary: PathBuf },
}

/// What `worktree_creation::Reply` says to a [`TrustRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TrustReply {
    Trusted,
    Untrusted {
        /// Whether any approval was recorded.
        revoked: bool,
    },
}

impl TrustRequest {
    pub fn encode(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|error| {
            format!("The project's path can't be sent to the background service: {error}")
        })
    }
}

impl TrustReply {
    pub fn decode(reply: &str) -> Result<Self, String> {
        serde_json::from_str(reply).map_err(|error| error.to_string())
    }
}

/// Resolves the primary (non-bare) checkout of the Git repository containing `path`.
pub fn primary_checkout(path: &Path, cancel: &CancellationToken) -> Result<PathBuf, SetupError> {
    check_cancel(cancel)?;
    git_lock::primary_checkout(path, cancel)
        .map_err(error)?
        .ok_or_else(|| error("this repository is bare, so it has no main checkout to set up from"))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedCopy {
    pub path: PathBuf,
    pub reason: String,
}

/// The caller opens `command` in an interactive terminal card in the new
/// checkout, and projects that terminal's running/success/failure state on its row.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupPreparation {
    pub skipped: bool,
    pub copied: Vec<PathBuf>,
    pub skipped_paths: Vec<SkippedCopy>,
    pub missing_patterns: Vec<String>,
    pub command: Option<String>,
    /// The commands this project hasn't been trusted to run, which `command`
    /// therefore leaves out.
    #[serde(default)]
    pub trust_required: bool,
}

/// Load a checked-in configuration from the primary checkout, not the new branch.
/// A missing config is normal. Symbolic links and oversized configs are refused.
pub fn load(primary: &Path) -> Result<Option<SetupPlan>, SetupError> {
    let root = fs_safety::Root::open(primary).map_err(error)?;
    let mut file = match fs_safety::open_beneath(&root, Path::new(CONFIG_PATH)) {
        Ok(file) => file,
        Err(err) if err.is_not_found() => return Ok(None),
        Err(err) => return Err(error(err)),
    };
    if !file.metadata().map_err(error)?.is_file() {
        return Err(error("setup config must be a regular file"));
    }
    let bytes = fs_safety::read_bounded(&mut file, CONFIG_LIMIT).map_err(error)?;
    if bytes.len() as u64 > CONFIG_LIMIT {
        return Err(error("setup config exceeds 64 KiB"));
    }
    let config: Config =
        toml::from_str(std::str::from_utf8(&bytes).map_err(error)?).map_err(error)?;
    if config.copy.len() > 128 {
        return Err(error("at most 128 copy patterns are allowed"));
    }
    for pattern in &config.copy {
        pattern_components(pattern)?;
    }
    let commands = match config.setup {
        None => vec![],
        Some(Commands::One(command)) => vec![command],
        Some(Commands::Many(commands)) => commands,
    };
    if commands.len() > 32
        || commands
            .iter()
            .any(|s| s.trim().is_empty() || s.contains('\0'))
    {
        return Err(error(
            "setup needs at most 32 nonempty commands without NUL bytes",
        ));
    }
    Ok(Some(SetupPlan {
        copy: config.copy,
        commands,
        fingerprint: sha256_hex(&bytes),
    }))
}

fn current(primary: &Path, plan: &SetupPlan) -> Result<(), SetupError> {
    if load(primary)?.as_ref() != Some(plan) {
        return Err(SetupError::ConfigChanged);
    }
    Ok(())
}

fn git(
    primary: &Path,
    args: impl IntoIterator<Item = OsString>,
    cancel: &CancellationToken,
) -> Result<crate::process::ProcessOutput, SetupError> {
    check_cancel(cancel)?;
    // Share the repository service's invocation boundary: inherited Git
    // redirection variables must never select another clone or index.
    let spec = git_lock::git_base("git", primary, true)
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args);
    SystemProcessExecutor.execute(&spec, cancel).map_err(error)
}

pub fn is_trusted(
    primary: &Path,
    plan: &SetupPlan,
    cancel: &CancellationToken,
) -> Result<bool, SetupError> {
    if !plan.requires_trust() {
        return Ok(true);
    }
    check_cancel(cancel)?;
    let spec = git_lock::git_reading("git", primary, true).args([
        "-c",
        "core.hooksPath=/dev/null",
        "config",
        "--local",
        "--get",
        TRUST_KEY,
    ]);
    let output = SystemProcessExecutor
        .execute(&spec, cancel)
        .map_err(error)?;
    match output.exit_code {
        Some(0) => Ok(output.stdout == format!("{}\n", plan.fingerprint).as_bytes()),
        Some(1) => Ok(false),
        _ => Err(error("could not read this project's setup trust")),
    }
}

/// Call only after the person, or an agent with Full approvals, approved this
/// exact plan for this project. A repository file cannot grant trust to itself,
/// and changing config revokes it.
pub fn trust(
    primary: &Path,
    plan: &SetupPlan,
    cancel: &CancellationToken,
) -> Result<(), SetupError> {
    current(primary, plan)?;
    let output = git(
        primary,
        [
            "config",
            "--local",
            "--replace-all",
            TRUST_KEY,
            &plan.fingerprint,
        ]
        .map(OsString::from),
        cancel,
    )?;
    if !output.success {
        return Err(error("could not save this project's setup trust"));
    }
    Ok(())
}

/// Revoke any recorded local Git setup trust for this repository.
/// Returns `Ok(true)` if trust was removed, or `Ok(false)` if none was recorded.
pub fn untrust(primary: &Path, cancel: &CancellationToken) -> Result<bool, SetupError> {
    let output = git(
        primary,
        ["config", "--local", "--unset-all", TRUST_KEY].map(OsString::from),
        cancel,
    )?;
    match output.exit_code {
        Some(0) => Ok(true),
        Some(5) => Ok(false),
        _ => Err(error("could not revoke this project's setup trust")),
    }
}

fn pattern_components(pattern: &str) -> Result<Vec<&str>, SetupError> {
    if pattern.is_empty() || pattern.contains(['\0', '\\']) || Path::new(pattern).is_absolute() {
        return Err(error("copy patterns must be nonempty relative glob paths"));
    }
    let parts: Vec<_> = pattern.split('/').collect();
    if parts.len() > 32
        || parts
            .iter()
            .any(|s| s.is_empty() || matches!(*s, "." | ".." | ".git"))
    {
        return Err(error(
            "copy patterns cannot escape the checkout or select .git",
        ));
    }
    glob::Pattern::new(pattern).map_err(error)?;
    Ok(parts)
}

fn matches(
    root: &fs_safety::Root,
    parts: &[&str],
    path: &Path,
    scanned: &mut usize,
    found: &mut BTreeSet<PathBuf>,
    cancel: &CancellationToken,
) -> Result<(), SetupError> {
    check_cancel(cancel)?;
    if path.components().count() > SCAN_DEPTH_LIMIT {
        return Err(error("copy glob exceeds 64 directory levels"));
    }
    if parts.is_empty() {
        if path.as_os_str().is_empty() {
            return Ok(());
        }
        match fs_safety::metadata_beneath(root, path) {
            Ok(metadata) if metadata.is_file() => {
                found.insert(path.into());
            }
            Ok(_) => {}
            Err(err) if err.is_not_found() => {}
            Err(err) => return Err(error(err)),
        }
        if found.len() > COPY_LIMIT {
            return Err(error("copy matches exceed 10000 files"));
        }
        return Ok(());
    }
    if parts[0] == "**" {
        matches(root, &parts[1..], path, scanned, found, cancel)?;
    }
    // Exact names need no directory enumeration, including in a huge or
    // searchable-but-not-readable primary checkout.
    let entries = if !parts[0].contains(['*', '?', '[']) {
        vec![OsString::from(parts[0])]
    } else {
        let entries = match fs_safety::directory_entries_beneath(
            root,
            path,
            SCAN_LIMIT.saturating_sub(*scanned),
        ) {
            Ok(entries) => entries,
            Err(err) if err.is_not_found() => return Ok(()),
            Err(err) => return Err(error(err)),
        };
        *scanned += entries.len();
        if *scanned > SCAN_LIMIT {
            return Err(error("copy scan exceeds 100000 directory entries"));
        }
        entries
    };
    let component = glob::Pattern::new(parts[0]).map_err(error)?;
    for name in entries {
        check_cancel(cancel)?;
        if name == ".git" || (!component.matches_path(Path::new(&name)) && parts[0] != "**") {
            continue;
        }
        let child = path.join(name);
        let metadata = match fs_safety::metadata_beneath(root, &child) {
            Ok(metadata) => metadata,
            // Symlinks and unreadable entries cannot be copied or traversed.
            Err(_) => continue,
        };
        // A primary checkout may physically contain managed worktrees.
        // Never recurse into another Git checkout, including the destination
        // itself, when a broad glob such as **/.env is configured.
        if metadata.is_dir()
            && crate::git_marker::present_beneath(root, &child.join(".git")).map_err(error)?
        {
            continue;
        }
        if parts[0] == "**" {
            if metadata.is_dir() {
                matches(root, parts, &child, scanned, found, cancel)?;
            } else if parts.len() == 1 && metadata.is_file() {
                found.insert(child);
            }
        } else if parts.len() == 1 {
            if metadata.is_file() {
                found.insert(child);
            }
        } else if metadata.is_dir() {
            matches(root, &parts[1..], &child, scanned, found, cancel)?;
        }
        if found.len() > COPY_LIMIT {
            return Err(error("copy matches exceed 10000 files"));
        }
    }
    Ok(())
}

/// Copy approved files and return a shell recipe; never run it implicitly.
/// Skip is checked before config, Git, trust, or filesystem effects. Copies
/// need no trust. Commands do: without it, the recipe is withheld.
pub fn prepare(
    primary: &Path,
    destination: &Path,
    plan: &SetupPlan,
    skip: bool,
    cancel: &CancellationToken,
) -> Result<SetupPreparation, SetupError> {
    prepare_with_checkpoint(primary, destination, plan, skip, cancel, || {})
}

fn prepare_with_checkpoint(
    primary: &Path,
    destination: &Path,
    plan: &SetupPlan,
    skip: bool,
    cancel: &CancellationToken,
    after_checkout_capture: impl FnOnce(),
) -> Result<SetupPreparation, SetupError> {
    prepare_with_checkpoints(
        primary,
        destination,
        plan,
        skip,
        cancel,
        after_checkout_capture,
        |_, _, _| {},
    )
}

fn prepare_with_checkpoints(
    primary: &Path,
    destination: &Path,
    plan: &SetupPlan,
    skip: bool,
    cancel: &CancellationToken,
    after_checkout_capture: impl FnOnce(),
    mut before_copy_publication: impl FnMut(&fs_safety::Root, &fs::File, &Path),
) -> Result<SetupPreparation, SetupError> {
    if skip {
        return Ok(SetupPreparation {
            skipped: true,
            ..Default::default()
        });
    }
    check_cancel(cancel)?;
    let _protection = crate::worktree_cleanup::protect(destination).map_err(error)?;
    current(primary, plan)?;
    let common = git_lock::common_dir(primary, cancel).map_err(error)?;
    if fs::canonicalize(primary).map_err(error)? == fs::canonicalize(destination).map_err(error)? {
        return Err(error(
            "setup source and destination must be different checkouts of the same repository",
        ));
    }
    let source = fs_safety::Root::open(primary).map_err(error)?;
    let checkout = SetupCheckout::capture(destination, &common)?;
    after_checkout_capture();
    let target = &checkout.target;
    let mut result = SetupPreparation::default();
    let mut found = BTreeSet::new();
    let mut scanned = 0;
    for pattern in &plan.copy {
        let mut matched = BTreeSet::new();
        matches(
            &source,
            &pattern_components(pattern)?,
            Path::new(""),
            &mut scanned,
            &mut matched,
            cancel,
        )?;
        if matched.is_empty() {
            result.missing_patterns.push(pattern.clone());
        }
        found.extend(matched);
        if found.len() > COPY_LIMIT {
            return Err(error("copy matches exceed 10000 files"));
        }
    }
    checkout.check()?;
    let index_lock =
        GitFileLock::acquire_at(&checkout.admin, std::ffi::OsStr::new("index")).map_err(error)?;
    let index = SetupIndex::capture(&checkout.admin)?;
    let mut tracked = HashSet::new();
    // ls-files has no stdin pathspec support. Bound argv and output to the
    // selected candidates rather than reading an unrelated huge index.
    let mut pending = found.iter().peekable();
    while pending.peek().is_some() {
        check_cancel(cancel)?;
        let mut args: Vec<OsString> = ["ls-files", "--cached", "-z", "--"]
            .map(OsString::from)
            .into();
        let mut size = 0;
        while let Some(path) = pending.peek() {
            let length = path.as_os_str().as_encoded_bytes().len() + 1;
            if size + length > 32 * 1024 && size > 0 {
                break;
            }
            args.push(path.as_os_str().to_owned());
            size += length;
            pending.next();
        }
        let output = checkout.tracked(&index, args, cancel)?;
        if !output.success {
            return Err(error("could not read destination tracked files"));
        }
        tracked.extend(
            output
                .stdout
                .split(|b| *b == 0)
                .filter(|b| !b.is_empty())
                .map(|b| PathBuf::from(OsString::from_vec(b.to_vec()))),
        );
    }
    for path in found {
        check_cancel(cancel)?;
        checkout.check()?;
        index_lock.check().map_err(error)?;
        index.check(&checkout.admin)?;
        if tracked.contains(&path) {
            result.skipped_paths.push(SkippedCopy {
                path,
                reason: "tracked destination is never overwritten".into(),
            });
            continue;
        }
        let mut input = match fs_safety::open_beneath(&source, &path) {
            Ok(file) => file,
            Err(err) if err.is_not_found() => {
                result.skipped_paths.push(SkippedCopy {
                    path,
                    reason: "source disappeared".into(),
                });
                continue;
            }
            Err(err) => return Err(error(err)),
        };
        let permissions = CopyPermissions::capture(&input)?;
        let metadata = &permissions.metadata;
        if !metadata.is_file() || metadata.len() > FILE_LIMIT {
            return Err(error(format!(
                "{} is not a regular file up to 64 MiB",
                path.display()
            )));
        }
        // Establish anonymous-file support before creating copy directories.
        // Its inode stays out of other users' reach until exact no-replace
        // publication; a shared parent cannot replace a temporary source or
        // cleanup target.
        let mut output = fs_safety::create_anonymous_in(target, 0o600).map_err(error)?;
        let parent = fs_safety::create_directories_beneath(
            target,
            path.parent().unwrap_or(Path::new("")),
            0o700,
        )
        .map_err(error)?;
        if output.metadata().map_err(error)?.dev() != parent.metadata().map_err(error)?.dev() {
            return Err(error(
                "Setup copies cannot cross filesystems from their retained checkout",
            ));
        }
        let copied = (|| {
            let mut total = 0u64;
            let mut buffer = [0u8; 64 * 1024];
            loop {
                check_cancel(cancel)?;
                let read = input.read(&mut buffer).map_err(error)?;
                if read == 0 {
                    break;
                }
                total += read as u64;
                if total > FILE_LIMIT {
                    return Err(error("source grew beyond the copy limit"));
                }
                output.write_all(&buffer[..read]).map_err(error)?;
            }
            // Keep the temporary copy private while removing inherited ACL
            // identities and restoring the source group. Raising its mode
            // first could expose bytes to a destination's unrelated group or
            // named ACL user before the source's permissions replace them.
            permissions.apply(&input, &output)?;
            output.sync_all().map_err(error)?;
            check_cancel(cancel)?;
            checkout.check()?;
            index_lock.check().map_err(error)?;
            index.check(&checkout.admin)?;
            permissions.check(&input)?;
            before_copy_publication(&parent, &output, &path);
            fs_safety::link_anonymous_new(
                &parent,
                &mut output,
                path.file_name().expect("matched file has a name"),
            )
            .map_err(SetupError::Filesystem)
        })();
        match copied {
            Ok(()) => {
                fs_safety::sync_directory(&parent).map_err(error)?;
                result.copied.push(path);
            }
            Err(err) => {
                // Existing destination is always kept, including dangling symlinks.
                if matches!(&err, SetupError::Filesystem(cause) if cause.is_already_exists()) {
                    result.skipped_paths.push(SkippedCopy {
                        path,
                        reason: "destination already exists".into(),
                    });
                } else {
                    return Err(err);
                }
            }
        }
    }
    check_cancel(cancel)?;
    checkout.check()?;
    current(primary, plan)?;
    if !is_trusted(primary, plan, cancel)? {
        result.trust_required = true;
        return Ok(result);
    }
    result.command = plan.command();
    Ok(result)
}

/// The terminal that runs `command`, from [`SetupPreparation::command`], in
/// `worktree`. Its mark, `CAGENTS_WORKTREE_SETUP=1`, keeps an upgrade or
/// recovery from ever running it again.
pub fn launch_recipe(worktree: PathBuf, command: String) -> LaunchRecipe {
    LaunchRecipe {
        program: "/bin/sh".to_owned(),
        arguments: vec!["-c".to_owned(), command],
        working_directory: worktree,
        environment: [("CAGENTS_WORKTREE_SETUP".to_owned(), "1".to_owned())].into(),
        unset_environment: [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_PREFIX",
        ]
        .map(str::to_owned)
        .into(),
    }
}

/// Reads the setup file and its trust again from the primary checkout, and
/// succeeds only if `recipe` is exactly what they set up in its worktree now.
pub fn confirm(recipe: &LaunchRecipe, cancel: &CancellationToken) -> Result<(), SetupError> {
    let worktree = &recipe.working_directory;
    let primary = primary_checkout(worktree, cancel)?;
    let common = git_lock::common_dir(&primary, cancel).map_err(error)?;
    // Also refuses the primary checkout, which is not a linked one.
    let checkout = SetupCheckout::capture(worktree, &common)?;
    let plan = load(&primary)?.ok_or(SetupError::ConfigChanged)?;
    if !is_trusted(&primary, &plan, cancel)? {
        return Err(SetupError::TrustRequired);
    }
    let expected = plan
        .command()
        .map(|command| launch_recipe(worktree.clone(), command));
    if expected.as_ref() != Some(recipe) {
        return Err(SetupError::ConfigChanged);
    }
    // The trust was read after the file: neither may have changed since.
    current(&primary, &plan)?;
    checkout.check()
}

/// Generated `.cagents/worktree.toml` starter configuration inferred from a
/// repository's primary checkout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupTemplate {
    pub toml: String,
    pub copy: Vec<String>,
    pub setup: Vec<String>,
    pub detected: Vec<String>,
}

fn has_regular_file(root: &Path, name: &str) -> bool {
    fs::symlink_metadata(root.join(name))
        .map(|metadata| metadata.file_type().is_file())
        .unwrap_or(false)
}

fn has_dotenv_file(root: &Path) -> bool {
    let Ok(entries) = fs::read_dir(root) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return false;
        };
        (name == ".env" || name.starts_with(".env."))
            && !name.ends_with(".example")
            && !name.ends_with(".sample")
            && !name.ends_with(".template")
            && entry
                .file_type()
                .map(|kind| kind.is_file())
                .unwrap_or(false)
    })
}

fn format_toml_string_array(items: &[String]) -> String {
    let quoted: Vec<String> = items
        .iter()
        .map(|item| serde_json::to_string(item).unwrap_or_else(|_| format!("\"{item}\"")))
        .collect();
    format!("[{}]", quoted.join(", "))
}

/// Inspect `primary` and generate a starter `.cagents/worktree.toml` tailored
/// to the repository's detected toolchain and local env files.
pub fn generate_template(primary: &Path) -> SetupTemplate {
    let mut detected = Vec::new();
    let mut copy = Vec::new();
    let mut setup = Vec::new();

    if has_dotenv_file(primary) {
        detected.push("dotenv".to_owned());
        copy.push(".env".to_owned());
        copy.push(".env.*".to_owned());
    }
    if has_regular_file(primary, "mise.toml") || has_regular_file(primary, ".mise.toml") {
        detected.push("mise".to_owned());
        setup.push("mise trust".to_owned());
    }
    if has_regular_file(primary, "pnpm-lock.yaml") {
        detected.push("pnpm".to_owned());
        setup.push("pnpm install --frozen-lockfile".to_owned());
    } else if has_regular_file(primary, "yarn.lock") {
        detected.push("yarn".to_owned());
        setup.push("yarn install --frozen-lockfile".to_owned());
    } else if has_regular_file(primary, "bun.lock") || has_regular_file(primary, "bun.lockb") {
        detected.push("bun".to_owned());
        setup.push("bun install --frozen-lockfile".to_owned());
    } else if has_regular_file(primary, "package-lock.json") {
        detected.push("npm".to_owned());
        setup.push("npm ci".to_owned());
    } else if has_regular_file(primary, "package.json") {
        detected.push("node".to_owned());
        setup.push("npm install".to_owned());
    }
    if has_regular_file(primary, "uv.lock") {
        detected.push("uv".to_owned());
        setup.push("uv sync".to_owned());
    }

    let mut lines = vec![
        "# Worktree setup for linked checkouts created by cagents.".to_owned(),
        "# Review this file, then approve setup commands with `cagents work setup trust`."
            .to_owned(),
        String::new(),
    ];
    if copy.is_empty() {
        lines.push(
            "# Untracked files copied from the primary checkout into new worktrees:".to_owned(),
        );
        lines.push("# copy = [\".env\", \".env.*\"]".to_owned());
        lines.push("copy = []".to_owned());
    } else {
        lines.push(
            "# Untracked files copied from the primary checkout into new worktrees:".to_owned(),
        );
        lines.push(format!("copy = {}", format_toml_string_array(&copy)));
    }
    lines.push(String::new());
    if setup.is_empty() {
        lines.push(
            "# Shell commands run in order after copying (requires explicit trust):".to_owned(),
        );
        lines.push("# setup = [\"pnpm install\", \"mise trust\"]".to_owned());
        lines.push("setup = []".to_owned());
    } else {
        lines.push(
            "# Shell commands run in order after copying (requires explicit trust):".to_owned(),
        );
        lines.push(format!("setup = {}", format_toml_string_array(&setup)));
    }
    lines.push(String::new());

    SetupTemplate {
        toml: lines.join("\n"),
        copy,
        setup,
        detected,
    }
}

/// Write a generated `.cagents/worktree.toml` into `primary`, refusing
/// symlinks and refusing to overwrite an existing config unless `force` is set.
pub fn write_template(
    primary: &Path,
    template: &SetupTemplate,
    force: bool,
) -> Result<PathBuf, SetupError> {
    let dir = primary.join(".cagents");
    match fs::symlink_metadata(&dir) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
                return Err(error(format!(
                    "{} must be a real directory, not a symlink or file",
                    dir.display()
                )));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(&dir).map_err(error)?;
        }
        Err(err) => return Err(error(err)),
    }

    let path = primary.join(CONFIG_PATH);
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(error(format!(
                    "{} must be a regular file, not a symlink",
                    path.display()
                )));
            }
            if !force {
                return Err(error(format!(
                    "{} already exists (pass --force to overwrite)",
                    path.display()
                )));
            }
            fs::write(&path, &template.toml).map_err(error)?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            fs::write(&path, &template.toml).map_err(error)?;
        }
        Err(err) => return Err(error(err)),
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::fd::AsRawFd, os::unix::fs::symlink, process::Command};

    struct Fixture {
        _directory: tempfile::TempDir,
        primary: PathBuf,
        destination: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            Self::with_nested_destination(false)
        }
        fn with_nested_destination(nested: bool) -> Self {
            let directory = crate::test_fixture::tempdir().unwrap();
            let primary = directory.path().join("primary");
            let destination = if nested {
                primary.join(".worktrees/new")
            } else {
                directory.path().join("new")
            };
            fs::create_dir(&primary).unwrap();
            let fixture = Self {
                _directory: directory,
                primary,
                destination,
            };
            fixture.git(&["init", "-b", "main"]);
            fs::write(fixture.primary.join("tracked"), "committed").unwrap();
            fixture.git(&["add", "tracked"]);
            fixture.git(&[
                "-c",
                "user.name=Contract",
                "-c",
                "user.email=contract@example.invalid",
                "commit",
                "-m",
                "initial",
            ]);
            fixture.git(&[
                "worktree",
                "add",
                "--detach",
                fixture.destination.to_str().unwrap(),
            ]);
            fixture
        }
        fn git(&self, args: &[&str]) {
            let mut command = Command::new("git");
            for (key, _) in
                std::env::vars_os().filter(|(key, _)| key.as_encoded_bytes().starts_with(b"GIT_"))
            {
                command.env_remove(key);
            }
            let output = command
                .current_dir(&self.primary)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "core.fsmonitor=false",
                    "-c",
                    "init.templateDir=",
                    // Its cleanup in the background takes a worktree that is
                    // just being added for a dead one.
                    "-c",
                    "maintenance.auto=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        fn config(&self, text: &str) -> SetupPlan {
            fs::create_dir_all(self.primary.join(".cagents")).unwrap();
            fs::write(self.primary.join(CONFIG_PATH), text).unwrap();
            load(&self.primary).unwrap().unwrap()
        }
        fn prepare(&self, plan: &SetupPlan) -> Result<SetupPreparation, SetupError> {
            prepare(
                &self.primary,
                &self.destination,
                plan,
                false,
                &CancellationToken::new(),
            )
        }
    }

    /// The configuration `copy` alone, and with commands nobody has trusted:
    /// what a copy may touch must not depend on them.
    fn alone_and_with_untrusted_commands(copy: &str) -> [String; 2] {
        [
            copy.to_owned(),
            format!("{copy}\nsetup = 'touch setup-ran'"),
        ]
    }

    /// Untrusted commands are held back and copy-only plans have none.
    fn assert_no_command(plan: &SetupPlan, result: &SetupPreparation) {
        assert_eq!(result.command, None);
        assert_eq!(result.trust_required, plan.requires_trust());
    }

    #[test]
    fn parses_both_command_forms_and_rejects_unknown_or_escaping_config() {
        let fixture = Fixture::new();
        assert!(load(&fixture.primary).unwrap().is_none());
        assert_eq!(fixture.config("setup = 'pnpm i'\n").commands, ["pnpm i"]);
        assert_eq!(
            fixture.config("setup = ['one', 'two']\n").commands,
            ["one", "two"]
        );
        for text in [
            "copy = ['../secret']",
            "copy = ['.git/config']",
            "copy = ['/etc/passwd']",
            "copy = ['a//b']",
            "copy = ['[']",
            "setpu = 'oops'",
            "setup = ''",
            "copy = ['../secret']\nsetup = 'true'",
            "copy = ['.git/config']\nsetup = 'true'",
            "copy = ['/etc/passwd']\nsetup = 'true'",
        ] {
            fs::write(fixture.primary.join(CONFIG_PATH), text).unwrap();
            assert!(load(&fixture.primary).is_err(), "{text}");
        }
    }

    #[test]
    fn copies_preserve_modes_skip_missing_sources_and_never_overwrite_tracked_files() {
        for config in
            alone_and_with_untrusted_commands("copy = ['.env*', 'tracked', 'missing/local.toml']")
        {
            let fixture = Fixture::new();
            let plan = fixture.config(&config);
            fs::write(fixture.primary.join(".env"), "secret").unwrap();
            fs::set_permissions(
                fixture.primary.join(".env"),
                fs::Permissions::from_mode(0o640),
            )
            .unwrap();
            fs::write(fixture.primary.join("tracked"), "local change").unwrap();
            // Even a tracked file absent in the destination must not be recreated.
            fs::remove_file(fixture.destination.join("tracked")).unwrap();
            let result = fixture.prepare(&plan).unwrap();
            assert_no_command(&plan, &result);
            assert_eq!(result.copied, [PathBuf::from(".env")]);
            assert_eq!(
                fs::read(fixture.destination.join(".env")).unwrap(),
                b"secret"
            );
            assert_eq!(
                fs::metadata(fixture.destination.join(".env"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o640
            );
            assert!(!fixture.destination.join("tracked").exists());
            assert_eq!(result.skipped_paths[0].path, PathBuf::from("tracked"));
            assert_eq!(result.missing_patterns, ["missing/local.toml"]);
            let admin = git_lock::git_dir(&fixture.destination, &CancellationToken::new()).unwrap();
            assert!(!admin.join("index.lock").exists());
        }
    }

    #[test]
    fn retained_checkout_rejects_a_named_symlink_to_the_same_directory() {
        let fixture = Fixture::new();
        let common = git_lock::common_dir(&fixture.primary, &CancellationToken::new()).unwrap();
        let checkout = SetupCheckout::capture(&fixture.destination, &common).unwrap();
        let moved = fixture.destination.with_file_name("moved");
        fs::rename(&fixture.destination, &moved).unwrap();
        symlink(&moved, &fixture.destination).unwrap();
        assert!(
            checkout
                .check()
                .unwrap_err()
                .to_string()
                .contains("directory changed")
        );
        assert!(!moved.join(".env").exists());
    }

    #[test]
    fn retargeted_gitfile_cannot_prove_another_index_before_copy() {
        let fixture = Fixture::new();
        let unrelated = Fixture::new();
        let plan = fixture.config("copy = ['tracked']");
        fs::write(
            fixture.primary.join("tracked"),
            "local source that must stay absent",
        )
        .unwrap();
        fs::remove_file(fixture.destination.join("tracked")).unwrap();
        // B's index has no candidate at all. The old discovery-by-path reader
        // would prove B while its retained target still wrote into A.
        unrelated.git(&["rm", "tracked"]);
        let foreign = fs::read(unrelated.destination.join(".git")).unwrap();
        let foreign_admin =
            git_lock::git_dir(&unrelated.destination, &CancellationToken::new()).unwrap();
        // Ensure the linked foreign index, too, lacks the candidate.
        let foreign_index = fs::read(unrelated.primary.join(".git/index")).unwrap();
        fs::write(foreign_admin.join("index"), foreign_index).unwrap();
        let original_gitfile = fs::read(fixture.destination.join(".git")).unwrap();
        let result = prepare_with_checkpoint(
            &fixture.primary,
            &fixture.destination,
            &plan,
            false,
            &CancellationToken::new(),
            || fs::write(fixture.destination.join(".git"), &foreign).unwrap(),
        );
        fs::write(fixture.destination.join(".git"), original_gitfile).unwrap();
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Git identity changed")
        );
        assert!(!fixture.destination.join("tracked").exists());
        assert_eq!(
            fs::read(fixture.primary.join("tracked")).unwrap(),
            b"local source that must stay absent"
        );
    }

    #[test]
    fn pinned_index_reads_original_tracked_set_and_refuses_replaced_index_or_backlink() {
        let fixture = Fixture::new();
        let cancel = CancellationToken::new();
        let common = git_lock::common_dir(&fixture.primary, &cancel).unwrap();
        let checkout = SetupCheckout::capture(&fixture.destination, &common).unwrap();
        let _lock =
            GitFileLock::acquire_at(&checkout.admin, std::ffi::OsStr::new("index")).unwrap();
        let index = SetupIndex::capture(&checkout.admin).unwrap();
        let output = checkout
            .tracked(
                &index,
                ["ls-files", "--cached", "-z", "--", "tracked"]
                    .map(OsString::from)
                    .into(),
                &cancel,
            )
            .unwrap();
        assert!(output.success);
        assert_eq!(output.stdout, b"tracked\0");
        let original_index = fs::read(checkout.admin.path().join("index")).unwrap();
        fs::rename(
            checkout.admin.path().join("index"),
            checkout.admin.path().join("old-index"),
        )
        .unwrap();
        fs::write(checkout.admin.path().join("index"), original_index).unwrap();
        assert!(
            checkout
                .tracked(&index, vec!["ls-files".into()], &cancel)
                .unwrap_err()
                .to_string()
                .contains("index changed")
        );
        fs::write(
            checkout.admin.path().join("gitdir"),
            fixture.primary.join(".git").as_os_str().as_encoded_bytes(),
        )
        .unwrap();
        assert!(
            checkout
                .check()
                .unwrap_err()
                .to_string()
                .contains("Git identity changed")
        );
        assert!(!fixture.destination.join(".env").exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn setup_git_starts_in_the_retained_worktree_and_reads_the_retained_index() {
        let fixture = Fixture::new();
        let cancel = CancellationToken::new();
        let common = git_lock::common_dir(&fixture.primary, &cancel).unwrap();
        let checkout = SetupCheckout::capture(&fixture.destination, &common).unwrap();
        let index = SetupIndex::capture(&checkout.admin).unwrap();
        let git = checkout.git(&index).unwrap().env("PATH", ".");
        assert!(git.program.is_absolute());

        let moved = fixture.destination.with_file_name("moved");
        fs::rename(&fixture.destination, &moved).unwrap();
        fs::create_dir(&fixture.destination).unwrap();
        let index_path = checkout.admin.path().join("index");
        fs::rename(&index_path, index_path.with_file_name("old-index")).unwrap();
        fs::write(&index_path, "replacement").unwrap();

        let show_root = SystemProcessExecutor
            .execute(&git.clone().args(["rev-parse", "--show-toplevel"]), &cancel)
            .unwrap();
        assert!(show_root.success, "{show_root:?}");
        assert_eq!(
            show_root.stdout.strip_suffix(b"\n").unwrap(),
            moved.canonicalize().unwrap().as_os_str().as_encoded_bytes()
        );
        let listed = SystemProcessExecutor
            .execute(
                &git.args(["ls-files", "--cached", "-z", "--", "tracked"]),
                &cancel,
            )
            .unwrap();
        assert!(listed.success, "{listed:?}");
        assert_eq!(listed.stdout, b"tracked\0");
    }

    /// Git lists a submodule's main checkout, and a `--separate-git-dir` one,
    /// as the directory holding its own data, which has no setup file.
    #[test]
    fn setup_is_read_where_a_main_checkout_kept_apart_from_its_git_directory_is() {
        let source = Fixture::new();
        let fixture = Fixture::new();
        let root = fixture._directory.path().canonicalize().unwrap();
        let (kept, apart) = (root.join("kept"), root.join("apart"));
        fixture.git(&[
            "init",
            "--separate-git-dir",
            kept.to_str().unwrap(),
            apart.to_str().unwrap(),
        ]);
        fixture.git(&[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            source.primary.to_str().unwrap(),
            "module",
        ]);
        let module = root.join("primary/module");
        let cancel = CancellationToken::new();
        for (from, checkout) in [
            (module.clone(), &module),
            (root.join("primary/.git/modules/module"), &module),
            (apart.clone(), &apart),
        ] {
            assert_eq!(
                primary_checkout(&from, &cancel).unwrap(),
                *checkout,
                "from {}",
                from.display()
            );
        }
        // Nothing in this Git directory says where its checkout is.
        assert!(primary_checkout(&kept, &cancel).is_err());

        fixture.git(&["init", "--bare", root.join("bare.git").to_str().unwrap()]);
        assert_eq!(
            git_lock::primary_checkout(&root.join("bare.git"), &cancel),
            Ok(None)
        );
    }

    #[test]
    fn literal_copy_works_without_enumerating_primary_directory() {
        let fixture = Fixture::new();
        fs::write(fixture.primary.join(".env"), "secret").unwrap();
        let plan = fixture.config("copy = ['.env']");
        fs::set_permissions(&fixture.primary, fs::Permissions::from_mode(0o111)).unwrap();
        let result = fixture.prepare(&plan);
        fs::set_permissions(&fixture.primary, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(result.unwrap().copied, [PathBuf::from(".env")]);
        assert_eq!(
            fs::read(fixture.destination.join(".env")).unwrap(),
            b"secret"
        );
    }

    /// Linux keeps the output unnamed until publication, so no entry in the
    /// destination can stand in for it.
    #[cfg(target_os = "linux")]
    fn assert_unreachable_before_publication(parent: &fs_safety::Root, output: &fs::File) {
        assert_eq!(output.metadata().unwrap().nlink(), 0);
        assert!(
            !fs::read_dir(parent.path()).unwrap().any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .as_encoded_bytes()
                    .starts_with(b".cagents-tmp-")
            }),
            "the copied output must have no replaceable source entry"
        );
    }

    /// Darwin names the output once, inside a staging directory only this
    /// user can enter or change, and nowhere in the destination itself.
    #[cfg(target_os = "macos")]
    fn assert_unreachable_before_publication(parent: &fs_safety::Root, output: &fs::File) {
        let held = output.metadata().unwrap();
        assert_eq!(held.nlink(), 1);
        let mut staging = Vec::new();
        for entry in fs::read_dir(parent.path()).unwrap() {
            let entry = entry.unwrap();
            let metadata = fs::symlink_metadata(entry.path()).unwrap();
            assert_ne!(
                (metadata.dev(), metadata.ino()),
                (held.dev(), held.ino()),
                "the copied output must have no replaceable source entry"
            );
            if metadata.is_dir()
                && entry
                    .file_name()
                    .as_encoded_bytes()
                    .starts_with(b".cagents-tmp-")
            {
                assert_eq!(metadata.mode() & 0o7777, 0o700);
                staging.push(entry.path());
            }
        }
        let [staging] = staging.as_slice() else {
            panic!("expected one staging directory, found {staging:?}");
        };
        let names: Vec<_> = fs::read_dir(staging)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        let [named] = names.as_slice() else {
            panic!("expected the staged output alone, found {names:?}");
        };
        let named = fs::symlink_metadata(named).unwrap();
        assert_eq!((named.dev(), named.ino()), (held.dev(), held.ino()));
    }

    #[test]
    fn anonymous_copy_publishes_the_owned_inode_and_never_cleans_foreign_names() {
        use std::os::unix::fs::FileExt;
        for collision in [false, true] {
            let fixture = Fixture::new();
            fs::write(fixture.primary.join(".env"), "original private copy").unwrap();
            let plan = fixture.config("copy = ['.env']");
            fs::set_permissions(&fixture.destination, fs::Permissions::from_mode(0o2770)).unwrap();
            let outside = fixture.primary.parent().unwrap().join("outside");
            fs::write(&outside, "foreign destination").unwrap();
            let foreign = fixture.destination.join(".cagents-tmp-foreign");
            let mut retained = None;
            let result = prepare_with_checkpoints(
                &fixture.primary,
                &fixture.destination,
                &plan,
                false,
                &CancellationToken::new(),
                || {},
                |parent, output, path| {
                    assert_eq!(path, Path::new(".env"));
                    assert_unreachable_before_publication(parent, output);
                    retained = Some(output.try_clone().unwrap());
                    fs::write(&foreign, "foreign temporary lookalike").unwrap();
                    if collision {
                        symlink(&outside, fixture.destination.join(".env")).unwrap();
                    }
                },
            )
            .unwrap();
            let output = retained.unwrap();
            let mut bytes = vec![0; "original private copy".len()];
            assert_eq!(output.read_at(&mut bytes, 0).unwrap(), bytes.len());
            assert_eq!(bytes.as_slice(), b"original private copy");
            if collision {
                assert!(result.copied.is_empty());
                assert_eq!(result.skipped_paths[0].path, Path::new(".env"));
                assert_eq!(
                    fs::read_link(fixture.destination.join(".env")).unwrap(),
                    outside
                );
                assert_eq!(output.metadata().unwrap().nlink(), 0);
            } else {
                assert_eq!(result.copied, [PathBuf::from(".env")]);
                let named = fs::symlink_metadata(fixture.destination.join(".env")).unwrap();
                let held = output.metadata().unwrap();
                assert!(named.is_file());
                assert_eq!((named.dev(), named.ino()), (held.dev(), held.ino()));
                // A later replacement is not cleanup authority for the File.
                fs::remove_file(fixture.destination.join(".env")).unwrap();
                symlink(&outside, fixture.destination.join(".env")).unwrap();
            }
            drop(output);
            assert_eq!(
                fs::read_to_string(&foreign).unwrap(),
                "foreign temporary lookalike"
            );
            assert_eq!(fs::read_to_string(&outside).unwrap(), "foreign destination");
            assert_eq!(
                fs::read_link(fixture.destination.join(".env")).unwrap(),
                outside
            );
        }
        eprintln!("SETUP_ANONYMOUS_COPY_VERIFIED");
    }

    #[test]
    fn anonymous_copy_preserves_mode_under_restrictive_umask() {
        const CHILD: &str = "CAGENTS_SETUP_ANONYMOUS_UMASK_CHILD";
        if std::env::var_os(CHILD).as_deref() != Some(std::ffi::OsStr::new("1")) {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "worktree_setup::tests::anonymous_copy_preserves_mode_under_restrictive_umask",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("RUST_TEST_THREADS", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("SETUP_ANONYMOUS_UMASK_VERIFIED")
            );
            eprintln!("{}", String::from_utf8_lossy(&output.stderr));
            return;
        }
        // This is the sole selected test in a disposable subprocess; changing
        // its umask cannot affect the parent harness or another test thread.
        unsafe {
            libc::umask(0o077);
        }
        let fixture = Fixture::new();
        fs::write(fixture.primary.join(".env"), "private bytes").unwrap();
        fs::set_permissions(
            fixture.primary.join(".env"),
            fs::Permissions::from_mode(0o640),
        )
        .unwrap();
        let plan = fixture.config("copy = ['.env']");
        let result = fixture.prepare(&plan).unwrap();
        assert_eq!(result.copied, [PathBuf::from(".env")]);
        assert_eq!(
            fs::read(fixture.destination.join(".env")).unwrap(),
            b"private bytes"
        );
        assert_eq!(
            fs::metadata(fixture.destination.join(".env"))
                .unwrap()
                .mode()
                & 0o777,
            0o640
        );
        eprintln!("SETUP_ANONYMOUS_UMASK_VERIFIED");
    }

    #[test]
    fn changed_source_cannot_publish_new_private_bytes_with_old_permissions() {
        struct RewritingReader {
            input: fs::File,
            path: PathBuf,
            rewrite: Option<Vec<u8>>,
        }
        impl Read for RewritingReader {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                let count = self.input.read(buffer)?;
                if let Some(bytes) = self.rewrite.take() {
                    // A deterministic interleaving after the first read, with
                    // no sleep or dependence on the copy thread's scheduling.
                    fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600))?;
                    fs::write(&self.path, bytes)?;
                }
                Ok(count)
            }
        }
        let fixture = Fixture::new();
        let path = fixture.primary.join(".env");
        fs::write(&path, vec![b'p'; 65536]).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let input = fs::File::open(&path).unwrap();
        let snapshot = CopyPermissions::capture(&input).unwrap();
        let mut private = vec![b'p'; 65536];
        private.extend_from_slice(b"new private bytes");
        let mut reader = RewritingReader {
            input: input.try_clone().unwrap(),
            path: path.clone(),
            rewrite: Some(private),
        };
        let temporary = tempfile::NamedTempFile::new_in(&fixture.destination).unwrap();
        let mut output = temporary.reopen().unwrap();
        std::io::copy(&mut reader, &mut output).unwrap();
        assert!(
            fs::read(temporary.path())
                .unwrap()
                .ends_with(b"new private bytes")
        );
        assert!(
            snapshot
                .apply(&input, &output)
                .unwrap_err()
                .to_string()
                .contains("source changed")
        );
        assert_eq!(output.metadata().unwrap().mode() & 0o777, 0o600);
        assert!(!fixture.destination.join(".env").exists());
        assert!(fixture.destination.join("tracked").exists());
    }

    #[test]
    fn source_changes_after_permission_application_refuse_publication() {
        let fixture = Fixture::new();
        let path = fixture.primary.join(".env");
        fs::write(&path, "original bytes").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let input = fs::File::open(&path).unwrap();
        let snapshot = CopyPermissions::capture(&input).unwrap();
        let temporary = tempfile::NamedTempFile::new_in(&fixture.destination).unwrap();
        snapshot.apply(&input, temporary.as_file()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            snapshot
                .check(&input)
                .unwrap_err()
                .to_string()
                .contains("source changed")
        );
        assert!(!fixture.destination.join(".env").exists());
    }

    // POSIX ACLs are Linux's `system.posix_acl_*` extended attributes; Darwin
    // keeps ACLs outside xattrs, and its xattr calls take a position argument.
    #[cfg(target_os = "linux")]
    #[test]
    fn copy_preserves_restrictive_access_acl_and_removes_inherited_acl() {
        use std::os::fd::AsRawFd;
        fn write_acl(file: &fs::File, name: &std::ffi::CStr, value: &[u8]) -> bool {
            // SAFETY: file and both borrowed buffers outlive this call.
            let result = unsafe {
                libc::fsetxattr(
                    file.as_raw_fd(),
                    name.as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                )
            };
            if result == 0 {
                return true;
            }
            let error = std::io::Error::last_os_error();
            if matches!(error.raw_os_error(), Some(libc::EOPNOTSUPP | libc::EINVAL)) {
                eprintln!("SETUP_ACL_FIXTURE_UNSUPPORTED: {error}");
                return false;
            }
            panic!("could not set fixture ACL: {error}");
        }
        fn read_acl(file: &fs::File) -> Option<Vec<u8>> {
            let name = c"system.posix_acl_access";
            // SAFETY: file/name remain live; null with zero size queries length.
            let size = unsafe {
                libc::fgetxattr(file.as_raw_fd(), name.as_ptr(), std::ptr::null_mut(), 0)
            };
            if size < 0 {
                let error = std::io::Error::last_os_error();
                assert_eq!(error.raw_os_error(), Some(libc::ENODATA), "{error}");
                return None;
            }
            let mut value = vec![0u8; size as usize];
            // SAFETY: value is writable for its entire passed length.
            let read = unsafe {
                libc::fgetxattr(
                    file.as_raw_fd(),
                    name.as_ptr(),
                    value.as_mut_ptr().cast(),
                    value.len(),
                )
            };
            assert_eq!(read, size);
            Some(value)
        }
        let fixture = Fixture::new();
        fs::write(fixture.primary.join(".env.restricted"), "restricted").unwrap();
        fs::write(fixture.primary.join(".env.plain"), "plain").unwrap();
        let source = fs::File::open(fixture.primary.join(".env.restricted")).unwrap();
        // Linux POSIX ACL v2: group mode0640 is the readable mask; the owning
        // group itself has no access. A mode-only copy would broaden access.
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
        if !write_acl(&source, c"system.posix_acl_access", &acl) {
            return;
        }
        assert_eq!(
            source.metadata().unwrap().permissions().mode() & 0o777,
            0o640
        );
        let parent = fs::File::open(&fixture.destination).unwrap();
        assert!(write_acl(&parent, c"system.posix_acl_default", &acl));
        fs::set_permissions(
            fixture.primary.join(".env.plain"),
            fs::Permissions::from_mode(0o640),
        )
        .unwrap();
        let plan = fixture.config("copy = ['.env*']");
        assert_eq!(fixture.prepare(&plan).unwrap().copied.len(), 2);
        let restricted = fs::File::open(fixture.destination.join(".env.restricted")).unwrap();
        let plain = fs::File::open(fixture.destination.join(".env.plain")).unwrap();
        assert_eq!(read_acl(&restricted), Some(acl));
        assert_eq!(read_acl(&plain), None);
        assert_eq!(
            plain.metadata().unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(
            fs::read(fixture.destination.join(".env.restricted")).unwrap(),
            b"restricted"
        );
        assert_eq!(
            fs::read(fixture.destination.join(".env.plain")).unwrap(),
            b"plain"
        );
        println!("SETUP_ACL_COPY_VERIFIED");
    }

    // Capability qualification, separate from the ordinary same-group control:
    // cargo test --locked --no-default-features -p cagents --features host --lib worktree_setup::tests::copy_preserves_source_group_in_setgid_destination -- --exact --ignored --test-threads=1
    #[test]
    #[ignore = "requires an assignable distinct supplementary group and setgid/O_TMPFILE inheritance"]
    fn copy_preserves_source_group_in_setgid_destination() {
        use std::os::unix::fs::MetadataExt;
        let fixture = Fixture::new();
        fs::write(fixture.primary.join(".env"), "private source group").unwrap();
        fs::set_permissions(
            fixture.primary.join(".env"),
            fs::Permissions::from_mode(0o640),
        )
        .unwrap();
        let source_group = fs::metadata(fixture.primary.join(".env")).unwrap().gid();
        // SAFETY: null/zero queries the supplementary group count.
        let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
        assert!(count >= 0, "getgroups: {}", std::io::Error::last_os_error());
        let mut groups = vec![0 as libc::gid_t; count as usize];
        // SAFETY: groups is writable for count gid_t values.
        let actual_count = unsafe { libc::getgroups(count, groups.as_mut_ptr()) };
        assert!(
            actual_count >= 0,
            "getgroups: {}",
            std::io::Error::last_os_error()
        );
        assert!(
            actual_count as usize <= groups.len(),
            "supplementary groups changed"
        );
        groups.truncate(actual_count as usize);
        groups.sort_unstable();
        groups.dedup();
        let destination = fs::File::open(&fixture.destination).unwrap();
        let destination_owner = destination.metadata().unwrap().uid();
        let mut destination_group = None;
        for group in groups.into_iter().filter(|group| *group != source_group) {
            // Membership can survive a namespace mapping that prevents actual
            // assignment. Probe only this owned fixture, never process groups.
            // SAFETY: the directory descriptor is live; MAX keeps its owner.
            if unsafe { libc::fchown(destination.as_raw_fd(), libc::uid_t::MAX, group) } == 0 {
                let installed = destination.metadata().unwrap();
                assert_eq!(installed.uid(), destination_owner);
                assert_eq!(installed.gid(), group);
                destination_group = Some(group);
                break;
            }
            let error = std::io::Error::last_os_error();
            assert!(
                matches!(error.raw_os_error(), Some(libc::EPERM | libc::EINVAL)),
                "unexpected group-assignment failure: {error}"
            );
        }
        let destination_group = destination_group.expect(
            "SETUP_GROUP_CONTRAST_UNQUALIFIED: no assignable actual supplementary group distinct from the source",
        );
        assert_ne!(source_group, destination_group);
        destination
            .set_permissions(fs::Permissions::from_mode(0o2770))
            .unwrap();
        let metadata = destination.metadata().unwrap();
        assert_eq!(metadata.gid(), destination_group);
        assert_ne!(metadata.mode() & 0o2000, 0, "destination lost setgid");
        {
            // Match the production anonymous-copy creation, proving the group
            // that preserve_group must actually replace before publication.
            let root = fs_safety::Root::open(&fixture.destination).unwrap();
            let inherited = fs_safety::create_anonymous_in(&root, 0o600).unwrap();
            let inherited_group = inherited.metadata().unwrap().gid();
            assert_eq!(inherited_group, destination_group);
            assert_ne!(inherited_group, source_group);
        }
        let plan = fixture.config("copy = ['.env']");
        assert_eq!(
            fixture.prepare(&plan).unwrap().copied,
            vec![PathBuf::from(".env")]
        );
        let copied = fs::metadata(fixture.destination.join(".env")).unwrap();
        assert_eq!(copied.gid(), source_group);
        assert_eq!(copied.permissions().mode() & 0o777, 0o640);
        assert_eq!(
            fs::metadata(&fixture.destination).unwrap().gid(),
            destination_group
        );
        assert_eq!(
            fs::read(fixture.destination.join(".env")).unwrap(),
            b"private source group"
        );
        assert_ne!(destination.metadata().unwrap().mode() & 0o2000, 0);
        assert_eq!(
            fs::metadata(fixture.primary.join(".env")).unwrap().gid(),
            source_group
        );
        println!("SETUP_GROUP_COPY_VERIFIED");
    }

    #[test]
    fn copy_preserves_bytes_mode_and_matching_source_group() {
        // This ordinary copy control does not exercise group restoration:
        // preserve_group returns before fchown when both groups already match.
        let fixture = Fixture::new();
        fs::write(fixture.primary.join(".env"), "private source group").unwrap();
        fs::set_permissions(
            fixture.primary.join(".env"),
            fs::Permissions::from_mode(0o640),
        )
        .unwrap();
        let source_group = fs::metadata(fixture.primary.join(".env")).unwrap().gid();
        let destination_group = fs::metadata(&fixture.destination).unwrap().gid();
        assert_eq!(source_group, destination_group);
        let plan = fixture.config("copy = ['.env']");
        assert_eq!(
            fixture.prepare(&plan).unwrap().copied,
            vec![PathBuf::from(".env")]
        );
        let copied = fs::metadata(fixture.destination.join(".env")).unwrap();
        assert_eq!(copied.gid(), source_group);
        assert_eq!(copied.permissions().mode() & 0o777, 0o640);
        assert_eq!(
            fs::read(fixture.destination.join(".env")).unwrap(),
            b"private source group"
        );
        assert_eq!(
            fs::metadata(fixture.primary.join(".env")).unwrap().gid(),
            source_group
        );
        assert_eq!(
            fs::metadata(&fixture.destination).unwrap().gid(),
            destination_group
        );
    }

    #[test]
    fn recursive_globs_are_bounded_to_real_directories_and_copy_nested_files() {
        for config in alone_and_with_untrusted_commands("copy = ['config/**/*.pem']") {
            let fixture = Fixture::new();
            fs::create_dir_all(fixture.primary.join("config/nested")).unwrap();
            fs::write(fixture.primary.join("config/root.pem"), "root").unwrap();
            fs::write(fixture.primary.join("config/nested/cert.pem"), "cert").unwrap();
            let outside = fixture._directory.path().join("outside");
            fs::create_dir(&outside).unwrap();
            fs::write(outside.join("secret.pem"), "outside").unwrap();
            symlink(&outside, fixture.primary.join("config/link")).unwrap();
            symlink(
                outside.join("secret.pem"),
                fixture.primary.join("config/linked.pem"),
            )
            .unwrap();
            let plan = fixture.config(&config);
            let result = fixture.prepare(&plan).unwrap();
            assert_no_command(&plan, &result);
            assert_eq!(result.copied.len(), 2);
            assert_eq!(
                fs::read(fixture.destination.join("config/nested/cert.pem")).unwrap(),
                b"cert"
            );
            assert!(!fixture.destination.join("config/link").exists());
            assert!(!fixture.destination.join("config/linked.pem").exists());
        }
    }

    #[test]
    fn deep_glob_traversal_refuses_before_copy_and_keeps_created_checkout() {
        for config in alone_and_with_untrusted_commands("copy = ['**/.env']") {
            let fixture = Fixture::new();
            let mut directory = fixture.primary.clone();
            for _ in 0..SCAN_DEPTH_LIMIT + 2 {
                directory.push("nested");
            }
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join(".env"), "deep secret").unwrap();
            let plan = fixture.config(&config);
            assert!(
                fixture
                    .prepare(&plan)
                    .unwrap_err()
                    .to_string()
                    .contains("64 directory levels")
            );
            assert_eq!(fs::read(directory.join(".env")).unwrap(), b"deep secret");
            assert!(fixture.destination.join("tracked").exists());
            assert!(!fixture.destination.join("nested").exists());
        }
    }

    #[test]
    fn broad_globs_do_not_copy_other_managed_worktrees_or_the_destination() {
        for text in alone_and_with_untrusted_commands("copy = ['**/.env']") {
            let fixture = Fixture::with_nested_destination(true);
            let other = fixture.primary.join(".worktrees/other");
            fixture.git(&["worktree", "add", "--detach", other.to_str().unwrap()]);
            fs::write(fixture.primary.join(".env"), "primary secret").unwrap();
            fs::write(other.join(".env"), "other agent secret").unwrap();
            fs::write(fixture.primary.join(".git/.env"), "in the repository").unwrap();
            let config = fixture.primary.join("config");
            fs::create_dir_all(config.join(".git")).unwrap();
            fs::write(config.join(".env"), "nested config").unwrap();
            let plan = fixture.config(&text);
            let result = fixture.prepare(&plan).unwrap();
            assert_no_command(&plan, &result);
            assert_eq!(
                result.copied,
                [PathBuf::from(".env"), PathBuf::from("config/.env")]
            );
            assert_eq!(
                fs::read(fixture.destination.join("config/.env")).unwrap(),
                b"nested config"
            );
            assert_eq!(
                fs::read(fixture.destination.join(".env")).unwrap(),
                b"primary secret"
            );
            assert!(!fixture.destination.join(".worktrees").exists());
            assert_eq!(fs::read(other.join(".env")).unwrap(), b"other agent secret");
            // A second preparation must not feed the destination's new .env back
            // into a nested copy of itself.
            assert!(fixture.prepare(&plan).unwrap().copied.is_empty());
            assert!(!fixture.destination.join(".worktrees").exists());
        }
    }

    #[test]
    fn refuses_symlinked_destination_parent_and_keeps_outside_content() {
        for config in alone_and_with_untrusted_commands("copy = ['config/local']") {
            let fixture = Fixture::new();
            fs::create_dir(fixture.primary.join("config")).unwrap();
            fs::write(fixture.primary.join("config/local"), "source").unwrap();
            let outside = fixture._directory.path().join("outside");
            fs::create_dir(&outside).unwrap();
            symlink(&outside, fixture.destination.join("config")).unwrap();
            let plan = fixture.config(&config);
            assert!(fixture.prepare(&plan).is_err());
            assert!(!outside.join("local").exists());
            assert!(fixture.destination.exists());
        }
    }

    #[test]
    fn keeps_existing_untracked_and_dangling_symlink_destinations() {
        for config in alone_and_with_untrusted_commands("copy = ['.env*']") {
            let fixture = Fixture::new();
            fs::write(fixture.primary.join(".env"), "source").unwrap();
            fs::write(fixture.primary.join(".env.local"), "source local").unwrap();
            fs::write(fixture.destination.join(".env"), "existing").unwrap();
            symlink("missing", fixture.destination.join(".env.local")).unwrap();
            let plan = fixture.config(&config);
            let result = fixture.prepare(&plan).unwrap();
            assert_no_command(&plan, &result);
            assert!(result.copied.is_empty());
            assert_eq!(result.skipped_paths.len(), 2);
            assert_eq!(
                fs::read(fixture.destination.join(".env")).unwrap(),
                b"existing"
            );
            assert_eq!(
                fs::read_link(fixture.destination.join(".env.local")).unwrap(),
                PathBuf::from("missing")
            );
        }
    }

    #[test]
    fn explicit_trust_is_project_local_and_exact_config_changes_revoke_it() {
        let fixture = Fixture::new();
        fs::write(fixture.primary.join(".env"), "secret").unwrap();
        let plan = fixture.config("copy = ['.env']\nsetup = 'printf done > setup-result'");
        let token = CancellationToken::new();
        assert!(!is_trusted(&fixture.primary, &plan, &token).unwrap());
        let untrusted = fixture.prepare(&plan).unwrap();
        assert_eq!(untrusted.copied, [PathBuf::from(".env")]);
        assert!(untrusted.trust_required);
        assert_eq!(untrusted.command, None);
        trust(&fixture.primary, &plan, &token).unwrap();
        assert!(is_trusted(&fixture.primary, &plan, &token).unwrap());
        let preparation = fixture.prepare(&plan).unwrap();
        assert!(!preparation.trust_required);
        assert!(
            !fixture.destination.join("setup-result").exists(),
            "prepare must never run commands"
        );
        let output = Command::new("/bin/sh")
            .args(["-c", preparation.command.as_deref().unwrap()])
            .current_dir(&fixture.destination)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            fs::read(fixture.destination.join("setup-result")).unwrap(),
            b"done"
        );
        let other = Fixture::new();
        let same_plan = other.config("copy = ['.env']\nsetup = 'printf done > setup-result'");
        assert_eq!(plan.fingerprint, same_plan.fingerprint);
        assert!(!is_trusted(&other.primary, &same_plan, &token).unwrap());
        let changed = fixture.config("copy = ['.env']\nsetup = 'printf changed'");
        assert!(matches!(
            fixture.prepare(&plan),
            Err(SetupError::ConfigChanged)
        ));
        assert!(!is_trusted(&fixture.primary, &changed, &token).unwrap());
        assert!(matches!(
            trust(&fixture.primary, &plan, &token),
            Err(SetupError::ConfigChanged)
        ));
    }

    #[test]
    fn skip_has_no_io_and_cancel_keeps_created_checkout_usable() {
        let fixture = Fixture::new();
        let plan = fixture.config("setup = 'false'");
        let token = CancellationToken::new();
        token.cancel();
        let skipped = prepare(
            Path::new("/missing-primary"),
            Path::new("/missing-destination"),
            &plan,
            true,
            &token,
        )
        .unwrap();
        assert!(skipped.skipped);
        assert!(matches!(
            prepare(&fixture.primary, &fixture.destination, &plan, false, &token),
            Err(SetupError::Cancelled)
        ));
        assert!(fixture.destination.join("tracked").exists());
    }

    #[test]
    fn terminal_recipe_preserves_quotes_and_stops_after_failed_command() {
        let fixture = Fixture::new();
        let plan = fixture.config(
            "setup = [\"printf '%s' \\\"a'b\\\" > quoted\", 'false', 'touch should-not-exist']",
        );
        trust(&fixture.primary, &plan, &CancellationToken::new()).unwrap();
        let result = fixture.prepare(&plan).unwrap();
        let output = Command::new("/bin/sh")
            .args(["-c", result.command.as_deref().unwrap()])
            .current_dir(&fixture.destination)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert_eq!(
            fs::read(fixture.destination.join("quoted")).unwrap(),
            b"a'b"
        );
        assert!(!fixture.destination.join("should-not-exist").exists());
        assert!(fixture.destination.join("tracked").exists());
    }

    #[test]
    fn inherited_git_environment_cannot_redirect_setup() {
        const CHILD_PRIMARY: &str = "CAGENTS_SETUP_TEST_PRIMARY";
        const CHILD_DESTINATION: &str = "CAGENTS_SETUP_TEST_DESTINATION";
        const MARKER: &str = "SETUP_ENV_BOUNDARY_VERIFIED";
        if let Some(primary) = std::env::var_os(CHILD_PRIMARY) {
            let primary = PathBuf::from(primary);
            let destination = PathBuf::from(std::env::var_os(CHILD_DESTINATION).unwrap());
            let plan = load(&primary).unwrap().unwrap();
            let cancel = CancellationToken::new();
            assert!(!is_trusted(&primary, &plan, &cancel).unwrap());
            let untrusted = prepare(&primary, &destination, &plan, false, &cancel).unwrap();
            assert!(untrusted.trust_required);
            assert_eq!(untrusted.command, None);
            fs::remove_file(destination.join(".env")).unwrap();
            // Explicit approval here must update this clone, not inherited GIT_DIR.
            trust(&primary, &plan, &cancel).unwrap();
            let prepared = prepare(&primary, &destination, &plan, false, &cancel).unwrap();
            assert_eq!(prepared.copied, [PathBuf::from(".env")]);
            assert_eq!(prepared.skipped_paths[0].path, PathBuf::from("tracked"));
            assert!(!destination.join("tracked").exists());
            println!("{MARKER}");
            return;
        }
        let fixture = Fixture::new();
        let other = Fixture::new();
        let config = "copy = ['.env', 'tracked']\nsetup = 'printf setup'";
        fixture.config(config);
        let other_plan = other.config(config);
        trust(&other.primary, &other_plan, &CancellationToken::new()).unwrap();
        fs::write(fixture.primary.join(".env"), "secret").unwrap();
        fs::write(
            fixture.primary.join("tracked"),
            "must not restore deleted tracked file",
        )
        .unwrap();
        fs::remove_file(fixture.destination.join("tracked")).unwrap();
        // Isolate environment mutation in a subprocess so other parallel tests
        // never inherit these intentionally hostile redirections.
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "worktree_setup::tests::inherited_git_environment_cannot_redirect_setup",
                "--nocapture",
            ])
            .env(CHILD_PRIMARY, &fixture.primary)
            .env(CHILD_DESTINATION, &fixture.destination)
            .env("GIT_DIR", other.primary.join(".git"))
            .env("GIT_WORK_TREE", &other.primary)
            .env("GIT_COMMON_DIR", other.primary.join(".git"))
            .env(
                "GIT_INDEX_FILE",
                fixture._directory.path().join("missing-index"),
            )
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains(MARKER));
    }

    #[test]
    fn symlinked_config_cannot_supply_a_setup_plan() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.primary.join(".cagents")).unwrap();
        let external = fixture._directory.path().join("external.toml");
        fs::write(&external, "setup = 'false'").unwrap();
        symlink(&external, fixture.primary.join(CONFIG_PATH)).unwrap();
        assert!(load(&fixture.primary).is_err());
    }

    #[test]
    fn generate_and_write_template_detects_stack_and_round_trips_through_load() {
        let fixture = Fixture::new();
        fs::write(fixture.primary.join(".env"), "SECRET=1\n").unwrap();
        fs::write(fixture.primary.join("mise.toml"), "[tools]\n").unwrap();
        fs::write(
            fixture.primary.join("pnpm-lock.yaml"),
            "lockfileVersion: '9.0'\n",
        )
        .unwrap();

        let template = generate_template(&fixture.primary);
        assert_eq!(template.detected, vec!["dotenv", "mise", "pnpm"]);
        assert_eq!(template.copy, vec![".env", ".env.*"]);
        assert_eq!(
            template.setup,
            vec!["mise trust", "pnpm install --frozen-lockfile"]
        );

        let written = write_template(&fixture.primary, &template, false).unwrap();
        assert_eq!(written, fixture.primary.join(CONFIG_PATH));

        // Second write without --force must fail; with --force must succeed.
        assert!(write_template(&fixture.primary, &template, false).is_err());
        assert!(write_template(&fixture.primary, &template, true).is_ok());

        let loaded = load(&fixture.primary)
            .unwrap()
            .expect("generated config must load");
        assert_eq!(loaded.copy, template.copy);
        assert_eq!(loaded.commands, template.setup);
    }

    #[test]
    fn generate_template_for_plain_repo_round_trips_as_empty_valid_config() {
        let fixture = Fixture::new();
        let template = generate_template(&fixture.primary);
        assert!(template.detected.is_empty());
        assert!(template.copy.is_empty());
        assert!(template.setup.is_empty());
        write_template(&fixture.primary, &template, false).unwrap();
        let loaded = load(&fixture.primary)
            .unwrap()
            .expect("empty template must still parse cleanly");
        assert!(loaded.copy.is_empty());
        assert!(loaded.commands.is_empty());
        assert!(!loaded.requires_trust());
    }
}
