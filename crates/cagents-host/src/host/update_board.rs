//! Where updates stand, for every window, command and phone that shows it.
//!
//! Whoever learns something writes it here: what gets the next version ready,
//! what switches to it, and what hears from the linked computers. All of them
//! only change their own part of [`Status`].

use std::{
    sync::{Mutex, MutexGuard, PoisonError, mpsc},
    time::Instant,
};

use crate::{
    process::CancellationToken,
    update::face::{Here, Status},
};

pub(in crate::host) struct UpdateBoard(Mutex<Board>);

struct Board {
    status: Status,
    /// Whoever waits for the next change.
    waiting: Vec<(u64, mpsc::SyncSender<()>)>,
    next: u64,
}

impl Default for UpdateBoard {
    fn default() -> Self {
        Self(Mutex::new(Board {
            status: Status {
                here: Here {
                    running: crate::version().to_owned(),
                    ..Here::default()
                },
                ..Status::default()
            },
            waiting: Vec::new(),
            next: 0,
        }))
    }
}

impl UpdateBoard {
    fn board(&self) -> MutexGuard<'_, Board> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "for what gets versions ready and switches to them"
        )
    )]
    pub(in crate::host) fn change(&self, edit: impl FnOnce(&mut Status)) {
        let mut board = self.board();
        let before = board.status.clone();
        edit(&mut board.status);
        if board.status != before {
            for (_, waiting) in &board.waiting {
                // A full channel already wakes whoever it belongs to.
                let _ = waiting.try_send(());
            }
        }
    }

    /// The status as soon as it isn't `known`, or whatever it is at `until`
    /// or once nobody waits for the answer.
    pub(in crate::host) fn wait(
        &self,
        known: Option<&Status>,
        cancel: &CancellationToken,
        until: Instant,
    ) -> Status {
        let (wake, woken) = mpsc::sync_channel(1);
        let _cancelled = cancel.register_signal(wake.clone());
        let mut board = self.board();
        let id = board.next;
        board.next += 1;
        board.waiting.push((id, wake));
        while known == Some(&board.status) && !cancel.is_cancelled() {
            let Some(left) = until.checked_duration_since(Instant::now()) else {
                break;
            };
            drop(board);
            let _ = woken.recv_timeout(left);
            board = self.board();
        }
        board.waiting.retain(|(waiting, _)| *waiting != id);
        board.status.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::face::Offer;
    use std::{sync::Arc, thread, time::Duration};

    fn offer(status: &mut Status) {
        status.offer = Some(Offer {
            version: "9.9.9".into(),
            notes: None,
        });
    }

    #[test]
    fn a_window_hears_of_a_change_and_of_nothing_else() {
        let board = Arc::new(UpdateBoard::default());
        let cancel = CancellationToken::new();
        let far = Instant::now() + Duration::from_secs(60);
        // Whoever knows nothing is told at once.
        let known = board.wait(None, &cancel, far);
        assert_eq!(known.here.running, crate::version());
        // Nothing new by the end: the same answer again.
        assert_eq!(board.wait(Some(&known), &cancel, Instant::now()), known);

        let waiting = thread::spawn({
            let (board, known) = (Arc::clone(&board), known.clone());
            move || board.wait(Some(&known), &CancellationToken::new(), far)
        });
        while board.board().waiting.is_empty() {
            thread::yield_now();
        }
        board.change(|_| {});
        board.change(offer);
        let told = waiting.join().unwrap();
        assert_eq!(told.offer.unwrap().version, "9.9.9");
        assert!(board.board().waiting.is_empty());
    }

    #[test]
    fn a_window_that_left_is_not_waited_for() {
        let board = Arc::new(UpdateBoard::default());
        let cancel = CancellationToken::new();
        let known = board.wait(None, &cancel, Instant::now());
        cancel.cancel();
        let far = Instant::now() + Duration::from_secs(60);
        assert_eq!(board.wait(Some(&known), &cancel, far), known);
        assert!(board.board().waiting.is_empty());
    }
}
