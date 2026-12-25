//! An editor pane's reads and saves of a worktree file, answered where the
//! worktree is: a device window's pane asks the device's daemon, which
//! answers with these, holding the file to the worktree as a pane on this
//! computer holds its own.

use cagents::file_read::Reader;
use cagents::fs_safety::{FileRevision, ResolveError, Root};
use cagents::repository::editor_file::{
    EditorSource, FILE_PART_BYTES, FileReadReply, FileReadRequest, FileWriteOutcome,
    FileWriteRequest, MAX_EDITABLE_FILE_BYTES, ReplaceRefusal, SaveExpectation,
    publish_replacement, resolve_editor_source,
};
use cagents::repository::{RepoPath, RepositoryError};
use std::path::Path;

fn failure(message: impl Into<String>) -> RepositoryError {
    RepositoryError::File(message.into())
}

fn name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

fn resolve_failure(path: &Path, error: &ResolveError) -> RepositoryError {
    let name = name(path);
    if error.is_not_found() {
        return failure(format!(
            "{name} isn't in this checkout any more. It may have been moved or removed."
        ));
    }
    match error {
        ResolveError::Escaped { .. } => failure(format!(
            "{name} is reached through a link, so it can't be opened here."
        )),
        error => failure(format!("Couldn't open {name}: {error}")),
    }
}

fn validated(path: &Path) -> Result<(), RepositoryError> {
    RepoPath::parse(path)
        .map(drop)
        .map_err(|_| failure(format!("{} isn't a file in this checkout.", path.display())))
}

fn open_root(worktree: &Path) -> Result<Root, RepositoryError> {
    Root::open(worktree).map_err(|error| {
        failure(format!(
            "Couldn't open the checkout at {}: {error}",
            worktree.display()
        ))
    })
}

/// One part of the file `request` names, following its links while they
/// stay in the worktree.
pub(crate) fn read(request: &FileReadRequest) -> Result<FileReadReply, RepositoryError> {
    validated(&request.path)?;
    let root = open_root(&request.worktree)?;
    let (source, read_only) = match resolve_editor_source(&root, &request.path)
        .map_err(|error| resolve_failure(&request.path, &error))?
    {
        EditorSource::Refused {
            link,
            target,
            refusal,
        } => {
            return Ok(FileReadReply::Refused {
                link,
                target,
                refusal,
            });
        }
        EditorSource::WorktreeItself { source } => {
            return Ok(FileReadReply::NotRegular { source });
        }
        EditorSource::Found { source, metadata } if !metadata.is_file() => {
            return Ok(FileReadReply::NotRegular { source });
        }
        EditorSource::Found { source, metadata } => (source, metadata.permissions().readonly()),
    };
    let reader =
        Reader::open_beneath(&root, &source).map_err(|error| resolve_failure(&source, &error))?;
    if !reader.info.regular {
        return Ok(FileReadReply::NotRegular { source });
    }
    let (fingerprint, total) = (reader.info.fingerprint, reader.info.bytes);
    if request
        .expected
        .is_some_and(|expected| expected != fingerprint)
        || request.offset > total
    {
        return Ok(FileReadReply::Changed);
    }
    let want = (total - request.offset).min(FILE_PART_BYTES as u64);
    let (bytes, revision) = match reader.read_at_versioned(request.offset, want) {
        Ok(read) => read,
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
            return Ok(FileReadReply::Changed);
        }
        Err(error) => return Err(failure(format!("Couldn't read {}: {error}", name(&source)))),
    };
    // A file that shrank after it was opened is a different version.
    if (bytes.len() as u64) < want {
        return Ok(FileReadReply::Changed);
    }
    Ok(FileReadReply::Part {
        source,
        fingerprint,
        revision: Some(revision),
        read_only,
        total,
        bytes,
    })
}

/// How many times a save's check of the current file starts over because
/// the file changed while it was read.
const VERSION_READ_ATTEMPTS: usize = 4;

/// The exact version and BLAKE3 hash of the current file, capped at one
/// byte more than any editable buffer can contain.
fn current_version(root: &Root, path: &Path) -> Result<(FileRevision, [u8; 32]), RepositoryError> {
    for _ in 0..VERSION_READ_ATTEMPTS {
        let reader =
            Reader::open_beneath(root, path).map_err(|error| resolve_failure(path, &error))?;
        if !reader.info.regular {
            return Err(failure(format!(
                "{} is no longer a regular file. Reload it before saving.",
                name(path)
            )));
        }
        match reader.read_at_versioned(0, MAX_EDITABLE_FILE_BYTES + 1) {
            Ok((bytes, revision)) => return Ok((revision, *blake3::hash(&bytes).as_bytes())),
            // Changed while it was read: the next attempt reads the newer one.
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => {
                return Err(failure(format!("Couldn't read {}: {error}", name(path))));
            }
        }
    }
    Err(failure(format!(
        "{} kept changing while it was being saved. Save again once it settles.",
        name(path)
    )))
}

/// Saves `request`'s content over the file it was read from, if that still
/// holds content the save expects, keeping the file's owner, permissions,
/// ACL and extended attributes. `checkout` is the worktree the caller
/// selected and locked; without one the worktree is opened here.
pub(crate) fn write(
    request: &FileWriteRequest,
    checkout: Option<&Root>,
    sync_parent: impl FnOnce(&Root) -> std::io::Result<()>,
) -> Result<FileWriteOutcome, RepositoryError> {
    validated(&request.path)?;
    let opened;
    let root = match checkout {
        Some(root) => root,
        None => {
            opened = open_root(&request.worktree)?;
            &opened
        }
    };
    // The buffer's source, not a link to it: one that has become a link
    // since is another file.
    match resolve_editor_source(root, &request.path)
        .map_err(|error| resolve_failure(&request.path, &error))?
    {
        EditorSource::Found { source, metadata }
            if source == request.path && metadata.is_file() =>
        {
            if request.unless_read_only && metadata.permissions().readonly() {
                return Ok(FileWriteOutcome::ReadOnly);
            }
        }
        _ => {
            return Err(failure(format!(
                "{} is no longer the file this tab opened. Reload it before saving.",
                name(&request.path)
            )));
        }
    }
    let expected = |current: FileRevision, hash: &[u8; 32]| match &request.expected {
        SaveExpectation::Any => true,
        SaveExpectation::OneOf(hashes) => hashes.contains(hash),
        SaveExpectation::Observed {
            revision,
            content_hash,
        } => current == *revision && content_hash.is_none_or(|expected| expected == *hash),
    };
    let (current, disk_hash) = current_version(root, &request.path)?;
    if !expected(current, &disk_hash) {
        return Ok(FileWriteOutcome::Conflict { disk_hash });
    }
    let accepted = std::cell::Cell::new(disk_hash);
    let published = publish_replacement(
        root,
        &request.path,
        request.content.as_bytes(),
        || {
            let (current, now) = current_version(root, &request.path)
                .map_err(|error| ReplaceRefusal::Failed(error.to_string()))?;
            if !expected(current, &now) {
                return Err(ReplaceRefusal::Changed);
            }
            accepted.set(now);
            Ok(())
        },
        |folder, replaced| {
            current_version(folder, replaced).is_ok_and(|(_, hash)| hash == accepted.get())
        },
        sync_parent,
    );
    let published = match published {
        Ok(published) => published,
        Err(ReplaceRefusal::Changed) => {
            let (_, disk_hash) = current_version(root, &request.path)?;
            return Ok(FileWriteOutcome::Conflict { disk_hash });
        }
        Err(ReplaceRefusal::Failed(error)) => {
            return Err(failure(format!(
                "Couldn't save {}: {error}",
                name(&request.path)
            )));
        }
    };
    if matches!(request.expected, SaveExpectation::Observed { .. }) {
        return Ok(FileWriteOutcome::SavedObserved {
            revision: FileRevision::of(&published.file).ok(),
            durability_error: published.durability_error,
        });
    }
    Ok(match published.durability_error {
        None => FileWriteOutcome::Saved,
        Some(error) => FileWriteOutcome::SavedUnconfirmed { error },
    })
}

#[cfg(test)]
mod tests;
