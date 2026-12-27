//! Host-only daemon process supervision: exact-child reaping, subreaper orphan
//! adoption, child exit events, Darwin descendant tracking, hosted-work
//! protection, owned-children teardown, local socket peer-scope ancestry,
//! Linux systemd/cgroup process-scope isolation, and Claude subagent
//! prompt-cache launch settings.

// Track the configured checkout identity in compiler dep-info, including when
// another worktree's source mtimes predate the shared cached artifact.
const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

pub mod adopted_orphans;
pub mod child_events;
pub mod child_reaper;
#[cfg(target_os = "macos")]
pub mod descendants;
pub mod hosted_work;
pub mod owned_children;
mod peer_scope;
#[cfg(target_os = "linux")]
pub use peer_scope::{HostedAncestry, hosted_ancestry};
pub use peer_scope::{peer_process, peer_requires_session_authority};
pub mod process_scope;
pub mod subagent_cache;

cagents::test_binary_setup!();
