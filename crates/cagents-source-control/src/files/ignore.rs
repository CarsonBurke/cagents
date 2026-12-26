//! Adds one file or folder to the `.gitignore` at the top of its checkout.

use super::open_root;
use cagents::fs_safety::{self, FileRevision, Root};
use cagents::repository::editor_file::{MAX_EDITABLE_FILE_BYTES, publish_replacement};
use cagents::repository::{
    CancellationToken, IndexTag, MutationFailure, MutationOutcome, ProcessExecutor, RepoPath,
    RepositoryError, RepositoryService, git_failure, parse_tagged_index_paths,
};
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
            fs_safety::publish_new_between(root, &temporary, root, NAME.as_ref())
                .map_err(|error| error.to_string())
        });
    if written.is_err() {
        let _ = fs_safety::unlink_within(root, &temporary);
    }
    written
}

/// The rules Git reads where the checkout has no `.gitignore`: the index's,
/// if a sparse checkout left the file out, and otherwise none.
fn left_out<E: ProcessExecutor>(
    service: &RepositoryService<E>,
    worktree: &Path,
    cancellation: &CancellationToken,
) -> Result<Vec<u8>, RepositoryError> {
    let tagged = service.run_checked(
        &service.git_literal_read(worktree, ["ls-files", "-t", "-z", "--", NAME]),
        cancellation,
    )?;
    let left_out = parse_tagged_index_paths(&tagged.stdout)?
        .iter()
        .any(|(_, tag)| *tag == IndexTag::SkipWorktree);
    if !left_out {
        return Ok(Vec::new());
    }
    let entry = format!(":0:{NAME}");
    let rules = service.run_checked(
        &service.git_literal_read(worktree, ["cat-file", "blob", entry.as_str()]),
        cancellation,
    )?;
    Ok(rules.stdout)
}

/// Why Git still doesn't ignore `path`, or `None` if it does.
fn still_included<E: ProcessExecutor>(
    service: &RepositoryService<E>,
    worktree: &Path,
    path: &RepoPath,
    cancellation: &CancellationToken,
) -> Result<Option<String>, RepositoryError> {
    // As in `Index::untracked_refusal`: a "./" prefix keeps ":(top)x" literal.
    let input = [&b"./"[..], path.as_bytes(), b"\0"].concat();
    let arguments = [
        "check-ignore",
        "--no-index",
        "--verbose",
        "--non-matching",
        "-z",
        "--stdin",
    ];
    let command = service.git_read(worktree, arguments).stdin(input);
    let output = service.run(&command, cancellation)?;
    // One says that no rule matched.
    if !matches!(output.exit_code, Some(0 | 1)) {
        return Err(git_failure(&command, output).into());
    }
    let mut fields = output.stdout.split(|&byte| byte == 0);
    let (Some(source), Some(line), Some(rule)) = (fields.next(), fields.next(), fields.next())
    else {
        return Err(RepositoryError::InvalidOutput {
            field: "check_ignore",
            reason: "it said nothing of the path".into(),
        });
    };
    Ok(if rule.is_empty() {
        Some("Git found no rule that ignores it".into())
    } else if rule.starts_with(b"!") {
        let [source, line, rule] = [source, line, rule].map(String::from_utf8_lossy);
        Some(format!("“{rule}” on line {line} of {source} includes it"))
    } else {
        None
    })
}

fn add<E: ProcessExecutor>(
    service: &RepositoryService<E>,
    worktree: &Path,
    root: &Root,
    path: &RepoPath,
    cancellation: &CancellationToken,
) -> Result<(), String> {
    let pattern = pattern(path)
        .ok_or_else(|| format!("{NAME} can't hold a name with a line break in it."))?;
    let current = read(root)?;
    let rules = match &current {
        Some((rules, _)) => with_pattern(rules, &pattern),
        // A file made without them would end the rules the index holds.
        None => left_out(service, worktree, cancellation)
            .map(|rules| with_pattern(&rules, &pattern))
            .map_err(|error| format!("Couldn't read {NAME}: {error}"))?,
    };
    let Some(rules) = rules else {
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
/// A `.gitignore` nearer the file still has the last word. The outcome is then
/// [`MutationOutcome::PartiallyApplied`], and names its rule.
pub fn add_to_gitignore<E: ProcessExecutor>(
    service: &RepositoryService<E>,
    worktree: &Path,
    path: RepoPath,
    checkout: Option<&Root>,
    cancellation: &CancellationToken,
) -> Result<MutationOutcome, RepositoryError> {
    let opened;
    let root = match checkout {
        Some(root) => root,
        None => {
            opened = open_root(worktree)?;
            &opened
        }
    };
    if let Err(reason) = add(service, worktree, root, &path, cancellation) {
        return Ok(MutationOutcome::NotApplied {
            failure: MutationFailure::Rejected { reason },
        });
    }
    // The rule is in place, whether or not Git can say what came of it. A
    // failure to ask is in the log already.
    let included = still_included(service, worktree, &path, cancellation).unwrap_or_default();
    let paths = vec![path.clone()];
    Ok(match included {
        None => MutationOutcome::Applied { paths },
        Some(reason) => MutationOutcome::PartiallyApplied {
            paths,
            failures: vec![MutationFailure::Path { path, reason }],
        },
    })
}

#[cfg(test)]
mod tests;
