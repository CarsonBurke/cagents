//! Admission of root discovery, which reads the checkout off the update thread.
use super::*;

pub(super) use cagents::language_server_root::discover;

pub(super) const MAX_PENDING: usize = 256;
const MAX_WORKERS: usize = 2;
pub(super) const BUSY_REASON: &str = "language-server root discovery is busy; retry this document";

pub(super) fn worker_slots() -> Arc<tokio::sync::Semaphore> {
    static SLOTS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    Arc::clone(SLOTS.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(MAX_WORKERS))))
}
pub(super) fn admission_slots() -> Arc<tokio::sync::Semaphore> {
    static SLOTS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    Arc::clone(SLOTS.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(MAX_PENDING))))
}

#[cfg(any(test, feature = "test-support"))]
pub(super) fn discover_root(path: &Path, worktree: &Path, markers: &[String]) -> PathBuf {
    discover(path, worktree, markers, &AtomicBool::new(false))
        .unwrap_or_else(|| worktree.to_owned())
}
