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
    work::{Restore, Restored},
    worktree_content::SNAPSHOT_REFS,
};

use super::branch::{git_command, git_read_command};

/// Checking out a large repository takes minutes on a slow disk. All steps
/// together end within [`crate::worktree_deletion::DEADLINE`], so the person
/// hears how it went.
const CHECKOUT_TIME: std::time::Duration = std::time::Duration::from_secs(7 * 60);
const APPLY_TIME: std::time::Duration = std::time::Duration::from_secs(3 * 60);
const UNDO_TIME: std::time::Duration = std::time::Duration::from_secs(2 * 60);

/// A hook would run before the unsaved work is back, and what it writes there
/// would stand in its way. The changes also came from this very repository, so
/// nothing about them needs correcting. Hooks set in Git's configuration don't
/// heed the first; see [`populate`].
const UNCHANGED: [&str; 4] = [
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "apply.whitespace=nowarn",
];

/// What a snapshot says of the worktree it was taken from.
#[derive(Debug, PartialEq, Eq)]
struct Origin {
    path: PathBuf,
    branch: Option<String>,
    head: String,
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
    name.strip_prefix(SNAPSHOT_REFS)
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

fn parse_origin(shown: &str) -> Option<Origin> {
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

fn shell_word(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}

/// The way out for a worktree that came back without all of its work.
fn start_over(repository: &Path, path: &Path) -> String {
    format!(
        "If an earlier try left it unfinished and you have changed nothing there since, run `git -C {} worktree remove --force -- {}` and try again",
        shell_word(repository),
        shell_word(path)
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
    let registered = crate::repository::RepositoryService::system("git")
        .list_worktrees(repository, cancellation)
        .map_err(|error| error.to_string())?
        .into_iter()
        .any(|record| record.path == path);
    match (there, registered) {
        (false, false) => Ok(()),
        (true, true) => Err(format!(
            "{shown} is a worktree already. To put the unsaved work into it, run `git -C {} stash apply --index {snapshot}`. {}",
            shell_word(path),
            start_over(repository, path)
        )),
        (true, false) => Err(format!(
            "{shown} exists already. Move it away and try again"
        )),
        (false, true) => Err(format!(
            "Git still has a record of a worktree at {shown}, whose folder is gone. Run `git -C {} worktree remove -- {}` and try again",
            shell_word(repository),
            shell_word(path)
        )),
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

/// Fills the worktree just made, and puts the unsaved work into it. That is at
/// the very commit the snapshot was taken on, so nothing can conflict.
///
/// The files are written apart from `git worktree add`, as only that would run
/// a `post-checkout` hook set in Git's configuration.
fn populate(
    origin: &Origin,
    snapshot: &str,
    cancellation: &CancellationToken,
) -> Result<(), String> {
    let head = read(
        &origin.path,
        &["rev-parse", "--verify", "HEAD"],
        cancellation,
    )?;
    if head != origin.head {
        return Err("its branch moved on meanwhile".into());
    }
    let checkout = git_command(&origin.path)
        .timeout(CHECKOUT_TIME)
        .args(UNCHANGED)
        .args(["reset", "--hard", "--quiet"]);
    run(checkout, cancellation)?;
    // `--index` also brings back which changes were staged.
    let apply = git_command(&origin.path)
        .timeout(APPLY_TIME)
        .args(UNCHANGED)
        .args(["stash", "apply", "--index", "--quiet", snapshot]);
    run(apply, cancellation).map(drop)
}

/// Takes the worktree away again, unless anything in it differs from the
/// commit it was made at. Someone may have written or committed there already,
/// and Git by itself removes ignored files, and new ones too where the
/// person's settings hide them.
fn undo(repository: &Path, origin: &Origin) -> Result<(), String> {
    let path = &origin.path;
    // What stopped the restore doesn't stop this.
    let cancellation = CancellationToken::new();
    const SHOW_NEW: [&str; 2] = ["-c", "status.showUntrackedFiles=all"];
    let status = run(
        git_read_command(path)
            .args(SHOW_NEW)
            .args(["status", "--porcelain", "--ignored"]),
        &cancellation,
    )?;
    if !status.is_empty() {
        return Err("it holds changes".into());
    }
    // On no branch, nothing else would hold a commit made meanwhile.
    if read(path, &["rev-parse", "--verify", "HEAD"], &cancellation)? != origin.head {
        return Err("it is on another commit".into());
    }
    run(
        git_command(repository)
            .timeout(UNDO_TIME)
            .args(SHOW_NEW)
            .args(["worktree", "remove", "--"])
            .args([path.as_os_str()]),
        &cancellation,
    )
    .map(drop)
}

/// Makes the worktree again where it was and puts its unsaved work back.
pub(in crate::host) fn restore(
    request: &Restore,
    cancellation: &CancellationToken,
) -> Result<Restored, String> {
    let repository = request.project.as_path();
    if !repository.is_absolute() {
        return Err("The project's path must be absolute".into());
    }
    let origin = origin(repository, &request.snapshot, cancellation)?;
    ensure_free(repository, &origin.path, &request.snapshot, cancellation)?;
    let checkout = checkout(repository, &origin, cancellation)?;
    let mut add = git_command(repository).args(UNCHANGED).args([
        "worktree",
        "add",
        "--quiet",
        "--no-checkout",
    ]);
    add = match &checkout {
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
        .map_err(|error| format!("The worktree could not be made again: {error}"))?;
    populate(&origin, &request.snapshot, cancellation).map_err(|error| {
        let path = &origin.path;
        if undo(repository, &origin).is_ok() {
            format!(
                "The unsaved work could not be put back, so nothing was restored. It is still in {}: {error}",
                request.snapshot
            )
        } else {
            format!(
                "The worktree at {} came back without all of its unsaved work, which is still in the snapshot: {error}. {}",
                path.display(),
                start_over(repository, path)
            )
        }
    })?;
    let (branch, note) = match checkout {
        Checkout::Branch(branch) | Checkout::NewBranch(branch) => (Some(branch), None),
        Checkout::Detached(note) => (None, note),
    };
    Ok(Restored {
        path: origin.path,
        branch,
        note,
    })
}

#[cfg(test)]
mod tests;
