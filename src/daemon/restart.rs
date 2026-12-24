//! What a person is told before a daemon restart, wherever it runs.
use serde::{Deserialize, Serialize};

/// What `cagents daemon restart --check` found. A window showing a device
/// reads it from that device over SSH, so a field added later has a default.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    /// Names the daemon that was running, for `--confirm`: a restart stops
    /// only that one. `None` when none was, so there is only one to start.
    pub daemon: Option<String>,
    /// Hosted terminals and conversations a restart stops. `None` when the
    /// daemon didn't say.
    #[serde(default)]
    pub sessions: Option<u64>,
    /// Those of the conversations' background subagents still running.
    #[serde(default)]
    pub background_subagents: Option<u64>,
}

/// The arguments that make [`Review`], and those that act on one.
pub const CHECK_ARGUMENTS: &str = "--json daemon restart --check";
pub const CONFIRM_ARGUMENTS: &str = "--json daemon restart --confirm";
