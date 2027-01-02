// Track the configured checkout identity in compiler dep-info, including when
// another worktree's source mtimes predate the shared cached artifact.
const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

/// The version this executable reports about itself: the product version plus
/// the build metadata it was compiled with (`0.1.3+local.3d80e6d`), or the bare
/// product version for a release build. Use this to verify an installed build's
/// identity; ignore its metadata only when ordering published release versions.
///
/// An executable states it with [`stamp_version!`], which records it before
/// `main`; in one that never does, such as a unit test, this is
/// `<product version>+unstamped`.
pub fn version() -> &'static str {
    build_version::current()
}

#[doc(hidden)]
pub mod build_version;
#[doc(hidden)]
pub mod names;
#[doc(hidden)]
pub mod native_chat_capacity;
pub mod search_match;
// Workspace fixtures share this support. Dependency builds use only part of it.
#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code))]
#[doc(hidden)]
pub mod test_fixture;

pub mod account;
pub mod agent;
pub mod agent_execution;
pub mod artifact;
pub mod automations;
pub mod browser_agent;
pub mod candidates;
pub mod chat;
#[cfg(any(feature = "ui", feature = "host", not(test)))]
pub mod chat_pictures;
#[cfg(any(feature = "ui", feature = "host"))]
pub mod clone_recipe;
pub mod close_proof;
pub mod commands;
pub use cagents_os::companion;
pub mod control;
pub mod conversation_search;
#[doc(hidden)]
pub mod daemon;
#[cfg(feature = "ui")]
#[doc(hidden)]
pub mod daemon_health;
#[doc(hidden)]
pub use cagents_os::descriptor;
pub use cagents_os::descriptor_frame;
/// The open-descriptor limit of a process that holds many daemon connections:
/// the daemon, and any process connected to a device through SSH.
pub mod descriptor_limit;
pub mod device;
use cagents_os::device_selection;
pub mod device_service;
pub mod device_stats;
pub mod device_trust;
pub mod diagnostics;
pub use cagents_os::digest;
pub mod document_link;
#[cfg(any(feature = "ui", feature = "host"))]
pub mod file_read;
#[cfg(any(feature = "ui", feature = "host"))]
pub mod file_search;
#[cfg(any(feature = "ui", feature = "host"))]
#[doc(hidden)]
pub mod file_url;
#[cfg(any(feature = "ui", feature = "host"))]
pub mod file_watch;
pub mod folder_names;
#[doc(hidden)]
pub use cagents_os::filesystem_recovery_context;
#[cfg(all(
    any(test, feature = "test-support"),
    feature = "host",
    target_os = "linux"
))]
#[doc(hidden)]
pub mod fixture_startup;
#[doc(hidden)]
pub use cagents_os::flock;
pub use cagents_os::fs_safety;
pub use cagents_os::fs_watch;
pub use cagents_os::git_marker;
pub use cagents_os::heap;
#[doc(hidden)]
pub use cagents_os::loopback as os_loopback;
// The CLI links this and `repository` for the phone's bridge, which asks the
// daemon's Git; their tests run in the lanes that run Git themselves.
#[cfg(any(feature = "ui", feature = "host", not(test)))]
pub mod github;
pub use cagents_repository::git_requirement;
pub use cagents_repository::github_identity;
pub use cagents_repository::github_status;
#[cfg(any(feature = "ui", feature = "host"))]
pub mod github_sign_in;
pub mod hidden_text;
/// The installation on disk: its versions, moving between them and going back.
pub use cagents_install as install;
#[doc(hidden)]
pub mod install_guard;
use cagents_os::instance_identity;
pub mod instance;
pub mod layout_metrics;
#[cfg(any(feature = "ui", feature = "host"))]
#[doc(hidden)]
pub mod lineage_birth;
pub mod linear;
pub mod location;
#[cfg(any(feature = "ui", feature = "host"))]
mod login_script;
pub mod markdown_syntax;
pub mod mobile;
pub mod model;
pub mod model_catalog;
pub mod moment;
/// What a new agent starts with, wherever it starts.
pub mod new_agents;
pub mod notifications;
#[doc(hidden)]
pub mod path_watch;
pub mod performance;
// UI unit tests that exercise private repository paths use
// the window store source directly to avoid a dependency back to this crate.
#[cfg(all(test, feature = "ui"))]
#[allow(dead_code)]
#[path = "../crates/cagents-window-store/src/damaged_database.rs"]
mod damaged_database;
#[cfg(all(test, feature = "ui"))]
#[path = "persistence_fixture.rs"]
mod persistence;
#[doc(hidden)]
pub use cagents_os::hosted_peer;
#[cfg(feature = "host")]
pub use cagents_os::peer_confinement;
pub use cagents_os::pinned_process;
pub use cagents_os::process;
pub mod project_catalog;
pub mod project_location;
pub mod project_sessions;
pub mod prompt_data;
pub mod proposals;
#[cfg(any(feature = "ui", feature = "host"))]
pub mod pull_request_checkout;
#[cfg(any(feature = "ui", feature = "host"))]
#[doc(hidden)]
pub mod read_only_database;
pub use cagents_os::recovery_authority;
#[cfg(any(feature = "ui", feature = "host", not(test)))]
pub mod repository;
#[cfg(feature = "ui")]
pub mod review_cache;
pub mod revision;
#[doc(hidden)]
pub use cagents_os::secure_file;
mod selected_file_path;
pub mod serving_version;
pub mod settings;
pub mod terminal;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use cagents_os::test_timing;
#[cfg(all(
    any(test, feature = "test-support"),
    any(feature = "host", feature = "ui")
))]
#[doc(hidden)]
pub mod test_tracing;
#[doc(hidden)]
pub mod transcript_cache;
#[cfg(any(feature = "ui", feature = "host"))]
pub mod transcript_location;
pub mod unified_diff;
pub mod update;
pub mod upgrade;
pub mod usage;
#[doc(hidden)]
pub use cagents_os::user_runtime;
pub mod git_lock;
pub mod work;
pub mod worktree_cleanup;
pub use cagents_os::window_words;
use cagents_os::worktree_protection;
pub use cagents_repository::worktree_content;
#[cfg(any(feature = "ui", feature = "host"))]
pub mod worktree_creation;
pub mod worktree_deletion;
pub mod worktree_setup;
#[cfg(any(feature = "ui", feature = "host", not(test)))]
pub mod worktree_snapshot;
pub use terminal::ipc as terminal_ipc;
/// The shared half of the sidebar model. Ungated: the CLI mutates it, the
/// daemon owns it and the UI mirrors it, so all three lanes name these types.
pub mod workspace_model;
