//! What each conversation's pull requests were last listed as, so a chat
//! can label the pull requests it names as soon as it shows, before the
//! daemon has listed them again.
//!
//! Every window reads and writes one store, apart from their own window
//! databases, because one conversation can show in several windows and
//! each window's chats label from what any of them last saw. The store
//! keeps one cached list and its last listing time per conversation.

use std::{
    fs, io,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};

use super::{
    DEFAULT_BUSY_TIMEOUT, Result, StoreError, configure_connection, enforce_private_database,
    enforce_sqlite_sidecars, prepare_private_database, sqlite_sidecar_path,
};
use crate::instance::{OwnedLock, owned_file_lock};
use crate::model::TerminalId;
use crate::secure_file::open_private_append_file;

const SCHEMA: u32 = 1;

/// Conversations kept, those listed most recently.
pub const KEPT_CONVERSATIONS: usize = 256;
/// Bytes one conversation's list may take; a longer one is not kept.
pub const MAX_LIST_BYTES: usize = 256 << 10;
/// Bytes a load reads in all, newest lists first.
pub const MAX_LOADED_BYTES: usize = 8 << 20;

/// One conversation's list, as the caller serialized it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RememberedList {
    pub conversation: TerminalId,
    /// When the list was taken, which orders lists for keeping.
    pub listed_at_unix_ms: u64,
    pub list: String,
}

/// The shared record. A separate lock covers each connection's lifetime and
/// serializes recovery across windows.
pub struct PullRequestMemoryStore {
    path: PathBuf,
}

impl PullRequestMemoryStore {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The lists kept, newest first, up to [`MAX_LOADED_BYTES`] in all.
    pub fn load(&self) -> Result<Vec<RememberedList>> {
        self.with(DEFAULT_BUSY_TIMEOUT, |connection| {
            let mut statement = connection.prepare(
                "SELECT conversation, listed_at, list FROM lists
                 ORDER BY listed_at DESC LIMIT ?1",
            )?;
            let mut rows = statement.query([KEPT_CONVERSATIONS as i64])?;
            let mut lists = Vec::new();
            let mut bytes = 0usize;
            while let Some(row) = rows.next()? {
                let conversation: String = row.get(0)?;
                let listed_at: i64 = row.get(1)?;
                let list: String = row.get(2)?;
                // A row this build cannot read is another build's.
                let (Ok(conversation), Ok(listed_at_unix_ms)) =
                    (conversation.parse(), u64::try_from(listed_at))
                else {
                    continue;
                };
                if list.len() > MAX_LIST_BYTES {
                    continue;
                }
                bytes += list.len();
                if bytes > MAX_LOADED_BYTES {
                    break;
                }
                lists.push(RememberedList {
                    conversation,
                    listed_at_unix_ms,
                    list,
                });
            }
            Ok(lists)
        })
    }

    /// Keeps `lists` in place of what each conversation had, then forgets
    /// all but the [`KEPT_CONVERSATIONS`] listed most recently. A list
    /// older than the one kept for its conversation, as another window may
    /// have written since, leaves the newer one.
    pub fn save(&self, lists: &[RememberedList]) -> Result<()> {
        self.save_with_refreshes(lists, &[], DEFAULT_BUSY_TIMEOUT)
    }

    /// On exit, save pending lists and timing refreshes if the store is free.
    /// A refresh only replaces the list if it has not advanced since the
    /// refresh began.
    pub fn flush(
        &self,
        lists: &[RememberedList],
        refreshes: &[(RememberedList, u64)],
    ) -> Result<()> {
        match self.save_with_refreshes(lists, refreshes, Duration::ZERO) {
            Err(StoreError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => Ok(()),
            Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(error, _)))
                if matches!(
                    error.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ) =>
            {
                Ok(())
            }
            result => result,
        }
    }

    fn save_with_refreshes(
        &self,
        lists: &[RememberedList],
        refreshes: &[(RememberedList, u64)],
        busy_timeout: Duration,
    ) -> Result<()> {
        self.with(busy_timeout, |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            {
                let mut keep = transaction.prepare_cached(
                    "INSERT INTO lists (conversation, listed_at, list) VALUES (?1, ?2, ?3)
                     ON CONFLICT(conversation) DO UPDATE
                     SET listed_at = excluded.listed_at, list = excluded.list
                     WHERE excluded.listed_at >= listed_at
                       AND (?4 IS NULL OR listed_at <= ?4)
                       AND (listed_at IS NOT excluded.listed_at OR list IS NOT excluded.list)",
                )?;
                let writes = lists.iter().map(|list| (list, None)).chain(
                    refreshes
                        .iter()
                        .map(|(list, previous)| (list, Some(*previous))),
                );
                for (remembered, previous) in writes {
                    if remembered.list.len() > MAX_LIST_BYTES {
                        continue;
                    }
                    keep.execute(params![
                        remembered.conversation.to_string(),
                        i64::try_from(remembered.listed_at_unix_ms).unwrap_or(i64::MAX),
                        remembered.list,
                        previous.map(|at| i64::try_from(at).unwrap_or(i64::MAX)),
                    ])?;
                }
            }
            transaction.execute(
                "DELETE FROM lists WHERE conversation NOT IN (
                    SELECT conversation FROM lists ORDER BY listed_at DESC LIMIT ?1
                )",
                [KEPT_CONVERSATIONS as i64],
            )?;
            transaction.commit()?;
            Ok(())
        })
    }

    /// Whether this build must leave the store alone.
    pub fn unusable_after(error: &StoreError) -> bool {
        matches!(error, StoreError::UnsupportedSchema { .. })
    }

    fn with<T>(
        &self,
        busy_timeout: Duration,
        work: impl Fn(&mut Connection) -> Result<T>,
    ) -> Result<T> {
        let path = &self.path;
        let _lock = lock(path, busy_timeout)?;
        let recovered = sqlite_sidecar_path(path, ".recovered");
        let using_recovered = recovered.try_exists()?;
        let run = |path: &Path| work(&mut open(path, busy_timeout)?);
        match run(if using_recovered { &recovered } else { path }) {
            Err(error) if corrupt(&error) => {
                tracing::warn!(%error, "Recreating corrupt pull request memory store");
                // Older windows can hold SQLite connections to the original
                // files without taking our lock. The recovered path is only
                // used under this lock, so only its files can be replaced.
                if using_recovered {
                    // Remove the database last so an interrupted cleanup can
                    // be retried while the corrupt file is still present.
                    for suffix in ["-wal", "-shm", "-journal", ""] {
                        match fs::remove_file(sqlite_sidecar_path(&recovered, suffix)) {
                            Ok(()) => {}
                            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                            Err(error) => return Err(error.into()),
                        }
                    }
                }
                run(&recovered)
            }
            result => result,
        }
    }
}

/// Takes the store's file lock, waiting as long as SQLite would for its own.
/// The lock unlocks as the request ends, even if a concurrent fork copied the
/// descriptor before exec; closing the file alone would not, and a flush,
/// which never waits, would then skip its save.
fn lock(path: &Path, busy_timeout: Duration) -> Result<OwnedLock> {
    let file = open_private_append_file(&sqlite_sidecar_path(path, ".lock"))?;
    let deadline = Instant::now() + busy_timeout;
    loop {
        match owned_file_lock(file.try_clone()?, libc::LOCK_EX | libc::LOCK_NB) {
            Ok(lock) => return Ok(lock),
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(25));
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn corrupt(error: &StoreError) -> bool {
    matches!(
        error,
        StoreError::Sqlite(rusqlite::Error::SqliteFailure(error, _))
            if matches!(
                error.code,
                rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
            )
    )
}

fn open(path: &Path, busy_timeout: Duration) -> Result<Connection> {
    prepare_private_database(path)?;
    let connection = Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(busy_timeout)?;
    let found: u32 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if found > SCHEMA {
        return Err(StoreError::UnsupportedSchema {
            found,
            supported: SCHEMA,
        });
    }
    configure_connection(&connection, busy_timeout)?;
    enforce_sqlite_sidecars(path)?;
    if found == 0 {
        connection.execute_batch(
            "BEGIN IMMEDIATE;
            CREATE TABLE IF NOT EXISTS lists (
                conversation TEXT PRIMARY KEY NOT NULL,
                listed_at INTEGER NOT NULL,
                list TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS lists_by_age ON lists (listed_at);
            PRAGMA user_version = 1;
            COMMIT;",
        )?;
    }
    enforce_private_database(path)?;
    enforce_sqlite_sidecars(path)?;
    Ok(connection)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(conversation: TerminalId, at: u64, list: &str) -> RememberedList {
        RememberedList {
            conversation,
            listed_at_unix_ms: at,
            list: list.into(),
        }
    }

    /// Two stores on one file stand for two windows' processes.
    #[test]
    fn a_conversation_keeps_its_newest_list_from_any_window() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("pull-request-memory.sqlite3");
        let (one, two) = (
            PullRequestMemoryStore::at(&path),
            PullRequestMemoryStore::at(&path),
        );
        let (a, b) = (TerminalId::new(), TerminalId::new());
        assert_eq!(one.load().unwrap(), []);
        one.save(&[list(a, 10, "a at 10"), list(b, 20, "b at 20")])
            .unwrap();
        two.save(&[list(a, 30, "a at 30")]).unwrap();
        // A window still holding an older list doesn't replace the newer.
        one.save(&[list(a, 15, "a at 15")]).unwrap();
        assert_eq!(
            two.load().unwrap(),
            [list(a, 30, "a at 30"), list(b, 20, "b at 20")]
        );
    }

    #[test]
    fn a_newer_listing_time_is_kept_when_the_list_is_identical() {
        let directory = tempfile::tempdir().unwrap();
        let store = PullRequestMemoryStore::at(directory.path().join("memory.sqlite3"));
        let conversation = TerminalId::new();
        store.save(&[list(conversation, 10, "{}")]).unwrap();
        let relisted = list(conversation, 20, "{}");
        store.save(std::slice::from_ref(&relisted)).unwrap();
        assert_eq!(store.load().unwrap(), [relisted]);
    }

    #[test]
    fn flush_persists_a_refresh_when_uncontended() {
        let directory = tempfile::tempdir().unwrap();
        let store = PullRequestMemoryStore::at(directory.path().join("memory.sqlite3"));
        let conversation = TerminalId::new();
        store.save(&[list(conversation, 10, "original")]).unwrap();
        let refreshed = list(conversation, 20, "new read times");
        store.flush(&[], &[(refreshed.clone(), 10)]).unwrap();
        assert_eq!(store.load().unwrap(), [refreshed]);
    }

    #[test]
    fn flush_skips_a_held_file_lock_without_waiting() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("memory.sqlite3");
        let store = PullRequestMemoryStore::at(&path);
        let original = list(TerminalId::new(), 10, "original");
        store.save(std::slice::from_ref(&original)).unwrap();
        let lock = open_private_append_file(&sqlite_sidecar_path(&path, ".lock")).unwrap();
        lock.try_lock().unwrap();
        let refreshes = [(list(original.conversation, 20, "new read times"), 10)];

        let started = Instant::now();
        store.flush(&[], &refreshes).unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(lock);
        assert_eq!(store.load().unwrap(), [original]);
    }

    #[test]
    fn flush_saves_after_a_request_whose_lock_a_fork_copied() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("memory.sqlite3");
        let store = PullRequestMemoryStore::at(&path);
        let original = list(TerminalId::new(), 10, "original");
        store.save(std::slice::from_ref(&original)).unwrap();
        // Model a child another thread forked during a request, paused
        // before exec: it shares the lock's open file description.
        let request = lock(&path, Duration::ZERO).unwrap();
        let fork = request.try_clone().unwrap();
        drop(request);
        let refreshed = list(original.conversation, 20, "new read times");

        store.flush(&[], &[(refreshed.clone(), 10)]).unwrap();
        drop(fork);
        assert_eq!(store.load().unwrap(), [refreshed]);
    }

    #[test]
    fn flush_skips_a_busy_sqlite_writer_without_waiting() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("memory.sqlite3");
        let store = PullRequestMemoryStore::at(&path);
        let original = list(TerminalId::new(), 10, "original");
        store.save(std::slice::from_ref(&original)).unwrap();
        // An older window can write without acquiring the file lock.
        let mut legacy = open(&path, DEFAULT_BUSY_TIMEOUT).unwrap();
        let transaction = legacy
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let refreshes = [(list(original.conversation, 20, "new read times"), 10)];

        let started = Instant::now();
        store.flush(&[], &refreshes).unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        transaction.rollback().unwrap();
        assert_eq!(store.load().unwrap(), [original]);
    }

    #[test]
    fn only_the_most_recently_listed_conversations_are_kept() {
        let directory = tempfile::tempdir().unwrap();
        let store = PullRequestMemoryStore::at(directory.path().join("memory.sqlite3"));
        let lists = (0..KEPT_CONVERSATIONS as u64 + 3)
            .map(|at| list(TerminalId::new(), at, "{}"))
            .collect::<Vec<_>>();
        store.save(&lists).unwrap();
        let kept = store.load().unwrap();
        assert_eq!(kept.len(), KEPT_CONVERSATIONS);
        assert_eq!(kept[0], lists[lists.len() - 1]);
        assert_eq!(kept[kept.len() - 1].listed_at_unix_ms, 3);
    }

    #[test]
    fn an_oversized_list_is_not_kept() {
        let directory = tempfile::tempdir().unwrap();
        let store = PullRequestMemoryStore::at(directory.path().join("memory.sqlite3"));
        let long = "x".repeat(MAX_LIST_BYTES + 1);
        store
            .save(&[
                list(TerminalId::new(), 1, &long),
                list(TerminalId::new(), 2, "{}"),
            ])
            .unwrap();
        assert_eq!(store.load().unwrap().len(), 1);
    }

    #[test]
    fn a_newer_schema_is_refused_rather_than_rewritten() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("memory.sqlite3");
        PullRequestMemoryStore::at(&path).load().unwrap();
        Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", SCHEMA + 1)
            .unwrap();
        let refused = PullRequestMemoryStore::at(&path).load().unwrap_err();
        assert!(matches!(refused, StoreError::UnsupportedSchema { .. }));
        assert!(PullRequestMemoryStore::unusable_after(&refused));
        let version: u32 = Connection::open(&path)
            .unwrap()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA + 1);
    }

    #[test]
    fn load_recreates_a_corrupt_store_and_a_save_survives_reopening_it() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("memory.sqlite3");
        fs::write(&path, b"not an SQLite database").unwrap();
        let store = PullRequestMemoryStore::at(&path);
        assert_eq!(store.load().unwrap(), []);
        let remembered = list(TerminalId::new(), 1, "{}");
        store.save(std::slice::from_ref(&remembered)).unwrap();
        assert_eq!(
            PullRequestMemoryStore::at(&path).load().unwrap(),
            [remembered]
        );
        assert_eq!(fs::read(&path).unwrap(), b"not an SQLite database");
    }

    #[test]
    fn recovery_leaves_the_files_of_an_unlocked_wal_connection_in_place() {
        use std::{cell::Cell, os::unix::fs::MetadataExt};

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("memory.sqlite3");
        let legacy = open(&path, DEFAULT_BUSY_TIMEOUT).unwrap();
        let conversation = TerminalId::new();
        legacy
            .execute(
                "INSERT INTO lists VALUES (?1, 1, '{}')",
                [conversation.to_string()],
            )
            .unwrap();
        let paths = ["", "-wal", "-shm"].map(|suffix| sqlite_sidecar_path(&path, suffix));
        let inodes = || {
            paths
                .each_ref()
                .map(|path| fs::metadata(path).unwrap().ino())
        };
        let before = inodes();

        let store = PullRequestMemoryStore::at(&path);
        let first_attempt = Cell::new(true);
        let count: u64 = store
            .with(DEFAULT_BUSY_TIMEOUT, |connection| {
                if first_attempt.replace(false) {
                    return Err(rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
                        None,
                    )
                    .into());
                }
                Ok(connection.query_row("SELECT count(*) FROM lists", [], |row| row.get(0))?)
            })
            .unwrap();
        assert_eq!(count, 0);
        assert_eq!(inodes(), before);
        assert_eq!(
            legacy
                .execute("UPDATE lists SET listed_at = 2", [])
                .unwrap(),
            1
        );
        assert!(store.load().unwrap().is_empty());
    }

    #[test]
    fn a_filesystem_error_leaves_the_store_in_place_and_allows_retry() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("memory.sqlite3");
        fs::create_dir(&path).unwrap();
        let store = PullRequestMemoryStore::at(&path);
        assert!(matches!(store.load(), Err(StoreError::Io(_))));
        assert!(path.is_dir());
        fs::remove_dir(&path).unwrap();
        assert_eq!(store.load().unwrap(), []);
    }

    #[test]
    fn a_busy_or_full_store_is_asked_again() {
        let failure = |code| {
            StoreError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                None,
            ))
        };
        for code in [
            rusqlite::ffi::SQLITE_BUSY,
            rusqlite::ffi::SQLITE_LOCKED,
            rusqlite::ffi::SQLITE_FULL,
            rusqlite::ffi::SQLITE_IOERR,
            rusqlite::ffi::SQLITE_CANTOPEN,
        ] {
            assert!(!PullRequestMemoryStore::unusable_after(&failure(code)));
            assert!(!corrupt(&failure(code)));
        }
        assert!(corrupt(&failure(rusqlite::ffi::SQLITE_NOTADB)));
        assert!(corrupt(&failure(rusqlite::ffi::SQLITE_CORRUPT)));
    }
}
