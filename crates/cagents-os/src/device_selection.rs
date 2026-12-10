//! Whether this process acts for another computer.
//!
//! The shared library's `device` module records it when it selects a remote
//! device. It is kept apart from the connection machinery there so the
//! low-level filesystem and process modules can refuse local work for a
//! remote window without depending on it.

use std::sync::atomic::{AtomicBool, Ordering};

static REMOTE: AtomicBool = AtomicBool::new(false);

pub fn select_remote() {
    REMOTE.store(true, Ordering::Release);
}

/// Whether a remote device is selected, so this computer's files and
/// processes are not the window's.
pub fn is_remote() -> bool {
    REMOTE.load(Ordering::Acquire)
}
