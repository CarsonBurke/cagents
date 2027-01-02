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

/// What this process takes for granted about the database: its saves are
/// numbered from the one before, and a worktree being made or a chat being
/// taken up elsewhere finds its row as it left it.
#[derive(Debug, PartialEq, Eq)]
struct Contents(String);

impl Contents {
    fn of(connection: &Connection) -> Result<Self> {
        let mut contents = String::new();
        for (table, generation) in [
            ("workspaces", "generation"),
            ("cards", "generation"),
            ("projects", "generation"),
            ("worktrees", "generation"),
            ("terminal_recipes", "generation"),
            ("transcript_metadata", "generation"),
            ("browser_restore", "generation"),
            ("pending_operations", "base_generation"),
        ] {
            // Not every write counts the generation up, but each says when.
            let of_table: String = connection.query_row(
                &format!(
                    "SELECT count(*) || ' ' || coalesce(sum({generation}), 0) || ' ' ||
                        coalesce(sum(updated_at_unix_ms), 0) || ' '
                     FROM {table}"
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
    ///
    /// What the window's writer still has to save must be saved before. As it
    /// waits for the database too, nobody can wait for it while this lasts.
    /// What the window keeps in [`Carried`](super::Carried) isn't part of this:
    /// that has to be on disk before, and nothing handed over until the end.
    pub fn lend(&self) -> Result<Lent<'_>> {
        let mut inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let nothing = Connection::open_in_memory()?;
        let left = Contents::of(&inner.connection)?;
        let closes = keep_log(&inner.connection, true)
            .and_then(|()| mark_clean_shutdown(&mut inner.connection));
        let closed = closes.and_then(|()| {
            let connection = std::mem::replace(&mut inner.connection, nothing);
            connection.close().map_err(|(connection, error)| {
                inner.connection = connection;
                error.into()
            })
        });
        if let Err(error) = closed {
            keep_log(&inner.connection, false)?;
            mark_running(&mut inner.connection)?;
            return Err(error);
        }
        inner.closed = true;
        Ok(Lent {
            store: self,
            inner,
            left,
        })
    }
}

/// Whether closing `connection` leaves the database's log as it is.
fn keep_log(connection: &Connection, keep: bool) -> Result<()> {
    connection.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, keep)?;
    Ok(())
}

/// An end from here on is a crash.
fn mark_running(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    set_metadata(&transaction, "clean_shutdown", "0")?;
    transaction.commit()?;
    Ok(())
}

impl Lent<'_> {
    /// Opens the database again. False if another program changed what this
    /// one builds on. The store then stays closed, as it does after an error:
    /// only opening the window anew can go on from there.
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
        mark_running(&mut connection)?;
        self.inner.connection = connection;
        self.inner.settled_metadata.clear();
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

    /// Some writes leave the generation of what they change alone.
    #[test]
    fn a_store_in_which_another_program_went_on_with_something_stays_closed() {
        for change in [
            "UPDATE cards SET content_json = '{}', content_hash = NULL, updated_at_unix_ms = 2",
            "UPDATE pending_operations SET payload_json = '{}', updated_at_unix_ms = 2",
            "DELETE FROM pending_operations",
        ] {
            let directory = crate::test_fixture::tempdir().unwrap();
            let store = open(directory.path());
            let execute = |store: &StateStore, sql| {
                let inner = store.lock_inner().unwrap();
                inner.connection.execute_batch(sql).unwrap();
            };
            execute(
                &store,
                "INSERT INTO workspaces
                    (workspace_id, generation, schema_version, existence_json, updated_at_unix_ms)
                    VALUES ('window', 1, 1, '{}', 1);
                 INSERT INTO cards
                    (card_id, workspace_id, ordinal, generation, title, width_fraction,
                     existence_json, kind_tag, content_json, updated_at_unix_ms, content_hash)
                    VALUES ('chat', 'window', 0, 1, '', 1.0, '{}', 'chat', '[]', 1, 7);
                 INSERT INTO pending_operations
                    (operation_id, entity_kind, entity_id, action, base_generation, payload_json,
                     status, created_at_unix_ms, updated_at_unix_ms)
                    VALUES ('make', 'worktree', 'new', 'create', 0, '[]', 'pending', 1, 1);",
            );
            let lent = store.lend().unwrap();
            let other = open(directory.path());
            execute(&other, change);
            drop(other);
            assert!(!lent.take_back().unwrap(), "{change}");
        }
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
