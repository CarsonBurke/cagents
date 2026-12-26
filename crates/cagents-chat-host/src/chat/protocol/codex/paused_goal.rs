//! Goals cagents paused itself while it opened their threads. Codex keeps no
//! reason for a pause, so a chat that closes before its goal goes on again
//! leaves a note of it here for its next opening.

use crate::digest::sha256_hex;
use serde_json::{Value, json};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub(super) struct PausedGoals {
    /// `None` keeps no notes.
    directory: Option<PathBuf>,
}

impl Default for PausedGoals {
    fn default() -> Self {
        Self { directory: root() }
    }
}

fn root() -> Option<PathBuf> {
    // Tests supply their own.
    if cfg!(test) || crate::test_binary::is_test_binary() {
        return None;
    }
    Some(
        crate::instance::project_dirs()?
            .data_dir()
            .join("codex-paused-goals"),
    )
}

/// What tells one pause of a goal from another: a later change has Codex give
/// the goal another `updatedAt`. That counts whole seconds, so a pause by the
/// person in the very second of cagents' own can't be told apart from it.
fn pause(goal: &Value) -> Option<Value> {
    (goal["status"] == "paused" && goal["createdAt"].is_i64() && goal["updatedAt"].is_i64()).then(
        || {
            json!({"createdAt":goal["createdAt"],"updatedAt":goal["updatedAt"],
                "objective":goal["objective"]})
        },
    )
}

fn write(path: &Path, note: &Value) -> io::Result<()> {
    let directory = path.parent().expect("a note has a directory");
    crate::secure_file::prepare_private_directory(directory)?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(&mut file, note)?;
    file.persist(path)?;
    Ok(())
}

impl PausedGoals {
    #[cfg(test)]
    pub(super) fn new(directory: PathBuf) -> Self {
        Self {
            directory: Some(directory),
        }
    }

    fn path(&self, thread: &str) -> Option<PathBuf> {
        let name = format!("{}.json", sha256_hex(thread.as_bytes()));
        Some(self.directory.as_ref()?.join(name))
    }

    /// Notes that `goal`, as Codex answered, has its pause from cagents.
    pub(super) fn note(&self, thread: &str, goal: &Value) {
        if let Some(path) = self.path(thread)
            && let Some(note) = pause(goal)
            && let Err(error) = write(&path, &note)
        {
            tracing::warn!(%error, "Cannot note that a Codex goal is to go on");
        }
    }

    /// Whether `goal` still has the pause cagents gave it.
    pub(super) fn is_ours(&self, thread: &str, goal: &Value) -> bool {
        let noted = || {
            let note = fs::read(self.path(thread)?).ok()?;
            serde_json::from_slice::<Value>(&note).ok()
        };
        pause(goal).is_some_and(|pause| noted() == Some(pause))
    }

    /// The goal goes on, or its pause is the person's now.
    pub(super) fn forget(&self, thread: &str) {
        if let Some(path) = self.path(thread)
            && let Err(error) = fs::remove_file(path)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "Cannot remove the note of a Codex goal");
        }
    }
}
