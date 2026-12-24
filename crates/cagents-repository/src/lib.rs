//! GitHub and repository state beneath the shared library: repository and
//! pull-request identities, the shared pull-request status service and the
//! content checks for a worktree.
//!
//! It names nothing in the shared library, so editing the application does
//! not recompile it. The shared library re-exports each module under its old
//! path.

pub mod commands;
pub mod git;
pub mod git_read;
pub mod git_requirement;
// The CLI links it for the phone's bridge; its tests run in the other lanes.
#[cfg(any(feature = "host", feature = "ui", not(test)))]
pub mod github;
pub mod github_identity;
#[doc(hidden)]
pub mod github_rate_limit;
pub mod github_status;
#[doc(hidden)]
pub mod peer_encoding;
pub mod project_location;
pub mod review;
pub mod timestamp;
pub mod worktree_cleanup;
pub mod worktree_content;

/// Shared Work board data and classification.
pub mod work;

use cagents_os::{process, user_runtime};

/// Clone-local default shared by the local and device creation paths.
pub const DEFAULT_MANAGED_WORKTREE_DIRECTORY: &str = ".worktrees/";

// The host lane's killed-owner fixture runs beneath the supervisor the
// shared library's tests use.
#[cfg(all(test, feature = "host", target_os = "linux"))]
#[path = "../../../tests/support/retained_fixture.rs"]
mod retained_fixture;
