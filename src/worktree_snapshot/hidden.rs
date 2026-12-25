//! Edits Git was told not to look for.
use super::{ContentError, checked, git_command};
use crate::{process::CancellationToken, repository::git_read};
use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::Path};

/// A tracked file in `worktree` that differs from its index entry though Git
/// says nothing of it, as the entry is flagged skip-worktree or
/// assume-unchanged. `git worktree remove` takes such an edit for no change.
pub fn hidden_edit(
    worktree: &Path,
    cancellation: &CancellationToken,
) -> Result<Option<String>, ContentError> {
    // "<tag> <mode> <oid> <stage>\t<path>"
    let listed = checked(
        &git_command(worktree).args(["ls-files", "-z", "-v", "-s"]),
        cancellation,
    )?;
    let mut flagged = Vec::new();
    for entry in listed.split_inclusive(|byte| *byte == 0) {
        let [tag, b' ', entry @ ..] = entry else {
            return Err(ContentError::Git("unexpected ls-files output".into()));
        };
        if tag.is_ascii_lowercase() || *tag == b'S' {
            flagged.extend_from_slice(entry);
        }
    }
    if flagged.is_empty() {
        return Ok(None);
    }
    // An index of these entries alone has neither their flags nor a file's
    // times to trust, so Git reads each file.
    let scratch = tempfile::tempdir()?;
    let git = |arguments: &[&str]| {
        git_command(worktree)
            .env("GIT_INDEX_FILE", scratch.path().join("index"))
            .args(arguments)
    };
    checked(
        &git(&["update-index", "-z", "--index-info"]).stdin(flagged),
        cancellation,
    )?;
    // Unless Git may refresh this index, it names every file whose times it
    // doesn't know.
    let changed = git(&["-c", "diff.autoRefreshIndex=true", "diff"])
        .args(git_read::PLAIN_DIFF)
        .args([
            "--name-status",
            "--no-renames",
            "--ignore-submodules=none",
            "-z",
        ]);
    // "<status>\0<path>\0"
    let changed = checked(&changed, cancellation)?;
    let fields = changed.split(|byte| *byte == 0).collect::<Vec<_>>();
    Ok(fields
        .as_chunks::<2>()
        .0
        .iter()
        // One that isn't there lost nothing, unless a folder has its place.
        .find(|[status, path]| *status != b"D" || worktree.join(OsStr::from_bytes(path)).is_dir())
        .map(|[_, path]| String::from_utf8_lossy(path).into_owned()))
}
