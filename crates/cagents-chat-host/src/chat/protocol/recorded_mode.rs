//! The permission mode a conversation was last in by a record that doesn't go
//! through the daemon: its provider's own, or what the process that had it
//! saved. The daemon can have missed a change, as where the process was killed
//! right after.

use std::time::{SystemTime, UNIX_EPOCH};

use super::{Launch, acp, codex};
use crate::agent::Provider;

/// The mode recorded last, to compare with one chosen in cagents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedMode {
    /// `None` where no mode stands for what is recorded, as where a path is
    /// denied.
    pub mode: Option<String>,
    /// When, in Unix milliseconds, rounded up, where the record says so.
    pub at: Option<u64>,
}

/// What the conversation that `launch` opens is recorded in since `known`, in
/// Unix milliseconds. Where nothing says when that was, it can have been since.
/// `None` for a provider without such a record too.
pub fn recorded_mode(launch: &Launch, known: u64) -> Option<RecordedMode> {
    let id = launch.session_id.as_deref()?;
    let recorded = match launch.provider {
        Provider::Codex => {
            let home = launch.provider.session_root(&launch.recipe)?;
            // A long record takes a while to read.
            if codex::unrecorded_since(&home, id, known) {
                return None;
            }
            codex::recorded_mode(&home, id)?
        }
        Provider::Antigravity => acp::antigravity::recorded_mode(launch, id)?,
        Provider::Claude | Provider::Muse | Provider::Omp | Provider::OpenCode | Provider::Vibe => {
            return None;
        }
    };
    recorded.at.is_none_or(|at| at > known).then_some(recorded)
}

/// `time` in Unix milliseconds, rounded up, so that it doesn't pass for earlier
/// than it was.
pub(super) fn milliseconds(time: SystemTime) -> Option<u64> {
    let since = time.duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(since.as_nanos().div_ceil(1_000_000)).ok()
}
