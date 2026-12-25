//! Edits Git was told not to look for.
use super::{ContentError, checked, git_command};
use crate::{process::CancellationToken, repository::git_read};
use std::path::Path;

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
    let edited = checked(
        &git(&["diff", "--name-only", "-z", "--diff-filter=d"]).args(git_read::PLAIN_DIFF),
        cancellation,
    )?;
    Ok(edited
        .split(|byte| *byte == 0)
        .find(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).into_owned()))
}
