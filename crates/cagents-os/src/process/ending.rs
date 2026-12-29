//! Whether a process that can't be read is only ending. Darwin refuses the
//! arguments of a live process it protects and those of one that is exiting
//! with the same `EINVAL`, so the refusal alone says neither.

use std::{
    cell::Cell,
    io,
    time::{Duration, Instant},
};

/// Where a process is in its life, by the kernel's own process table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Running,
    /// It has begun to exit. Its threads may still be finishing a call and its
    /// files may still be open.
    Exiting,
    /// It is a zombie, or nothing holds its pid.
    Ended,
}

/// How long one look at the processes waits in all for those that are exiting.
pub const PATIENCE: Duration = Duration::from_millis(1500);

const PAUSE: Duration = Duration::from_millis(1);

/// What is left of the time that the looks sharing it may wait for processes
/// that are exiting. Only waiting uses it up, so one process that hangs in its
/// exit costs them all no more than this together, and looks that find nobody
/// exiting leave it whole for the next.
#[derive(Debug)]
pub struct Patience {
    left: Cell<Duration>,
    deadline: Option<Instant>,
}

impl Patience {
    pub fn new(left: Duration) -> Self {
        Self {
            left: Cell::new(left),
            deadline: None,
        }
    }

    /// None of it lasts past `deadline`.
    #[must_use]
    pub fn until(self, deadline: Instant) -> Self {
        Self {
            deadline: Some(deadline),
            ..self
        }
    }

    fn left(&self) -> Duration {
        let left = self.left.get();
        self.deadline.map_or(left, |deadline| {
            left.min(deadline.saturating_duration_since(Instant::now()))
        })
    }

    /// Waits a moment, or answers `false` if nothing is left.
    fn pause(&self) -> bool {
        let left = self.left();
        if left.is_zero() {
            return false;
        }
        let begun = Instant::now();
        std::thread::sleep(PAUSE.min(left));
        self.left
            .set(self.left.get().saturating_sub(begun.elapsed()));
        true
    }
}

/// Waits for a process that is exiting to end while there is `patience`, and
/// answers what it was last seen as. One that runs is not waited for. The
/// first look is taken even with no patience left.
pub(super) fn settle(
    mut look: impl FnMut() -> io::Result<Stage>,
    patience: &Patience,
) -> io::Result<Stage> {
    loop {
        let stage = look()?;
        if stage != Stage::Exiting || !patience.pause() {
            return Ok(stage);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(30);

    /// What settling answers for these looks in turn, and how many it took.
    fn settled(looks: &[Stage], patience: &Patience) -> (Stage, usize) {
        let mut taken = 0;
        let stage = settle(
            || {
                let stage = looks[taken.min(looks.len() - 1)];
                taken += 1;
                Ok(stage)
            },
            patience,
        )
        .unwrap();
        (stage, taken)
    }

    #[test]
    fn an_exiting_process_counts_as_ended_only_once_it_has() {
        use Stage::{Ended, Exiting, Running};
        let long = Patience::new(LONG);
        assert_eq!(settled(&[Ended], &long), (Ended, 1));
        assert_eq!(settled(&[Exiting, Exiting, Ended], &long), (Ended, 3));
        // It may still be writing, so running out of patience proves nothing.
        assert_eq!(
            settled(&[Exiting], &Patience::new(Duration::ZERO)),
            (Exiting, 1)
        );
        // A process that runs is reported at once, however it can't be read.
        assert_eq!(settled(&[Running], &long), (Running, 1));
        // The pid went to another process, which runs.
        assert_eq!(settled(&[Exiting, Running], &long), (Running, 2));
    }

    #[test]
    fn looks_share_one_wait_which_only_an_exit_uses_up() {
        use Stage::{Ended, Exiting, Running};
        let shared = Patience::new(Duration::from_millis(20));
        for _ in 0..100 {
            assert_eq!(settled(&[Running], &shared), (Running, 1));
            assert_eq!(settled(&[Ended], &shared), (Ended, 1));
        }
        assert_eq!(shared.left(), Duration::from_millis(20));
        // One that hangs takes all of it, and the next look waits no more.
        let (stage, looks) = settled(&[Exiting], &shared);
        assert_eq!(stage, Exiting);
        assert!(looks > 1);
        assert_eq!(shared.left(), Duration::ZERO);
        assert_eq!(settled(&[Exiting], &shared), (Exiting, 1));
        assert_eq!(settled(&[Ended], &shared), (Ended, 1));
    }

    #[test]
    fn no_wait_outlasts_the_deadline_it_was_given() {
        let late = Patience::new(LONG).until(Instant::now());
        assert_eq!(settled(&[Stage::Exiting], &late), (Stage::Exiting, 1));
    }

    #[test]
    fn a_process_table_that_cannot_be_read_proves_no_end() {
        let error = settle(
            || Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            &Patience::new(LONG),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }
}
