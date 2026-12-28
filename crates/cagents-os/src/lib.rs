//! The operating-system layer the rest of cagents stands on: descriptors,
//! processes, locks, the runtime directory and the filesystem operations
//! that resist a concurrently changing tree.
//!
//! It names nothing above it, so editing the application never recompiles
//! it. The shared library re-exports each module under its old path.

pub mod browser_devtools;
pub mod companion;
pub mod credentials;
#[doc(hidden)]
pub mod descriptor;
pub mod descriptor_frame;
#[doc(hidden)]
pub mod device_selection;
/// Hashes as the lowercase hex that names files, records and locks on disk.
pub mod digest;
#[doc(hidden)]
pub mod filesystem_recovery_context;
#[doc(hidden)]
pub mod flock;
pub mod fs_safety;
/// Watches on open files that wake only the subscribers of the changed inode.
pub mod fs_watch;
pub mod git_marker;
pub mod heap;
pub mod hosted_peer;
pub mod instance_identity;
pub mod loopback;
#[cfg(feature = "host")]
pub mod peer_confinement;
pub mod pinned_process;
pub mod process;
pub mod recovery_authority;
#[doc(hidden)]
pub mod secure_file;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_timing;
#[doc(hidden)]
pub mod user_runtime;
pub mod window_words;
#[doc(hidden)]
pub mod worktree_protection;
