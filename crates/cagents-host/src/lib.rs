//! The host that `cagentsd` runs: terminals, conversations, automations and
//! the state they share, behind the daemon's socket.
//!
//! The daemon builds on the shared library as though it were still one of its
//! modules: `crate::chat` and the like name the library's, so the host's paths
//! read as they did before it became a crate of its own.

// Track the configured checkout identity in compiler dep-info, including when
// another worktree's source mtimes predate the shared cached artifact.
const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

use cagents::*;
use cagents_fixture_workspace as fixture_workspace;
use cagents_git_watch as git_watch;
use cagents_window_store as persistence;
use cagents_window_store::damaged_database;

/// The shared library's terminal module with the terminal host's worker.
pub use cagents_terminal_host::{session_environment, terminal};

pub use cagents_chat_host::stopped_turns;

/// The shared library's chat modules, with the native conversations the
/// daemon runs beside them.
pub mod chat {
    pub use cagents::chat::*;
    pub use cagents_chat_host::chat::{native_holder, protocol, runtime};
}

/// Shared accounts with lifecycle execution owned by the daemon.
pub(crate) mod account {
    pub use cagents::account::*;
    pub use cagents_chat_host::handoff;

    pub(crate) mod omp_policy;
    pub(crate) mod remote;
    pub(crate) mod reported_limits;
}

pub mod host;
pub mod supervisor;
pub mod tray;

cagents::test_binary_setup!();

/// Temporary storage for fixtures that publish paths as durable identities.
#[cfg(test)]
fn fixture_tempdir() -> std::io::Result<tempfile::TempDir> {
    tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)
}
