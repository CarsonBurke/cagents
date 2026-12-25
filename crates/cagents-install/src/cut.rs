//! Stops a test's changes after a number of them, as a power cut does: from
//! then on nothing changes any more.

use std::cell::Cell;

thread_local! {
    static LEFT: Cell<Option<u32>> = const { Cell::new(None) };
    static STOPPED: Cell<bool> = const { Cell::new(false) };
}

/// Lets `changes` more changes happen on this thread.
pub(crate) fn after(changes: u32) {
    LEFT.set(Some(changes));
}

/// Lets every change happen again. Returns whether one was stopped.
pub(crate) fn never() -> bool {
    LEFT.set(None);
    STOPPED.take()
}

/// Whether the change that is about to happen still does.
pub(crate) fn here() -> std::io::Result<()> {
    match LEFT.get() {
        Some(0) => {
            STOPPED.set(true);
            Err(std::io::Error::other("cut off"))
        }
        left => {
            LEFT.set(left.map(|left| left - 1));
            Ok(())
        }
    }
}
