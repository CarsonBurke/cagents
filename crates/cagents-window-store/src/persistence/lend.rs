//! Letting go of a window's database for as long as another program tries to
//! take the window over, and taking it back if that fails.

use std::sync::MutexGuard;

use rusqlite::{Connection, OpenFlags, TransactionBehavior, config::DbConfig};

use super::{
    DEFAULT_BUSY_TIMEOUT, Result, StateStore, StoreInner, configure_connection,
    enforce_private_database, enforce_sqlite_sidecars, ensure_open, mark_clean_shutdown, migrate,
    set_metadata,
};

/// A database nobody in this process has open. Whoever needs it here waits
/// until it is back, or finds the store closed once this is dropped.
pub struct Lent<'a> {
    store: &'a StateStore,
    inner: MutexGuard<'a, StoreInner>,
    left: Contents,
}

/// What a later save here takes for granted about the database.
#[derive(Debug, PartialEq, Eq)]
struct Contents(String);

impl Contents {
    fn of(connection: &Connection) -> Result<Self> {
        let mut contents = String::new();
        for table in [
            "workspaces",
            "cards",
            "projects",
            "worktrees",
            "terminal_recipes",
            "transcript_metadata",
            "browser_restore",
        ] {
            let of_table: String = connection.query_row(
                &format!(
                    "SELECT count(*) || ' ' || coalesce(sum(generation), 0) || ' ' FROM {table}"
                ),
                [],
                |row| row.get(0),
            )?;
            contents.push_str(&of_table);
        }
        Ok(Self(contents))
    }
}

impl StateStore {
    /// Closes the database as [`Self::shutdown`] does, but for folding its log
    /// into it: the program that opens it next reads the log instead of
    /// waiting for the disk.
    pub fn lend(&self) -> Result<Lent<'_>> {
        let mut inner = self.lock_inner()?;
        ensure_open(&inner)?;
        mark_clean_shutdown(&mut inner.connection)?;
        let left = Contents::of(&inner.connection)?;
        inner
            .connection
            .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
        let nothing = Connection::open_in_memory()?;
        let connection = std::mem::replace(&mut inner.connection, nothing);
        if let Err((connection, error)) = connection.close() {
            inner.connection = connection;
            return Err(error.into());
        }
        inner.closed = true;
        Ok(Lent {
            store: self,
            inner,
            left,
        })
    }
}

impl Lent<'_> {
    /// Opens the database again. False, and it stays closed, if another
    /// program changed what this one's saves build on: only opening the window
    /// anew can go on from there.
    pub fn take_back(mut self) -> Result<bool> {
        let path = &self.store.path;
        enforce_private_database(path)?;
        let mut connection = Connection::open_with_flags(
            crate::secure_file::sqlite_path(path),
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        configure_connection(&connection, DEFAULT_BUSY_TIMEOUT)?;
        enforce_sqlite_sidecars(path)?;
        migrate(&mut connection)?;
        if Contents::of(&connection)? != self.left {
            return Ok(false);
        }
        // An end from here on is a crash again.
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        set_metadata(&transaction, "clean_shutdown", "0")?;
        transaction.commit()?;
        self.inner.connection = connection;
        self.inner.closed = false;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::BootId;
    use std::collections::BTreeMap;

    fn open(directory: &std::path::Path) -> StateStore {
        StateStore::open(directory.join("sessions.sqlite3"), BootId::new("boot")).unwrap()
    }

    #[test]
    fn a_store_that_comes_back_unchanged_goes_on() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let store = open(directory.path());
        store.save_window_view("the old window's").unwrap();

        let lent = store.lend().unwrap();
        // Another program finds it closed in order, and leaves no trace here.
        let other = open(directory.path());
        assert!(!other.recovery_report().dirty_shutdown);
        assert_eq!(
            other.load_window_view().unwrap().as_deref(),
            Some("the old window's")
        );
        drop(other);
        assert!(lent.take_back().unwrap());

        store.save_window_view("later").unwrap();
        drop(store);
        let after = open(directory.path());
        assert!(after.recovery_report().dirty_shutdown);
        assert_eq!(after.load_window_view().unwrap().as_deref(), Some("later"));
    }

    #[test]
    fn whoever_needs_a_lent_store_waits_for_it() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let store = open(directory.path());
        std::thread::scope(|scope| {
            let lent = store.lend().unwrap();
            let (asks, asked) = std::sync::mpsc::channel();
            let store = &store;
            let waits = scope.spawn(move || {
                asks.send(()).unwrap();
                store.save_window_view("meanwhile")
            });
            asked.recv().unwrap();
            assert!(!waits.is_finished());
            assert!(lent.take_back().unwrap());
            waits.join().unwrap().unwrap();
        });
        assert_eq!(
            store.load_window_view().unwrap().as_deref(),
            Some("meanwhile")
        );
    }

    /// A save here would build on what is no longer there.
    #[test]
    fn a_store_another_program_wrote_stays_closed() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let store = open(directory.path());
        let lent = store.lend().unwrap();
        let other = open(directory.path());
        other
            .save_workspace(
                &Default::default(),
                super::super::SnapshotBase {
                    workspace: 0,
                    cards: &BTreeMap::new(),
                },
            )
            .unwrap();
        drop(other);
        assert!(!lent.take_back().unwrap());
        assert!(matches!(
            store.load_window_view(),
            Err(super::super::StoreError::Closed)
        ));
    }

    #[test]
    fn a_store_that_is_not_taken_back_is_closed() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let store = open(directory.path());
        drop(store.lend().unwrap());
        assert!(matches!(
            store.save_window_view("lost"),
            Err(super::super::StoreError::Closed)
        ));
    }
}
