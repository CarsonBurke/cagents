//! The browser panes a window last knew to be the person's, kept beside its
//! saved workspace so a later start without the daemon can still open them.
//!
//! The daemon gives every pane an agent opens a new browser session, so a
//! session the window once knew to be the person's stays the person's: the
//! record can only be stale by naming a pane that has since closed, which
//! opens nothing. A pane it doesn't name waits for the daemon.

use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use serde::{Deserialize, Serialize};

use crate::model::BrowserId;

/// What the file holds.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Record {
    persons: Vec<BrowserId>,
}

/// The file for the window whose workspace is saved at `database`.
pub(super) fn path_beside(database: &Path) -> PathBuf {
    database.with_file_name("browser-owners.json")
}

/// The record at `path`; nothing when it is missing or unreadable, which
/// only means its panes wait for the daemon.
pub(super) fn load(path: &Path) -> HashSet<BrowserId> {
    match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<Record>(&bytes) {
            Ok(record) => record.persons.into_iter().collect(),
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "ignored an unreadable record of the person's browser panes");
                HashSet::new()
            }
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => HashSet::new(),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "could not read the record of the person's browser panes");
            HashSet::new()
        }
    }
}

/// Writes the record off the UI thread. Writes that overlap end with the
/// newest: each writes whatever is newest when it gets its turn.
#[derive(Debug)]
pub(super) struct Writer {
    path: PathBuf,
    /// The newest record and its generation.
    newest: Mutex<(u64, Vec<BrowserId>)>,
    /// The generation on disk, held while writing.
    written: Mutex<u64>,
}

impl Writer {
    pub(super) fn new(path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            path,
            newest: Mutex::new((0, Vec::new())),
            written: Mutex::new(0),
        })
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn save(self: &Arc<Self>, persons: Vec<BrowserId>) {
        {
            let mut newest = self.newest.lock().unwrap_or_else(PoisonError::into_inner);
            newest.0 += 1;
            newest.1 = persons;
        }
        let writer = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("cagents-browser-owners".into())
            .spawn(move || writer.write_newest());
        if let Err(error) = spawned {
            tracing::warn!(%error, "could not start saving the person's browser panes");
        }
    }

    fn write_newest(&self) {
        let mut written = self.written.lock().unwrap_or_else(PoisonError::into_inner);
        let (generation, persons) = {
            let newest = self.newest.lock().unwrap_or_else(PoisonError::into_inner);
            (newest.0, newest.1.clone())
        };
        if generation <= *written {
            return;
        }
        match write(&self.path, &Record { persons }) {
            Ok(()) => *written = generation,
            Err(error) => {
                tracing::warn!(path = %self.path.display(), %error, "could not save the person's browser panes");
            }
        }
    }
}

fn write(path: &Path, record: &Record) -> io::Result<()> {
    let bytes = serde_json::to_vec(record).map_err(io::Error::other)?;
    let partial = path.with_extension("json.partial");
    std::fs::write(&partial, bytes)?;
    std::fs::rename(&partial, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_record_survives_a_restart_and_a_damaged_one_names_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_beside(&directory.path().join("sessions.sqlite3"));
        assert!(load(&path).is_empty());
        let persons = vec![BrowserId::new(), BrowserId::new()];
        let writer = Writer::new(path.clone());
        writer.save(vec![BrowserId::new()]);
        writer.save(persons.clone());
        // Each save's thread writes the newest; wait for the last word.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while load(&path) != persons.iter().copied().collect::<HashSet<_>>() {
            assert!(
                std::time::Instant::now() < deadline,
                "the record was not saved"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::fs::write(&path, b"{not json").unwrap();
        assert!(load(&path).is_empty());
    }
}
