//! Shared Git process helpers and atomic lockfile ownership available across
//! every lane (CLI, host, and UI).

use std::{
    ffi::{OsStr, OsString},
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use cagents_os::credentials::lines_without_credentials;
use cagents_repository::git_read;

use crate::{
    fs_safety,
    process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor},
    project_location,
};

/// Builds a Git command with inherited repository-redirection environment
/// variables stripped and interactive prompts disabled.
pub(crate) fn git_base(
    program: impl Into<PathBuf>,
    repository: &Path,
    literal_pathspecs: bool,
) -> CommandSpec {
    let mut command = CommandSpec::new(program);
    if literal_pathspecs {
        command = command.arg("--literal-pathspecs");
    }
    command = command
        .args([OsStr::new("-C"), repository.as_os_str()])
        .args(["-c", git_read::NO_MONITOR])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat");
    for variable in project_location::GIT_REPOSITORY_ENVIRONMENT {
        command = command.env_remove(variable);
    }
    command
}

/// [`git_base`] for a command that only reads `repository`.
pub(crate) fn git_reading(
    program: impl Into<PathBuf>,
    repository: &Path,
    literal_pathspecs: bool,
) -> CommandSpec {
    git_base(program, repository, literal_pathspecs)
        .args(["-c", git_read::bare_repositories(repository)])
}

#[cfg_attr(
    not(any(target_os = "macos", feature = "ui", feature = "host")),
    allow(dead_code)
)]
pub(crate) fn resolved_git_executable(program: &Path) -> Result<PathBuf, String> {
    if program.is_absolute() || program.components().count() > 1 {
        return fs::canonicalize(program).map_err(|error| error.to_string());
    }
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|directory| directory.join(program))
        .find(|path| {
            fs::metadata(path).is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        })
        .ok_or_else(|| "Git executable could not be resolved".into())
        .and_then(|path| fs::canonicalize(path).map_err(|error| error.to_string()))
}

fn parse_single_path_line(stdout: &[u8], field: &str) -> Result<PathBuf, String> {
    let text = std::str::from_utf8(stdout)
        .map_err(|_| format!("Git {field} output was not valid UTF-8"))?;
    let line = text
        .lines()
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .ok_or_else(|| format!("Git {field} returned empty output"))?;
    Ok(PathBuf::from(line))
}

/// Resolves the canonical Git common directory for `repository`.
pub(crate) fn common_dir(
    repository: &Path,
    cancellation: &CancellationToken,
) -> Result<PathBuf, String> {
    let spec = git_reading("git", repository, false).args([
        "-c",
        "core.hooksPath=/dev/null",
        "rev-parse",
        "--path-format=absolute",
        "--git-common-dir",
    ]);
    let output = SystemProcessExecutor
        .execute(&spec, cancellation)
        .map_err(|error| error.to_string())?;
    if !output.success {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "git rev-parse --git-common-dir failed: {}",
            lines_without_credentials(stderr.trim())
        ));
    }
    let path = parse_single_path_line(&output.stdout, "common_dir")?;
    fs::canonicalize(path).map_err(|error| error.to_string())
}

/// Resolves the canonical Git directory for `worktree`.
#[cfg(test)]
pub(crate) fn git_dir(
    worktree: &Path,
    cancellation: &CancellationToken,
) -> Result<PathBuf, String> {
    let spec = git_reading("git", worktree, false).args([
        "-c",
        "core.hooksPath=/dev/null",
        "rev-parse",
        "--path-format=absolute",
        "--git-dir",
    ]);
    let output = SystemProcessExecutor
        .execute(&spec, cancellation)
        .map_err(|error| error.to_string())?;
    if !output.success {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git rev-parse --git-dir failed: {}", stderr.trim()));
    }
    let path = parse_single_path_line(&output.stdout, "git_dir")?;
    fs::canonicalize(path).map_err(|error| error.to_string())
}

/// Resolves the primary checkout of the Git repository containing `path`.
/// `None` for a bare repository, which has none.
pub(crate) fn primary_checkout(
    path: &Path,
    cancellation: &CancellationToken,
) -> Result<Option<PathBuf>, String> {
    let spec = git_reading("git", path, false).args([
        "-c",
        "core.hooksPath=/dev/null",
        "worktree",
        "list",
        "--porcelain",
    ]);
    let output = SystemProcessExecutor
        .execute(&spec, cancellation)
        .map_err(|error| error.to_string())?;
    if !output.success {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "Not a Git repository: {}",
            lines_without_credentials(stderr.trim())
        ));
    }
    let text = std::str::from_utf8(&output.stdout)
        .map_err(|_| "Git worktree list output was not valid UTF-8".to_owned())?;
    let mut first_path: Option<PathBuf> = None;
    let mut first_bare = false;
    for line in text.lines() {
        if line.is_empty() {
            if first_path.is_some() {
                break;
            }
            continue;
        }
        if let Some(worktree) = line.strip_prefix("worktree ") {
            if first_path.is_none() {
                first_path = Some(PathBuf::from(worktree));
            }
        } else if line == "bare" && first_path.is_some() {
            first_bare = true;
        }
    }
    if first_bare {
        return Ok(None);
    }
    let primary = first_path.ok_or_else(|| "Git listed no worktrees".to_owned())?;
    let primary = fs::canonicalize(primary).map_err(|error| error.to_string())?;
    if project_location::git_directories(&primary).is_some() {
        return Ok(Some(primary));
    }
    // Git lists the main checkout of a submodule, or of a repository made
    // with `--separate-git-dir`, as the directory holding its own data.
    project_location::primary_git_checkout(path, &primary, cancellation)
        .map(Some)
        .ok_or_else(|| {
            "cagents can't find this project's main folder, only the one where Git keeps its data"
                .to_owned()
        })
}

/// Never publish file bytes or remove a foreign/stale lock. A crash leaves
/// the same lock file Git itself leaves. The daemon removes one only when it
/// is from before the computer started; any other needs a person to delete it.
pub struct GitFileLock {
    pub(crate) parent: fs_safety::Root,
    pub(crate) name: OsString,
    pub(crate) file: fs::File,
    pub(crate) version: (u64, u64, u64, i64, i64, i64, i64),
    pub(crate) active: bool,
}

impl GitFileLock {
    /// Git removed the containing administrative directory itself.
    #[cfg(any(feature = "ui", feature = "host", not(test)))]
    pub(crate) fn retired_with_directory(&mut self) {
        self.active = false;
    }

    #[cfg(any(test, feature = "host"))]
    #[cfg_attr(not(any(feature = "ui", feature = "host")), allow(dead_code))]
    pub(crate) fn acquire(index: &Path) -> Result<Self, String> {
        if !index.is_absolute() {
            return Err("Git reported a relative index path".into());
        }
        let parent = index.parent().ok_or("Git reported no index parent")?;
        let parent = fs_safety::Root::open(parent).map_err(|error| error.to_string())?;
        let name = index.file_name().ok_or("Git reported no index name")?;
        Self::acquire_in(parent, name)
    }

    /// Lock an actual registered administrative directory already retained by
    /// its common namespace, without reopening a mutable checkout locator.
    pub fn acquire_beneath(parent: &fs_safety::Root, name: &OsStr) -> Result<Self, String> {
        if !matches!(
            (
                Path::new(name).components().next(),
                Path::new(name).components().count()
            ),
            (Some(std::path::Component::Normal(_)), 1)
        ) {
            return Err("Git lock name must be one ordinary component".into());
        }
        Self::acquire_in(parent.try_clone().map_err(|error| error.to_string())?, name)
    }

    /// Acquire through the same retained admin directory as the Git reader.
    /// Share the canonical one-component guard and retained-root writer.
    pub(crate) fn acquire_at(
        parent: &fs_safety::Root,
        index: &std::ffi::OsStr,
    ) -> Result<Self, String> {
        if Path::new(index).components().count() != 1 || index == "." || index == ".." {
            return Err("Git reported an invalid index name".into());
        }
        Self::acquire_beneath(parent, index)
    }

    fn acquire_in(parent: fs_safety::Root, name: &OsStr) -> Result<Self, String> {
        let mut name = name.to_owned();
        name.push(".lock");
        let (file, temporary) =
            fs_safety::create_temporary_in(&parent, 0o600).map_err(|error| error.to_string())?;
        if let Err(error) = fs_safety::publish_new_between(&parent, &temporary, &parent, &name) {
            let mut reason = format!(
                "cannot acquire {}: {error}",
                parent.path().join(&name).display()
            );
            if error.is_already_exists() {
                reason.push_str(
                    "; another Git command is using it, or one that was cut short left it \
                     behind and it has to be deleted",
                );
            }
            let cleanup = fs_safety::unlink_within(&parent, &temporary);
            return Err(match cleanup {
                Ok(()) => reason,
                Err(cleanup) => format!("{reason}; temporary cleanup failed: {cleanup}"),
            });
        }
        let metadata = file.metadata().map_err(|error| {
            format!(
                "index lock acquired but its metadata is unavailable; left {} untouched: {error}",
                parent.path().join(&name).display()
            )
        })?;
        Ok(Self {
            parent,
            name,
            version: Self::version(&metadata),
            file,
            active: true,
        })
    }

    /// Returns the retained lock's device and inode while its name still
    /// resolves to it.
    pub fn retained_identity(&self) -> Result<(u64, u64), String> {
        use std::os::unix::fs::MetadataExt;
        self.owns_lock()?;
        let metadata = self.file.metadata().map_err(|error| error.to_string())?;
        Ok((metadata.dev(), metadata.ino()))
    }

    pub(crate) fn version(metadata: &fs::Metadata) -> (u64, u64, u64, i64, i64, i64, i64) {
        use std::os::unix::fs::MetadataExt;
        (
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
            metadata.mtime(),
            metadata.mtime_nsec(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        )
    }

    fn owns_lock(&self) -> Result<(), String> {
        let opened = self.file.metadata().map_err(|error| error.to_string())?;
        let named = fs_safety::metadata_beneath(&self.parent, Path::new(&self.name))
            .map_err(|error| error.to_string())?;
        if Self::version(&opened) != self.version || Self::version(&named) != self.version {
            return Err(
                "index lock was replaced or modified; foreign evidence was preserved".into(),
            );
        }
        Ok(())
    }

    /// Verifies that the lock and its parent directory still name the retained files.
    pub fn check(&self) -> Result<(), String> {
        use std::os::unix::fs::MetadataExt;
        let opened = self.parent.metadata().map_err(|error| error.to_string())?;
        let named = fs::metadata(self.parent.path()).map_err(|error| error.to_string())?;
        if (opened.dev(), opened.ino()) != (named.dev(), named.ino()) {
            return Err("the index directory was replaced; no further files were deleted".into());
        }
        self.owns_lock()
    }

    /// Replaces the file this locks with a copy of `contents`, as Git
    /// publishes an index: written to the lock, which then takes the file's
    /// name and so is held no longer. The copy keeps its modification time,
    /// which Git compares with the files it records.
    #[cfg(any(feature = "ui", feature = "host"))]
    pub fn publish(&mut self, contents: &Path) -> Result<(), String> {
        use std::os::unix::ffi::OsStrExt as _;
        self.check()?;
        let name = self
            .name
            .as_bytes()
            .strip_suffix(b".lock")
            .map(|name| OsStr::from_bytes(name).to_owned())
            .ok_or("the Git lock has no file to replace")?;
        let written = (|| {
            let mut source = fs::File::open(contents)?;
            let metadata = source.metadata()?;
            std::io::copy(&mut source, &mut self.file)?;
            let mode = fs_safety::metadata_beneath(&self.parent, Path::new(&name))
                .map_err(std::io::Error::other)?
                .permissions();
            self.file.set_permissions(mode)?;
            self.file
                .set_times(fs::FileTimes::new().set_modified(metadata.modified()?))?;
            self.file.sync_all()
        })();
        // The lock is still this one, and still to be removed, after a write
        // that failed half-way.
        self.version = Self::version(&self.file.metadata().map_err(|error| error.to_string())?);
        written.map_err(|error| format!("cannot write the index: {error}"))?;
        self.check()?;
        fs_safety::rename_within(&self.parent, &self.name, &name)
            .map_err(|error| error.to_string())?;
        self.active = false;
        if let Err(error) = fs_safety::sync_directory(&self.parent) {
            // Published all the same; only a power cut could still undo it.
            tracing::warn!(%error, "could not sync the index's folder");
        }
        Ok(())
    }

    pub fn release(&mut self) -> Result<(), String> {
        if !std::mem::take(&mut self.active) {
            return Ok(());
        }
        self.owns_lock()?;
        fs_safety::unlink_within(&self.parent, &self.name).map_err(|error| error.to_string())
    }
}

impl Drop for GitFileLock {
    fn drop(&mut self) {
        if self.active
            && let Err(reason) = self.release()
        {
            tracing::warn!(path = %self.parent.path().join(&self.name).display(), %reason, "discard index lock cleanup failed");
        }
    }
}
