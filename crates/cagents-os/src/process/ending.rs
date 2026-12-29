//! Whether a process that can't be read is only ending. Darwin refuses the
//! arguments of a live process it protects and those of one that is exiting
//! with the same `EINVAL`, so the refusal alone says neither.

use std::{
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

const PAUSE: Duration = Duration::from_millis(1);

/// Waits until `deadline` for a process that is exiting to end, and answers
/// what it was last seen as. One that runs is not waited for. The first look
/// is taken even after the deadline.
pub(super) fn settle(
    mut look: impl FnMut() -> io::Result<Stage>,
    deadline: Instant,
) -> io::Result<Stage> {
    loop {
        let stage = look()?;
        if stage != Stage::Exiting || Instant::now() >= deadline {
            return Ok(stage);
        }
        std::thread::sleep(PAUSE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What settling answers for these looks in turn, and how many it took.
    fn settled(looks: &[Stage], patience: Duration) -> (Stage, usize) {
        let mut taken = 0;
        let stage = settle(
            || {
                let stage = looks[taken.min(looks.len() - 1)];
                taken += 1;
                Ok(stage)
            },
            Instant::now() + patience,
        )
        .unwrap();
        (stage, taken)
    }

    #[test]
    fn an_exiting_process_counts_as_ended_only_once_it_has() {
        use Stage::{Ended, Exiting, Running};
        let long = Duration::from_secs(30);
        assert_eq!(settled(&[Ended], long), (Ended, 1));
        assert_eq!(settled(&[Exiting, Exiting, Ended], long), (Ended, 3));
        // It may still be writing, so running out of patience proves nothing.
        assert_eq!(settled(&[Exiting], Duration::ZERO), (Exiting, 1));
        // A process that runs is reported at once, however it can't be read.
        assert_eq!(settled(&[Running], long), (Running, 1));
        // The pid went to another process, which runs.
        assert_eq!(settled(&[Exiting, Running], long), (Running, 2));
    }

    #[test]
    fn a_process_table_that_cannot_be_read_proves_no_end() {
        let error = settle(
            || Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            Instant::now(),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }
}
