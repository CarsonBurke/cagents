//! How a platform thread hands the shell what one turn of its loop read.

use crate::futures::futures::channel::mpsc;

/// Queues `items` for the shell, then wakes its event loop, unless there are
/// none. The wake comes last, so the iteration it starts finds them all and
/// ends with the update that handles them.
///
/// A turn that read nothing for the shell must leave no trace. The SCTK
/// thread used to queue an `AboutToWait` on every turn, and each ran an
/// update inside whichever winit callback was draining the queue. Redraws
/// and input waited until the queue ran dry.
pub fn hand_over<T>(
    sender: &mpsc::UnboundedSender<T>,
    items: impl IntoIterator<Item = T>,
    wake_up: impl FnOnce(),
) {
    let mut queued = false;
    for item in items {
        queued |= sender.unbounded_send(item).is_ok();
    }
    if queued {
        wake_up();
    }
}
