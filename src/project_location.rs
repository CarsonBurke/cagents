//! Shared filesystem discovery for project opens in the CLI and native UI.

use std::{
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[cfg(any(feature = "ui", feature = "host", not(test)))]
use crate::repository::{WorktreeRecord, stable_worktree_id, worktree_birth_time};
use crate::{git_requirement, model::ProjectKind, workspace_model::primary_checkout};

use cagents_repository::git_read;
pub(crate) use cagents_repository::project_location::GIT_REPOSITORY_ENVIRONMENT;
use cagents_repository::project_location::named_git_directory;
pub use cagents_repository::project_location::{
    GitDirectories, claimed_repository, common_directory, files_written, find_common_directory,
    git_directories, own_git_directory, recorded_repository,
};

#[derive(Debug, PartialEq, Eq)]
pub struct ProjectLocation {
    pub key: PathBuf,
    pub kind: ProjectKind,
}

/// The kind of the open project kept under a path, if one is.
pub type OpenProjects<'a> = &'a dyn Fn(&Path) -> Option<ProjectKind>;

impl ProjectLocation {
    /// The open project kept under exactly `folder`, as it is on disk now.
    /// One opened as a folder that has since become a repository's main
    /// checkout is a Git project under the key it has, unless that repository
    /// is open on its own, and a folder again without its `.git`. One that
    /// can't be told stays what it was.
    pub fn recorded(folder: PathBuf, kind: ProjectKind, open: OpenProjects) -> Self {
        let kind = match kind {
            ProjectKind::Folder
                if open(&folder.join(".git")).is_none() && is_main_checkout(&folder) =>
            {
                ProjectKind::Git
            }
            ProjectKind::Git if matches!(recorded_repository(&folder), Ok(None)) => {
                ProjectKind::Folder
            }
            kind => kind,
        };
        Self { key: folder, kind }
    }

    /// The project once kept under `folder` and closed, whose folder has become
    /// a repository's main checkout. It reopens under the key it had, with what
    /// is still recorded for it, unless the repository has been its own project.
    pub fn reopened(
        folder: PathBuf,
        open: OpenProjects,
        closed: &dyn Fn(&Path) -> bool,
    ) -> Option<Self> {
        (closed(&folder) && !closed(&folder.join(".git")))
            .then(|| Self::recorded(folder, ProjectKind::Folder, open))
            .filter(|location| location.kind == ProjectKind::Git)
    }

    /// This discovered location, or the open project that already stands for
    /// its repository under its main checkout's path.
    pub fn among(self, open: OpenProjects) -> Self {
        let Some(folder) = (self.kind == ProjectKind::Git && open(&self.key).is_none())
            .then(|| main_checkout_of(&self.key))
            .flatten()
        else {
            return self;
        };
        match open(folder) {
            Some(kind) => match Self::recorded(folder.to_path_buf(), kind, open) {
                recorded if recorded.kind == ProjectKind::Git => recorded,
                _ => self,
            },
            None => self,
        }
    }
}

/// The folder whose own `.git` the common Git directory `common` is.
pub fn main_checkout_of(common: &Path) -> Option<&Path> {
    common
        .file_name()
        .filter(|name| *name == ".git")
        .and_then(|_| common.parent())
}

/// Whether Git itself takes `folder` for the main checkout of the repository
/// in its own `.git`. Starts no Git process where there is no such directory.
pub fn is_main_checkout(folder: &Path) -> bool {
    own_git_directory(folder).is_some_and(|common| {
        primary_git_checkout(folder, &common, &Default::default()).as_deref() == Some(folder)
    })
}

/// Preserve an already-open project's key before interpreting Git metadata.
/// Otherwise checkouts and linked worktrees resolve to one Git key.
pub fn resolve(
    path: &Path,
    model: Option<&crate::workspace_model::WorkspaceModel>,
) -> Result<ProjectLocation, String> {
    let from = fs::canonicalize(path).map_err(|error| error.to_string())?;
    let open = |path: &Path| {
        model
            .and_then(|model| model.project(path))
            .map(|project| project.kind)
    };
    if let Some(kind) = open(&from) {
        return Ok(ProjectLocation::recorded(from, kind, &open));
    }
    let closed = |path: &Path| {
        model.is_some_and(|model| model.closed_projects.iter().any(|closed| closed == path))
    };
    if let Some(location) = ProjectLocation::reopened(from.clone(), &open, &closed) {
        return Ok(location);
    }
    discover(&from).map(|location| location.among(&open))
}

/// Resolve the existing part of an absolute path through the filesystem,
/// retaining absent components. A `..` after a symlink refers to the target's
/// parent, even if the checkout farther along the path is gone.
pub fn canonicalize_with_missing_tail(path: &Path) -> io::Result<PathBuf> {
    use std::path::Component;

    let mut prefix = path.components();
    let mut tail = Vec::new();
    let mut resolved = loop {
        match prefix.as_path().canonicalize() {
            Ok(resolved) => break resolved,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let Some(component) = prefix.next_back() else {
                    return Err(error);
                };
                tail.push(component);
            }
            Err(error) => return Err(error),
        }
    };
    for component in tail.into_iter().rev() {
        if component == Component::ParentDir {
            resolved.pop();
            continue;
        }
        resolved.push(component);
        match resolved.canonicalize() {
            Ok(path) => resolved = path,
            // A dangling symlink has a directory entry. Guessing which
            // project it names would turn a broken path into a destructive edit.
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && fs::symlink_metadata(&resolved)
                        .is_err_and(|missing| missing.kind() == io::ErrorKind::NotFound) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(resolved)
}

/// Structured failure from project/checkout discovery so UI surfaces can show
/// plain-language reasons without leaking raw paths, `io::Error` codes, or Git
/// stderr, while CLI/host callers still get the full `Display` message.
#[derive(Debug)]
pub enum DiscoverError {
    ResolveFolder {
        path: PathBuf,
        error: io::Error,
    },
    NotADirectory {
        path: PathBuf,
    },
    RunGit {
        error: io::Error,
    },
    /// The folder is a repository, and this computer has no Git to read it.
    GitMissing,
    /// Git can't read projects as cagents does; `version` as it says it.
    GitTooOld {
        version: String,
    },
    InvalidGitPath(&'static str),
    ResolveGitDirectory {
        key: String,
        error: io::Error,
    },
    ReadFolder {
        path: PathBuf,
        error: io::Error,
    },
    InspectPath {
        path: PathBuf,
        error: io::Error,
    },
    GitDiscoveryFailed {
        directory: PathBuf,
        /// Exactly what Git said, for a window to read the command it names
        /// from. Show the error's `Display` instead.
        diagnostic: String,
    },
}

impl std::fmt::Display for DiscoverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ResolveFolder { path, error } => {
                write!(f, "could not resolve folder {}: {error}", path.display())
            }
            Self::NotADirectory { path } => write!(f, "`{}` is not a directory", path.display()),
            Self::RunGit { error } => write!(f, "could not run git: {error}"),
            Self::GitMissing => f.write_str(git_requirement::missing()),
            Self::GitTooOld { version } => f.write_str(&git_requirement::too_old(version)),
            Self::InvalidGitPath(message) => f.write_str(message),
            Self::ResolveGitDirectory { key, error } => {
                write!(f, "could not resolve Git directory {key}: {error}")
            }
            Self::ReadFolder { path, error } => {
                write!(f, "could not read folder {}: {error}", path.display())
            }
            Self::InspectPath { path, error } => {
                write!(f, "could not inspect {}: {error}", path.display())
            }
            Self::GitDiscoveryFailed {
                directory,
                diagnostic,
            } => write!(
                f,
                "could not discover project {}: {}",
                directory.display(),
                cagents_os::credentials::lines_without_credentials(diagnostic)
            ),
        }
    }
}

impl std::error::Error for DiscoverError {}

/// Git projects use the common metadata directory; plain folders use their
/// canonical directory. Only Git's specific no-repository answer permits the
/// latter, and existing metadata must not be hidden by that fallback.
pub fn discover(path: &Path) -> Result<ProjectLocation, String> {
    discover_with_context(path, true).map_err(|error| error.to_string())
}

/// Resolve a path selected in the application independently of the Git
/// environment of the shell that launched it, like the full repository read.
pub fn discover_checkout(path: &Path) -> Result<ProjectLocation, DiscoverError> {
    discover_with_context(path, false)
}

fn discover_with_context(
    path: &Path,
    inherit_git_context: bool,
) -> Result<ProjectLocation, DiscoverError> {
    let directory = fs::canonicalize(path).map_err(|error| DiscoverError::ResolveFolder {
        path: path.to_path_buf(),
        error,
    })?;
    if !directory.is_dir() {
        return Err(DiscoverError::NotADirectory { path: directory });
    }
    let mut command = Command::new("git");
    command.args(git_read::locating(&directory));
    if !inherit_git_context {
        for variable in GIT_REPOSITORY_ENVIRONMENT {
            command.env_remove(variable);
        }
    }
    let output = match command
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .env("LC_ALL", "C")
        .current_dir(&directory)
        .stdin(Stdio::null())
        .output()
    {
        Ok(output) => output,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return without_git(directory, inherit_git_context);
        }
        Err(error) => {
            // Git starts in the folder, so one that may not be entered fails here.
            if let Err(error) = fs::symlink_metadata(directory.join(".")) {
                return Err(DiscoverError::ReadFolder {
                    path: directory,
                    error,
                });
            }
            return Err(DiscoverError::RunGit { error });
        }
    };
    if output.status.success() {
        if let Some(version) = git_requirement::outdated(Path::new("git")) {
            return Err(DiscoverError::GitTooOld { version });
        }
        let key = String::from_utf8(output.stdout).map_err(|_| {
            DiscoverError::InvalidGitPath("git reported a repository path that is not valid UTF-8")
        })?;
        // Git writes one output newline; whitespace before it belongs to the
        // directory name, including a newline at the end of that name.
        let key = key.strip_suffix('\n').unwrap_or(&key);
        if key.is_empty() {
            return Err(DiscoverError::InvalidGitPath(
                "git reported an empty repository path",
            ));
        }
        let key = fs::canonicalize(key).map_err(|error| DiscoverError::ResolveGitDirectory {
            key: key.to_owned(),
            error,
        })?;
        remember_checkout(&directory, &key);
        return Ok(ProjectLocation {
            key,
            kind: ProjectKind::Git,
        });
    }
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    let diagnostic = diagnostic.trim();
    let missing = diagnostic
        == "fatal: not a git repository (or any of the parent directories): .git"
        || (diagnostic
            .starts_with("fatal: not a git repository (or any parent up to mount point ")
            && diagnostic.ends_with(
                ")\nStopping at filesystem boundary (GIT_DISCOVERY_ACROSS_FILESYSTEM not set).",
            ));
    if git_requirement::is_macos_stand_in(diagnostic) {
        return without_git(directory, inherit_git_context);
    }
    if missing && !has_git_metadata(&directory, inherit_git_context)? {
        return plain_folder(directory);
    }
    // A folder of another user's is trusted first, with the command Git names.
    if !diagnostic.starts_with("fatal: detected dubious ownership in repository at '")
        && let Some(closed) = closed_to_account(&directory)
    {
        return Err(closed);
    }
    Err(DiscoverError::GitDiscoveryFailed {
        directory,
        diagnostic: diagnostic.to_owned(),
    })
}

/// What the account isn't allowed to read of the project at `directory`, for a
/// Git that failed there. Git takes a repository it may not read for none, so
/// this asks the files themselves. It reads the disk, so never on the
/// interface's thread.
pub fn closed_to_account(directory: &Path) -> Option<DiscoverError> {
    let inspected =
        |path: PathBuf| refused(&path).map(|error| DiscoverError::InspectPath { path, error });
    let repository_itself = directory.file_name().is_some_and(|name| name == ".git");
    if !repository_itself && let Some(error) = refused(directory) {
        return Some(DiscoverError::ReadFolder {
            path: directory.to_path_buf(),
            error,
        });
    }
    let marker = directory
        .ancestors()
        .map(marker_at)
        .find(|marker| crate::git_marker::present(marker).unwrap_or(true))
        // A bare repository has no marker.
        .unwrap_or_else(|| directory.to_path_buf());
    if let Some(closed) = inspected(marker.clone()) {
        return Some(closed);
    }
    let closed_in = |metadata: &Path| {
        REPOSITORY_ENTRIES
            .iter()
            .find_map(|name| inspected(metadata.join(name)))
    };
    if marker.is_dir() {
        return closed_in(&marker);
    }
    // A linked worktree's repository is in another folder, which is the one to
    // name. The outermost folder that may not be entered hides all within it.
    let private = named_git_directory(&marker)?;
    let outermost = private
        .ancestors()
        .filter_map(|path| Some((path, entry_refused(path)?)))
        .last();
    if let Some((path, error)) = outermost {
        return Some(DiscoverError::ReadFolder {
            path: fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()),
            error,
        });
    }
    let private = fs::canonicalize(private).ok()?;
    closed_in(&private).or_else(|| closed_in(&git_directories(marker.parent()?)?.common))
}

/// What Git reads to take a directory for a repository, where it's there.
const REPOSITORY_ENTRIES: [&str; 6] = [
    "HEAD",
    "commondir",
    "objects",
    "refs",
    "config",
    "config.worktree",
];

/// Why Git may not use `path`: a file it can't read, or a folder it can't
/// enter. It need not list one.
fn refused(path: &Path) -> Option<io::Error> {
    match fs::metadata(path) {
        Ok(entry) if entry.is_dir() => entry_refused(path),
        Ok(entry) if entry.is_file() => fs::File::open(path).err().filter(is_refusal),
        // Opening a pipe would wait for its writer.
        Ok(_) => None,
        Err(error) => Some(error).filter(is_refusal),
    }
}

/// Why the account may not enter the folder at `path`, which may be one it can
/// enter without listing, as a shared `/home` often is.
fn entry_refused(path: &Path) -> Option<io::Error> {
    fs::symlink_metadata(path.join("."))
        .err()
        .filter(is_refusal)
}

fn is_refusal(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::PermissionDenied
}

/// A plain folder needs no Git, so it opens on a computer that has none.
fn without_git(
    directory: PathBuf,
    inherit_git_context: bool,
) -> Result<ProjectLocation, DiscoverError> {
    if has_git_metadata(&directory, inherit_git_context)? {
        return Err(DiscoverError::GitMissing);
    }
    plain_folder(directory)
}

fn plain_folder(directory: PathBuf) -> Result<ProjectLocation, DiscoverError> {
    // Verify that the selected folder is readable as well as searchable.
    fs::read_dir(&directory).map_err(|error| DiscoverError::ReadFolder {
        path: directory.clone(),
        error,
    })?;
    Ok(ProjectLocation {
        key: directory,
        kind: ProjectKind::Folder,
    })
}

fn exists(path: &Path) -> Result<bool, DiscoverError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(DiscoverError::InspectPath {
            path: path.to_path_buf(),
            error,
        }),
    }
}

fn has_git_metadata(directory: &Path, inherit_git_context: bool) -> Result<bool, DiscoverError> {
    if inherit_git_context
        && ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR"]
            .iter()
            .any(|name| std::env::var_os(name).is_some())
    {
        return Ok(true);
    }
    for ancestor in directory.ancestors() {
        let marker = marker_at(ancestor);
        if crate::git_marker::present(&marker).map_err(|error| DiscoverError::InspectPath {
            path: marker,
            error,
        })? || (exists(&ancestor.join("HEAD"))?
            && (exists(&ancestor.join("objects"))? || exists(&ancestor.join("refs"))?))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Where Git keeps the metadata of a checkout at `directory`, which may be
/// that metadata itself.
fn marker_at(directory: &Path) -> PathBuf {
    if directory.file_name().is_some_and(|name| name == ".git") {
        directory.to_owned()
    } else {
        directory.join(".git")
    }
}

/// Where a directory sits: the checkout containing it and the open project it
/// belongs to. Read from the filesystem as Git discovers a repository, without
/// running Git, so listing many sessions stays cheap.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Placement {
    pub worktree: Option<PathBuf>,
    pub project: Option<PathBuf>,
}

#[cfg(feature = "host")]
pub fn place(path: &Path, model: &crate::workspace_model::WorkspaceModel) -> Placement {
    place_among(path, &model.projects)
}

/// [`place`] among `projects`, for a client that read the open projects
/// rather than the whole workspace model.
pub fn place_among(path: &Path, projects: &[crate::workspace_model::ModelProject]) -> Placement {
    let Ok(directory) = fs::canonicalize(path) else {
        return Placement::default();
    };
    placed(&directory, &|candidate: &Path| {
        projects
            .iter()
            .find(|project| project.repository == candidate)
            .map(|project| project.kind)
    })
}

fn placed(directory: &Path, opened: OpenProjects) -> Placement {
    let checkout = checkout(directory);
    // An open folder keeps its own identity, as in `resolve`, and the nearest
    // open project wins over an enclosing one: a folder inside the checkout,
    // then the checkout's repository, then whatever holds the checkout.
    let Some((worktree, common)) = checkout else {
        let project = directory
            .ancestors()
            .find(|ancestor| opened(ancestor).is_some())
            .map(Path::to_path_buf);
        return Placement {
            worktree: None,
            project,
        };
    };
    let project = directory
        .ancestors()
        .take_while(|ancestor| ancestor.starts_with(&worktree))
        .find(|ancestor| opened(ancestor).is_some())
        .map(Path::to_path_buf)
        .or_else(|| {
            main_checkout_of(&common)
                .filter(|folder| opened(folder) == Some(ProjectKind::Git))
                .map(Path::to_path_buf)
        })
        .or_else(|| opened(&common).is_some().then_some(common))
        // A submodule or a clone nested in an open repository is not opened
        // itself; it belongs to the project of the checkout around it, which
        // is nearer than any folder enclosing that checkout.
        .or_else(|| {
            worktree
                .parent()
                .and_then(|parent| placed(parent, opened).project)
        });
    Placement {
        worktree: Some(worktree),
        project,
    }
}

/// The working tree that contains `directory` and its Git common directory.
fn checkout(directory: &Path) -> Option<(PathBuf, PathBuf)> {
    directory.ancestors().find_map(|ancestor| {
        git_directories(ancestor).map(|directories| (ancestor.to_path_buf(), directories.common))
    })
}

/// Where a Git directory kept apart from its checkout names that checkout,
/// if Git's own `core.worktree` doesn't. What it says is checked when it is
/// read, so one that is out of date only stops helping.
const CHECKOUT_RECORD: &str = "cagents-checkout";

/// Keeps the main checkout that `selected` is in with its `repository`, where
/// nothing leads back to one. Git writes no way there for
/// `--separate-git-dir`, and the project is known by that directory from here
/// on, in every window and after a restart.
fn remember_checkout(selected: &Path, repository: &Path) {
    let cancellation = Default::default();
    if let Some(root) = separate_checkout(selected, repository, &cancellation)
        && primary_git_checkout(repository, repository, &cancellation).is_none()
    {
        record_checkout(repository, &root);
    }
}

/// Has the project at `repository` found by the checkout that `selected` is
/// in from now on, because the person opened that one. A copied checkout names
/// the same Git directory as the one it was copied from, and only this tells
/// which of them they work in.
pub fn remember_opened_checkout(selected: &Path, repository: &Path) {
    let cancellation = Default::default();
    if let Some(root) = separate_checkout(selected, repository, &cancellation)
        && primary_git_checkout(repository, repository, &cancellation).as_ref() != Some(&root)
    {
        record_checkout(repository, &root);
    }
}

/// The main checkout that `selected` is in, for a `repository` whose path
/// doesn't name it.
fn separate_checkout(
    selected: &Path,
    repository: &Path,
    cancellation: &crate::process::CancellationToken,
) -> Option<PathBuf> {
    if primary_checkout(repository) != repository {
        return None;
    }
    let (root, _) = checkout(selected)?;
    works_as_primary(&root, repository, cancellation).then_some(root)
}

/// Whether `root` is the main checkout of `repository`, and Git run there
/// works on its files. A submodule that was moved by hand still names its Git
/// directory, whose `core.worktree` names the folder it was moved from.
fn works_as_primary(
    root: &Path,
    repository: &Path,
    cancellation: &crate::process::CancellationToken,
) -> bool {
    is_primary_checkout(root, repository)
        && verified_root(root, repository, cancellation).as_deref() == Some(root)
}

fn record_checkout(repository: &Path, root: &Path) {
    // One that can't be written leaves the project as it was without it.
    if let Err(error) = write_checkout_record(repository, root) {
        tracing::debug!(repository = %repository.display(), %error, "Main checkout not recorded");
    }
}

/// Whoever may read or write the repository may do so with its record, as Git
/// has it for a repository that several people share.
fn write_checkout_record(repository: &Path, root: &Path) -> io::Result<()> {
    use std::{
        io::Write,
        os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    };

    let shared = fs::metadata(repository)?.permissions().mode() & 0o666;
    let mut temporary = tempfile::Builder::new()
        .prefix(CHECKOUT_RECORD)
        .tempfile_in(repository)?;
    temporary.write_all(root.as_os_str().as_bytes())?;
    temporary
        .as_file()
        .set_permissions(fs::Permissions::from_mode(shared))?;
    temporary
        .persist(repository.join(CHECKOUT_RECORD))
        .map_err(|error| error.error)?;
    Ok(())
}

/// The main checkout recorded for `repository` when it was last opened, as
/// long as it still is that.
pub(crate) fn remembered_checkout(
    repository: &Path,
    cancellation: &crate::process::CancellationToken,
) -> Option<PathBuf> {
    use std::{
        io::Read,
        os::unix::{ffi::OsStringExt, fs::OpenOptionsExt},
    };

    // Far more than any path takes. An unusual entry must not hold this up.
    const MAX_RECORD: u64 = 64 * 1024;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(repository.join(CHECKOUT_RECORD))
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut recorded = Vec::new();
    file.take(MAX_RECORD).read_to_end(&mut recorded).ok()?;
    let recorded = PathBuf::from(std::ffi::OsString::from_vec(recorded));
    if !recorded.is_absolute() {
        return None;
    }
    let root = recorded.canonicalize().ok()?;
    works_as_primary(&root, repository, cancellation).then_some(root)
}

/// The folder a person knows the project at `repository` by, to print in place
/// of its key. That is the key itself where its main checkout can't be found,
/// or is on another device.
pub fn project_folder(repository: &Path) -> PathBuf {
    let named = primary_checkout(repository);
    if named != repository || crate::device::is_remote() || !repository.join("HEAD").is_file() {
        return named.to_path_buf();
    }
    primary_git_checkout(repository, repository, &Default::default())
        .unwrap_or_else(|| repository.to_path_buf())
}

/// Find the primary checkout on the machine that owns the repository. A
/// linked checkout's private Git directory differs from the common directory.
/// A separate Git directory has no backlink unless Git can resolve its
/// configured worktree, so one whose checkout was never opened has no answer.
pub fn primary_git_checkout(
    selected: &Path,
    repository: &Path,
    cancellation: &crate::process::CancellationToken,
) -> Option<PathBuf> {
    verified_root(selected, repository, cancellation).or_else(|| {
        (selected != repository)
            .then(|| verified_root(repository, repository, cancellation))
            .flatten()
            .or_else(|| remembered_checkout(repository, cancellation))
    })
}

/// The folder Git works on when it is run in `from`, if that is the main
/// checkout of `repository`.
fn verified_root(
    from: &Path,
    repository: &Path,
    cancellation: &crate::process::CancellationToken,
) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;

    let output = rev_parse(from, "--show-toplevel", cancellation).ok()?;
    let path = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
    let path = Path::new(std::ffi::OsStr::from_bytes(path));
    if !path.is_absolute() {
        return None;
    }
    let root = path.canonicalize().ok()?;
    is_primary_checkout(&root, &common_directory(repository)).then_some(root)
}

/// What Git answers `query` with from `from`, whichever repository the
/// environment names.
fn rev_parse(
    from: &Path,
    query: &str,
    cancellation: &crate::process::CancellationToken,
) -> Result<crate::process::ProcessOutput, crate::process::ProcessFailure> {
    use crate::process::{CommandSpec, ProcessExecutor, SystemProcessExecutor};

    let mut command = CommandSpec::new("git").output_limits(64 * 1024, 64 * 1024);
    for variable in GIT_REPOSITORY_ENVIRONMENT {
        command = command.env_remove(variable);
    }
    SystemProcessExecutor
        .execute(
            &command.cwd(from).args(git_read::locating(from)).args([
                "rev-parse",
                "--path-format=absolute",
                query,
            ]),
            cancellation,
        )?
        .require_success(Path::new("git"))
}

/// Whether `root` is the main checkout of `repository` itself, rather than one
/// of its linked worktrees or another repository's checkout. Reads only the
/// marker files, not Git.
pub fn is_primary_checkout(root: &Path, repository: &Path) -> bool {
    git_directories(root).is_some_and(|directories| {
        directories.private == repository && directories.common == repository
    })
}

/// Names the main checkout in `records`, a listing of `repository`'s
/// worktrees. Git lists a submodule's or a `--separate-git-dir` repository's
/// main checkout as the Git directory, where nobody works, so that row takes
/// the path, and with it the ID and birth time, of the checkout found from
/// `selected`. A checkout found by an earlier listing (`known`) stands when
/// Git can't find it now, so a passing failure doesn't bring the Git
/// directory back, unless its folder holds another repository by now.
///
/// `None` for a repository inside its checkout, whose key names it, and for a
/// bare one, which has none: neither asks Git anything. The key itself when
/// the main checkout can't be found.
#[cfg(any(feature = "ui", feature = "host", not(test)))]
pub fn resolve_primary_row(
    records: &mut [WorktreeRecord],
    selected: &Path,
    known: Option<&Path>,
    repository: &Path,
    cancellation: &crate::process::CancellationToken,
) -> Option<PathBuf> {
    if primary_checkout(repository) != repository {
        return None;
    }
    // Git lists the main checkout first.
    let main = records.first_mut().filter(|record| !record.bare)?;
    if main.path != repository {
        return Some(main.path.clone());
    }
    let known = known.filter(|known| *known != repository);
    let Some(root) = primary_git_checkout(known.unwrap_or(selected), repository, cancellation)
        .or_else(|| {
            known
                .filter(|known| {
                    git_directories(known).is_none() || is_primary_checkout(known, repository)
                })
                .map(Path::to_path_buf)
        })
    else {
        return Some(repository.to_path_buf());
    };
    main.id = stable_worktree_id(&root);
    main.created_at_unix_ms = fs::metadata(&root)
        .ok()
        .and_then(|metadata| worktree_birth_time(&metadata));
    main.path.clone_from(&root);
    Some(root)
}

/// Where an agent asked to start in `directory` starts. A project whose Git
/// directory is kept apart from its checkout is keyed by that directory, so
/// naming the project alone names a place holding only Git's own data: its
/// main checkout, found from `selected`, stands in, and without one nothing
/// starts there. A bare repository, like a plain folder, is its own.
#[cfg(any(feature = "ui", feature = "host"))]
pub fn start_directory(
    directory: PathBuf,
    project: &ProjectLocation,
    selected: &Path,
) -> Result<PathBuf, String> {
    let repository = project.key.as_path();
    if project.kind != ProjectKind::Git
        || directory != repository
        || primary_checkout(repository) != repository
        || !repository.join("HEAD").is_file()
    {
        return Ok(directory);
    }
    let cancellation = crate::process::CancellationToken::new();
    let bare = rev_parse(repository, "--is-bare-repository", &cancellation);
    if matches!(&bare, Ok(output) if output.stdout.trim_ascii() == b"true") {
        return Ok(directory);
    }
    if let Some(checkout) = primary_git_checkout(selected, repository, &cancellation) {
        return Ok(checkout);
    }
    Err(match bare {
        Ok(_) => NO_MAIN_CHECKOUT.into(),
        // Git also fails where the checkout it was told of is gone.
        Err(failure) if failure.kind == crate::process::ProcessFailureKind::Exit => {
            format!(
                "{NO_MAIN_CHECKOUT}. Git says: {}",
                failure.reported_detail()
            )
        }
        Err(failure) => format!("Couldn't read this project with Git: {failure}"),
    })
}

/// Why nothing starts in a project whose main checkout can't be found.
pub const NO_MAIN_CHECKOUT: &str = "cagents can't find this project's main folder, only the one where Git keeps its data, so an agent can't start there";

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(any(feature = "ui", feature = "host", target_os = "linux"))]
    use crate::process::{
        CancellationToken, CommandSpec, ProcessExecutor, ProcessOutput, SystemProcessExecutor,
    };

    #[cfg(any(feature = "ui", feature = "host", target_os = "linux"))]
    fn fixture_command(program: impl Into<PathBuf>) -> CommandSpec {
        let mut command = CommandSpec::new(program);
        for (name, _) in std::env::vars_os() {
            if name.as_encoded_bytes().starts_with(b"GIT_") {
                command = command.env_remove(name);
            }
        }
        command
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .timeout(std::time::Duration::from_secs(30))
            .output_limits(64 * 1024, 64 * 1024)
    }

    #[cfg(any(feature = "ui", feature = "host", target_os = "linux"))]
    fn execute_fixture(command: CommandSpec) -> ProcessOutput {
        SystemProcessExecutor
            .execute(&command, &CancellationToken::new())
            .and_then(|output| output.require_success(&command.program))
            // The error quotes one line, and an isolated case that panics puts
            // its reason on a later one.
            .unwrap_or_else(|error| panic!("{error}\n{}", error.output_lines().join("\n")))
    }

    #[cfg(any(feature = "ui", feature = "host", target_os = "linux"))]
    fn git(directory: &Path, arguments: &[&std::ffi::OsStr]) {
        execute_fixture(
            fixture_command("git")
                .args(arguments.iter().copied())
                .cwd(directory),
        );
    }

    // discover intentionally honors the caller's Git environment. Run these
    // fixtures in an isolated child so both setup and discovery see the same
    // controlled configuration without mutating the parallel test parent.
    #[cfg(any(feature = "ui", feature = "host", target_os = "linux"))]
    fn isolated_git_case(qualified: &str) -> bool {
        isolated_git_case_with(qualified, |command| command)
    }

    #[cfg(any(feature = "ui", feature = "host", target_os = "linux"))]
    fn isolated_git_case_with(
        qualified: &str,
        configure: impl FnOnce(CommandSpec) -> CommandSpec,
    ) -> bool {
        let case = qualified
            .strip_prefix(concat!(env!("CARGO_CRATE_NAME"), "::"))
            .unwrap_or(qualified);
        if std::env::var("CAGENTS_PROJECT_LOCATION_CASE").as_deref() == Ok(case) {
            return false;
        }
        let output = execute_fixture(configure(
            fixture_command(std::env::current_exe().unwrap())
                .args([
                    case,
                    "--exact",
                    "--nocapture",
                    "--test-threads=1",
                    "--color=never",
                ])
                .env("CAGENTS_PROJECT_LOCATION_CASE", case)
                .timeout(std::time::Duration::from_secs(90))
                .output_limits(256 * 1024, 256 * 1024),
        ));
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(&format!("test {case} ... ok"))
                && stdout.contains("test result: ok. 1 passed; 0 failed;"),
            "exact child did not run the owning regression: {stdout}"
        );
        print!("{stdout}");
        true
    }

    #[cfg(any(feature = "ui", feature = "host", target_os = "linux"))]
    #[test]
    fn checkout_discovery_ignores_the_launch_shells_repository() {
        const FIXTURE: &str = "CAGENTS_PROJECT_LOCATION_CHECKOUT_FIXTURE";
        if let Some(root) = std::env::var_os(FIXTURE).map(PathBuf::from) {
            let checkout = root.join("selected");
            assert_eq!(discover(&checkout).unwrap().key, root.join("ambient/.git"));
            assert_eq!(
                discover_checkout(&checkout).unwrap().key,
                checkout.join(".git")
            );
            let folder = root.join("folder");
            assert_eq!(
                discover_checkout(&folder).unwrap(),
                ProjectLocation {
                    key: folder,
                    kind: ProjectKind::Folder,
                }
            );
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        for checkout in ["selected", "ambient"] {
            git(
                &root,
                &[
                    "init".as_ref(),
                    "--quiet".as_ref(),
                    "--template=".as_ref(),
                    checkout.as_ref(),
                ],
            );
        }
        fs::create_dir(root.join("folder")).unwrap();
        assert!(isolated_git_case_with(
            concat!(
                module_path!(),
                "::checkout_discovery_ignores_the_launch_shells_repository"
            ),
            |command| command
                .env(FIXTURE, root.as_os_str())
                .env("GIT_DIR", root.join("ambient/.git"))
                .env("GIT_WORK_TREE", root.join("ambient")),
        ));
    }

    /// Git's own trace shows the settings of each way to locate a repository,
    /// and each still locates a linked worktree and a bare project.
    #[cfg(any(feature = "ui", feature = "host", target_os = "linux"))]
    #[test]
    fn locating_a_repository_only_reads_it() {
        const FIXTURE: &str = "CAGENTS_PROJECT_LOCATION_SETTINGS_FIXTURE";
        if let Some(root) = std::env::var_os(FIXTURE).map(PathBuf::from) {
            let (linked, project) = (root.join("linked"), root.join("project.git"));
            for directory in [&linked, &project] {
                assert_eq!(discover(directory).unwrap().key, project);
                assert_eq!(discover_checkout(directory).unwrap().key, project);
                assert_eq!(crate::control::repository_key(directory).unwrap(), project);
                assert_eq!(
                    crate::git_lock::common_dir(directory, &CancellationToken::new()).unwrap(),
                    project
                );
            }
            // A bare project has no primary checkout to find.
            assert_eq!(
                primary_git_checkout(&linked, &project, &CancellationToken::new()),
                None
            );
            assert_eq!(
                crate::linear::context::resolve_at(&linked)
                    .unwrap_err()
                    .kind,
                "linear_issue_required"
            );
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let project = root.join("project.git");
        git(
            &root,
            &["init", "--quiet", "--bare", "--template=", "project.git"].map(AsRef::as_ref),
        );
        // Written into the bare project without a checkout to commit from.
        let made = |arguments: &[&str]| {
            let output = execute_fixture(
                fixture_command("git")
                    .args([
                        "-c",
                        "user.name=Fixture",
                        "-c",
                        "user.email=fixture@example.test",
                    ])
                    .args(arguments.iter().copied())
                    .cwd(&project),
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        let tree = made(&["mktree"]);
        let commit = made(&["commit-tree", "-m", "initial", &tree]);
        made(&[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "topic",
            "../linked",
            &commit,
        ]);
        let trace = root.join("trace");
        assert!(isolated_git_case_with(
            concat!(module_path!(), "::locating_a_repository_only_reads_it"),
            |command| command
                .env(FIXTURE, root.as_os_str())
                .env("GIT_TRACE2_EVENT", trace.as_os_str()),
        ));
        let started = fs::read_to_string(&trace)
            .unwrap()
            .lines()
            .map(|event| serde_json::from_str::<serde_json::Value>(event).unwrap())
            .filter(|event| event["event"] == "start")
            .map(|event| event["argv"].to_string())
            // Asking Git for its version opens no repository.
            .filter(|arguments| arguments != r#"["git","version"]"#)
            .collect::<Vec<_>>();
        assert!(started.len() >= 10, "{started:#?}");
        for arguments in started {
            assert!(
                arguments.contains("\"core.fsmonitor=false\""),
                "{arguments}"
            );
            assert!(arguments.contains("\"safe.bareRepository="), "{arguments}");
        }
    }

    #[cfg(any(feature = "ui", feature = "host", target_os = "linux"))]
    #[test]
    fn discovery_preserves_trailing_git_directory_whitespace() {
        if isolated_git_case(concat!(
            module_path!(),
            "::discovery_preserves_trailing_git_directory_whitespace"
        )) {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        for name in ["bare-space ", "bare-tab\t", "bare-newline\n"] {
            let directory = root.path().join(name);
            // A real decoy also catches silently adopting the trimmed path.
            for path in [directory.as_path(), &root.path().join(name.trim_end())] {
                git(
                    root.path(),
                    &[
                        "init".as_ref(),
                        "--quiet".as_ref(),
                        "--bare".as_ref(),
                        "--template=".as_ref(),
                        path.as_os_str(),
                    ],
                );
            }
            assert_eq!(
                discover(&directory).unwrap(),
                ProjectLocation {
                    key: directory.canonicalize().unwrap(),
                    kind: ProjectKind::Git,
                }
            );
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn placement_preserves_git_marker_and_common_directory_whitespace() {
        if isolated_git_case(concat!(
            module_path!(),
            "::placement_preserves_git_marker_and_common_directory_whitespace"
        )) {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        for suffix in [" ", "\t"] {
            let repository = root.path().join(format!("repository{suffix}"));
            let metadata = root.path().join(format!("metadata{suffix}"));
            git(
                root.path(),
                &[
                    "init".as_ref(),
                    "--quiet".as_ref(),
                    "--template=".as_ref(),
                    "--separate-git-dir".as_ref(),
                    metadata.as_os_str(),
                    repository.as_os_str(),
                ],
            );
            let key = metadata.canonicalize().unwrap();
            let mut model = crate::workspace_model::WorkspaceModel::default();
            model.projects.push(crate::workspace_model::ModelProject {
                repository: key.clone(),
                name: "repository".into(),
                kind: ProjectKind::Git,
                ordinal: 1,
            });
            assert_eq!(discover(&repository).unwrap().key, key);
            assert_eq!(
                place(&repository, &model),
                Placement {
                    worktree: Some(repository.canonicalize().unwrap()),
                    project: Some(key.clone()),
                }
            );
            let marker_path = repository.join(".git");
            let original_marker = fs::read(&marker_path).unwrap();
            let enclosing = place(root.path(), &model);
            for prefix in ["gitdir:", "gitdir:\t", "gitdir:  "] {
                fs::write(&marker_path, format!("{prefix}{}\n", key.display())).unwrap();
                assert!(discover(&repository).is_err(), "Git rejects {prefix:?}");
                assert_eq!(place(&repository, &model), enclosing);
            }
            fs::write(&marker_path, original_marker).unwrap();

            git(
                &repository,
                &[
                    "-c".as_ref(),
                    "user.name=Fixture".as_ref(),
                    "-c".as_ref(),
                    "user.email=fixture@example.invalid".as_ref(),
                    "commit".as_ref(),
                    "--quiet".as_ref(),
                    "--allow-empty".as_ref(),
                    "-m".as_ref(),
                    "root".as_ref(),
                ],
            );
            let linked = root.path().join(format!("linked{suffix}"));
            git(
                &repository,
                &[
                    "worktree".as_ref(),
                    "add".as_ref(),
                    "--quiet".as_ref(),
                    "--detach".as_ref(),
                    linked.as_os_str(),
                ],
            );
            let marker = fs::read_to_string(linked.join(".git")).unwrap();
            let private = Path::new(
                marker
                    .strip_prefix("gitdir: ")
                    .unwrap()
                    .trim_end_matches(['\r', '\n']),
            );
            // Git accepts an absolute commondir, with CRLF as its terminator.
            fs::write(private.join("commondir"), format!("{}\r\n", key.display())).unwrap();
            assert_eq!(discover(&linked).unwrap().key, key);
            assert_eq!(
                place(&linked, &model),
                Placement {
                    worktree: Some(linked.canonicalize().unwrap()),
                    project: Some(key),
                }
            );
        }
    }

    /// #5703: a Git project is keyed by its common Git directory, which is
    /// not what a person opened. Wherever the project is shown, it is named by
    /// the checkout that directory belongs to, reached from any of its
    /// worktrees; a bare repository has no checkout and is its own folder.
    #[cfg(any(feature = "ui", feature = "host", target_os = "linux"))]
    #[test]
    fn a_git_project_is_shown_as_the_folder_its_key_belongs_to() {
        if isolated_git_case(concat!(
            module_path!(),
            "::a_git_project_is_shown_as_the_folder_its_key_belongs_to"
        )) {
            return;
        }
        use crate::workspace_model::primary_checkout;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let run = |at: &Path, arguments: &[&str]| {
            let arguments: Vec<&std::ffi::OsStr> = arguments.iter().map(|a| a.as_ref()).collect();
            git(at, &arguments);
        };
        let main = root.join("acme-api");
        fs::create_dir_all(main.join("src")).unwrap();
        run(&main, &["init", "--quiet", "--template="]);
        run(
            &main,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "root",
            ],
        );
        run(
            &main,
            &["worktree", "add", "--quiet", "--detach", "../acme-api-fix"],
        );
        let bare = root.join("mirror.git");
        run(
            &root,
            &["init", "--quiet", "--bare", "--template=", "mirror.git"],
        );
        // A separate Git directory remains the key, while the checkout
        // supplies the project's display name.
        let metadata = root.join("meta");
        run(
            &root,
            &[
                "init",
                "--quiet",
                "--template=",
                "--separate-git-dir",
                "meta",
                "apart",
            ],
        );

        let apart = root.join("apart");
        let superproject = root.join("superproject");
        run(&root, &["init", "--quiet", "--template=", "superproject"]);
        run(
            &superproject,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "--name",
                "module-storage",
                "../acme-api",
                "module-checkout",
            ],
        );
        let submodule_key = superproject.join(".git/modules/module-storage");
        for (opened, folder, name) in [
            (main.clone(), &main, "acme-api"),
            (main.join("src"), &main, "acme-api"),
            (root.join("acme-api-fix"), &main, "acme-api"),
            (bare.clone(), &bare, "mirror.git"),
            (apart, &metadata, "apart"),
            (
                superproject.join("module-checkout"),
                &submodule_key,
                "module-checkout",
            ),
        ] {
            let key = discover(&opened).unwrap().key;
            assert_eq!(
                primary_checkout(&key),
                folder,
                "opened {}",
                opened.display()
            );
            assert_eq!(
                crate::workspace_model::repository_display_name(
                    &key,
                    primary_git_checkout(&opened, &key, &Default::default()).as_deref(),
                ),
                name,
            );
        }
        assert_eq!(discover(&main).unwrap().key, main.join(".git"));
        assert_eq!(discover(&bare).unwrap().key, bare);
    }

    /// Git can't name the checkout of a `--separate-git-dir` repository from
    /// its Git directory, which is all that a restart has.
    #[cfg(any(feature = "ui", feature = "host"))]
    #[test]
    fn a_checkout_opened_once_is_found_from_its_separate_git_directory() {
        if isolated_git_case(concat!(
            module_path!(),
            "::a_checkout_opened_once_is_found_from_its_separate_git_directory"
        )) {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let run = |at: &Path, arguments: &[&str]| {
            let arguments: Vec<&std::ffi::OsStr> = arguments.iter().map(|a| a.as_ref()).collect();
            git(at, &arguments);
        };
        let init = ["init", "--quiet", "--template="];
        run(
            &root,
            &[&init[..], &["--separate-git-dir", "meta", "apart"]].concat(),
        );
        run(&root, &[&init[..], &["plain"]].concat());
        let (key, apart, plain) = (root.join("meta"), root.join("apart"), root.join("plain"));
        run(
            &apart,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "initial",
            ],
        );
        run(
            &apart,
            &["worktree", "add", "--quiet", "--detach", "../linked"],
        );
        use std::os::unix::fs::PermissionsExt;
        let service = crate::repository::RepositoryService::system("git");
        let cancellation = CancellationToken::new();
        let found = || {
            let found = primary_git_checkout(&key, &key, &cancellation);
            let read = service.discover(&key, &cancellation);
            assert_eq!(read.ok().and_then(|read| read.worktree_root), found);
            assert_eq!(project_folder(&key), found.clone().unwrap_or(key.clone()));
            found
        };

        // Neither its Git directory nor a linked worktree says where it is.
        for opened in [&key, &root.join("linked")] {
            assert_eq!(discover(opened).unwrap().key, key);
            assert_eq!(found(), None);
        }
        let folder = apart.join("src");
        fs::create_dir(&folder).unwrap();
        assert_eq!(discover_checkout(&folder).unwrap().key, key);
        assert_eq!(found(), Some(apart.clone()));
        assert_eq!(discover(&root.join("linked")).unwrap().key, key);
        assert_eq!(found(), Some(apart.clone()));

        // One moved away is unknown until it is opened where it is now, and
        // another repository in its place is not taken for it.
        let moved = root.join("moved");
        fs::rename(&apart, &moved).unwrap();
        assert_eq!(found(), None);
        fs::rename(&plain, &apart).unwrap();
        assert_eq!(found(), None);
        assert_eq!(discover(&moved).unwrap().key, key);
        assert_eq!(found(), Some(moved.clone()));

        // A copy names the same Git directory. Coming by it changes nothing
        // while the one known is there; opening it does.
        let copy = root.join("copy");
        fs::create_dir(&copy).unwrap();
        fs::copy(moved.join(".git"), copy.join(".git")).unwrap();
        assert_eq!(discover(&copy).unwrap().key, key);
        assert_eq!(found(), Some(moved.clone()));
        remember_opened_checkout(&copy, &key);
        assert_eq!(found(), Some(copy.clone()));
        remember_opened_checkout(&root.join("linked"), &key);
        assert_eq!(found(), Some(copy));

        // Everyone the repository is shared with can read and replace it.
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode();
        for (shared, kept) in [(0o700, 0o600), (0o755, 0o644), (0o2775, 0o664)] {
            fs::set_permissions(&key, fs::Permissions::from_mode(shared)).unwrap();
            fs::remove_file(key.join(CHECKOUT_RECORD)).unwrap();
            remember_opened_checkout(&moved, &key);
            assert_eq!(mode(&key.join(CHECKOUT_RECORD)) & 0o777, kept);
        }

        // A repository inside its checkout needs no record.
        assert_eq!(discover(&apart).unwrap().key, apart.join(".git"));
        assert!(!apart.join(".git").join(CHECKOUT_RECORD).exists());
        assert_eq!(project_folder(&apart.join(".git")), apart);
    }

    /// Git run in a submodule that was moved by hand works on the folder it
    /// was moved from, once there is one again. An agent started where it is
    /// now would change files it can't see.
    #[cfg(any(feature = "ui", feature = "host", target_os = "linux"))]
    #[test]
    fn a_checkout_that_git_works_on_elsewhere_is_never_remembered() {
        use std::os::unix::ffi::OsStrExt;

        if isolated_git_case(concat!(
            module_path!(),
            "::a_checkout_that_git_works_on_elsewhere_is_never_remembered"
        )) {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let (key, sub, moved) = (root.join("modules"), root.join("sub"), root.join("moved"));
        git(
            &root,
            &[
                "init",
                "--quiet",
                "--template=",
                "--separate-git-dir",
                "modules",
                "sub",
            ]
            .map(AsRef::as_ref),
        );
        git(
            &sub,
            &["config", "core.worktree", "../sub"].map(AsRef::as_ref),
        );
        let found = || primary_git_checkout(&key, &key, &CancellationToken::new());
        assert_eq!(found(), Some(sub.clone()));

        fs::rename(&sub, &moved).unwrap();
        fs::create_dir(&sub).unwrap();
        assert_eq!(discover(&moved).unwrap().key, key);
        remember_opened_checkout(&moved, &key);
        assert!(!key.join(CHECKOUT_RECORD).exists());
        // Nor is one trusted that was true before.
        fs::write(key.join(CHECKOUT_RECORD), moved.as_os_str().as_bytes()).unwrap();
        assert_eq!(found(), None);
        assert_eq!(project_folder(&key), key);
    }

    /// Git lists a submodule's main checkout, and a `--separate-git-dir` one,
    /// as the Git directory that keys it.
    #[cfg(any(feature = "ui", feature = "host"))]
    #[test]
    fn a_main_checkout_kept_apart_from_its_git_directory_is_found() {
        if isolated_git_case(concat!(
            module_path!(),
            "::a_main_checkout_kept_apart_from_its_git_directory_is_found"
        )) {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let run = |at: &Path, arguments: &[&str]| {
            let arguments: Vec<&std::ffi::OsStr> = arguments.iter().map(|a| a.as_ref()).collect();
            git(at, &arguments);
        };
        run(
            &root,
            &[
                "init",
                "--quiet",
                "--template=",
                "--separate-git-dir",
                "meta",
                "apart",
            ],
        );
        run(
            &root,
            &["init", "--quiet", "--bare", "--template=", "bare.git"],
        );
        run(&root, &["init", "--quiet", "--template=", "plain"]);
        let (key, apart) = (root.join("meta"), root.join("apart"));
        let (bare, plain) = (root.join("bare.git"), root.join("plain"));
        let cancellation = CancellationToken::new();
        let list = |key: &Path| {
            crate::repository::RepositoryService::system("git")
                .list_worktrees(key, &cancellation)
                .unwrap()
        };
        let resolve = |records: &mut [WorktreeRecord], selected: &Path, known: Option<&Path>| {
            resolve_primary_row(records, selected, known, &key, &cancellation)
        };

        let project = |key: &Path| ProjectLocation {
            key: key.to_path_buf(),
            kind: ProjectKind::Git,
        };

        // Only its own checkout can name it until Git records where that is.
        let raw = list(&key);
        let mut records = raw.clone();
        assert_eq!(resolve(&mut records, &key, None), Some(key.clone()));
        assert_eq!(records, raw);
        assert_eq!(
            start_directory(key.clone(), &project(&key), &key),
            Err(NO_MAIN_CHECKOUT.to_owned())
        );
        assert_eq!(
            start_directory(key.clone(), &project(&key), &apart),
            Ok(apart.clone())
        );
        let folder = ProjectLocation {
            key: key.clone(),
            kind: ProjectKind::Folder,
        };
        assert_eq!(start_directory(key.clone(), &folder, &key), Ok(key.clone()));
        // One found before stands while its folder is missing, but not once
        // another repository has taken the folder.
        let gone = root.join("gone");
        for (known, primary) in [(&gone, &gone), (&plain, &key)] {
            let mut records = raw.clone();
            assert_eq!(
                resolve(&mut records, &key, Some(known.as_path())),
                Some(primary.clone())
            );
            assert_eq!(records[0].path, *primary);
        }
        for (selected, known) in [(&apart, None), (&key, Some(apart.as_path()))] {
            let mut records = raw.clone();
            assert_eq!(resolve(&mut records, selected, known), Some(apart.clone()));
            assert_eq!(records[0].path, apart);
            assert_eq!(records[0].id, stable_worktree_id(&apart));
            assert_eq!(
                records[0].created_at_unix_ms,
                worktree_birth_time(&fs::metadata(&apart).unwrap())
            );
        }
        run(&apart, &["config", "core.worktree", "../apart"]);
        let mut records = raw.clone();
        assert_eq!(resolve(&mut records, &key, None), Some(apart.clone()));
        assert_eq!(
            start_directory(key.clone(), &project(&key), &key),
            Ok(apart.clone())
        );
        assert!(is_primary_checkout(&apart, &key));
        assert!(!is_primary_checkout(&plain, &key));

        // Nor is one kept under its folder's own path, whatever files it holds.
        fs::write(plain.join("HEAD"), "").unwrap();
        assert!(!is_primary_checkout(&plain, &plain));
        assert_eq!(
            start_directory(plain.clone(), &project(&plain), &plain),
            Ok(plain.clone())
        );

        // A bare repository and one inside its checkout stay as Git lists them.
        for (key, start) in [(bare.clone(), &bare), (plain.join(".git"), &plain)] {
            let raw = list(&key);
            let mut records = raw.clone();
            assert_eq!(
                resolve_primary_row(&mut records, &key, None, &key, &cancellation),
                None
            );
            assert_eq!(records, raw);
            assert_eq!(
                start_directory(start.clone(), &project(&key), &key),
                Ok(start.clone())
            );
        }
    }

    #[cfg(any(feature = "ui", feature = "host", target_os = "linux"))]
    #[test]
    fn a_missing_or_old_git_is_named_with_what_to_do() {
        const FIXTURE: &str = "CAGENTS_PROJECT_LOCATION_NO_GIT_FIXTURE";
        if let Some(root) = std::env::var_os(FIXTURE).map(PathBuf::from) {
            // Without Git, a plain folder still opens and a repository says why not.
            assert_eq!(
                discover_checkout(&root.join("folder")).unwrap(),
                ProjectLocation {
                    key: root.join("folder"),
                    kind: ProjectKind::Folder,
                }
            );
            let error = discover_checkout(&root.join("repository")).unwrap_err();
            assert!(matches!(error, DiscoverError::GitMissing), "{error}");
            // The directory is on the search path, so this is what Git is now.
            use std::os::unix::fs::PermissionsExt;
            let git = root.join("bin/git");
            fs::write(
                &git,
                format!(
                    "#!/bin/sh\ncase $* in version) echo 'git version 2.34.1' ;; *) echo '{}' ;; esac\n",
                    root.join("repository/.git").display()
                ),
            )
            .unwrap();
            fs::set_permissions(&git, fs::Permissions::from_mode(0o755)).unwrap();
            let error = discover_checkout(&root.join("repository")).unwrap_err();
            assert_eq!(
                error.to_string(),
                crate::git_requirement::too_old("git version 2.34.1")
            );
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        for directory in ["bin", "folder", "repository/.git"] {
            fs::create_dir_all(root.join(directory)).unwrap();
        }
        fs::write(root.join("repository/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        assert!(isolated_git_case_with(
            concat!(
                module_path!(),
                "::a_missing_or_old_git_is_named_with_what_to_do"
            ),
            |command| command
                .env(FIXTURE, root.as_os_str())
                .env("PATH", root.join("bin")),
        ));
    }

    #[cfg(any(feature = "ui", feature = "host", target_os = "linux"))]
    #[test]
    fn an_open_folder_becomes_a_git_project_only_as_its_own_main_checkout() {
        use crate::workspace_model::{ModelProject, WorkspaceModel};

        if isolated_git_case(concat!(
            module_path!(),
            "::an_open_folder_becomes_a_git_project_only_as_its_own_main_checkout"
        )) {
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let run = |directory: &str, arguments: &[&str]| {
            let arguments = arguments.iter().map(std::ffi::OsStr::new);
            git(&root.join(directory), &arguments.collect::<Vec<_>>());
        };
        for folder in ["notes/src", "separate", "broken/.git"] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        let open = |folders: &[&str]| WorkspaceModel {
            projects: folders
                .iter()
                .map(|folder| ModelProject {
                    repository: root.join(folder),
                    name: "Notes".into(),
                    ordinal: 0,
                    kind: ProjectKind::Folder,
                })
                .collect(),
            ..Default::default()
        };
        let resolved = |folder: &str, model: &WorkspaceModel| {
            let location = resolve(&root.join(folder), Some(model)).unwrap();
            let key = location.key.strip_prefix(&root).unwrap().to_owned();
            (key.to_str().unwrap().to_owned(), location.kind)
        };
        let notes = open(&["notes"]);
        let folder = |key: &str| (key.to_owned(), ProjectKind::Folder);
        let repository = |key: &str| (key.to_owned(), ProjectKind::Git);
        assert_eq!(resolved("notes", &notes), folder("notes"));

        run("notes", &["init", "--quiet"]);
        assert_eq!(resolved("notes", &notes), repository("notes"));
        assert_eq!(resolved("notes/src", &notes), repository("notes"));
        assert_eq!(
            resolved("notes", &WorkspaceModel::default()),
            repository("notes/.git")
        );

        run(
            "notes",
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "root",
            ],
        );
        run("notes", &["worktree", "add", "--quiet", "../linked"]);
        assert_eq!(resolved("linked", &notes), repository("notes"));

        run("", &["init", "--quiet", "--bare", "bare"]);
        run(
            "separate",
            &["init", "--quiet", "--separate-git-dir", "../metadata"],
        );
        fs::write(root.join("broken/.git/HEAD"), "invalid ref\n").unwrap();
        for other in ["notes/src", "linked", "bare", "separate", "broken"] {
            assert_eq!(resolved(other, &open(&[other])), folder(other), "{other}");
        }

        // Both keys can be open: neither project takes the other's place.
        let both = open(&["notes", "notes/.git"]);
        assert_eq!(resolved("notes", &both), folder("notes"));

        let mut closed = WorkspaceModel {
            closed_projects: vec![root.join("notes")],
            ..Default::default()
        };
        assert_eq!(resolved("notes", &closed), repository("notes"));
        closed.closed_projects.push(root.join("notes/.git"));
        assert_eq!(resolved("notes", &closed), repository("notes/.git"));

        fs::remove_dir_all(root.join("notes/.git")).unwrap();
        let mut upgraded = open(&["notes"]);
        upgraded.projects[0].kind = ProjectKind::Git;
        assert_eq!(resolved("notes", &upgraded), folder("notes"));
    }

    #[cfg(any(feature = "ui", feature = "host", target_os = "linux"))]
    #[test]
    fn a_folder_another_user_owns_keeps_its_name_in_gits_command() {
        const FIXTURE: &str = "CAGENTS_PROJECT_LOCATION_OWNED_FIXTURE";
        if let Some(folder) = std::env::var_os(FIXTURE).map(PathBuf::from) {
            let error = discover_checkout(&folder).unwrap_err();
            let DiscoverError::GitDiscoveryFailed { diagnostic, .. } = &error else {
                panic!("{error}");
            };
            let command = format!(
                "\tgit config --global --add safe.directory {}",
                folder.display()
            );
            assert_eq!(diagnostic.lines().last(), Some(command.as_str()));
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let folder = fixture.path().canonicalize().unwrap();
        let folder = folder.join("sk-upload-retries-2024");
        fs::create_dir(&folder).unwrap();
        git(&folder, &["init".as_ref(), "--quiet".as_ref()]);
        assert!(isolated_git_case_with(
            concat!(
                module_path!(),
                "::a_folder_another_user_owns_keeps_its_name_in_gits_command"
            ),
            |command| command
                .env(FIXTURE, folder.as_os_str())
                .env("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1"),
        ));
    }

    #[test]
    fn plain_folders_have_canonical_folder_identity() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("folder")).unwrap();
        fs::create_dir(root.path().join(".git")).unwrap();
        assert_eq!(git_directories(root.path()), None);
        let selected = root.path().join("folder/..");
        assert_eq!(
            discover(&selected).unwrap(),
            ProjectLocation {
                key: root.path().canonicalize().unwrap(),
                kind: ProjectKind::Folder,
            }
        );
    }

    /// Without the permission to enter the folder, Git doesn't even start.
    #[test]
    fn a_folder_that_may_not_be_entered_is_the_one_named() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no pointer arguments or preconditions.
        if unsafe { libc::geteuid() } == 0 {
            // Root enters any folder.
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let locked = root.path().canonicalize().unwrap().join("locked");
        fs::create_dir(&locked).unwrap();
        for mode in [0o000, 0o444] {
            fs::set_permissions(&locked, fs::Permissions::from_mode(mode)).unwrap();
            let found = discover_checkout(&locked);
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
            let Err(DiscoverError::ReadFolder { path, error }) = found else {
                panic!("{mode:o}: {found:?}");
            };
            assert_eq!(path, locked);
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        }
    }

    #[test]
    fn broken_git_metadata_is_not_reinterpreted_as_a_folder() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join(".git")).unwrap();
        fs::write(root.path().join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        assert!(discover(root.path()).is_err());
        fs::remove_dir_all(root.path().join(".git")).unwrap();
        fs::write(
            root.path().join(".git"),
            "gitdir: /missing/cagents-test-git\n",
        )
        .unwrap();
        assert!(discover(root.path()).is_err());
    }

    /// A repository Git may not read is no repository to Git, and is one here.
    #[cfg(any(feature = "ui", feature = "host", target_os = "linux"))]
    #[test]
    fn what_is_closed_in_a_repository_is_named() {
        use std::os::unix::fs::PermissionsExt;
        if crate::user_runtime::current_uid() == 0 {
            // Root reads everything.
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let repository = root.join("repository");
        let inside = repository.join("source");
        fs::create_dir_all(&inside).unwrap();
        git(&repository, &["init".as_ref(), "--quiet".as_ref()]);
        let found_with = |closed: &Path, directory: &Path| {
            let open = fs::metadata(closed).unwrap().permissions();
            fs::set_permissions(closed, fs::Permissions::from_mode(0o000)).unwrap();
            let found = discover_checkout(directory);
            fs::set_permissions(closed, open).unwrap();
            found
        };
        for name in ["", "HEAD", "objects", "refs", "config"] {
            // Joining an empty name would add a slash.
            let closed = match name {
                "" => repository.join(".git"),
                name => repository.join(".git").join(name),
            };
            for directory in [&repository, &inside] {
                let found = found_with(&closed, directory);
                let Err(DiscoverError::InspectPath { path, error }) = found else {
                    panic!("{name}: {found:?}");
                };
                assert!(path.starts_with(&closed), "{name}: {}", path.display());
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            }
        }

        // A linked worktree's repository is elsewhere, and is the one to open.
        let linked = root.join("linked");
        let private = repository.join(".git/worktrees/linked");
        fs::create_dir_all(&private).unwrap();
        fs::create_dir(&linked).unwrap();
        fs::write(private.join("HEAD"), "ref: refs/heads/linked\n").unwrap();
        fs::write(private.join("commondir"), "../..\n").unwrap();
        fs::write(private.join("gitdir"), "../../../../linked/.git\n").unwrap();
        fs::write(
            linked.join(".git"),
            "gitdir: ../repository/.git/worktrees/linked\n",
        )
        .unwrap();
        assert_eq!(
            discover_checkout(&linked).unwrap().key,
            repository.join(".git")
        );
        for closed in [repository.clone(), repository.join(".git")] {
            let found = found_with(&closed, &linked);
            let Err(DiscoverError::ReadFolder { path, error }) = found else {
                panic!("{}: {found:?}", closed.display());
            };
            assert_eq!(path, closed);
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        }
        for closed in [
            private.join("HEAD"),
            private.join("commondir"),
            repository.join(".git/objects"),
        ] {
            let found = found_with(&closed, &linked);
            let Err(DiscoverError::InspectPath { path, error }) = found else {
                panic!("{}: {found:?}", closed.display());
            };
            assert_eq!(path, closed);
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        }

        // Git enters these folders without listing them, so a failure while
        // they can't be listed has another reason.
        for name in ["", ".git", ".git/objects", ".git/refs"] {
            let folder = repository.join(name);
            fs::set_permissions(&folder, fs::Permissions::from_mode(0o311)).unwrap();
            let closed = [&repository, &linked].map(|directory| closed_to_account(directory));
            fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(closed.iter().all(Option::is_none), "{name}: {closed:?}");
        }
    }

    /// A Git the account may not run fails to start as in a closed folder.
    #[cfg(any(feature = "ui", feature = "host", target_os = "linux"))]
    #[test]
    fn a_git_that_may_not_run_is_not_a_closed_folder() {
        const FIXTURE: &str = "CAGENTS_PROJECT_LOCATION_CLOSED_GIT_FIXTURE";
        if let Some(folder) = std::env::var_os(FIXTURE).map(PathBuf::from) {
            let found = discover_checkout(&folder);
            let Err(DiscoverError::RunGit { error }) = found else {
                panic!("{found:?}");
            };
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        for directory in ["bin", "folder"] {
            fs::create_dir(root.join(directory)).unwrap();
        }
        // Written without the permission to run it.
        fs::write(root.join("bin/git"), "#!/bin/sh\n").unwrap();
        assert!(isolated_git_case_with(
            concat!(
                module_path!(),
                "::a_git_that_may_not_run_is_not_a_closed_folder"
            ),
            |command| command
                .env(FIXTURE, root.join("folder"))
                .env("PATH", root.join("bin")),
        ));
    }

    #[cfg(feature = "host")]
    #[test]
    fn placement_follows_linked_worktrees_to_their_open_project_without_git() {
        let root = tempfile::tempdir().unwrap();
        let repository = root.path().join("repository");
        fs::create_dir_all(repository.join("src")).unwrap();
        let git = |arguments: &[&str]| {
            let status = Command::new("git")
                .args(arguments)
                .current_dir(&repository)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "git {arguments:?}");
        };
        git(&["init", "-q"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "root",
        ]);
        git(&["worktree", "add", "-q", "../linked"]);
        let key = repository.join(".git").canonicalize().unwrap();
        let mut model = crate::workspace_model::WorkspaceModel::default();
        assert_eq!(
            place(&repository.join("src"), &model),
            Placement {
                worktree: Some(repository.canonicalize().unwrap()),
                project: None,
            },
            "a checkout outside every open project has no project"
        );
        model.projects.push(crate::workspace_model::ModelProject {
            repository: key.clone(),
            name: "repository".into(),
            kind: ProjectKind::Git,
            ordinal: 1,
        });
        let linked = root.path().join("linked").canonicalize().unwrap();
        assert_eq!(
            place(&linked, &model),
            Placement {
                worktree: Some(linked),
                project: Some(key.clone()),
            }
        );
        assert_eq!(place(root.path(), &model), Placement::default());
        // A submodule's marker names a private directory with no `commondir`,
        // so it is a checkout of its own inside the open one.
        let module = repository.join("vendor/lib");
        fs::create_dir_all(&module).unwrap();
        let private = repository.join(".git/modules/lib");
        fs::create_dir_all(&private).unwrap();
        fs::write(module.join(".git"), "gitdir: ../../.git/modules/lib\n").unwrap();
        assert_eq!(
            place(&module, &model),
            Placement {
                worktree: Some(module.canonicalize().unwrap()),
                project: Some(key.clone()),
            }
        );
        // #3432: an open folder enclosing the repository is farther from the
        // submodule than the repository's own project.
        let enclosing = root.path().canonicalize().unwrap();
        model.projects.push(crate::workspace_model::ModelProject {
            repository: enclosing.clone(),
            name: "home".into(),
            kind: ProjectKind::Folder,
            ordinal: 2,
        });
        assert_eq!(place(&module, &model).project, Some(key.clone()));
        assert_eq!(place(&repository.join("src"), &model).project, Some(key));
        assert_eq!(place(root.path(), &model).project, Some(enclosing));

        // A project opened before Git was set up in it is kept under its folder.
        let folder = repository.canonicalize().unwrap();
        model.projects[0].repository.clone_from(&folder);
        assert_eq!(
            place(&root.path().join("linked"), &model).project,
            Some(folder)
        );
    }
}
