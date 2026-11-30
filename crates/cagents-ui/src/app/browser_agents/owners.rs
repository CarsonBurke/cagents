//! Whose the window's browser panes are, as far as it knows for certain,
//! kept beside its saved workspace so a later start without the daemon can
//! still open them: the person's in the person's profile, an agent's in its
//! lineage's.
//!
//! The daemon gives every pane an agent opens a new browser session, and the
//! person's panes get theirs from the window, so a session's owner never
//! changes: the record can only be stale by naming a pane that has since
//! closed, which opens nothing. A pane it doesn't name waits for the daemon.

use std::{
    collections::{HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use serde::{Deserialize, Serialize};

use crate::{agent_execution::Lineage, model::BrowserId};

/// Whose browser sessions the window knows.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Known {
    pub persons: HashSet<BrowserId>,
    pub agents: HashMap<BrowserId, Lineage>,
}

/// What the file holds.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Record {
    persons: Vec<BrowserId>,
    /// Missing from a record written before agents' panes were kept, which
    /// may have left one out.
    #[serde(default)]
    agents: Option<Vec<RecordedAgent>>,
}

#[derive(Debug, Serialize, Deserialize)]
struct RecordedAgent {
    browser: BrowserId,
    lineage: Lineage,
}

impl From<Record> for Known {
    fn from(record: Record) -> Self {
        Self {
            persons: record.persons.into_iter().collect(),
            agents: record
                .agents
                .into_iter()
                .flatten()
                .map(|agent| (agent.browser, agent.lineage))
                .collect(),
        }
    }
}

impl From<&Known> for Record {
    fn from(known: &Known) -> Self {
        let mut persons: Vec<BrowserId> = known.persons.iter().copied().collect();
        persons.sort_unstable_by_key(|browser| browser.to_string());
        let mut agents: Vec<RecordedAgent> = known
            .agents
            .iter()
            .map(|(browser, lineage)| RecordedAgent {
                browser: *browser,
                lineage: *lineage,
            })
            .collect();
        agents.sort_unstable_by_key(|agent| agent.browser.to_string());
        Self {
            persons,
            agents: Some(agents),
        }
    }
}

/// The file for the window whose workspace is saved at `database`.
pub(super) fn path_beside(database: &Path) -> PathBuf {
    database.with_file_name("browser-owners.json")
}

/// The record at `path`, and whether it is whole: one that is missing,
/// unreadable, or from before agents' panes were kept may leave out an
/// agent's pane, so a pane it doesn't name waits for the daemon. What a
/// record from before agents' panes names of the person's still holds.
pub(super) fn load(path: &Path) -> (Known, bool) {
    match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<Record>(&bytes) {
            Ok(record) => {
                let whole = record.agents.is_some();
                (record.into(), whole)
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "ignored an unreadable record of whose browser panes are whose");
                (Known::default(), false)
            }
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => (Known::default(), false),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "could not read the record of whose browser panes are whose");
            (Known::default(), false)
        }
    }
}

/// Writes the record off the UI thread. Writes that overlap end with the
/// newest: each writes whatever is newest when it gets its turn.
#[derive(Debug)]
pub(super) struct Writer {
    path: PathBuf,
    /// The newest record and its generation.
    newest: Mutex<(u64, Known)>,
    /// The generation on disk, held while writing.
    written: Mutex<u64>,
}

impl Writer {
    pub(super) fn new(path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            path,
            newest: Mutex::new((0, Known::default())),
            written: Mutex::new(0),
        })
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn save(self: &Arc<Self>, known: Known) {
        {
            let mut newest = self.newest.lock().unwrap_or_else(PoisonError::into_inner);
            newest.0 += 1;
            newest.1 = known;
        }
        let writer = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("cagents-browser-owners".into())
            .spawn(move || writer.write_newest());
        if let Err(error) = spawned {
            tracing::warn!(%error, "could not start saving whose browser panes are whose");
        }
    }

    fn write_newest(&self) {
        let mut written = self.written.lock().unwrap_or_else(PoisonError::into_inner);
        let (generation, known) = {
            let newest = self.newest.lock().unwrap_or_else(PoisonError::into_inner);
            (newest.0, newest.1.clone())
        };
        if generation <= *written {
            return;
        }
        match write(&self.path, &Record::from(&known)) {
            Ok(()) => *written = generation,
            Err(error) => {
                tracing::warn!(path = %self.path.display(), %error, "could not save whose browser panes are whose");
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
        assert_eq!(load(&path), (Known::default(), false));
        let known = Known {
            persons: HashSet::from([BrowserId::new(), BrowserId::new()]),
            agents: HashMap::from([(BrowserId::new(), Lineage(crate::model::TerminalId::new()))]),
        };
        let writer = Writer::new(path.clone());
        writer.save(Known {
            persons: HashSet::from([BrowserId::new()]),
            ..Known::default()
        });
        writer.save(known.clone());
        // Each save's thread writes the newest; wait for the last word.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while load(&path) != (known.clone(), true) {
            assert!(
                std::time::Instant::now() < deadline,
                "the record was not saved"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // A record from before agents were kept names only the person's.
        let person = BrowserId::new();
        std::fs::write(&path, format!(r#"{{"persons":["{person}"]}}"#)).unwrap();
        assert_eq!(
            load(&path),
            (
                Known {
                    persons: HashSet::from([person]),
                    ..Known::default()
                },
                false
            )
        );
        std::fs::write(&path, b"{not json").unwrap();
        assert_eq!(load(&path), (Known::default(), false));
    }
}
