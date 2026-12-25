//! Files discarded in a worktree that Undo can still put back, but not once the
//! worktree is gone: where no folder above it could keep them, they are in
//! Git's directory for it, and no snapshot holds them.
use std::path::Path;

use super::analysis;
use crate::repository::{RepositoryService, SavedDiscard};

pub(super) struct Discards(Vec<SavedDiscard>);

impl Discards {
    /// Those in the worktree at `path`, or why it stays: they can't be read.
    pub(super) fn in_worktree(path: &Path) -> Result<Self, String> {
        let repository = RepositoryService::system("git");
        cagents_source_control::Index::new(&repository)
            .discards_going_with(path)
            .map(Self)
            .map_err(|error| {
                format!("whether it keeps discarded files for Undo can't be read: {error}")
            })
    }

    /// What it means for the worktree to go, said of "it".
    pub(super) fn lost(&self) -> Option<String> {
        let files: usize = self.0.iter().map(|discard| discard.paths.len()).sum();
        let files = match files {
            0 => return None,
            1 => "1 discarded file".to_owned(),
            files => format!("{files} discarded files"),
        };
        Some(format!(
            "keeps {files} for Undo, which would be lost with it"
        ))
    }

    /// Makes the `token` of the worktree's content stand for these too.
    pub(super) fn bind(&self, token: &str) -> String {
        if self.0.is_empty() {
            return token.to_owned();
        }
        let mut parts = self
            .0
            .iter()
            .map(|discard| discard.recovery.as_bytes())
            .collect::<Vec<_>>();
        parts.sort_unstable();
        parts.push(token.as_bytes());
        analysis::token(&parts)
    }
}

/// Refuses the worktree at `path` while something goes with it that Undo can
/// still put back, or that can't be told.
pub(in crate::host::work) fn ensure_none(path: &Path) -> Result<(), String> {
    match Discards::in_worktree(path)?.lost() {
        Some(lost) => Err(format!("it {lost}")),
        None => Ok(()),
    }
}

/// Leaves one discarded file in Git's directory `admin` for `worktree`, as a
/// discard named `id` does, and returns the store.
#[cfg(test)]
pub(in crate::host) fn leave(admin: &Path, worktree: &Path, id: &str) -> std::path::PathBuf {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    // SAFETY: geteuid has no arguments or memory preconditions.
    let user = unsafe { libc::geteuid() };
    let store = admin.join(format!(".cagents-discard-{user}"));
    let batch = store.join(format!("discard-{id}"));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&batch)
        .unwrap();
    let checkout = worktree.metadata().unwrap();
    let paths = format!(
        "cagents-discard-v1 {} {}\0{}\0draft\0",
        checkout.dev(),
        checkout.ino(),
        worktree.display()
    );
    std::fs::write(batch.join("original-paths"), paths).unwrap();
    std::fs::write(batch.join("pending"), "").unwrap();
    std::fs::write(batch.join("0"), "unsaved").unwrap();
    store
}
