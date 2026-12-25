//! Whether a window stops right after it opens, each time.
//!
//! A window opens on what it showed last. If showing that ends cagents, so
//! would every start from then on, and the person could never open it again.

use std::{
    io::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

/// How many starts in a row have to end this way before the window opens
/// without what it showed.
const STOPPED_ENOUGH: u64 = 2;

/// How long a window has to stay open to have opened.
const OPENED_AFTER: Duration = Duration::from_secs(30);

/// A window that is opening. It is marked beside its saved data until it has
/// stayed open for a while or closed in order; one that crashed or was killed
/// before leaves the mark.
#[derive(Clone)]
pub struct Opening {
    mark: Arc<Mark>,
    /// How many starts before this one left theirs.
    stopped: u64,
}

struct Mark(PathBuf);

impl Opening {
    /// Marks the window whose saved data is at `database` as opening.
    pub fn of(database: &Path) -> std::io::Result<Self> {
        let mut path = database.as_os_str().to_owned();
        path.push(".opening");
        let mark = Mark(path.into());
        // One byte for each start.
        let mut file = crate::secure_file::open_private_append_file(&mark.0)?;
        let stopped = file.metadata()?.len();
        file.write_all(b".")?;
        Ok(Self {
            mark: Arc::new(mark),
            stopped,
        })
    }

    /// Whether what the window showed last seems to end it.
    pub fn keeps_stopping(&self) -> bool {
        self.stopped >= STOPPED_ENOUGH
    }

    /// The window is on screen, so it only has to stay there.
    pub fn shown(self) {
        let waits = std::thread::Builder::new()
            .name("cagents-opened".into())
            .spawn(move || {
                std::thread::sleep(OPENED_AFTER);
                self.mark.remove();
            });
        if let Err(error) = waits {
            tracing::warn!(%error, "this window stays marked as opening until it closes");
        }
    }

    /// The window closed or couldn't open, and nothing ended it.
    pub fn over(&self) {
        self.mark.remove();
    }
}

impl Mark {
    fn remove(&self) {
        if let Err(error) = std::fs::remove_file(&self.0)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "could not unmark this window as opening");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_keeps_stopping_only_after_two_starts_in_a_row_ended_early() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("sessions.sqlite3");
        let start = || Opening::of(&database).unwrap();

        // Dropped without a word, as a crash leaves it.
        assert!(!start().keeps_stopping());
        assert!(!start().keeps_stopping());
        assert!(start().keeps_stopping());
        // It opened on Home this time, and stops all the same.
        let again = start();
        assert!(again.keeps_stopping());
        again.over();
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);

        assert!(!start().keeps_stopping());
        start().over();
        assert!(!start().keeps_stopping());
    }
}
