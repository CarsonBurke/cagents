//! What each conversation's pull requests were last listed as, so a chat
//! can label the pull requests it names as soon as it shows, before the
//! daemon has listed them again.
//!
//! Every window reads and writes one store, apart from their own window
//! databases, because one conversation can show in several windows and
//! each window's chats label from what any of them last saw. The store
//! keeps one value per conversation, written only when that conversation's
//! list changes; what it holds is a cache, so whatever it cannot read is
//! left out rather than refused.

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};

use super::{
    DEFAULT_BUSY_TIMEOUT, Result, StoreError, configure_connection, enforce_private_database,
    enforce_sqlite_sidecars, prepare_private_database,
};
use crate::model::TerminalId;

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

/// The shared record, opened on first use and kept open: SQLite's locks on
/// a file are dropped when any descriptor of it closes, so the process keeps
/// a single connection rather than one per request.
pub struct PullRequestMemoryStore {
    path: PathBuf,
    connection: Mutex<Option<Connection>>,
}

impl PullRequestMemoryStore {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            connection: Mutex::new(None),
        }
    }

    /// The lists kept, newest first, up to [`MAX_LOADED_BYTES`] in all.
    pub fn load(&self) -> Result<Vec<RememberedList>> {
        self.with(|connection| {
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
        self.with(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            {
                let mut keep = transaction.prepare_cached(
                    "INSERT INTO lists (conversation, listed_at, list) VALUES (?1, ?2, ?3)
                     ON CONFLICT(conversation) DO UPDATE
                     SET listed_at = excluded.listed_at, list = excluded.list
                     WHERE excluded.listed_at >= listed_at AND list IS NOT excluded.list",
                )?;
                for remembered in lists {
                    if remembered.list.len() > MAX_LIST_BYTES {
                        continue;
                    }
                    keep.execute(params![
                        remembered.conversation.to_string(),
                        i64::try_from(remembered.listed_at_unix_ms).unwrap_or(i64::MAX),
                        remembered.list,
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

    /// Whether `error` leaves the store unusable for the rest of the run:
    /// one another build made, or a file that isn't a database. A busy or
    /// locked store, a full disk or a refused file may serve a later
    /// request, as [`Self::load`] and [`Self::save`] open afresh after any
    /// error.
    pub fn unusable_after(error: &StoreError) -> bool {
        use rusqlite::ErrorCode;

        match error {
            StoreError::UnsupportedSchema { .. } | StoreError::MutexPoisoned => true,
            StoreError::Sqlite(rusqlite::Error::SqliteFailure(error, _)) => matches!(
                error.code,
                ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase
            ),
            _ => false,
        }
    }

    fn with<T>(&self, work: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let mut connection = self
            .connection
            .lock()
            .map_err(|_| super::invalid_state!("pull request memory lock poisoned"))?;
        if connection.is_none() {
            *connection = Some(open(&self.path)?);
        }
        let result = work(connection.as_mut().expect("opened above"));
        // An error may have come from the connection itself: open afresh
        // next time rather than keep using it.
        if result.is_err() {
            *connection = None;
        }
        result
    }
}

fn open(path: &Path) -> Result<Connection> {
    prepare_private_database(path)?;
    let connection = Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    configure_connection(&connection, DEFAULT_BUSY_TIMEOUT)?;
    enforce_sqlite_sidecars(path)?;
    let found: u32 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if found > SCHEMA {
        return Err(StoreError::UnsupportedSchema {
            found,
            supported: SCHEMA,
        });
    }
    // Only a new store is written to here, so opening one another window
    // holds doesn't wait for its lock.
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
        }
        assert!(PullRequestMemoryStore::unusable_after(&failure(
            rusqlite::ffi::SQLITE_NOTADB
        )));
    }
}
