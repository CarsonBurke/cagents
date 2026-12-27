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
    update::face::{Here, Question, Status},
};

pub(in crate::host) struct UpdateBoard(Mutex<Board>);

struct Board {
    /// Says of a revision that it is this service's.
    service: uuid::Uuid,
    changes: u64,
    status: Status,
    /// Whoever waits for the next change.
    waiting: Vec<(u64, mpsc::SyncSender<()>)>,
    next: u64,
}

impl Default for UpdateBoard {
    fn default() -> Self {
        Self(Mutex::new(Board {
            service: uuid::Uuid::new_v4(),
            changes: 0,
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

impl Board {
    fn revision(&self) -> String {
        format!("{}-{}", self.service.simple(), self.changes)
    }
}

impl UpdateBoard {
    fn board(&self) -> MutexGuard<'_, Board> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(in crate::host) fn change(&self, edit: impl FnOnce(&mut Status)) {
        let mut board = self.board();
        let before = board.status.clone();
        edit(&mut board.status);
        if board.status != before {
            board.changes += 1;
            for (_, waiting) in &board.waiting {
                // A full channel already wakes whoever it belongs to.
                let _ = waiting.try_send(());
            }
        }
    }

    /// The status as soon as it isn't what the asker knows, or whatever it is
    /// at the end of the hold or once nobody waits for the answer.
    pub(in crate::host) fn answer(
        &self,
        question: &Question,
        cancel: &CancellationToken,
    ) -> Status {
        if let Some(version) = &question.told {
            self.change(|status| {
                status.seen(version);
            });
        }
        let until = Instant::now() + question.hold();
        let known = question.known.as_ref();
        let (wake, woken) = mpsc::sync_channel(1);
        let _cancelled = cancel.register_signal(wake.clone());
        let mut board = self.board();
        let id = board.next;
        board.next += 1;
        board.waiting.push((id, wake));
        while known == Some(&board.revision()) && !cancel.is_cancelled() {
            let Some(left) = until.checked_duration_since(Instant::now()) else {
                break;
            };
            drop(board);
            let _ = woken.recv_timeout(left);
            board = self.board();
        }
        board.waiting.retain(|(waiting, _)| *waiting != id);
        Status {
            revision: board.revision(),
            ..board.status.clone()
        }
    }
}

/// In a native evidence session a file says what the service would find out by
/// itself, so that each state of an update can be looked at without one.
#[cfg(feature = "development")]
pub(in crate::host) fn follow_fixture(board: std::sync::Arc<UpdateBoard>) {
    use std::{path::Path, time::Duration};

    let Some(root) = std::env::var_os("CAGENTS_EVIDENCE_FIXTURE") else {
        return;
    };
    let path = Path::new(&root).join("home/.config/fixture-update-face.json");
    let pause = Duration::from_millis(250);
    let followed = super::service::spawn("update-fixture", pause, move || {
        if let Some(said) = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Status>(&bytes).ok())
        {
            board.change(|status| *status = said);
        }
        std::thread::sleep(pause);
        super::service::Next::Continue
    });
    if let Err(error) = followed {
        tracing::warn!(%error, "the update fixture is not shown");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::face::{Offer, WentBack};
    use std::{sync::Arc, thread};

    fn asked(known: Option<&Status>, hold_seconds: u64) -> Question {
        Question {
            known: known.map(|status| status.revision.clone()),
            told: None,
            hold_seconds,
        }
    }

    #[test]
    fn a_window_hears_of_a_change_and_of_nothing_else() {
        let board = Arc::new(UpdateBoard::default());
        let cancel = CancellationToken::new();
        // Whoever knows nothing is told at once.
        let known = board.answer(&asked(None, 60), &cancel);
        assert_eq!(known.here.running, crate::version());
        // Nothing new by the end: the same answer again.
        assert_eq!(board.answer(&asked(Some(&known), 0), &cancel), known);

        let waiting = thread::spawn({
            let (board, question) = (Arc::clone(&board), asked(Some(&known), 60));
            move || board.answer(&question, &CancellationToken::new())
        });
        while board.board().waiting.is_empty() {
            thread::yield_now();
        }
        board.change(|_| {});
        board.change(|status| {
            status.offer = Some(Offer {
                version: "9.9.9".into(),
                ..Offer::default()
            });
        });
        let told = waiting.join().unwrap();
        assert_eq!(told.offer.unwrap().version, "9.9.9");
        assert!(board.board().waiting.is_empty());
    }

    #[test]
    fn a_window_that_left_is_not_waited_for() {
        let board = UpdateBoard::default();
        let cancel = CancellationToken::new();
        let known = board.answer(&asked(None, 0), &cancel);
        cancel.cancel();
        assert_eq!(board.answer(&asked(Some(&known), 60), &cancel), known);
        assert!(board.board().waiting.is_empty());
    }

    #[test]
    fn what_one_window_told_is_no_news_in_another() {
        let board = UpdateBoard::default();
        board.change(|status| {
            status.here.updated = Some("0.0.1".into());
            status.here.went_back = Some(WentBack {
                version: "9.9.9".into(),
                reason: String::new(),
            });
        });
        let tell = |version: &str| {
            let question = Question {
                told: Some(version.into()),
                ..Question::default()
            };
            board.answer(&question, &CancellationToken::new()).here
        };
        let here = tell(crate::version());
        assert_eq!(here.updated, None);
        assert!(here.went_back.is_some());
        assert_eq!(tell("9.9.9").went_back, None);
    }
}
