//! The daemon's native conversations: the provider protocols, the runtime
//! that drives them, and the holders that keep a conversation's process
//! running across a daemon restart.
//!
//! Like the daemon, this crate builds on the shared library as though it were
//! still one of its modules: `crate::chat` holds the library's chat modules
//! beside these, so their paths read as they did in the root package.

// Track the configured checkout identity in compiler dep-info, including when
// another worktree's source mtimes predate the shared cached artifact.
const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

use cagents::*;
pub use cagents_project_trust as project_trust;

pub mod daemon {
    pub use cagents::daemon::*;
    #[cfg(target_os = "macos")]
    pub use cagents_daemon_process::descendants;
    #[cfg(target_os = "linux")]
    pub use cagents_daemon_process::{HostedAncestry, hosted_ancestry};
    pub use cagents_daemon_process::{
        adopted_orphans, child_events, child_reaper, hosted_work, owned_children, peer_process,
        peer_requires_session_authority, process_scope,
    };
}

pub mod handoff;
pub mod stopped_turns;

pub mod chat {
    pub use cagents::chat::*;

    mod activity;
    pub(crate) mod claude_metadata;
    mod json_size;
    pub mod native_holder;
    pub mod notification;
    pub mod protocol;
    pub mod runtime;
    pub(crate) mod turn_work;
}

cagents::test_binary_setup!();
