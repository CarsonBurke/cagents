//! Makes a removed worktree again from the snapshot its removal kept.
//!
//! Everything that can refuse does so before Git makes anything. The snapshot
//! stays afterwards: it is small, and the person may still want what they
//! change next to be compared with it.
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

use crate::{
    process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor},
    repository::{
        MissingWorktree, ON_ANOTHER_DEVICE, RepositoryService, WorktreeRecord, worktree_locked,
    },
    work::{Restore, Restored},
    worktree_cleanup::{Progress, cut_short_advice, underway},
    worktree_content::{Blocker, FINISHED_REFS, Inspection, SNAPSHOT_REFS, Verdict},
};

use super::branch::{git_command, git_read_command};

/// Checking out a large repository takes minutes on a slow disk. All steps
/// together end within [`crate::worktree_deletion::DEADLINE`], so the person
/// hears how it went.
const CHECKOUT_TIME: std::time::Duration = std::time::Duration::from_secs(7 * 60);
const APPLY_TIME: std::time::Duration = std::time::Duration::from_secs(3 * 60);

/// A hook would run before the unsaved work is back, and what it writes there
/// would stand in its way. The changes also came from this very repository, so
/// nothing about them needs correcting. Hooks set in Git's configuration don't
/// heed the first; see [`populate`].
const UNCHANGED: [&str; 6] = [
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "apply.whitespace=nowarn",
    // Git can't reset a submodule that isn't there yet, and would stop.
    "-c",
    "submodule.recurse=false",
];

/// Goes before a command that reads a snapshot's trailers, which a person's
/// configuration may have Git look for after another character.
pub(super) const TRAILERS: [&str; 2] = ["-c", "trailer.separators=:"];

/// What a snapshot says of the worktree it was taken from.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Origin {
    pub(super) path: PathBuf,
    pub(super) branch: Option<String>,
    pub(super) head: String,
}

fn run(command: CommandSpec, cancellation: &CancellationToken) -> Result<String, String> {
    SystemProcessExecutor
        .execute(&command, cancellation)
        .and_then(|output| output.require_success(&command.program))
        .map(|output| {
            String::from_utf8_lossy(&output.stdout)
                .trim_end()
                .to_owned()
        })
        .map_err(|error| error.reported_detail())
}

fn read(
    repository: &Path,
    arguments: &[&str],
    cancellation: &CancellationToken,
) -> Result<String, String> {
    run(
        git_read_command(repository)
            .args(arguments)
            .output_limits(64 * 1024, 64 * 1024),
        cancellation,
    )
}

/// Whether `name` is one a removal gives a snapshot: a time and a commit.
fn names_snapshot(name: &str) -> bool {
    [SNAPSHOT_REFS, FINISHED_REFS]
        .into_iter()
        .find_map(|refs| name.strip_prefix(refs))
        .and_then(|name| name.split_once('-'))
        .is_some_and(|(time, commit)| {
            !time.is_empty()
                && time.bytes().all(|byte| byte.is_ascii_digit())
                && !commit.is_empty()
                && commit.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

fn origin(
    repository: &Path,
    snapshot: &str,
    cancellation: &CancellationToken,
) -> Result<Origin, String> {
    if !names_snapshot(snapshot) {
        return Err(format!("{snapshot} is not the name of a snapshot"));
    }
    // `git show` reads the files of a commit with several parents even without
    // printing a patch, so one damaged file would hide all of the snapshot.
    let shown = read(
        repository,
        &[
            TRAILERS[0],
            TRAILERS[1],
            "log",
            "--no-walk",
            "--no-patch",
            "--no-diff-merges",
            "--no-show-signature",
            "--format=%P%x00%s%x00%(trailers:key=Cagents-Worktree,valueonly,separator=%x00)",
            snapshot,
            "--",
        ],
        cancellation,
    )
    .map_err(|error| format!("The snapshot {snapshot} could not be read: {error}"))?;
    parse_origin(&shown)
        .ok_or_else(|| format!("{snapshot} doesn't say which worktree it was taken from"))
}

pub(super) fn parse_origin(shown: &str) -> Option<Origin> {
    let mut fields = shown.trim_end().split('\0');
    let head = fields.next()?.split(' ').next()?;
    // "WIP on <branch>: <commit>", where a branch name holds no colon.
    let (branch, short) = fields.next()?.strip_prefix("WIP on ")?.rsplit_once(": ")?;
    let path = PathBuf::from(fields.next()?);
    // A name that isn't text was kept with replacement characters in it, so
    // it names some other folder.
    (path.is_absolute()
        && !path.to_str()?.contains('\u{fffd}')
        && !short.is_empty()
        && head.starts_with(short))
    .then(|| Origin {
        path,
        branch: (branch != "(no branch)" && !branch.contains('\u{fffd}'))
            .then(|| branch.to_owned()),
        head: head.to_owned(),
    })
}

/// How to find the commits the worktree had moved away from, which the index's
/// commit has as parents beside the worktree's own.
fn moved_away_from(
    repository: &Path,
    origin: &Origin,
    snapshot: &str,
    cancellation: &CancellationToken,
) -> Result<Option<String>, String> {
    let parents = format!("{snapshot}^2^@");
    let kept = read(repository, &["rev-parse", &parents], cancellation)
        .map_err(|error| format!("The snapshot {snapshot} could not be read: {error}"))?;
    Ok((kept.lines().count() > 1).then(|| {
        format!(
            "Commits it had moved away from are kept: `git -C {} log '{parents}' --not HEAD`",
            shell_word(&origin.path)
        )
    }))
}

/// What a person runs to drop Git's record of the worktree at `path`, whose
/// folder is gone, in backquotes.
pub(super) fn remove_command(repository: &Path, path: &Path) -> String {
    format!(
        "`git -C {} worktree remove -- {}`",
        shell_word(repository),
        shell_word(path)
    )
}

fn shell_word(path: &Path) -> String {
    crate::process::shell_quote(&path.to_string_lossy())
}

/// The way out for a worktree that is there already. Even one that cagents
/// locked can hold somebody's files, so it is moved, not removed. Git moves
/// none that is `locked`.
fn start_over(repository: &Path, path: &Path, locked: bool) -> String {
    let (repository, path) = (shell_word(repository), shell_word(path));
    let unlock = if locked {
        format!("`git -C {repository} worktree unlock -- {path}`, then ")
    } else {
        String::new()
    };
    format!(
        "To restore the removed worktree in its place, first move it away with everything in it: run {unlock}`git -C {repository} worktree move -- {path} NEW-PATH` and try again"
    )
}

fn right_now(path: &Path) -> String {
    format!(
        "The worktree at {} is being restored or deleted right now. Try again in a moment",
        path.display()
    )
}

/// What to say of a worktree that isn't there while whatever locked it is at
/// `progress`. None of its files have gone yet: Git's lock goes before them.
fn unfinished(repository: &Path, path: &Path, progress: &Progress) -> String {
    let (what, folder) = match progress {
        Progress::Running => return right_now(path),
        Progress::Abandoned(files) => return cut_short_advice(repository, path, files.as_deref()),
        Progress::Unfinished(folder) | Progress::Decided(folder) => ("deletion", folder),
        Progress::Unmade(folder) => ("restore", folder),
    };
    let (project, word) = (shell_word(repository), shell_word(path));
    let mut what = format!(
        "cagents still has to finish an earlier {what} of the worktree at {}",
        path.display()
    );
    if matches!(progress, Progress::Unmade(_)) {
        what.push_str(". The unsaved work is still in the snapshot it was being restored from");
    }
    let place = folder.display();
    let unlock = format!("`git -C {project} worktree unlock -- {word}`");
    match folder.symlink_metadata() {
        Ok(_) => {
            let back = format!("run `mv -- {} {word}`, then {unlock}", shell_word(folder));
            let writable = format!(
                "check that you can write in {} and in the project's repository {}, and try again",
                folder.parent().unwrap_or(folder).display(),
                repository.display()
            );
            match progress {
                Progress::Unmade(_) => {
                    format!("{what}. What was made so far is in {place}. To go on, {writable}")
                }
                Progress::Decided(_) => format!(
                    "{what}. Its files are still in {place}, but are to be deleted. To keep them, {back}. To have them deleted, {writable}. {ON_ANOTHER_DEVICE}"
                ),
                _ => format!(
                    "{what}. Nothing was lost: its files are safe in {place}. To have them put back, {writable}. If that doesn't help, {back}. {ON_ANOTHER_DEVICE}"
                ),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => format!(
            "{what}. Its folder should be {place}. If that is on a disk that isn't connected, connect it and try again. If you deleted that folder, or its disk is gone for good, run {unlock} and try again. {ON_ANOTHER_DEVICE}"
        ),
        Err(error) => format!(
            "{what}. Its folder should be {place}, which can't be looked at: {error}. Try again once it can"
        ),
    }
}

/// What to say of a worktree that is there while an earlier removal or restore
/// of it isn't finished.
fn unended(repository: &Path, path: &Path) -> String {
    format!(
        "cagents still has to finish an earlier restore or deletion of this worktree. Nothing was lost, but it stays locked until then. If it still is when you try again, check that you can write in the project's repository and run `git -C {} worktree unlock -- {}`. {ON_ANOTHER_DEVICE}",
        shell_word(repository),
        shell_word(path)
    )
}

/// Why the worktree at `path`, which is `there` or not, stays while it is
/// locked for `reason`: one that cagents set may only be waited for.
pub(super) fn locked(
    repository: &Path,
    path: &Path,
    reason: Option<&str>,
    there: bool,
    cancellation: &CancellationToken,
) -> Result<String, String> {
    Ok(match progress(repository, path, reason, cancellation)? {
        None => worktree_locked(repository, path, reason),
        Some(Progress::Running) => right_now(path),
        Some(Progress::Abandoned(files)) => cut_short_advice(repository, path, files.as_deref()),
        Some(progress) if !there => unfinished(repository, path, &progress),
        Some(_) => unended(repository, path),
    })
}

/// [`locked`] of an inspected worktree, if that is what keeps it.
pub(super) fn lock_of(
    repository: &Path,
    inspection: &Inspection,
    cancellation: &CancellationToken,
) -> Result<Option<String>, String> {
    if inspection.verdict != Verdict::Blocked(Blocker::Locked) {
        return Ok(None);
    }
    let path = &inspection.path;
    match registration(repository, path, cancellation)? {
        Some(record) if record.lock.locked => locked(
            repository,
            path,
            record.lock.reason.as_deref(),
            true,
            cancellation,
        )
        .map(Some),
        _ => Ok(None),
    }
}

/// What Git has on record of a worktree at `path`.
fn registration(
    repository: &Path,
    path: &Path,
    cancellation: &CancellationToken,
) -> Result<Option<WorktreeRecord>, String> {
    RepositoryService::system("git")
        .list_worktrees(repository, cancellation)
        .map(|records| records.into_iter().find(|record| record.path == path))
        .map_err(|error| error.to_string())
}

/// What has become of whatever locked the worktree at `path` for `reason`, as
/// Git just said. `None` if that was no removal or restore.
pub(super) fn progress(
    repository: &Path,
    path: &Path,
    reason: Option<&str>,
    cancellation: &CancellationToken,
) -> Result<Option<Progress>, String> {
    let progress = reason.and_then(|reason| underway(repository, path, reason));
    // One that ended just now has taken its lock back.
    if progress
        .as_ref()
        .is_some_and(|progress| *progress != Progress::Running)
        && registration(repository, path, cancellation)?
            .and_then(|record| record.lock.reason)
            .as_deref()
            != reason
    {
        return Ok(Some(Progress::Running));
    }
    Ok(progress)
}

/// What to say of the worktree `meant` where Git still has a record of it and
/// its folder is gone. `None` if there is no such record.
pub(super) fn gone(
    repository: &Path,
    meant: impl Fn(&WorktreeRecord) -> bool,
    cancellation: &CancellationToken,
) -> Result<Option<String>, String> {
    let records = RepositoryService::system("git")
        .list_worktrees(repository, cancellation)
        .map_err(|error| error.to_string())?;
    let Some(record) = records
        .iter()
        .skip(1) // The first record is the primary worktree.
        .filter(|record| !record.bare && meant(record))
        .find(|record| {
            matches!(record.path.symlink_metadata(), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        })
    else {
        return Ok(None);
    };
    let refused = refuse_losing(
        repository,
        record,
        "This removes only a worktree whose folder is there.",
        cancellation,
    );
    Ok(Some(refused.err().unwrap_or_else(|| {
        format!(
            "The folder of the worktree at {} is gone. If it was moved, run `git worktree repair` in it. If it is on a disk that isn't connected, connect the disk first. If it is gone for good, run {}, which drops only Git's record of it. {ON_ANOTHER_DEVICE}",
            record.path.display(),
            remove_command(repository, &record.path)
        )
    })))
}

/// Refuses while Git's record of a later worktree in the same place, whose
/// folder is gone, holds work: the snapshot is of the earlier one.
fn refuse_losing_later(
    repository: &Path,
    later: Option<&WorktreeRecord>,
    snapshot: &str,
    cancellation: &CancellationToken,
) -> Result<(), String> {
    let Some(later) = later else {
        return Ok(());
    };
    refuse_losing(
        repository,
        later,
        &format!(
            "To leave it as it is, run git stash apply --index {snapshot} in another worktree of the project instead."
        ),
        cancellation,
    )
}

/// Refuses while the `record` of a worktree whose folder is gone holds work.
/// `elsewhere` is as for [`MissingWorktree::check`].
fn refuse_losing(
    repository: &Path,
    record: &WorktreeRecord,
    elsewhere: &str,
    cancellation: &CancellationToken,
) -> Result<(), String> {
    let common = crate::project_location::common_directory(repository).ok_or_else(|| {
        format!(
            "Git still has a record of a worktree at {}, whose folder is gone, but the project's repository can't be read. Try again once it can",
            record.path.display()
        )
    })?;
    MissingWorktree::check_unsaved(
        &RepositoryService::system("git"),
        repository,
        &common,
        record,
        elsewhere,
        cancellation,
    )
}

/// Refuses unless nothing is at `path` and Git may make a worktree there.
fn ensure_free(
    repository: &Path,
    path: &Path,
    snapshot: &str,
    cancellation: &CancellationToken,
) -> Result<(), String> {
    let shown = path.display();
    // A snapshot's word is only as good as whoever could write a ref here.
    if path.to_string_lossy().contains(char::is_control)
        || path.components().any(|part| part.as_os_str() == ".git")
    {
        return Err("The snapshot names a place where no worktree belongs".into());
    }
    let resolved = crate::project_location::canonicalize_with_missing_tail(path)
        .map_err(|error| format!("Cannot look at {shown}: {error}"))?;
    if resolved != path {
        return Err(format!(
            "{shown} now leads to {}, so the worktree can't be made again where it was",
            resolved.display()
        ));
    }
    let there = match path.symlink_metadata() {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(format!("Cannot look at {shown}: {error}")),
    };
    let registered = registration(repository, path, cancellation)?;
    // Git run in a folder without one would take the project around it.
    let there_itself = crate::project_location::git_directories(path).is_some();
    if !there_itself
        && let Err(error) = path.join(".git").symlink_metadata()
        && !matches!(
            error.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        )
    {
        return Err(format!("Cannot look at {shown}: {error}"));
    }
    let reason = registered
        .as_ref()
        .and_then(|record| record.lock.reason.as_deref());
    let progress = progress(repository, path, reason, cancellation)?;
    if progress == Some(Progress::Running) && (there_itself || !there) {
        return Err(right_now(path));
    }
    match (there, registered.is_some() && (there_itself || !there)) {
        (false, false) => Ok(()),
        (true, true) => Err(format!(
            "{shown} is a worktree already. If the snapshot holds unsaved work, `git -C {} stash apply --index {snapshot}` puts it there. {}",
            shell_word(path),
            match progress {
                Some(Progress::Unfinished(_) | Progress::Decided(_) | Progress::Unmade(_)) =>
                    unended(repository, path),
                _ => start_over(
                    repository,
                    path,
                    registered.is_some_and(|record| record.lock.locked),
                ),
            }
        )),
        (true, false) => Err(format!(
            "{shown} exists already. Move it away and try again"
        )),
        (false, true) => Err(match progress {
            Some(progress) => unfinished(repository, path, &progress),
            None => {
                refuse_losing_later(repository, registered.as_ref(), snapshot, cancellation)?;
                format!(
                    "Git still has a record of a worktree at {shown}, whose folder is gone. If it is on a disk that isn't connected, connect the disk first. If it is gone for good, run {} and try again",
                    remove_command(repository, path)
                )
            }
        }),
    }
}

/// How the worktree gets its commit back.
#[derive(Debug, PartialEq, Eq)]
enum Checkout {
    Branch(String),
    /// The branch went with the worktree.
    NewBranch(String),
    /// On no branch, and why, unless it was on none before.
    Detached(Option<String>),
}

fn checkout(
    repository: &Path,
    origin: &Origin,
    cancellation: &CancellationToken,
) -> Result<Checkout, String> {
    let Some(branch) = &origin.branch else {
        return Ok(Checkout::Detached(None));
    };
    let full = format!("refs/heads/{branch}");
    let tip = read(
        repository,
        &["for-each-ref", "--format=%(refname) %(objectname)", &full],
        cancellation,
    )?;
    // The pattern also matches branches below one of that name.
    let tip = tip
        .lines()
        .filter_map(|line| line.rsplit_once(' '))
        .find(|(name, _)| *name == full)
        .map(|(_, commit)| commit);
    let Some(tip) = tip else {
        return Ok(Checkout::NewBranch(branch.clone()));
    };
    if tip != origin.head {
        return Ok(Checkout::Detached(Some(format!(
            "{branch} has moved on since, so the worktree is on the commit it was on and on no branch"
        ))));
    }
    let elsewhere = crate::repository::RepositoryService::system("git")
        .list_worktrees(repository, cancellation)
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|record| record.branch.as_deref() == Some(full.as_str()));
    Ok(match elsewhere {
        None => Checkout::Branch(branch.clone()),
        Some(record) => Checkout::Detached(Some(format!(
            "{branch} is checked out in {}, so the worktree is on no branch",
            record.path.display()
        ))),
    })
}

/// Fills the worktree just made, whose files are in `folder` for now, and puts
/// the unsaved work into it. That is at the very commit the snapshot was taken
/// on, so nothing can conflict.
///
/// The files are written apart from `git worktree add`, as only that would run
/// a `post-checkout` hook set in Git's configuration.
fn populate(
    folder: &Path,
    origin: &Origin,
    snapshot: &str,
    cancellation: &CancellationToken,
) -> Result<(), String> {
    let head = read(folder, &["rev-parse", "--verify", "HEAD"], cancellation)?;
    if head != origin.head {
        return Err("its branch moved on meanwhile".into());
    }
    let checkout = git_command(folder)
        .timeout(CHECKOUT_TIME)
        .args(UNCHANGED)
        .args(["reset", "--hard", "--quiet"]);
    run(checkout, cancellation)?;
    // `--index` also brings back which changes were staged.
    let apply = git_command(folder)
        .timeout(APPLY_TIME)
        .args(UNCHANGED)
        .args(["stash", "apply", "--index", "--quiet", snapshot]);
    run(apply, cancellation).map(drop)
}

/// Makes the worktree again where it was and puts its unsaved work back. It
/// comes to be there with all of that or not at all.
pub(in crate::host) fn restore(
    request: &Restore,
    cancellation: &CancellationToken,
) -> Result<Restored, String> {
    let repository = request.project.as_path();
    if !repository.is_absolute() {
        return Err("The project's path must be absolute".into());
    }
    // An earlier try may have been cut short.
    crate::worktree_cleanup::recover_now(repository);
    let origin = origin(repository, &request.snapshot, cancellation)?;
    ensure_free(repository, &origin.path, &request.snapshot, cancellation)?;
    let checkout = checkout(repository, &origin, cancellation)?;
    let kept = moved_away_from(repository, &origin, &request.snapshot, cancellation)?;
    crate::worktree_cleanup::make_whole(
        repository,
        &origin.path,
        |lock| {
            let add = git_command(repository).args(UNCHANGED).args([
                "worktree",
                "add",
                "--quiet",
                "--no-checkout",
                "--lock",
                "--reason",
                lock,
            ]);
            let add = match &checkout {
                Checkout::Branch(branch) => add.args([
                    OsStr::new("--no-guess-remote"),
                    OsStr::new("--"),
                    origin.path.as_os_str(),
                    OsStr::new(branch),
                ]),
                Checkout::NewBranch(branch) => add.args([
                    OsStr::new("--no-track"),
                    OsStr::new("-b"),
                    OsStr::new(branch),
                    OsStr::new("--"),
                    origin.path.as_os_str(),
                    OsStr::new(&origin.head),
                ]),
                Checkout::Detached(_) => add.args([
                    OsStr::new("--detach"),
                    OsStr::new("--"),
                    origin.path.as_os_str(),
                    OsStr::new(&origin.head),
                ]),
            };
            run(add, cancellation)
                .map(drop)
                .map_err(|error| format!("Git could not make the worktree again: {error}"))
        },
        |folder| populate(folder, &origin, &request.snapshot, cancellation),
    )
    .map_err(|error| {
        format!(
            "Nothing was restored. What the worktree held is still in {}: {error}",
            request.snapshot
        )
    })?;
    let (branch, note) = match checkout {
        Checkout::Branch(branch) | Checkout::NewBranch(branch) => (Some(branch), None),
        Checkout::Detached(note) => (None, note),
    };
    let note = [note, kept]
        .into_iter()
        .flatten()
        .reduce(|note, kept| format!("{note}. {kept}"));
    Ok(Restored {
        path: origin.path,
        branch,
        note,
    })
}

#[cfg(test)]
mod tests;
