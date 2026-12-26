//! The commands stopped from here, for as long as their conversation is kept.
//!
//! Codex records a command it was asked to end as failed, and one that any
//! other signal ended just the same, so neither its history nor its rollout
//! can tell a stop once the conversation is opened again.
use crate::chat::protocol::saved;
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, io, path::Path};

#[derive(Debug, Deserialize, Serialize)]
struct StoppedCommand {
    /// Codex's own ID for the item.
    item: String,
}

impl saved::Fact for StoppedCommand {
    const KIND: &'static str = saved::STOPPED_COMMANDS;
    const LABEL: &'static str = "stopped Codex command";
    fn validate_scope(scope: &str) -> Result<(), String> {
        if saved::is_session_id(scope) {
            Ok(())
        } else {
            Err("Codex thread ID must be a canonical lowercase UUID".into())
        }
    }
    fn identity(&self) -> String {
        self.item.clone()
    }
}

/// Keeps that `item` of `thread`, a conversation of the Codex at `home`, was
/// stopped from here.
pub(super) fn save(root: &Path, thread: &str, item: &str, home: &Path) -> io::Result<()> {
    saved::save(
        root,
        thread,
        &StoppedCommand { item: item.into() },
        Some(&saved::Source::Codex { home: home.into() }),
    )
}

/// The items of `thread` stopped from here. What cannot be read leaves them
/// as Codex has them.
pub(super) fn load(root: Option<&Path>, thread: Option<&str>) -> HashSet<String> {
    let Some((root, thread)) = root.zip(thread.filter(|id| saved::is_session_id(id))) else {
        return HashSet::new();
    };
    match saved::load::<StoppedCommand>(root, thread) {
        Ok(stopped) => stopped.into_iter().map(|command| command.item).collect(),
        Err(error) => {
            tracing::warn!(%error, "Cannot read which commands were stopped");
            HashSet::new()
        }
    }
}
