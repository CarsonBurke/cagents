//! What a window holds that its next process must show again: text as it is
//! typed, the place in each conversation, the caret, open dialogs.
//!
//! The window's own store takes complete snapshots, each of which copies the
//! workspace on the UI thread, so it follows at most every second or so. This
//! file takes single values and has them on disk within [`WRITE_AFTER`], so a
//! window can be ended at any instant: by an update that replaces it, a crash
//! or a kill. It is a file of its own, so its writes never wait for a snapshot
//! being written, and no migration of the window's store concerns it.
//!
//! Each value is JSON under a key, such as a pane, and a facet, such as what
//! is typed in it. Facets are added, never changed in meaning: another version
//! of cagents, older or newer, reads this file after an update or its undoing.

use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use serde::{Serialize, de::DeserializeOwned};

use super::{
    DEFAULT_BUSY_TIMEOUT, Result, StoreError, configure_connection, enforce_private_database,
    enforce_sqlite_sidecars, is_damaged, prepare_private_database, sqlite_sidecar_path,
};
use crate::model::CardId;

const SCHEMA: u32 = 1;
const FILE: &str = "carried.sqlite3";

/// How long a change waits for others to be written with it.
const WRITE_AFTER: Duration = Duration::from_millis(80);
/// What each MiB waiting adds to that, so that typing in a very long text
/// doesn't rewrite all of it twelve times a second.
const WRITE_AFTER_PER_MIB: Duration = Duration::from_millis(200);
/// How often what is written is also made to survive a power cut.
const SYNC_AFTER: Duration = Duration::from_secs(1);
const RETRY_AFTER: Duration = Duration::from_secs(2);

/// What a value belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CarriedKey {
    Window,
    Card(CardId),
}

impl CarriedKey {
    fn name(self) -> String {
        match self {
            Self::Window => "window".into(),
            Self::Card(card) => format!("card:{card}"),
        }
    }

    fn parse(name: &str) -> Option<Self> {
        if name == "window" {
            return Some(Self::Window);
        }
        name.strip_prefix("card:")?.parse().ok().map(Self::Card)
    }
}

/// One value as it was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarriedValue {
    json: String,
    /// A version of cagents that doesn't know this facet has had the window
    /// open since. What the window's store holds of the same thing may then
    /// be newer.
    pub missed: bool,
}

/// Everything carried, as a window reads it once while it starts.
#[derive(Debug, Clone, Default)]
pub struct CarriedState(HashMap<(CarriedKey, String), CarriedValue>);

impl CarriedState {
    /// Takes a value out. One that this version can't read counts as none.
    pub fn take<T: DeserializeOwned>(
        &mut self,
        key: CarriedKey,
        facet: &'static str,
    ) -> Option<(T, bool)> {
        let value = self.0.remove(&(key, facet.to_owned()))?;
        match serde_json::from_str(&value.json) {
            Ok(read) => Some((read, value.missed)),
            Err(error) => {
                tracing::warn!(facet, %error, "could not read a carried value");
                None
            }
        }
    }

    /// The cards that `facet` is carried for.
    pub fn cards(&self, facet: &'static str) -> Vec<CardId> {
        self.0
            .keys()
            .filter(|(_, carried)| carried == facet)
            .filter_map(|(key, _)| match key {
                CarriedKey::Card(card) => Some(*card),
                CarriedKey::Window => None,
            })
            .collect()
    }

    /// What `database`'s window carries, read beside a window that has it
    /// open. Changes nothing.
    pub fn read(database: &Path) -> Result<Self> {
        let path = carried_path(database);
        if !path.try_exists()? {
            return Ok(Self::default());
        }
        let connection = Connection::open_with_flags(
            crate::secure_file::sqlite_path(&path),
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        connection.busy_timeout(DEFAULT_BUSY_TIMEOUT)?;
        check_schema(&connection)?;
        Self::load(&connection)
    }

    fn load(connection: &Connection) -> Result<Self> {
        let mut statement = connection.prepare("SELECT key, facet, value, missed FROM carried")?;
        let mut rows = statement.query([])?;
        let mut state = HashMap::new();
        while let Some(row) = rows.next()? {
            // A key of a kind this version doesn't know stays in the file.
            let Some(key) = CarriedKey::parse(&row.get::<_, String>(0)?) else {
                continue;
            };
            state.insert(
                (key, row.get(1)?),
                CarriedValue {
                    json: row.get(2)?,
                    missed: row.get(3)?,
                },
            );
        }
        Ok(Self(state))
    }
}

#[derive(Debug, Default)]
struct Waiting {
    /// `None` removes the value.
    changes: BTreeMap<(CarriedKey, &'static str), Option<String>>,
    bytes: usize,
    since: Option<Instant>,
    /// Counts what was handed over and what is on disk, for [`Carried::flush`].
    handed_over: u64,
    written: u64,
    failures: u64,
    flushing: bool,
    over: bool,
}

/// A window's carried values. Handing one over never waits for the disk.
pub struct Carried {
    waiting: Arc<(Mutex<Waiting>, Condvar)>,
    worker: Option<thread::JoinHandle<()>>,
    /// What each value was last handed over as.
    known: Mutex<HashMap<(CarriedKey, &'static str), u64>>,
}

impl std::fmt::Debug for Carried {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Carried").finish_non_exhaustive()
    }
}

fn carried_path(database: &Path) -> PathBuf {
    database.with_file_name(FILE)
}

impl Carried {
    /// Opens what the window of `database` carries, which only that window
    /// may do. `facets` are all that this version keeps up to date.
    pub fn open(database: &Path, facets: &[&'static str]) -> Result<(Self, CarriedState)> {
        let path = carried_path(database);
        let (connection, state) = match open(&path, facets) {
            // It holds nothing older than the last second or so that the
            // window's own store doesn't.
            Err(error) if is_damaged(&error) => {
                tracing::error!(%error, "replacing a damaged file of carried state");
                for suffix in ["-wal", "-shm", ""] {
                    match std::fs::remove_file(sqlite_sidecar_path(&path, suffix)) {
                        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                            return Err(error.into());
                        }
                        _ => {}
                    }
                }
                open(&path, facets)?
            }
            opened => opened?,
        };
        let waiting = Arc::new((Mutex::new(Waiting::default()), Condvar::new()));
        let shared = Arc::clone(&waiting);
        let worker = thread::Builder::new()
            .name("cagents-carried".into())
            .spawn(move || write_changes(connection, &path, &shared))?;
        Ok((
            Self {
                waiting,
                worker: Some(worker),
                known: Mutex::default(),
            },
            state,
        ))
    }

    /// Keeps `value` in place of what was carried. The same value again costs
    /// no write.
    pub fn keep<T: Serialize>(&self, key: CarriedKey, facet: &'static str, value: &T) {
        match serde_json::to_string(value) {
            Ok(json) => self.hand_over(key, facet, Some(json)),
            Err(error) => tracing::error!(facet, %error, "could not carry a value"),
        }
    }

    /// Carries nothing under `facet` any more.
    pub fn forget(&self, key: CarriedKey, facet: &'static str) {
        self.hand_over(key, facet, None);
    }

    fn hand_over(&self, key: CarriedKey, facet: &'static str, json: Option<String>) {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        json.hash(&mut hasher);
        let hash = hasher.finish();
        let Ok(mut known) = self.known.lock() else {
            return;
        };
        if known.insert((key, facet), hash) == Some(hash) {
            return;
        }
        drop(known);
        let (lock, changed) = &*self.waiting;
        let Ok(mut waiting) = lock.lock() else {
            return;
        };
        waiting.bytes += json.as_ref().map_or(0, String::len);
        if let Some(Some(replaced)) = waiting.changes.insert((key, facet), json) {
            waiting.bytes -= replaced.len();
        }
        waiting.handed_over += 1;
        // The writer sleeps out the wait of the first change by itself.
        if waiting.since.is_none() {
            waiting.since = Some(Instant::now());
            changed.notify_all();
        }
    }

    /// Writes everything handed over so far at once and waits for it, at most
    /// `limit`. Whether it is all on disk.
    pub fn flush(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        let (lock, changed) = &*self.waiting;
        let Ok(mut waiting) = lock.lock() else {
            return false;
        };
        let (wanted, failures) = (waiting.handed_over, waiting.failures);
        while waiting.written < wanted {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || waiting.failures != failures {
                return false;
            }
            waiting.flushing = true;
            changed.notify_all();
            match changed.wait_timeout(waiting, left) {
                Ok((next, _)) => waiting = next,
                Err(_) => return false,
            }
        }
        true
    }
}

impl Drop for Carried {
    fn drop(&mut self) {
        if let Ok(mut waiting) = self.waiting.0.lock() {
            waiting.over = true;
        }
        self.waiting.1.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn check_schema(connection: &Connection) -> Result<u32> {
    let found: u32 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if found > SCHEMA {
        return Err(StoreError::UnsupportedSchema {
            found,
            supported: SCHEMA,
        });
    }
    Ok(found)
}

fn open(path: &Path, facets: &[&'static str]) -> Result<(Connection, CarriedState)> {
    prepare_private_database(path)?;
    let mut connection = Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(DEFAULT_BUSY_TIMEOUT)?;
    let found = check_schema(&connection)?;
    configure_connection(&connection, DEFAULT_BUSY_TIMEOUT)?;
    enforce_sqlite_sidecars(path)?;
    if found == 0 {
        connection.execute_batch(
            "BEGIN IMMEDIATE;
             CREATE TABLE IF NOT EXISTS carried (
                key TEXT NOT NULL,
                facet TEXT NOT NULL,
                value TEXT NOT NULL,
                missed INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY(key, facet)
             ) STRICT, WITHOUT ROWID;
             PRAGMA user_version = 1;
             COMMIT;",
        )?;
    }
    enforce_private_database(path)?;
    enforce_sqlite_sidecars(path)?;
    let state = CarriedState::load(&connection)?;
    let known = serde_json::to_string(facets).expect("facets are strings");
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute(
        "UPDATE carried SET missed = 1
         WHERE missed = 0 AND facet NOT IN (SELECT value FROM json_each(?1))",
        [known],
    )?;
    transaction.commit()?;
    Ok((connection, state))
}

fn write_changes(mut connection: Connection, path: &Path, shared: &(Mutex<Waiting>, Condvar)) {
    let (lock, changed) = shared;
    let mut synced = Instant::now();
    let mut unsynced = false;
    let Ok(mut waiting) = lock.lock() else {
        return;
    };
    loop {
        let now = Instant::now();
        let due = waiting.since.map(|since| {
            if waiting.over || waiting.flushing {
                now
            } else {
                since + write_after(waiting.bytes)
            }
        });
        if waiting.since.is_none() {
            waiting.flushing = false;
        }
        let sync_due = unsynced.then(|| {
            if waiting.over {
                now
            } else {
                synced + SYNC_AFTER
            }
        });
        if due.is_some_and(|due| due <= now) {
            let changes = std::mem::take(&mut waiting.changes);
            let handed_over = waiting.handed_over;
            waiting.since = None;
            waiting.bytes = 0;
            waiting.flushing = false;
            drop(waiting);
            let written = write(&mut connection, &changes);
            let Ok(next) = lock.lock() else {
                return;
            };
            waiting = next;
            match written {
                Ok(()) => {
                    waiting.written = handed_over;
                    if !unsynced {
                        unsynced = true;
                        synced = now;
                    }
                }
                Err(error) => {
                    tracing::error!(%error, "could not write carried state");
                    if waiting.over {
                        return;
                    }
                    // What was changed meanwhile is newer.
                    for (key, value) in changes {
                        waiting.changes.entry(key).or_insert(value);
                    }
                    waiting.bytes = waiting.changes.values().flatten().map(String::len).sum();
                    waiting.since = Some(now + RETRY_AFTER);
                    waiting.flushing = false;
                    waiting.failures += 1;
                }
            }
            changed.notify_all();
            continue;
        }
        if sync_due.is_some_and(|due| due <= now) {
            drop(waiting);
            // The log holds everything not yet in the database itself.
            let log = sqlite_sidecar_path(path, "-wal");
            if let Err(error) = std::fs::File::open(log).and_then(|log| log.sync_data()) {
                tracing::debug!(%error, "could not sync carried state");
            }
            unsynced = false;
            let Ok(next) = lock.lock() else {
                return;
            };
            waiting = next;
            continue;
        }
        if waiting.over {
            return;
        }
        let next = [due, sync_due].into_iter().flatten().min();
        waiting = match next {
            Some(next) => match changed.wait_timeout(waiting, next - now) {
                Ok((waiting, _)) => waiting,
                Err(_) => return,
            },
            None => match changed.wait(waiting) {
                Ok(waiting) => waiting,
                Err(_) => return,
            },
        };
    }
}

fn write_after(bytes: usize) -> Duration {
    WRITE_AFTER + WRITE_AFTER_PER_MIB.mul_f64(bytes as f64 / f64::from(1 << 20))
}

fn write(
    connection: &mut Connection,
    changes: &BTreeMap<(CarriedKey, &'static str), Option<String>>,
) -> Result<()> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for ((key, facet), value) in changes {
        match value {
            Some(value) => transaction
                .prepare_cached(
                    "INSERT INTO carried (key, facet, value, missed) VALUES (?1, ?2, ?3, 0)
                     ON CONFLICT(key, facet) DO UPDATE SET value = excluded.value, missed = 0",
                )?
                .execute(params![key.name(), facet, value])?,
            None => transaction
                .prepare_cached("DELETE FROM carried WHERE key = ?1 AND facet = ?2")?
                .execute(params![key.name(), facet])?,
        };
    }
    transaction.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FACETS: &[&str] = &["draft", "reading"];

    fn window() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("sessions.sqlite3");
        (directory, database)
    }

    fn draft(state: &mut CarriedState, card: CardId) -> Option<(String, bool)> {
        state.take(CarriedKey::Card(card), "draft")
    }

    #[test]
    fn a_change_is_readable_beside_the_window_without_any_goodbye() {
        let (_directory, database) = window();
        let card = CardId::new();
        let (carried, state) = Carried::open(&database, FACETS).unwrap();
        assert!(state.0.is_empty());
        carried.keep(CarriedKey::Card(card), "draft", &"half a sen");
        carried.keep(CarriedKey::Card(card), "draft", &"half a sentence");
        assert!(carried.flush(Duration::from_secs(5)));
        // Never closed, as after a kill.
        std::mem::forget(carried);
        let mut read = CarriedState::read(&database).unwrap();
        assert_eq!(read.cards("draft"), [card]);
        assert_eq!(
            draft(&mut read, card),
            Some(("half a sentence".to_owned(), false))
        );
    }

    #[test]
    fn what_waits_is_written_as_the_window_closes() {
        let (_directory, database) = window();
        let (kept, gone) = (CardId::new(), CardId::new());
        let (carried, _) = Carried::open(&database, FACETS).unwrap();
        carried.keep(CarriedKey::Card(kept), "draft", &"kept");
        carried.keep(CarriedKey::Card(gone), "draft", &"sent");
        carried.forget(CarriedKey::Card(gone), "draft");
        drop(carried);
        let (_carried, mut state) = Carried::open(&database, FACETS).unwrap();
        assert_eq!(draft(&mut state, kept), Some(("kept".to_owned(), false)));
        assert_eq!(draft(&mut state, gone), None);
    }

    #[test]
    fn a_facet_this_version_does_not_know_stays_and_says_it_was_missed() {
        let (_directory, database) = window();
        let card = CardId::new();
        let (newer, _) = Carried::open(&database, &["draft", "later"]).unwrap();
        newer.keep(CarriedKey::Card(card), "later", &1);
        newer.keep(CarriedKey::Card(card), "draft", &"text");
        drop(newer);
        drop(Carried::open(&database, FACETS).unwrap());
        let (newer, mut state) = Carried::open(&database, &["draft", "later"]).unwrap();
        let key = CarriedKey::Card(card);
        assert_eq!(state.take::<u32>(key, "later"), Some((1, true)));
        assert_eq!(draft(&mut state, card), Some(("text".to_owned(), false)));
        // Written again by a version that knows it, it counts again.
        newer.keep(key, "later", &2);
        drop(newer);
        let mut state = CarriedState::read(&database).unwrap();
        assert_eq!(state.take::<u32>(key, "later"), Some((2, false)));
    }

    #[test]
    fn a_value_of_another_shape_counts_as_none() {
        let (_directory, database) = window();
        let (carried, _) = Carried::open(&database, FACETS).unwrap();
        carried.keep(CarriedKey::Window, "reading", &"not a number");
        drop(carried);
        let mut state = CarriedState::read(&database).unwrap();
        assert_eq!(state.take::<u32>(CarriedKey::Window, "reading"), None);
    }

    #[test]
    fn a_damaged_file_is_replaced() {
        let (_directory, database) = window();
        std::fs::write(carried_path(&database), [7; 8192]).unwrap();
        let (carried, state) = Carried::open(&database, FACETS).unwrap();
        assert!(state.0.is_empty());
        carried.keep(CarriedKey::Window, "draft", &"after");
        assert!(carried.flush(Duration::from_secs(5)));
    }

    #[test]
    fn a_long_text_waits_longer_for_its_next_change() {
        assert_eq!(write_after(0), WRITE_AFTER);
        assert_eq!(write_after(2 << 20), WRITE_AFTER + WRITE_AFTER_PER_MIB * 2);
    }
}
