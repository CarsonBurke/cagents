//! Adds one file or folder to the `.gitignore` at the top of its checkout.

use super::open_root;
use cagents::fs_safety::{self, FileRevision, Root};
use cagents::repository::editor_file::{MAX_EDITABLE_FILE_BYTES, publish_replacement};
use cagents::repository::{MutationFailure, MutationOutcome, RepoPath, RepositoryError};
use std::io::Write as _;
use std::path::Path;

const NAME: &str = ".gitignore";

/// The pattern that matches `path` and nothing else, or `None` for a name
/// with a line break, which no pattern can hold.
fn pattern(path: &RepoPath) -> Option<Vec<u8>> {
    let name = path.as_bytes();
    if name.contains(&b'\n') {
        return None;
    }
    // Starting at the checkout's top, it matches in no other folder, and a
    // leading `#` or `!` is a letter like any other.
    let mut pattern = vec![b'/'];
    for (index, &byte) in name.iter().enumerate() {
        let last = index + 1 == name.len();
        match byte {
            b'\\' | b'*' | b'?' | b'[' => pattern.extend([b'\\', byte]),
            // Git drops a space, or half a CRLF, from the end of a line.
            b' ' if last => pattern.extend(b"\\ "),
            b'\r' if last => pattern.extend(b"[\r]"),
            _ => pattern.push(byte),
        }
    }
    Some(pattern)
}

/// `rules` with `pattern` after them, in their own line endings and ending
/// in a line break only if they do. `None` if they hold it already and no
/// later rule could bring the file back.
fn with_pattern(rules: &[u8], pattern: &[u8]) -> Option<Vec<u8>> {
    let held = rules
        .split(|&byte| byte == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .rev()
        .take_while(|line| !line.starts_with(b"!"))
        .any(|line| line == pattern);
    if held {
        return None;
    }
    let ending: &[u8] = match rules.iter().rposition(|&byte| byte == b'\n') {
        Some(end) if rules[..end].ends_with(b"\r") => b"\r\n",
        _ => b"\n",
    };
    Some(if rules.is_empty() || rules.ends_with(b"\n") {
        [rules, pattern, ending].concat()
    } else {
        [rules, ending, pattern].concat()
    })
}

/// The current rules and which version of the file holds them, or `None`
/// where there is no file.
fn read(root: &Root) -> Result<Option<(Vec<u8>, FileRevision)>, String> {
    let metadata = match fs_safety::metadata_beneath(root, Path::new(NAME)) {
        Ok(metadata) => metadata,
        Err(error) if error.is_not_found() => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    if metadata.is_symlink() {
        return Err(format!("{NAME} is a link, which Git doesn't follow."));
    }
    if !metadata.is_file() {
        return Err(format!("{NAME} isn't a file."));
    }
    if metadata.permissions().readonly() {
        return Err(format!("{NAME} is read-only."));
    }
    let mut file =
        fs_safety::open_beneath(root, Path::new(NAME)).map_err(|error| error.to_string())?;
    let rules = fs_safety::read_bounded(&mut file, MAX_EDITABLE_FILE_BYTES)
        .map_err(|error| format!("Couldn't read {NAME}: {error}"))?;
    if rules.len() as u64 > MAX_EDITABLE_FILE_BYTES {
        return Err(format!("{NAME} is too large to edit here."));
    }
    let revision = FileRevision::of(&file).map_err(|error| error.to_string())?;
    Ok(Some((rules, revision)))
}

fn create(root: &Root, rules: &[u8]) -> Result<(), String> {
    let (mut file, temporary) =
        fs_safety::create_temporary_in(root, 0o666).map_err(|error| error.to_string())?;
    let written = file
        .write_all(rules)
        .and_then(|()| file.sync_all())
        .map_err(|error| error.to_string())
        .and_then(|()| {
            fs_safety::rename_new_within(root, &temporary, NAME.as_ref())
                .map_err(|error| error.to_string())
        });
    if written.is_err() {
        let _ = fs_safety::unlink_within(root, &temporary);
    }
    written
}

fn add(root: &Root, path: &RepoPath) -> Result<(), String> {
    let pattern = pattern(path)
        .ok_or_else(|| format!("{NAME} can't hold a name with a line break in it."))?;
    let current = read(root)?;
    let rules = current
        .as_ref()
        .map_or(&[][..], |(rules, _)| rules.as_slice());
    let Some(rules) = with_pattern(rules, &pattern) else {
        return Ok(());
    };
    // Once the rules are in place, a failed directory sync takes nothing back.
    if current.is_none() {
        create(root, &rules)?;
        let _ = fs_safety::sync_directory(root);
        return Ok(());
    }
    publish_replacement(
        root,
        Path::new(NAME),
        rules.as_slice(),
        || {
            if read(root)? == current {
                Ok(())
            } else {
                Err(format!(
                    "{NAME} changed while it was being saved. Try again."
                ))
            }
        },
        fs_safety::sync_directory,
    )
    .map(drop)
}

/// Adds `path` to the `.gitignore` at the top of `worktree`, making the file
/// if there is none. `checkout` is the worktree the caller selected and
/// locked; without one the worktree is opened here.
///
/// A `.gitignore` nearer the file still has the last word.
pub fn add_to_gitignore(
    worktree: &Path,
    path: RepoPath,
    checkout: Option<&Root>,
) -> Result<MutationOutcome, RepositoryError> {
    let opened;
    let root = match checkout {
        Some(root) => root,
        None => {
            opened = open_root(worktree)?;
            &opened
        }
    };
    Ok(match add(root, &path) {
        Ok(()) => MutationOutcome::Applied { paths: vec![path] },
        Err(reason) => MutationOutcome::NotApplied {
            failure: MutationFailure::Rejected { reason },
        },
    })
}

#[cfg(test)]
mod tests;
