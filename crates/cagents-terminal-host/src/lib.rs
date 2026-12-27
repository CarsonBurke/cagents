//! The daemon's terminals: each terminal's worker thread, its Ghostty
//! emulator and pseudo-terminal, the holder that keeps it across restarts,
//! and the reactor they share.
//!
//! The terminal host builds on the shared library as though it were still
//! one of its modules: `crate::terminal` is the library's, with the worker's
//! modules beside it, so the moved paths read as they did before.

// Track the configured checkout identity in compiler dep-info, including when
// another worktree's source mtimes predate the shared cached artifact.
const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

use cagents::*;
#[cfg(test)]
use cagents_window_store as persistence;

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

pub mod session_environment;

pub mod terminal {
    pub use cagents::terminal::*;

    mod reactor;
    mod service_init;
    mod worker;

    pub use worker::LastAgentHint;
    pub use worker::ParkedTerminalPromotion;
    #[cfg(any(test, feature = "test-support"))]
    pub use worker::RenderStreamFixture;
    pub use worker::TerminalHandle;
    pub use worker::TerminalRetirement;
    pub use worker::TerminalStartError;
    pub use worker::ViewportAnchor;
    pub use worker::WeakTerminalHandle;
    #[cfg(target_os = "macos")]
    pub use worker::holder::protects_replay as holder_protects_replay;
    pub use worker::holder::{
        inspect as inspect_holder, inspect_current as inspect_current_holder,
        inspect_until as inspect_holder_until,
    };
    pub use worker::recover_orphaned_freezes_in_runtime;
    pub use worker::stop_reading_output;
    pub use worker::sweep_stale_report_sockets;
    pub use worker::{ADOPT_TERMINAL_BEFORE_COMMIT, set_torture_fault_hook};
    pub use worker::{Claimed, InputClaim, InputNumber};
    pub use worker::{InputHandoffRefusal, InputSettling};
    pub use worker::{UpgradePreview, UpgradeSnapshot, UpgradeView};
    #[cfg(any(test, feature = "test-support"))]
    pub use worker::{fail_next_census_for_test, flush_archived_notices};
}

cagents::test_binary_setup!();
