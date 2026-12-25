//! Directory leases for repository operations and displayed worktrees.

use std::{io, path::Path, sync::OnceLock};

use cagents_os::{user_runtime::runtime_directory, worktree_protection::acquire};

pub use cagents_os::worktree_protection::Protection;

static DISPLAY_PROTECTION: OnceLock<fn() -> bool> = OnceLock::new();

/// The application registers its process-wide policy before admitting a
/// window or an editor. Both entry points register the same predicate.
#[doc(hidden)]
pub fn register_display_protection(policy: fn() -> bool) {
    DISPLAY_PROTECTION.get_or_init(|| policy);
}

/// Retain cleanup protection for a directory displayed by a local window.
/// A process without a display policy, or one whose policy declines, does
/// not interpret the supplied path on this computer.
pub fn protect(directory: &Path) -> io::Result<Option<Protection>> {
    if !DISPLAY_PROTECTION.get().is_some_and(|allows| allows()) {
        return Ok(None);
    }
    acquire(&runtime_directory()?, directory, false).map(Some)
}

/// Local mutations need directory protection even outside an initialized UI.
/// Callers retain this guard until their commands have returned. What those
/// leave running is covered by the [`Protection::retained_child_files`] it
/// inherited.
pub fn protect_operation(directory: &Path) -> io::Result<Protection> {
    acquire(&runtime_directory()?, directory, false)
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;

    #[test]
    fn headless_display_protection_does_not_resolve_paths() {
        let dir = tempfile::tempdir().unwrap();
        assert!(protect(&dir.path().join("missing")).unwrap().is_none());
    }
}
