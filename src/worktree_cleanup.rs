//! Conservative automatic cleanup and process-owned protection of worktrees.
//!
//! The leases themselves are in [`crate::worktree_protection`].
#[cfg(feature = "host")]
mod aside;

use crate::worktree_protection::acquire;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use crate::worktree_protection::fixture_protection;
pub use crate::worktree_protection::protect_root_operation;
#[cfg(feature = "host")]
pub use aside::{
    Hold, Progress, Survey, make_whole, recover, recover_now, survey, survey_unless, survey_while,
    underway,
};
#[cfg(any(feature = "host", feature = "ui", not(test)))]
pub(crate) use cagents_repository::worktree_cleanup::protect_operation;
pub use cagents_repository::worktree_cleanup::{Protection, protect};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
};

/// Why a local or device removal stopped before deleting anything: what is
/// at the worktree's path may no longer be what the user confirmed, so only
/// a fresh confirmation may remove it.
///
/// It names no control: a window offers its own way to confirm again, and a
/// device panel has none.
pub const WORKTREE_CHANGED: &str =
    "The worktree could no longer be verified at the confirmed path. Nothing was deleted.";

/// [`WORKTREE_CHANGED`] as a device daemon from before it was reworded still
/// sends it.
const LEGACY_WORKTREE_CHANGED: &str = "The worktree changed before it could be removed. Try again.";

/// Whether a removal's refusal is [`WORKTREE_CHANGED`], in either wording a
/// daemon may send.
pub fn is_worktree_changed(refusal: &str) -> bool {
    refusal == WORKTREE_CHANGED || refusal == LEGACY_WORKTREE_CHANGED
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RemovalRequest {
    pub repository: PathBuf,
    pub path: PathBuf,
    pub branch: String,
    pub head_oid: String,
    pub source_repository: crate::github_identity::GitHubRepoKey,
    pub pull_request: crate::github_identity::PullRequestKey,
}

/// A worktree Git has just removed at the user's request, as it was right
/// before the removal.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RemovedWorktree {
    /// The canonical common directory of its repository.
    pub common_dir: PathBuf,
    /// Its canonical Git administrative directory.
    pub admin_dir: PathBuf,
    pub path: PathBuf,
    /// The branch it had checked out, as a full ref.
    pub branch: Option<String>,
}

/// A worktree identified before a fenced removal takes its fences, which the
/// removal confirms again once it holds them.
#[cfg(feature = "host")]
pub struct FencedTarget {
    repository: PathBuf,
    /// The checked-out branch's short name; `None` when detached.
    branch: Option<String>,
    ref_storage: crate::repository::RefStorage,
    common_dir: PathBuf,
    checkout: crate::fs_safety::Root,
    admin: crate::fs_safety::Root,
}

#[cfg(feature = "host")]
impl FencedTarget {
    /// Identifies the worktree at `path`, a canonical directory registered
    /// with `repository`, as it is now.
    pub fn capture(repository: &Path, path: &Path, branch: Option<String>) -> Result<Self, String> {
        let open = |path, replaced: &str| {
            crate::fs_safety::Root::open(path).map_err(|error| {
                if crate::fs_safety::names_no_directory(&error) {
                    replaced.to_owned()
                } else {
                    error.to_string()
                }
            })
        };
        let checkout = open(path, "Worktree is not a directory")?;
        let cancellation = crate::process::CancellationToken::new();
        let service = crate::repository::RepositoryService::system("git");
        let common_dir = service
            .common_dir(repository, &cancellation)
            .map_err(|error| error.to_string())?;
        if service
            .common_dir(path, &cancellation)
            .map_err(|error| error.to_string())?
            != common_dir
        {
            return Err("Worktree repository changed".into());
        }
        use crate::process::ProcessExecutor;
        let command = cleanup_ref_storage_command(repository);
        let output = crate::process::SystemProcessExecutor
            .execute(&command, &cancellation)
            .map_err(|error| error.to_string())?;
        let ref_storage = match output.exit_code {
            Some(1) => crate::repository::RefStorage::Files,
            Some(0) => crate::repository::RefStorage::from_config_value(Some(&output.stdout)),
            _ => crate::repository::RefStorage::Unsupported,
        };
        if ref_storage == crate::repository::RefStorage::Unsupported {
            return Err(
                "This repository uses an unsupported Git reference storage format, so nothing was \
                 deleted."
                    .into(),
            );
        }
        let admin_dir = service
            .git_dir(path, &cancellation)
            .map_err(|error| error.to_string())?;
        let admin = open(&admin_dir, "Worktree administrative identity changed")?;
        let target = Self {
            repository: repository.to_owned(),
            branch,
            ref_storage,
            common_dir,
            checkout,
            admin,
        };
        target.ensure_directories_current()?;
        Ok(target)
    }

    pub fn checkout(&self) -> &crate::fs_safety::Root {
        &self.checkout
    }

    fn ensure_directories_current(&self) -> Result<(), String> {
        if !self.admin.is_current() {
            return Err("Worktree administrative identity changed".into());
        }
        if !self.checkout.is_current() {
            return Err("Worktree directory was replaced".into());
        }
        Ok(())
    }
}

#[cfg(feature = "host")]
fn cleanup_ref_storage_command(repository: &Path) -> crate::process::CommandSpec {
    crate::repository::RepositoryService::system("git")
        .git_read(repository, ["config", "--get", "extensions.refStorage"])
}

/// Git's own check for changed and untracked files. `git worktree remove`
/// makes one like it.
#[cfg(feature = "host")]
fn cleanup_status_command(path: &Path) -> crate::process::CommandSpec {
    crate::repository::RepositoryService::system("git")
        .git_base(path, false)
        // Its configuration may hide them.
        .args(["-c", "status.showUntrackedFiles=all"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["status", "--porcelain", "--ignore-submodules=none"])
}

/// Removes Git's record of a worktree whose folder has been taken away. Git
/// isn't told to force it, so it keeps a folder with work in it that comes to
/// be there in between.
#[cfg(feature = "host")]
fn cleanup_retire_command(repository: &Path, path: &Path) -> crate::process::CommandSpec {
    crate::repository::RepositoryService::system("git")
        .git_base(repository, false)
        .args(["-c", "status.showUntrackedFiles=all"])
        .args(["worktree", "remove", "--"])
        .arg(path.as_os_str())
        .output_limits(64 * 1024, 64 * 1024)
}

/// The record of the worktree whose canonical path is `path`. Git may know it
/// by a path that leads there through a link.
#[cfg(feature = "host")]
fn record_at<'a>(
    records: &'a [crate::repository::WorktreeRecord],
    path: &Path,
) -> Option<&'a crate::repository::WorktreeRecord> {
    records.iter().find(|record| {
        record.path == path
            || crate::project_location::canonicalize_with_missing_tail(&record.path)
                .is_ok_and(|resolved| resolved == path)
    })
}

/// `command`, stopped at `deadline` if there is one.
#[cfg(feature = "host")]
fn until(
    command: crate::process::CommandSpec,
    deadline: Option<std::time::Instant>,
) -> crate::process::CommandSpec {
    match deadline {
        Some(deadline) => {
            command.timeout(deadline.saturating_duration_since(std::time::Instant::now()))
        }
        None => command,
    }
}

/// [`cleanup_retire_command`] for the worktree whose canonical path was
/// `path`, unless Git has no such record any more.
#[cfg(feature = "host")]
fn retire(
    service: &crate::repository::RepositoryService<impl crate::process::ProcessExecutor>,
    repository: &Path,
    path: &Path,
    hold: &Hold,
    deadline: Option<std::time::Instant>,
) -> Result<(), String> {
    let cancellation = crate::process::CancellationToken::new();
    let registered = || {
        service
            .list_worktrees(repository, &cancellation)
            .map(|records| record_at(&records, path).map(|record| record.path.clone()))
            .map_err(|error| error.to_string())
    };
    let Some(known) = registered()? else {
        return Ok(());
    };
    let command = hold.shared_with(until(cleanup_retire_command(repository, &known), deadline))?;
    let result = service
        .executor()
        .execute(&command, &cancellation)
        .and_then(|output| output.require_success(&command.program));
    if let Err(error) = result
        && registered()?.is_some()
    {
        return Err(error.reported_detail());
    }
    Ok(())
}

/// Removes a worktree behind every fence that keeps its content from changing
/// or coming back into use: the window launch fence, every running window's
/// word that what it shows is protected, `admit`, the independent-editor
/// census, the exclusive directory lease, and Git's own locks on HEAD and the
/// branch. `verify` runs once the target's identity is confirmed under those
/// locks; it may still refuse, or act on the worktree before it goes. It
/// returns a [`survey`] from just before it read what is in there, so that a
/// write at any time after shows. Git's locks on packed refs and config are
/// checked after it. The folder is then taken away, and `left` is told where
/// it is, to refuse if something still uses it. `before_decide` runs once the
/// folder is set aside and verified unchanged, immediately before the removal
/// is decided on disk. `force` removes it even with changes, which `verify`
/// must have accounted for.
///
/// The caller holds the worktree's own reservation and no control admission,
/// so a long inspection and deletion hold off no other request.
#[cfg(feature = "host")]
pub fn remove_fenced(
    target: FencedTarget,
    admit: impl FnOnce() -> Result<(), String>,
    verify: impl FnOnce() -> Result<Survey, String>,
    left: impl FnOnce(&Path) -> Result<(), String>,
    before_decide: impl FnOnce() -> Result<(), String>,
    force: bool,
) -> Result<crate::repository::RemovedWorktree, String> {
    let launch = crate::instance::worktree_mutation_launch_fence().map_err(|_| {
        "An update or another worktree removal is in progress; retry shortly".to_owned()
    })?;
    let windows =
        crate::instance::verified_admitted_windows().map_err(|error| error.to_string())?;
    if let Some(window) = windows
        .iter()
        .find(|window| !window.protects_worktrees().unwrap_or(false))
    {
        return Err(unready_window(window.device().as_deref()));
    }
    // Busy applications skip before the independent-editor process census.
    // Admission remains fenced while directory leases are then acquired.
    admit()?;
    let _editors =
        crate::instance::verified_running_editors().map_err(|error| error.to_string())?;
    let _directory = acquire(
        &crate::instance::runtime_directory().map_err(|error| error.to_string())?,
        target.checkout.path(),
        true,
    )
    .map_err(|_| "Worktree is selected or open in an editor".to_owned())?;
    // A window launched from here on cannot take the shared lease that showing
    // the worktree needs, as a running window that selects it now cannot.
    drop(launch);
    remove_fenced_checkout(
        target,
        verify,
        left,
        before_decide,
        force,
        &crate::repository::RepositoryService::system("git"),
    )
}

/// Why nothing may be removed while a window hasn't said that what it uses is
/// protected, and what to do. `device` is the other computer it shows, if any.
#[cfg(any(feature = "host", test))]
fn unready_window(device: Option<&str>) -> String {
    match device {
        Some(device) => format!(
            "Nothing was deleted. The cagents window that shows {device} may still be using \
             files on this computer. Send or discard attachments that haven't reached {device}, \
             or close that window, then try again."
        ),
        None => "Nothing was deleted. A cagents window hasn't finished protecting the folders it \
                 shows. Try again in half a minute. If that doesn't help, close your cagents windows."
            .into(),
    }
}

/// Removes a worktree as [`remove_fenced`] does, for a person who confirmed
/// what would be lost. It takes no window lease: a window showing the
/// worktree, theirs included, does not stop its deletion. The caller holds
/// the worktree's removal reservation, and `verify` and `left` rule out other
/// processes.
#[cfg(feature = "host")]
pub fn remove_confirmed(
    target: FencedTarget,
    verify: impl FnOnce() -> Result<Survey, String>,
    left: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<RemovedWorktree, String> {
    remove_fenced_checkout(
        target,
        verify,
        left,
        || Ok(()),
        true,
        &crate::repository::RepositoryService::system("git"),
    )
}

/// The running cagents windows. Each holds the directories it shows open to
/// protect them from automatic cleanup, which is no use of a worktree the
/// person deletes. A window that is starting, or another deletion, holds this
/// up for a moment.
#[cfg(feature = "host")]
pub fn running_windows() -> Result<Vec<crate::instance::VerifiedWindow>, String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let read = match crate::instance::worktree_mutation_launch_fence() {
            Ok(_launch) => crate::instance::verified_admitted_windows().map_err(|error| {
                let reason = error.to_string();
                (error, reason)
            }),
            Err(error) => Err((
                error,
                "An update or another worktree deletion is in progress. Try again shortly.".into(),
            )),
        };
        match read {
            Ok(windows) => return Ok(windows),
            Err((error, _))
                if error.kind() == io::ErrorKind::WouldBlock
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err((error, reason)) => {
                tracing::warn!(%error, "could not identify the running windows");
                return Err(reason);
            }
        }
    }
}

/// What was in the worktree's folder is no longer what was checked.
#[cfg(feature = "host")]
pub const WRITTEN_MEANWHILE: &str =
    "Something wrote in the worktree while it was being deleted. Nothing was deleted.";

/// The worktree's HEAD or checked-out branch moved while it was being checked.
#[cfg(feature = "host")]
pub const REF_CHANGED: &str =
    "The worktree's HEAD or branch changed while it was being checked. Nothing was deleted.";

/// Whether a submodule is checked out in the worktree whose files are in
/// `folder`: one whose directory holds a `.git`. One never checked out there is
/// removed like any directory. Only a gitlink can hold one: every other index
/// entry is a file.
#[cfg(feature = "host")]
pub(crate) fn has_checked_out_submodule(
    service: &crate::repository::RepositoryService<impl crate::process::ProcessExecutor>,
    folder: &Path,
) -> Result<bool, String> {
    let index = service
        .index_paths(folder, &crate::process::CancellationToken::new())
        .map_err(|error| error.to_string())?;
    Ok(index.gitlinks
        && index.paths.iter().any(|path| {
            // A tracked symlink is a file entry, even when it points at
            // a directory holding a `.git`.
            let entry = folder.join(path.as_os_str());
            std::fs::symlink_metadata(&entry).is_ok_and(|metadata| metadata.is_dir())
                && entry.join(".git").exists()
        }))
}

/// Refuses a worktree, whose files are in `folder`, that `git worktree remove`
/// would refuse. Git itself can't once the folder is set aside.
#[cfg(feature = "host")]
fn refuse_changed(
    service: &crate::repository::RepositoryService<impl crate::process::ProcessExecutor>,
    folder: &Path,
    admin: &crate::fs_safety::Root,
    deadline: Option<std::time::Instant>,
) -> Result<(), String> {
    let command = until(cleanup_status_command(folder), deadline);
    let changes = service
        .executor()
        .execute(&command, &crate::process::CancellationToken::new())
        .and_then(|output| output.require_success(&command.program))
        .map_err(|error| error.reported_detail())?;
    if !changes.stdout.is_empty() {
        return Err("The worktree has changed or untracked files. Nothing was deleted.".into());
    }
    if std::fs::read_dir(admin.path().join("modules"))
        .is_ok_and(|mut modules| modules.next().is_some())
        || has_checked_out_submodule(service, folder)?
    {
        return Err("The worktree has submodules of its own. Nothing was deleted.".into());
    }
    Ok(())
}

/// Takes the worktree's folder away from `path`, where nobody can reach it any
/// more, and has Git forget the worktree once `last` has found nothing against
/// that in the folder and `before_decide` has run immediately before deciding
/// the removal on disk. Its files go after this has returned. Whatever stops
/// it, a kill of this process included, leaves the worktree as it was or gone.
#[cfg(feature = "host")]
fn take_away(
    mut removal: aside::Removal,
    service: &crate::repository::RepositoryService<impl crate::process::ProcessExecutor>,
    repository: &Path,
    path: &Path,
    deadline: Option<std::time::Instant>,
    last: impl FnOnce(&Path) -> Result<(), String>,
    before_decide: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    removal.set_aside()?;
    // What was in the folder already, or wrote since it was checked, shows now.
    let settled = last(&removal.aside())
        .and_then(|()| before_decide())
        .and_then(|()| {
            removal.decide().map_err(|error| {
                format!("What the repository keeps of the worktree couldn't be written to disk: {error}. Nothing was deleted.")
            })
        })
        .and_then(|()| {
            removal.let_go().map_err(|error| {
                format!("Git's lock on the worktree couldn't be removed: {error}. Nothing was deleted.")
            })?;
            let hold = removal.share();
            retire(service, repository, path, &hold, deadline)
        });
    if let Err(reason) = settled {
        return Err(removal.put_back(&reason));
    }
    removal.delete_in_background();
    Ok(())
}

/// Removes a worktree that the caller found clean and holds the lock `head`
/// of, unless it was changed since. Git is given until `deadline`.
#[cfg(feature = "host")]
pub(crate) fn remove_clean_checkout(
    service: &crate::repository::RepositoryService<impl crate::process::ProcessExecutor>,
    repository: &Path,
    common: &Path,
    checkout: &crate::fs_safety::Root,
    admin: &crate::fs_safety::Root,
    head: &crate::repository::GitFileLock,
    deadline: std::time::Instant,
) -> Result<(), String> {
    let removal = aside::Removal::begin(common, checkout, admin, &[head]).map_err(unrecorded)?;
    let deadline = Some(deadline);
    take_away(
        removal,
        service,
        repository,
        checkout.path(),
        deadline,
        |aside| refuse_changed(service, aside, admin, deadline),
        || Ok(()),
    )
}

#[cfg(feature = "host")]
fn unrecorded(error: io::Error) -> String {
    format!("The removal can't be recorded: {error}. Nothing was deleted.")
}

#[cfg(feature = "host")]
#[derive(Debug, PartialEq, Eq)]
struct ReftableHeadState {
    symref: Option<Vec<u8>>,
    head_oid: Option<Vec<u8>>,
}

#[cfg(feature = "host")]
fn capture_reftable_head_state(
    service: &crate::repository::RepositoryService<impl crate::process::ProcessExecutor>,
    path: &Path,
    expected_branch: Option<&str>,
    cancellation: &crate::process::CancellationToken,
) -> Result<ReftableHeadState, String> {
    let query = |arguments: &[&str]| -> Result<Option<Vec<u8>>, String> {
        let command = service.git_read(path, arguments.iter().copied());
        let output = service
            .executor()
            .execute(&command, cancellation)
            .map_err(|error| error.to_string())?;
        match output.exit_code {
            Some(0) => Ok(Some(output.stdout.trim_ascii_end().to_vec())),
            Some(1) => Ok(None),
            _ => match output.require_success(&command.program) {
                Ok(_) => Err("Git exited unexpectedly while checking HEAD".into()),
                Err(error) => Err(error.reported_detail()),
            },
        }
    };
    let symref = query(&["symbolic-ref", "-q", "HEAD"])?;
    let matches_expected = match expected_branch {
        Some(branch) => symref.as_deref() == Some(format!("refs/heads/{branch}").as_bytes()),
        None => symref.is_none(),
    };
    if !matches_expected {
        return Err(REF_CHANGED.into());
    }
    let head_oid = query(&["rev-parse", "-q", "--verify", "HEAD^{commit}"])?;
    Ok(ReftableHeadState { symref, head_oid })
}

#[cfg(feature = "host")]
fn remove_fenced_checkout(
    target: FencedTarget,
    verify: impl FnOnce() -> Result<Survey, String>,
    left: impl FnOnce(&Path) -> Result<(), String>,
    before_decide: impl FnOnce() -> Result<(), String>,
    force: bool,
    service: &crate::repository::RepositoryService<impl crate::process::ProcessExecutor>,
) -> Result<RemovedWorktree, String> {
    let path = target.checkout.path();
    target.ensure_directories_current()?;
    let is_reftable = match target.ref_storage {
        crate::repository::RefStorage::Files => false,
        crate::repository::RefStorage::Reftable => true,
        crate::repository::RefStorage::Unsupported => {
            return Err(
                "This repository uses an unsupported Git reference storage format, so nothing was \
                 deleted."
                    .into(),
            );
        }
    };
    // Git's own metadata locks prevent checkout, commit, and ref maintenance
    // from changing the confirmed head during removal.
    let mut head = if is_reftable {
        let stack = crate::fs_safety::open_directory_beneath(&target.admin, Path::new("reftable"))
            .map_err(|error| error.to_string())?;
        crate::repository::GitFileLock::acquire_beneath(
            &stack,
            std::ffi::OsStr::new("tables.list"),
        )?
    } else {
        crate::repository::GitFileLock::acquire_beneath(
            &target.admin,
            std::ffi::OsStr::new("HEAD"),
        )?
    };
    let branch = if is_reftable {
        None
    } else {
        target
            .branch
            .as_ref()
            .map(|branch| {
                // A packed branch below a directory of refs may have no loose
                // directory to lock in; Git creates leading directories alike.
                let loose = target.common_dir.join("refs/heads").join(branch);
                if Path::new(branch)
                    .components()
                    .any(|part| !matches!(part, std::path::Component::Normal(_)))
                {
                    return Err(format!("Branch {branch} is not a valid branch name"));
                }
                if let Some(parent) = loose.parent() {
                    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
                }
                crate::repository::GitFileLock::acquire(&loose)
            })
            .transpose()?
    };
    head.check()?;
    if let Some(branch) = &branch {
        branch.check()?;
    }
    target.ensure_directories_current()?;
    let cancellation = crate::process::CancellationToken::new();
    if service
        .common_dir(&target.repository, &cancellation)
        .map_err(|error| error.to_string())?
        != target.common_dir
        || service
            .git_dir(path, &cancellation)
            .map_err(|error| error.to_string())?
            != target.admin.path()
    {
        return Err("Worktree administrative identity changed".into());
    }
    let before_reftable = if is_reftable {
        Some(capture_reftable_head_state(
            service,
            path,
            target.branch.as_deref(),
            &cancellation,
        )?)
    } else {
        None
    };
    let mut removal = if is_reftable {
        None
    } else {
        let locks = std::iter::once(&head).chain(&branch).collect::<Vec<_>>();
        Some(
            aside::Removal::begin(&target.common_dir, &target.checkout, &target.admin, &locks)
                .map_err(unrecorded)?,
        )
    };
    let checked = verify()?;
    // In the files backend, repository-wide locks confirm that no ref packing
    // or config write is in flight as the removal commits, then go: the HEAD
    // and branch locks alone fix the confirmed head. In the reftable backend,
    // the shared tables.list lock is acquired after `verify` (which may write
    // a snapshot ref into the shared store) and held through removal once HEAD
    // and the checked-out branch are re-verified unchanged under both locks.
    let common_refs = if is_reftable {
        let common_root =
            crate::fs_safety::Root::open(&target.common_dir).map_err(|error| error.to_string())?;
        let common_stack =
            crate::fs_safety::open_directory_beneath(&common_root, Path::new("reftable"))
                .map_err(|error| error.to_string())?;
        let common_refs = crate::repository::GitFileLock::acquire_beneath(
            &common_stack,
            std::ffi::OsStr::new("tables.list"),
        )
        .and_then(|lock| {
            lock.check()?;
            Ok(lock)
        })
        .map_err(|error| {
            format!("Another Git operation in this repository is running ({error}); retry shortly")
        })?;
        crate::repository::GitFileLock::acquire_beneath(
            &common_root,
            std::ffi::OsStr::new("config"),
        )
        .and_then(|lock| lock.check())
        .map_err(|error| {
            format!("Another Git operation in this repository is running ({error}); retry shortly")
        })?;
        head.check()?;
        common_refs.check()?;
        if service
            .ref_storage(&target.repository, &cancellation)
            .map_err(|error| error.to_string())?
            != crate::repository::RefStorage::Reftable
        {
            return Err(REF_CHANGED.into());
        }
        let after_reftable =
            capture_reftable_head_state(service, path, target.branch.as_deref(), &cancellation)?;
        if before_reftable.as_ref() != Some(&after_reftable) {
            return Err(REF_CHANGED.into());
        }
        removal = Some(
            aside::Removal::begin(
                &target.common_dir,
                &target.checkout,
                &target.admin,
                &[&head, &common_refs],
            )
            .map_err(unrecorded)?,
        );
        Some(common_refs)
    } else {
        for name in ["packed-refs", "config"] {
            crate::repository::GitFileLock::acquire(&target.common_dir.join(name))
                .and_then(|lock| lock.check())
                .map_err(|error| {
                    format!(
                        "Another Git operation in this repository is running ({error}); retry shortly"
                    )
                })?;
        }
        None
    };
    let records = service
        .list_worktrees(&target.repository, &cancellation)
        .map_err(|error| error.to_string())?;
    crate::repository::refuse_nested_worktrees(path, &records)?;
    // Git's registration can still name the path after a checkout swap.
    target.ensure_directories_current()?;
    let record = record_at(&records, path)
        .ok_or("Git no longer lists this worktree. Nothing was deleted.")?;
    if record.lock.locked {
        return Err(match &record.lock.reason {
            Some(reason) => format!(
                "This worktree is locked: {}. Unlock it with git worktree unlock first.",
                reason.trim().trim_end_matches('.')
            ),
            None => "This worktree is locked. Unlock it with git worktree unlock first.".into(),
        });
    }
    if !force {
        refuse_changed(service, path, &target.admin, None)?;
    }
    target.ensure_directories_current()?;
    take_away(
        removal.expect("removal record initialized before take_away"),
        service,
        &target.repository,
        path,
        None,
        |aside| {
            left(aside)?;
            if aside::survey(aside)? == checked {
                Ok(())
            } else {
                Err(WRITTEN_MEANWHILE.into())
            }
        },
        before_decide,
    )?;
    head.retired_with_directory();
    drop(common_refs);
    Ok(crate::repository::RemovedWorktree {
        common_dir: target.common_dir,
        admin_dir: target.admin.path().to_owned(),
        path: path.to_owned(),
        branch: target.branch.map(|branch| format!("refs/heads/{branch}")),
    })
}

static STANDALONE_EDITOR: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn register_display_protection() {
    cagents_repository::worktree_cleanup::register_display_protection(|| {
        (crate::instance::window_is_initialized()
            || STANDALONE_EDITOR.load(std::sync::atomic::Ordering::Acquire))
            && crate::device::selected().is_none()
    });
}

/// Declare the independent editor before constructing its UI. Readiness is
/// published separately, after its exact startup descriptors are protected.
pub fn prepare_standalone_editor_protection() {
    register_display_protection();
    STANDALONE_EDITOR.store(true, std::sync::atomic::Ordering::Release);
}

static EDITOR_STARTUP_PROTECTIONS: std::sync::OnceLock<Vec<Protection>> =
    std::sync::OnceLock::new();

/// Independent ceditor windows share local directory leases without joining
/// workspace activation. Startup guards live until this editor process exits.
pub fn complete_standalone_editor_protection(paths: &[PathBuf]) -> io::Result<()> {
    if !STANDALONE_EDITOR.load(std::sync::atomic::Ordering::Acquire) {
        return Ok(());
    }
    let _launch = crate::instance::try_shared_launch_fence()?;
    let runtime = crate::instance::runtime_directory()?;
    let guards = initial_editor_protections(&runtime, paths)?;
    EDITOR_STARTUP_PROTECTIONS
        .set(guards)
        .map_err(|_| io::Error::other("editor startup protection already initialized"))?;
    crate::instance::standalone_editor_protection_ready()
}

fn initial_editor_protections(runtime: &Path, paths: &[PathBuf]) -> io::Result<Vec<Protection>> {
    let mut directories = std::collections::BTreeSet::new();
    for path in paths {
        let absolute = if path.is_absolute() {
            path.clone()
        } else {
            std::env::current_dir()?.join(path)
        };
        let directory = if absolute.is_dir() {
            absolute.as_path()
        } else {
            absolute
                .parent()
                .ok_or_else(|| io::Error::other("editor path has no parent"))?
        };
        match directory.canonicalize() {
            Ok(directory) => directories.insert(directory),
            // Cleanup has nothing to remove there; opening the path reports it.
            Err(error) if names_nothing(&error) => continue,
            Err(error) => return Err(unprotected(directory, &error)),
        };
        if let Ok(target) = absolute.canonicalize()
            && target != absolute
            && !target.is_dir()
            && let Some(parent) = target.parent()
        {
            directories.insert(parent.to_owned());
        }
    }
    let mut guards = Vec::with_capacity(directories.len());
    for directory in directories {
        match acquire(runtime, &directory, false) {
            Ok(guard) => guards.push(guard),
            // The runtime directory can be what is missing, so the folder has
            // to be gone too.
            Err(error) if names_nothing(&error) && !directory.is_dir() => {}
            Err(error) => return Err(unprotected(&directory, &error)),
        }
    }
    Ok(guards)
}

/// Whether `error` says a path leads to no folder, rather than that the
/// folder can't be reached.
fn names_nothing(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

fn unprotected(directory: &Path, error: &io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", directory.display()))
}

/// How long until what couldn't be protected is tried again.
const RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(30);

/// Selected scopes and restored editor descriptors remain protected even
/// when their actual widgets are parked or have not mounted yet.
#[derive(Default)]
pub struct WindowProtections {
    directories: BTreeMap<PathBuf, Protection>,
    resolved: BTreeMap<PathBuf, PathBuf>,
    requested: BTreeSet<PathBuf>,
    ready: Option<crate::instance::OwnedLock>,
    retry_after: Option<std::time::Instant>,
    last_failure: Option<String>,
    missing: BTreeSet<PathBuf>,
    /// Whether `ready` answers for a window that shows another computer.
    shows_device: bool,
    #[cfg(any(test, feature = "test-support"))]
    fixture_runtime: Option<PathBuf>,
}

/// The filesystem part of a window's first protection pass. A read owns its
/// new pathname leases but cannot certify the window ready for cleanup.
#[cfg(feature = "ui")]
#[derive(Debug)]
pub struct InitialWindowProtection {
    leases: BTreeMap<PathBuf, PreparedWindowLease>,
}

#[cfg(feature = "ui")]
#[derive(Debug)]
struct PreparedWindowLease {
    lease: Protection,
    roots: Vec<PathBuf>,
}

#[cfg(feature = "ui")]
impl PreparedWindowLease {
    fn covers_current_roots(&self, root: &crate::fs_safety::Root) -> io::Result<bool> {
        use std::os::unix::fs::MetadataExt;
        let directory = self.lease.directory();
        let mut required = std::iter::once(Ok(directory))
            .chain(crate::worktree_protection::worktree_ancestors(directory));
        // Capture used the same order as acquisition, one descriptor per root.
        for (expected, pinned) in self.roots.iter().zip(self.lease.held_directories()) {
            if required.next().transpose()? != Some(expected.as_path()) {
                return Ok(false);
            }
            let Ok(relative) = expected.strip_prefix("/") else {
                return Ok(false);
            };
            let Ok(named) = crate::fs_safety::open_directory_beneath(root, relative) else {
                return Ok(false);
            };
            let pinned = pinned.metadata()?;
            let named = named.metadata()?;
            if (pinned.dev(), pinned.ino()) != (named.dev(), named.ino()) {
                return Ok(false);
            }
        }
        Ok(required.next().transpose()?.is_none())
    }
}

#[cfg(feature = "ui")]
impl InitialWindowProtection {
    pub fn read(paths: BTreeSet<PathBuf>) -> Option<Self> {
        if crate::device::selected().is_some() {
            return None;
        }
        Self::read_in_runtime(paths, &crate::instance::runtime_directory().ok()?)
    }

    fn read_in_runtime(paths: BTreeSet<PathBuf>, runtime: &Path) -> Option<Self> {
        let mut leases = BTreeMap::new();
        for path in paths {
            let mut roots = Vec::new();
            let lease = crate::worktree_protection::acquire_with_directory_pin(
                runtime,
                &path,
                false,
                |root| {
                    roots.push(root.to_owned());
                    crate::worktree_protection::pin_directory(root)
                },
            )
            .ok()?;
            // Aliases need the ordinary synchronous pass because their
            // spelling is not covered by the physical pathname lease.
            if lease.directory() != path {
                return None;
            }
            leases.insert(path, PreparedWindowLease { lease, roots });
        }
        Some(Self { leases })
    }

    pub fn matches(&self, paths: &BTreeSet<PathBuf>) -> bool {
        self.leases.keys().eq(paths)
    }
}

impl WindowProtections {
    fn suspend_readiness(&mut self) {
        self.ready = None;
        self.requested.clear();
        self.retry_after = None;
        self.last_failure = None;
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn use_fixture_runtime(&mut self, runtime: PathBuf) {
        assert!(self.directories.is_empty());
        self.fixture_runtime = Some(runtime);
    }

    pub fn protect_next(&mut self, directory: &Path) -> io::Result<()> {
        #[cfg(any(test, feature = "test-support"))]
        let protection = match &self.fixture_runtime {
            Some(runtime) => Some(acquire(runtime, directory, false)?),
            None => protect(directory)?,
        };
        #[cfg(not(any(test, feature = "test-support")))]
        let protection = protect(directory)?;
        if let Some(protection) = protection {
            self.resolved
                .insert(directory.to_owned(), protection.directory().to_owned());
            self.directories
                .insert(protection.directory().to_owned(), protection);
            if self.shows_device {
                self.ready = None;
            }
        }
        Ok(())
    }

    /// A physical path read by a worker is already covered by the retained
    /// pathname lease. No directory or lock needs to be reopened.
    #[cfg(feature = "ui")]
    pub fn protects_path(&self, directory: &Path, physical: &Path) -> bool {
        self.resolved
            .get(directory)
            .is_some_and(|held| held == physical)
            && self.directories.contains_key(physical)
    }

    #[cfg(feature = "ui")]
    pub fn can_prepare_initial_sync(&self) -> bool {
        crate::instance::window_is_initialized()
            && crate::device::selected().is_none()
            && self.requested.is_empty()
            && self.ready.is_none()
            && self.retry_after.is_none()
    }

    /// Apply a current startup read, publishing the readiness marker only
    /// after every required lease has been accounted for on this window.
    #[cfg(feature = "ui")]
    pub fn install_initial_sync(&mut self, read: InitialWindowProtection) -> io::Result<bool> {
        self.install_initial_sync_with(read, crate::instance::window_protection_ready)
    }

    #[cfg(feature = "ui")]
    fn install_initial_sync_with(
        &mut self,
        InitialWindowProtection { leases }: InitialWindowProtection,
        ready: impl FnOnce() -> io::Result<crate::instance::OwnedLock>,
    ) -> io::Result<bool> {
        if !self.requested.is_empty() || self.ready.is_some() || self.retry_after.is_some() {
            return Ok(false);
        }
        let root = crate::fs_safety::Root::open_local(Path::new("/"))?;
        for lease in leases.values() {
            if !lease.covers_current_roots(&root)? {
                return Ok(false);
            }
        }
        let mut paths = Vec::with_capacity(leases.len());
        for (path, mut prepared) in leases {
            // Restoring the current scope may have admitted a different
            // directory at the same path before preparation began.
            if let Some(previous) = self.directories.remove(&path) {
                prepared.lease.retain_displaced_directory(previous);
            }
            self.directories.insert(path.clone(), prepared.lease);
            paths.push(path);
        }
        self.sync_with(
            paths,
            std::time::Instant::now(),
            |path| Ok(path.to_owned()),
            |_| Err(io::Error::other("directory lease was not prepared")),
            ready,
        )?;
        Ok(true)
    }

    pub fn sync(&mut self, directories: impl IntoIterator<Item = PathBuf>) -> io::Result<()> {
        if !crate::instance::window_is_initialized() {
            return Ok(());
        }
        if crate::device::selected().is_some() {
            // The paths are the device's. `sync_device` answers for what the
            // window holds here.
            self.show_device();
            return Ok(());
        }
        self.sync_with(
            directories,
            std::time::Instant::now(),
            |path| path.canonicalize(),
            |path| protect(path)?.ok_or_else(|| io::Error::other("window protection unavailable")),
            crate::instance::window_protection_ready,
        )
    }

    /// Lets worktrees of this computer be removed while the window shows
    /// another one. That takes proof that the window holds nothing here: no
    /// lease or folder of its own, no file `holds_local_files` tells of, and a
    /// device that isn't this computer under another name.
    #[cfg(feature = "ui")]
    pub fn sync_device(&mut self, holds_local_files: bool) -> io::Result<()> {
        if !crate::instance::window_is_initialized() || !crate::device::is_remote() {
            return Ok(());
        }
        self.sync_device_with(
            holds_local_files,
            crate::device::registry().primary().device_id(),
            std::time::Instant::now(),
            || {
                let dirs = crate::instance::project_dirs()
                    .ok_or_else(|| io::Error::other("no data directory"))?;
                crate::device::read_saved_id(dirs.data_dir())
            },
            crate::instance::window_protection_ready,
        )
    }

    #[cfg(any(feature = "ui", test))]
    fn sync_device_with(
        &mut self,
        holds_local_files: bool,
        device: Option<crate::device::DeviceId>,
        now: std::time::Instant,
        this_computer: impl FnOnce() -> io::Result<crate::device::DeviceId>,
        ready: impl FnOnce() -> io::Result<crate::instance::OwnedLock>,
    ) -> io::Result<()> {
        self.show_device();
        let holds_nothing =
            !holds_local_files && self.directories.is_empty() && self.requested.is_empty();
        let Some(device) = device.filter(|_| holds_nothing) else {
            self.ready = None;
            return Ok(());
        };
        if self.ready.is_some() || self.retry_after.is_some_and(|deadline| now < deadline) {
            return Ok(());
        }
        let ready = this_computer().and_then(|this_computer| {
            if this_computer == device {
                return Err(io::Error::other("the device is this computer"));
            }
            ready()
        });
        match ready {
            Ok(guard) => {
                self.ready = Some(guard);
                self.retry_after = None;
                self.last_failure = None;
                Ok(())
            }
            Err(error) => self.retry_later(now, error.to_string()),
        }
    }

    /// Withdraws what was said of local scopes. What the window asked for or
    /// holds here stays, and keeps it from being ready.
    fn show_device(&mut self) {
        if !std::mem::replace(&mut self.shows_device, true) {
            self.ready = None;
            self.retry_after = None;
            self.last_failure = None;
        }
    }

    /// Leaves the window unready, reporting `failure` unless it was the last.
    fn retry_later(&mut self, now: std::time::Instant, failure: String) -> io::Result<()> {
        self.ready = None;
        self.retry_after = Some(now + RETRY_DELAY);
        if self.last_failure.as_ref() == Some(&failure) {
            return Ok(());
        }
        self.last_failure = Some(failure.clone());
        Err(io::Error::other(failure))
    }

    /// Missing paths and failed leases are revisited on a slow timer. The
    /// ordinary unchanged-message path never touches the filesystem.
    fn sync_with(
        &mut self,
        directories: impl IntoIterator<Item = PathBuf>,
        now: std::time::Instant,
        mut canonicalize: impl FnMut(&Path) -> io::Result<PathBuf>,
        mut protect: impl FnMut(&Path) -> io::Result<Protection>,
        ready: impl FnOnce() -> io::Result<crate::instance::OwnedLock>,
    ) -> io::Result<()> {
        if std::mem::take(&mut self.shows_device) {
            // What made a device's window ready says nothing of local scopes.
            self.suspend_readiness();
        }
        let requested = directories
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>();
        let changed = requested != self.requested;
        if !changed
            && self.retry_after.is_none_or(|deadline| now < deadline)
            && (self.ready.is_some() || self.retry_after.is_some())
        {
            return Ok(());
        }
        if changed {
            self.last_failure = None;
        }
        self.requested = requested;
        let mut needed = std::collections::BTreeSet::new();
        let mut missing = std::collections::BTreeSet::new();
        let mut errors = Vec::new();
        // Continue after individual failures so every resolvable scope keeps
        // its lease. Preserve earlier guards until the replacement set is safe.
        for path in &self.requested {
            let directory = match canonicalize(path) {
                Ok(directory) => directory,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    missing.insert(path.clone());
                    // The path may have moved while an editor still uses its
                    // open descriptor. Keep its old inode lease until that
                    // requested scope leaves, without resolving the old path.
                    if let Some(previous) = self.resolved.get(path) {
                        needed.insert(previous.clone());
                    }
                    continue;
                }
                Err(error) => {
                    errors.push(format!("{}: {error}", path.display()));
                    continue;
                }
            };
            if !self.directories.contains_key(&directory) {
                match protect(&directory) {
                    Ok(guard) => {
                        self.directories.insert(directory.clone(), guard);
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        missing.insert(path.clone());
                        if let Some(previous) = self.resolved.get(path) {
                            needed.insert(previous.clone());
                        }
                        continue;
                    }
                    Err(error) => {
                        errors.push(format!("{}: {error}", path.display()));
                        continue;
                    }
                }
            }
            self.resolved.insert(path.clone(), directory.clone());
            needed.insert(directory);
        }
        self.resolved
            .retain(|path, _| self.requested.contains(path));
        if missing != self.missing && !missing.is_empty() {
            tracing::debug!(
                ?missing,
                "window directories are missing; retaining any existing worktree leases"
            );
        }
        self.missing = missing;
        if errors.is_empty() {
            if self.ready.is_none() {
                match ready() {
                    Ok(guard) => self.ready = Some(guard),
                    Err(error) => errors.push(error.to_string()),
                }
            }
            if errors.is_empty() {
                self.directories
                    .retain(|directory, _| needed.contains(directory));
                self.retry_after = (!self.missing.is_empty()).then_some(now + RETRY_DELAY);
                self.last_failure = None;
                return Ok(());
            }
        }
        self.retry_later(now, errors.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "ui")]
    #[test]
    fn initial_window_protection_keeps_cleanup_fenced_until_the_read_is_installed() {
        let fixture = tempfile::tempdir().unwrap();
        let runtime = fixture.path().join("runtime");
        let worktree = fixture.path().join("worktree");
        std::fs::create_dir(&runtime).unwrap();
        std::fs::create_dir(&worktree).unwrap();
        let worktree = worktree.canonicalize().unwrap();
        std::fs::write(worktree.join(".git"), "gitdir: ../metadata\n").unwrap();
        let nested = worktree.join("nested");
        std::fs::create_dir(&nested).unwrap();
        let marker = runtime.join("window-ready.lock");
        let read =
            InitialWindowProtection::read_in_runtime(BTreeSet::from([nested.clone()]), &runtime)
                .unwrap();
        assert!(!marker.exists());
        assert!(
            acquire(&runtime, &worktree, true)
                .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
        );

        let ready = || crate::instance::owned_lock(&marker, libc::LOCK_EX | libc::LOCK_NB);
        let mut protection = WindowProtections::default();
        assert!(protection.install_initial_sync_with(read, ready).unwrap());
        assert!(protection.protects_path(&nested, &nested));
        assert!(ready().is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock));
        assert!(
            acquire(&runtime, &worktree, true)
                .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
        );
        drop(protection);
        assert!(ready().is_ok());
    }

    #[cfg(feature = "ui")]
    #[test]
    fn initial_window_protection_reresolves_aliases_before_publishing_readiness() {
        let fixture = tempfile::tempdir().unwrap();
        let worktree = fixture.path().join("worktree");
        let alias = fixture.path().join("alias");
        std::fs::create_dir(&worktree).unwrap();
        std::os::unix::fs::symlink(&worktree, &alias).unwrap();
        let read =
            InitialWindowProtection::read_in_runtime(BTreeSet::from([alias]), fixture.path());
        assert!(read.is_none());
    }

    #[cfg(feature = "ui")]
    #[test]
    fn initial_window_protection_can_follow_explicit_scope_admission() {
        let fixture = tempfile::tempdir().unwrap();
        let runtime = fixture.path().canonicalize().unwrap();
        let selected = runtime.join("selected");
        let moved = runtime.join("moved");
        let restored = runtime.join("restored");
        std::fs::create_dir(&selected).unwrap();
        std::fs::create_dir(&restored).unwrap();
        let mut protections = WindowProtections::default();
        protections.use_fixture_runtime(runtime.clone());
        protections.protect_next(&selected).unwrap();
        assert!(protections.protects_path(&selected, &selected));
        std::fs::rename(&selected, &moved).unwrap();
        std::fs::create_dir(&selected).unwrap();
        let read = InitialWindowProtection::read_in_runtime(
            BTreeSet::from([selected.clone(), restored.clone()]),
            &runtime,
        )
        .unwrap();
        let marker = runtime.join("window-ready.lock");
        assert!(
            protections
                .install_initial_sync_with(read, || {
                    for path in [&selected, &moved, &restored] {
                        assert!(
                            acquire(&runtime, path, true)
                                .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
                        );
                    }
                    crate::instance::owned_lock(&marker, libc::LOCK_EX | libc::LOCK_NB)
                })
                .unwrap()
        );
        assert!(protections.ready.is_some());
        assert!(protections.protects_path(&restored, &restored));
        assert!(
            acquire(&runtime, &moved, true)
                .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
        );
    }

    #[cfg(feature = "ui")]
    #[test]
    fn initial_window_protection_rejects_paths_changed_after_preparation() {
        for redirect in [false, true] {
            let fixture = tempfile::tempdir().unwrap();
            let runtime = fixture.path().canonicalize().unwrap();
            let parent = runtime.join("parent");
            let renamed = runtime.join("renamed");
            let worktree = parent.join("worktree");
            std::fs::create_dir_all(&worktree).unwrap();
            let read = InitialWindowProtection::read_in_runtime(
                BTreeSet::from([worktree.clone()]),
                &runtime,
            )
            .unwrap();
            std::fs::rename(&parent, &renamed).unwrap();
            if redirect {
                // The endpoint still has the same inode. The physical
                // pathname for it has changed behind an intermediate link.
                std::os::unix::fs::symlink(&renamed, &parent).unwrap();
            } else {
                std::fs::create_dir_all(&worktree).unwrap();
            }

            let mut protection = WindowProtections::default();
            assert!(
                !protection
                    .install_initial_sync_with(read, || panic!(
                        "a stale lease cannot certify readiness"
                    ))
                    .unwrap()
            );
            assert!(protection.ready.is_none());
        }
    }

    #[cfg(feature = "ui")]
    #[test]
    fn initial_window_protection_rejects_git_ancestors_added_after_preparation() {
        let fixture = tempfile::tempdir().unwrap();
        let runtime = fixture.path().canonicalize().unwrap();
        let worktree = runtime.join("worktree");
        let nested = worktree.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        let read =
            InitialWindowProtection::read_in_runtime(BTreeSet::from([nested.clone()]), &runtime)
                .unwrap();
        std::fs::write(worktree.join(".git"), "gitdir: ../metadata\n").unwrap();

        let mut protection = WindowProtections::default();
        assert!(
            !protection
                .install_initial_sync_with(read, || panic!("the Git ancestor is unprotected"))
                .unwrap()
        );
        assert!(protection.ready.is_none());
        let marker = runtime.join("window-ready.lock");
        protection
            .sync_with(
                [nested],
                std::time::Instant::now(),
                |path| path.canonicalize(),
                |path| acquire(&runtime, path, false),
                || crate::instance::owned_lock(&marker, libc::LOCK_EX | libc::LOCK_NB),
            )
            .unwrap();
        assert!(protection.ready.is_some());
        assert!(
            acquire(&runtime, &worktree, true)
                .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
        );
    }

    /// A plain `File` holding a lock releases it only when every copy closes, and
    /// a sibling test's fork holds a copy until its exec. That is inferred: the test
    /// passed alone before this wait.
    #[cfg(any(feature = "host", feature = "ui"))]
    fn acquire_once_released(runtime: &Path, directory: &Path, exclusive: bool) -> Protection {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            match acquire(runtime, directory, exclusive) {
                Ok(protection) => return protection,
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10))
                }
                Err(error) => panic!("could not protect {}: {error}", directory.display()),
            }
        }
    }

    fn fixture_directory() -> tempfile::TempDir {
        // Positive fixtures need physical paths even when TMPDIR names a symlink.
        // Keep the TempDir guard; an exclusive lease rejects symlink components.
        let parent = std::env::temp_dir().canonicalize().unwrap();
        tempfile::tempdir_in(parent).unwrap()
    }

    pub(super) fn fixture_git(root: &Path) -> std::process::Command {
        let mut command = std::process::Command::new("git");
        command
            .args(["-c", "core.hooksPath=/dev/null", "-C"])
            .arg(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_COUNT",
        ] {
            command.env_remove(name);
        }
        command
    }

    #[cfg(feature = "host")]
    #[test]
    fn fenced_removal_rechecks_checkout_after_registration_read() {
        use crate::{
            process::{
                CancellationToken, CommandSpec, ProcessExecutor, ProcessFailure, ProcessOutput,
                SystemProcessExecutor,
            },
            repository::RepositoryService,
        };
        use std::{os::unix::fs::symlink, sync::Arc};

        struct ChangeCheckout {
            path: PathBuf,
            symlink: bool,
        }

        impl ProcessExecutor for ChangeCheckout {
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
                    let moved = self.path.with_file_name("moved");
                    std::fs::rename(&self.path, &moved).unwrap();
                    if self.symlink {
                        symlink(&moved, &self.path).unwrap();
                    } else {
                        std::fs::create_dir(&self.path).unwrap();
                        std::fs::copy(moved.join(".git"), self.path.join(".git")).unwrap();
                    }
                    std::fs::write(self.path.join("notes.txt"), "new work").unwrap();
                }
                Ok(output)
            }
        }

        let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
            module_path!(),
            "::fenced_removal_rechecks_checkout_after_registration_read"
        )) else {
            return;
        };
        for symlink in [false, true] {
            let fixture = crate::repository::retained_managed_fixture_directory();
            let repository = fixture.path().canonicalize().unwrap();
            let checkout = repository.join("linked");
            for arguments in [
                &["init", "-b", "main"][..],
                &[
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "commit",
                    "--allow-empty",
                    "-m",
                    "initial",
                ],
                &["worktree", "add", "-b", "feature", "linked"],
            ] {
                let output = fixture_git(&repository).args(arguments).output().unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            let target =
                FencedTarget::capture(&repository, &checkout, Some("feature".into())).unwrap();
            let service = RepositoryService::new(
                "git",
                Arc::new(ChangeCheckout {
                    path: checkout.clone(),
                    symlink,
                }),
            );

            let failure = remove_fenced_checkout(
                target,
                || survey(&checkout),
                |_| Ok(()),
                || Ok(()),
                true,
                &service,
            )
            .unwrap_err();

            assert_eq!(failure, "Worktree directory was replaced");
            assert!(checkout.with_file_name("moved").join(".git").is_file());
            assert_eq!(
                std::fs::read(checkout.join("notes.txt")).unwrap(),
                b"new work"
            );
            assert!(repository.join(".git/worktrees/linked/gitdir").is_file());
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn retiring_a_record_keeps_untracked_files_a_repository_hides() {
        use crate::process::{CancellationToken, ProcessExecutor, SystemProcessExecutor};

        let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
            module_path!(),
            "::retiring_a_record_keeps_untracked_files_a_repository_hides"
        )) else {
            return;
        };
        let fixture = crate::repository::retained_managed_fixture_directory();
        let repository = fixture.path().canonicalize().unwrap();
        let checkout = repository.join("linked");
        for arguments in [
            &["init", "-b", "main"][..],
            &["config", "status.showUntrackedFiles", "no"],
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "initial",
            ],
            &["worktree", "add", "-b", "feature", "linked"],
        ] {
            let output = fixture_git(&repository).args(arguments).output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let remove = || {
            let command = cleanup_retire_command(&repository, &checkout);
            SystemProcessExecutor
                .execute(&command, &CancellationToken::new())
                .unwrap()
                .success
        };
        let notes = checkout.join("notes.txt");
        std::fs::write(&notes, "new work").unwrap();
        assert!(!remove());
        assert_eq!(std::fs::read(&notes).unwrap(), b"new work");
        std::fs::remove_file(&notes).unwrap();
        assert!(remove());
        assert!(!checkout.exists());
    }

    #[cfg(feature = "host")]
    #[test]
    fn cleanup_commands_ignore_inherited_git_redirection() {
        use crate::process::ProcessExecutor;
        const FIXTURE: &str = "CAGENTS_CLEANUP_REDIRECT_FIXTURE";
        if let Some(root) = std::env::var_os(FIXTURE) {
            let root = PathBuf::from(root);
            let cancellation = crate::process::CancellationToken::new();
            let output = crate::process::SystemProcessExecutor
                .execute(
                    &cleanup_ref_storage_command(&root.join("primary")),
                    &cancellation,
                )
                .unwrap();
            assert_eq!(output.exit_code, Some(1));
            assert!(
                output.stdout.is_empty(),
                "foreign ref storage must not be read"
            );
            let command = cleanup_retire_command(&root.join("primary"), &root.join("worktree"));
            let removed = crate::process::SystemProcessExecutor
                .execute(&command, &cancellation)
                .unwrap();
            assert!(
                removed.success,
                "{}",
                String::from_utf8_lossy(&removed.stderr)
            );
            std::fs::write(root.join("child-completed"), "ok").unwrap();
            return;
        }
        let fixture = tempfile::tempdir_in("/var/tmp").unwrap();
        let root = fixture.path();
        for name in ["primary", "foreign"] {
            let repository = root.join(name);
            std::fs::create_dir(&repository).unwrap();
            for arguments in [
                vec!["init", "-b", "main"],
                vec![
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "commit",
                    "--allow-empty",
                    "-m",
                    "initial",
                ],
            ] {
                let output = fixture_git(&repository).args(arguments).output().unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
        let output = fixture_git(&root.join("primary"))
            .args(["worktree", "add", "-b", "feature"])
            .arg(root.join("worktree"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let foreign = root.join("foreign");
        let output = fixture_git(&foreign)
            .args(["config", "extensions.refStorage", "reftable"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let foreign_config = std::fs::read(foreign.join(".git/config")).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "worktree_cleanup::tests::cleanup_commands_ignore_inherited_git_redirection",
                "--nocapture",
            ])
            .env(FIXTURE, root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_DIR", foreign.join(".git"))
            .env("GIT_WORK_TREE", &foreign)
            .env("GIT_INDEX_FILE", foreign.join(".git/index"))
            .env("GIT_COMMON_DIR", foreign.join(".git"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(root.join("child-completed").exists());
        assert!(!root.join("worktree").exists());
        assert_eq!(
            std::fs::read(foreign.join(".git/config")).unwrap(),
            foreign_config
        );
    }

    #[cfg(feature = "host")]
    #[test]
    fn git_locks_keep_other_git_commands_from_changing_a_worktree() {
        let parent = Path::new("/var/tmp").canonicalize().unwrap();
        let directory = tempfile::tempdir_in(parent).unwrap();
        let repository = directory.path().join("repository");
        let worktree = directory.path().join("worktree");
        std::fs::create_dir(&repository).unwrap();
        let git = |root: &Path, arguments: &[&str]| {
            let output = fixture_git(root).args(arguments).output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&repository, &["init", "-b", "main"]);
        std::fs::write(repository.join("tracked"), "original").unwrap();
        git(&repository, &["add", "tracked"]);
        git(
            &repository,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-m",
                "initial",
            ],
        );
        git(
            &repository,
            &[
                "worktree",
                "add",
                "-b",
                "feature",
                worktree.to_str().unwrap(),
            ],
        );
        let tip = git(&worktree, &["rev-parse", "HEAD"]);

        let admin = PathBuf::from(git(&worktree, &["rev-parse", "--absolute-git-dir"]));
        let common = repository.join(".git");
        let mut head = crate::repository::GitFileLock::acquire(&admin.join("HEAD")).unwrap();
        let branch =
            crate::repository::GitFileLock::acquire(&common.join("refs/heads/feature")).unwrap();
        let packed = crate::repository::GitFileLock::acquire(&common.join("packed-refs")).unwrap();
        let config = crate::repository::GitFileLock::acquire(&common.join("config")).unwrap();
        let checkout = fixture_git(&worktree)
            .args(["checkout", "--detach"])
            .output()
            .unwrap();
        assert!(!checkout.status.success(), "HEAD lock must fence checkout");
        let update = fixture_git(&repository)
            .args(["update-ref", "refs/heads/feature", &tip])
            .output()
            .unwrap();
        assert!(
            !update.status.success(),
            "branch lock must fence ref writes"
        );
        std::fs::write(worktree.join("late-untracked"), "preserve").unwrap();
        let removal = fixture_git(&repository)
            .args(["worktree", "remove", "--"])
            .arg(&worktree)
            .output()
            .unwrap();
        assert!(!removal.status.success());
        assert_eq!(
            std::fs::read_to_string(worktree.join("late-untracked")).unwrap(),
            "preserve"
        );
        std::fs::remove_file(worktree.join("late-untracked")).unwrap();
        git(
            &repository,
            &["worktree", "remove", "--", worktree.to_str().unwrap()],
        );
        head.retired_with_directory();
        assert!(!worktree.exists());
        assert!(!admin.exists());
        drop((head, branch, packed, config));
        assert_eq!(git(&repository, &["rev-parse", "refs/heads/feature"]), tip);
        for path in [
            common.join("refs/heads/feature.lock"),
            common.join("packed-refs.lock"),
            common.join("config.lock"),
        ] {
            assert!(!path.exists());
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn reftable_fenced_removal_deletes_clean_worktree_and_refuses_moved_or_contended_refs() {
        let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
            module_path!(),
            "::reftable_fenced_removal_deletes_clean_worktree_and_refuses_moved_or_contended_refs"
        )) else {
            return;
        };
        let directory = crate::repository::retained_managed_fixture_directory();
        let root = directory.path().canonicalize().unwrap();
        let repository = root.join("repository");
        let worktree = root.join("worktree");
        std::fs::create_dir(&repository).unwrap();
        let git = |dir: &Path, arguments: &[&str]| {
            let output = fixture_git(dir).args(arguments).output().unwrap();
            assert!(
                output.status.success(),
                "{arguments:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(
            &repository,
            &["init", "--ref-format=reftable", "-b", "main"],
        );
        std::fs::write(repository.join("tracked"), "original").unwrap();
        git(&repository, &["add", "tracked"]);
        git(
            &repository,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-m",
                "initial",
            ],
        );
        let base = git(&repository, &["rev-parse", "HEAD"]);
        git(
            &repository,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "second",
            ],
        );
        let second = git(&repository, &["rev-parse", "HEAD"]);
        git(
            &repository,
            &[
                "worktree",
                "add",
                "-b",
                "feature",
                worktree.to_str().unwrap(),
                &base,
            ],
        );
        let admin = PathBuf::from(git(&worktree, &["rev-parse", "--absolute-git-dir"]));
        let common = repository.join(".git");
        let service = crate::repository::RepositoryService::system("git");

        // Contended worktree reftable lock refuses without touching anything.
        let held_admin =
            crate::repository::GitFileLock::acquire(&admin.join("reftable/tables.list")).unwrap();
        let target = FencedTarget::capture(&repository, &worktree, Some("feature".into())).unwrap();
        let error = remove_fenced_checkout(
            target,
            || survey(&worktree),
            |_| Ok(()),
            || Ok(()),
            false,
            &service,
        )
        .unwrap_err();
        assert!(error.contains("tables.list.lock"), "{error}");
        assert!(worktree.exists());
        assert_eq!(git(&repository, &["rev-parse", "refs/heads/feature"]), base);
        drop(held_admin);

        // Contended shared reftable lock refuses without touching anything.
        let held_common =
            crate::repository::GitFileLock::acquire(&common.join("reftable/tables.list")).unwrap();
        let target = FencedTarget::capture(&repository, &worktree, Some("feature".into())).unwrap();
        let error = remove_fenced_checkout(
            target,
            || survey(&worktree),
            |_| Ok(()),
            || Ok(()),
            false,
            &service,
        )
        .unwrap_err();
        assert!(error.contains("Another Git operation"), "{error}");
        assert!(worktree.exists());
        assert_eq!(git(&repository, &["rev-parse", "refs/heads/feature"]), base);
        drop(held_common);

        // During `verify`, worktree HEAD is fenced against checkout, and moving
        // the branch from outside is caught under the shared reftable lock.
        let target = FencedTarget::capture(&repository, &worktree, Some("feature".into())).unwrap();
        let error = remove_fenced_checkout(
            target,
            || {
                let detach = fixture_git(&worktree)
                    .args(["checkout", "--detach"])
                    .output()
                    .unwrap();
                assert!(
                    !detach.status.success(),
                    "worktree reftable lock must fence HEAD transitions"
                );
                git(&repository, &["update-ref", "refs/heads/feature", &second]);
                survey(&worktree)
            },
            |_| Ok(()),
            || Ok(()),
            false,
            &service,
        )
        .unwrap_err();
        assert_eq!(error, REF_CHANGED);
        assert!(worktree.exists());
        assert_eq!(
            git(&repository, &["rev-parse", "refs/heads/feature"]),
            second
        );
        assert!(!admin.join("reftable/tables.list.lock").exists());
        assert!(!common.join("reftable/tables.list.lock").exists());

        // Reset back and verify clean fenced removal succeeds with no leftover locks.
        git(&repository, &["update-ref", "refs/heads/feature", &base]);
        let target = FencedTarget::capture(&repository, &worktree, Some("feature".into())).unwrap();
        let removed = remove_fenced_checkout(
            target,
            || survey(&worktree),
            |_| Ok(()),
            || {
                let move_branch = fixture_git(&repository)
                    .args(["update-ref", "refs/heads/feature", &second])
                    .output()
                    .unwrap();
                assert!(
                    !move_branch.status.success(),
                    "shared reftable lock must fence branch writes during take_away"
                );
                Ok(())
            },
            false,
            &service,
        )
        .unwrap();
        assert_eq!(removed.path, worktree);
        assert!(!worktree.exists());
        assert!(!admin.exists());
        assert_eq!(git(&repository, &["rev-parse", "refs/heads/feature"]), base);
        assert!(!common.join("reftable/tables.list.lock").exists());
        assert!(!common.join("config.lock").exists());
    }

    #[test]
    fn independent_editor_startup_descriptors_protect_files_and_restored_folders_before_readiness()
    {
        let runtime = fixture_directory();
        let worktree = fixture_directory();
        std::fs::write(worktree.path().join(".git"), "gitdir: fixture").unwrap();
        let nested = worktree.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        let file = nested.join("notes.txt");
        std::fs::write(&file, "preserve").unwrap();
        let guards = initial_editor_protections(runtime.path(), &[file, nested]).unwrap();
        assert_eq!(
            acquire(runtime.path(), worktree.path(), true)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        drop(guards);
        acquire(runtime.path(), worktree.path(), true).unwrap();
    }

    #[test]
    fn independent_editor_startup_skips_only_folders_that_are_gone() {
        use std::os::unix::fs::symlink;
        let runtime = fixture_directory();
        let worktree = fixture_directory();
        let file = worktree.path().join("notes.txt");
        std::fs::write(&file, "preserve").unwrap();
        let guards = initial_editor_protections(
            runtime.path(),
            &[
                worktree.path().join("removed/lib.rs"),
                // A folder replaced by a file.
                file.join("lib.rs"),
                file.join("nested/lib.rs"),
                file,
            ],
        )
        .unwrap();
        assert_eq!(guards.len(), 1);
        assert_eq!(
            acquire(runtime.path(), worktree.path(), true)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        drop(guards);

        // A folder that may still be there is an error that names it.
        let looped = worktree.path().join("looped");
        symlink(&looped, &looped).unwrap();
        let error =
            initial_editor_protections(runtime.path(), &[looped.join("lib.rs")]).unwrap_err();
        assert!(error.to_string().contains("/looped: "), "{error}");
        let _removal = acquire(runtime.path(), worktree.path(), true).unwrap();
        let error = initial_editor_protections(runtime.path(), &[worktree.path().join("new.txt")])
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        // Nor is a lease that has nowhere to be kept a missing folder.
        let no_runtime = worktree.path().join("notes.txt");
        assert!(initial_editor_protections(&no_runtime, &[worktree.path().to_owned()]).is_err());
    }

    #[test]
    fn directory_identity_protection_survives_git_worktree_moves_and_path_replacement() {
        let fixture = tempfile::tempdir_in("/var/tmp").unwrap();
        let runtime = fixture.path().join("runtime");
        let repository = fixture.path().join("repository");
        let original = fixture.path().join("original");
        let moved = fixture.path().join("moved");
        std::fs::create_dir(&runtime).unwrap();
        std::fs::create_dir(&repository).unwrap();
        let git = |arguments: &[&std::ffi::OsStr]| {
            let output = fixture_git(&repository).args(arguments).output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init".as_ref(), "-b".as_ref(), "main".as_ref()]);
        git(&[
            "-c".as_ref(),
            "user.name=Fixture".as_ref(),
            "-c".as_ref(),
            "user.email=fixture@example.invalid".as_ref(),
            "commit".as_ref(),
            "--allow-empty".as_ref(),
            "-m".as_ref(),
            "Fixture".as_ref(),
        ]);
        git(&[
            "worktree".as_ref(),
            "add".as_ref(),
            "-b".as_ref(),
            "feature".as_ref(),
            original.as_os_str(),
        ]);
        let editor = acquire(&runtime, &original, false).unwrap();
        git(&[
            "worktree".as_ref(),
            "move".as_ref(),
            original.as_os_str(),
            moved.as_os_str(),
        ]);
        // An editor retaining the old descriptor still owns the moved inode.
        assert!(acquire(&runtime, &moved, true).is_err());
        std::fs::create_dir(&original).unwrap();
        // A replacement at the original pathname is covered by its path lease.
        assert!(acquire(&runtime, &original, true).is_err());
        drop(editor);
        let removal = acquire(&runtime, &moved, true).unwrap();
        assert!(acquire(&runtime, &moved, false).is_err());
        drop(removal);
        assert!(acquire(&runtime, &original, true).is_ok());
    }

    #[test]
    fn sync_retains_moved_directory_inode_lease_until_scope_leaves() {
        let runtime = fixture_directory();
        let fixture = fixture_directory();
        let original = fixture.path().join("original");
        let moved = fixture.path().join("moved");
        let present = fixture.path().join("present");
        std::fs::create_dir(&original).unwrap();
        std::fs::create_dir(&present).unwrap();
        let mut window = WindowProtections::default();
        let now = std::time::Instant::now();
        let sync = |window: &mut WindowProtections, paths: Vec<PathBuf>, now| {
            window.sync_with(
                paths,
                now,
                |path| path.canonicalize(),
                |path| acquire(runtime.path(), path, false),
                || {
                    crate::instance::owned_lock(
                        &runtime.path().join("ready"),
                        libc::LOCK_EX | libc::LOCK_NB,
                    )
                },
            )
        };
        sync(&mut window, vec![original.clone()], now).unwrap();
        std::fs::rename(&original, &moved).unwrap();
        // A changed set forces a refresh while the old requested path is
        // missing. Readiness survives, and the moved inode remains protected.
        sync(&mut window, vec![original.clone(), present.clone()], now).unwrap();
        assert!(window.ready.is_some());
        assert_eq!(
            acquire(runtime.path(), &moved, true).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        // Timer-driven retries retain the same lease as well.
        sync(
            &mut window,
            vec![original, present.clone()],
            now + std::time::Duration::from_secs(31),
        )
        .unwrap();
        assert_eq!(
            acquire(runtime.path(), &moved, true).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        sync(
            &mut window,
            vec![present],
            now + std::time::Duration::from_secs(32),
        )
        .unwrap();
        acquire(runtime.path(), &moved, true).unwrap();
    }

    #[test]
    #[cfg(any(feature = "ui", feature = "host"))]
    fn inherited_shared_protection_outlives_parent_guard_and_directory_replacement() {
        use std::io::{BufRead, Write};
        let runtime = fixture_directory();
        let tree = fixture_directory();
        let directory = tree.path().join("checkout");
        std::fs::create_dir(&directory).unwrap();
        let parent = acquire(runtime.path(), &directory, false).unwrap();
        let mut spec = crate::process::CommandSpec::new("/bin/sh")
            .args(["-c", "printf 'ready\\n'; read -r retired"]);
        for file in parent.retained_child_files().unwrap() {
            spec = spec.inherit_file(file).unwrap();
        }
        let mut command = spec.to_command();
        drop(spec);
        let mut child = command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        drop(command);
        let mut ready = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready, "ready\n");
        drop(parent); // OwnedLock's explicit unlock must not retire child locks.
        assert!(acquire(runtime.path(), &directory, true).is_err());
        let moved = tree.path().join("moved");
        std::fs::rename(&directory, &moved).unwrap();
        std::fs::create_dir(&directory).unwrap();
        assert!(acquire(runtime.path(), &directory, true).is_err());
        assert!(acquire(runtime.path(), &moved, true).is_err());
        child.stdin.take().unwrap().write_all(b"retire\n").unwrap();
        assert!(child.wait().unwrap().success());
        acquire_once_released(runtime.path(), &directory, true);
        acquire_once_released(runtime.path(), &moved, true);
    }

    #[test]
    fn child_shared_protection_never_downgrades_an_exclusive_guard() {
        let runtime = fixture_directory();
        let directory = fixture_directory();
        let exclusive = acquire(runtime.path(), directory.path(), true).unwrap();
        assert_eq!(
            exclusive.retained_child_files().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(acquire(runtime.path(), directory.path(), false).is_err());
        drop(exclusive);
        assert!(acquire(runtime.path(), directory.path(), false).is_ok());
    }

    #[test]
    fn directory_protection_blocks_removal_until_every_window_releases_it() {
        let runtime = fixture_directory();
        let directory = fixture_directory();
        let first = acquire(runtime.path(), directory.path(), false).unwrap();
        let second = acquire(runtime.path(), directory.path(), false).unwrap();
        assert_eq!(
            acquire(runtime.path(), directory.path(), true)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        drop(first);
        assert_eq!(
            acquire(runtime.path(), directory.path(), true)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        drop(second);
        let removal = acquire(runtime.path(), directory.path(), true).unwrap();
        assert_eq!(
            acquire(runtime.path(), directory.path(), false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        drop(removal);
        acquire(runtime.path(), directory.path(), false).unwrap();
    }

    #[test]
    fn missing_scope_keeps_other_scopes_ready_without_message_driven_io() {
        let runtime = fixture_directory();
        let present = fixture_directory();
        let missing = present.path().join("missing");
        let paths = vec![present.path().to_owned(), missing.clone()];
        let mut window = WindowProtections::default();
        let now = std::time::Instant::now();
        window
            .sync_with(
                paths.clone(),
                now,
                |path| path.canonicalize(),
                |path| acquire(runtime.path(), path, false),
                || {
                    crate::instance::owned_lock(
                        &runtime.path().join("ready"),
                        libc::LOCK_EX | libc::LOCK_NB,
                    )
                },
            )
            .unwrap();
        assert!(window.ready.is_some());
        assert!(window.missing.contains(&missing));
        assert_eq!(window.directories.len(), 1);
        assert_eq!(
            acquire(runtime.path(), present.path(), true)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        for _ in 0..100 {
            window
                .sync_with(
                    paths.clone(),
                    now,
                    |_| panic!("unchanged scopes performed filesystem I/O"),
                    |_| panic!("unchanged scopes acquired a lease"),
                    || panic!("unchanged scopes republished readiness"),
                )
                .unwrap();
        }
    }

    #[test]
    fn failed_scope_is_cached_and_logs_only_once_until_its_failure_changes() {
        let paths = vec![PathBuf::from("/scope")];
        let mut window = WindowProtections::default();
        let now = std::time::Instant::now();
        assert!(
            window
                .sync_with(
                    paths.clone(),
                    now,
                    |path| Ok(path.to_owned()),
                    |_| Err(io::Error::other("lease busy")),
                    || panic!("failed scopes cannot be ready"),
                )
                .is_err()
        );
        window
            .sync_with(
                paths.clone(),
                now,
                |_| panic!("cached failure performed I/O"),
                |_| panic!("cached failure acquired a lease"),
                || panic!("failed scopes cannot be ready"),
            )
            .unwrap();
        // The same failure after the retry deadline is not emitted again.
        window
            .sync_with(
                paths,
                now + std::time::Duration::from_secs(31),
                |path| Ok(path.to_owned()),
                |_| Err(io::Error::other("lease busy")),
                || panic!("failed scopes cannot be ready"),
            )
            .unwrap();
    }

    #[test]
    fn changed_scope_set_retries_before_backoff_expires() {
        let mut window = WindowProtections::default();
        let now = std::time::Instant::now();
        let mut attempts = 0;
        for paths in [vec![PathBuf::from("/one")], vec![PathBuf::from("/two")]] {
            assert!(
                window
                    .sync_with(
                        paths,
                        now,
                        |path| Ok(path.to_owned()),
                        |_| {
                            attempts += 1;
                            Err(io::Error::other("lease busy"))
                        },
                        || panic!("failed scopes cannot be ready"),
                    )
                    .is_err()
            );
        }
        assert_eq!(attempts, 2);
    }

    #[test]
    fn failed_scope_retries_after_backoff_and_restores_readiness() {
        let runtime = fixture_directory();
        let directory = fixture_directory();
        let paths = vec![directory.path().to_owned()];
        let mut window = WindowProtections::default();
        let now = std::time::Instant::now();
        assert!(
            window
                .sync_with(
                    paths.clone(),
                    now,
                    |path| path.canonicalize(),
                    |_| Err(io::Error::other("lease busy")),
                    || panic!("failed scopes cannot be ready"),
                )
                .is_err()
        );
        window
            .sync_with(
                paths,
                now + std::time::Duration::from_secs(31),
                |path| path.canonicalize(),
                |path| acquire(runtime.path(), path, false),
                || {
                    crate::instance::owned_lock(
                        &runtime.path().join("ready"),
                        libc::LOCK_EX | libc::LOCK_NB,
                    )
                },
            )
            .unwrap();
        assert!(window.ready.is_some());
        assert!(window.last_failure.is_none());
        assert!(window.retry_after.is_none());
    }

    /// Asks a device's window whether it is ready, with this computer's
    /// daemon at [`THIS_COMPUTER`] and the marker in `runtime`.
    fn sync_device(
        window: &mut WindowProtections,
        runtime: &Path,
        holds_local_files: bool,
        device: Option<&str>,
        now: std::time::Instant,
    ) -> io::Result<()> {
        window.sync_device_with(
            holds_local_files,
            device.map(|id| id.parse().unwrap()),
            now,
            || Ok(THIS_COMPUTER.parse().unwrap()),
            || crate::instance::owned_lock(&runtime.join("ready"), libc::LOCK_EX | libc::LOCK_NB),
        )
    }

    const THIS_COMPUTER: &str = "00000000-0000-4000-8000-000000000001";
    const ANOTHER: &str = "00000000-0000-4000-8000-000000000002";

    #[test]
    fn a_device_window_is_ready_only_while_it_holds_nothing_here() {
        let runtime = fixture_directory();
        let directory = fixture_directory();
        let now = std::time::Instant::now();
        let mut window = WindowProtections::default();

        sync_device(&mut window, runtime.path(), false, Some(ANOTHER), now).unwrap();
        assert!(window.ready.is_some());

        // A file of this computer waits in a draft, then is sent.
        sync_device(&mut window, runtime.path(), true, Some(ANOTHER), now).unwrap();
        assert!(window.ready.is_none());
        sync_device(&mut window, runtime.path(), false, Some(ANOTHER), now).unwrap();
        assert!(window.ready.is_some());

        // A folder it takes a lease on counts from that moment.
        window.fixture_runtime = Some(runtime.path().to_owned());
        window.protect_next(directory.path()).unwrap();
        assert!(window.ready.is_none());
        sync_device(&mut window, runtime.path(), false, Some(ANOTHER), now).unwrap();
        assert!(window.ready.is_none());
    }

    #[test]
    fn a_device_window_isnt_ready_for_a_device_that_may_be_this_computer() {
        let runtime = fixture_directory();
        let now = std::time::Instant::now();
        let mut window = WindowProtections::default();
        // Until the device has told its ID, it could be any computer.
        sync_device(&mut window, runtime.path(), false, None, now).unwrap();
        assert!(window.ready.is_none());

        sync_device(&mut window, runtime.path(), false, Some(THIS_COMPUTER), now).unwrap_err();
        assert!(window.ready.is_none());

        let mut window = WindowProtections::default();
        window
            .sync_device_with(
                false,
                Some(ANOTHER.parse().unwrap()),
                now,
                || Err(io::ErrorKind::NotFound.into()),
                || panic!("this computer's own ID is unknown"),
            )
            .unwrap_err();
        assert!(window.ready.is_none());
        // It is looked for again, but not at every update.
        sync_device(&mut window, runtime.path(), false, Some(ANOTHER), now).unwrap();
        assert!(window.ready.is_none());
        let later = now + RETRY_DELAY;
        sync_device(&mut window, runtime.path(), false, Some(ANOTHER), later).unwrap();
        assert!(window.ready.is_some());
    }

    #[test]
    fn a_window_is_never_ready_between_this_computer_and_a_device() {
        let runtime = fixture_directory();
        let directory = fixture_directory();
        let now = std::time::Instant::now();
        let marker = runtime.path().join("ready");
        let ready = || crate::instance::owned_lock(&marker, libc::LOCK_EX | libc::LOCK_NB);
        let mut window = WindowProtections::default();
        let local = |window: &mut WindowProtections, protect: bool| {
            window.sync_with(
                [directory.path().to_owned()],
                now,
                |path| path.canonicalize(),
                |path| {
                    // The window can't be ready while its lease is still sought.
                    drop(ready().expect("the window is still ready"));
                    if protect {
                        acquire(runtime.path(), path, false)
                    } else {
                        Err(io::Error::other("busy"))
                    }
                },
                ready,
            )
        };

        // A folder it never managed to protect still counts.
        local(&mut window, false).unwrap_err();
        sync_device(&mut window, runtime.path(), false, Some(ANOTHER), now).unwrap();
        assert!(window.ready.is_none());

        let mut window = WindowProtections::default();
        sync_device(&mut window, runtime.path(), false, Some(ANOTHER), now).unwrap();
        assert!(window.ready.is_some());
        local(&mut window, true).unwrap();
        assert!(window.ready.is_some());
        window.show_device();
        assert!(window.ready.is_none());
        sync_device(&mut window, runtime.path(), false, Some(ANOTHER), now).unwrap();
        assert!(window.ready.is_none(), "it still holds the folder");
    }

    #[test]
    fn a_refused_removal_names_the_window_and_what_to_do() {
        let device = unready_window(Some("build-host"));
        assert!(device.contains("window that shows build-host"), "{device}");
        assert!(device.contains("close that window"), "{device}");
        let local = unready_window(None);
        assert!(local.contains("Try again in half a minute"), "{local}");
        for refusal in [device, local] {
            assert!(refusal.starts_with("Nothing was deleted. "), "{refusal}");
        }
    }

    #[test]
    fn device_switch_revokes_readiness_without_exposing_retained_local_editors() {
        let runtime = fixture_directory();
        let directory = fixture_directory();
        let guard = acquire(runtime.path(), directory.path(), false).unwrap();
        let path = guard.directory().to_owned();
        let marker = runtime.path().join("ready");
        let mut window = WindowProtections {
            directories: [(path.clone(), guard)].into(),
            requested: [path].into(),
            ready: Some(
                crate::instance::owned_lock(&marker, libc::LOCK_EX | libc::LOCK_NB).unwrap(),
            ),
            ..Default::default()
        };
        window.suspend_readiness();
        assert!(window.ready.is_none());
        assert!(window.requested.is_empty());
        assert_eq!(
            acquire(runtime.path(), directory.path(), true)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        let ready = crate::instance::owned_lock(&marker, libc::LOCK_EX | libc::LOCK_NB).unwrap();
        drop((ready, window));
        acquire(runtime.path(), directory.path(), true).unwrap();
    }

    #[test]
    fn nested_editors_protect_containing_worktrees() {
        let runtime = fixture_directory();
        let directory = fixture_directory();
        let marker = directory.path().join(".git");
        std::fs::create_dir(&marker).unwrap();
        let nested = directory.path().join("nested/folder");
        std::fs::create_dir_all(&nested).unwrap();
        let editor = acquire(runtime.path(), &nested, false).unwrap();
        drop(acquire(runtime.path(), directory.path(), true).unwrap());
        drop(editor);

        std::fs::write(marker.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let editor = acquire(runtime.path(), &nested, false).unwrap();
        assert_eq!(
            acquire(runtime.path(), directory.path(), true)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        drop(editor);
        acquire(runtime.path(), directory.path(), true).unwrap();
    }

    /// A dotfiles checkout reached through `~/.gemini` or `~/.config`.
    fn linked_directory() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let fixture = fixture_directory();
        let physical = fixture.path().join("dotfiles/gemini/brain");
        std::fs::create_dir_all(&physical).unwrap();
        let home = fixture.path().join("home");
        std::fs::create_dir(&home).unwrap();
        std::os::unix::fs::symlink(fixture.path().join("dotfiles/gemini"), home.join(".gemini"))
            .unwrap();
        (fixture, home.join(".gemini/brain"), physical)
    }

    #[test]
    fn shared_lease_follows_a_symlinked_ancestor_to_the_physical_directory() {
        let runtime = fixture_directory();
        let (_fixture, linked, physical) = linked_directory();
        let reader = acquire(runtime.path(), &linked, false).unwrap();
        assert_eq!(reader.directory(), physical);
        assert_eq!(reader.requested(), linked);
        // Removal of the physical directory waits for the reader.
        assert_eq!(
            acquire(runtime.path(), &physical, true).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(reader);
        acquire(runtime.path(), &physical, true).unwrap();
    }

    #[test]
    fn exclusive_lease_still_refuses_a_symlinked_ancestor() {
        let runtime = fixture_directory();
        let (_fixture, linked, _physical) = linked_directory();
        let error = acquire(runtime.path(), &linked, true).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("symbolic links are not allowed"));
    }

    #[test]
    fn independent_editor_startup_protects_a_file_under_a_symlinked_directory() {
        let runtime = fixture_directory();
        let (_fixture, linked, physical) = linked_directory();
        std::fs::write(physical.join("notes.md"), "# Notes").unwrap();
        let guards =
            initial_editor_protections(runtime.path(), &[linked.join("notes.md")]).unwrap();
        assert_eq!(
            acquire(runtime.path(), &physical, true).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(guards);
    }
}
