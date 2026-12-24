//! Registry commits that reach the disk only once nobody waits for the locks
//! they were made under.

use std::{
    cell::Cell,
    fs::File,
    path::{Path, PathBuf},
    sync::{
        Arc, MutexGuard, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use rusqlite::{Connection, OpenFlags, hooks::Wal};

use super::{HostWrites, Registry};

/// One connection's commits that may not have reached the disk.
pub(super) struct Unsynced {
    database: PathBuf,
    /// The write-ahead log, open from before the first commit that relies on
    /// it. The connection keeps the file in place for as long as it is open.
    wal: OnceLock<File>,
    /// Counts the locks under which something was committed.
    committed: AtomicU64,
    /// The highest of those known to have reached the disk.
    synced: AtomicU64,
}

impl Unsynced {
    pub(super) fn new(database: &Path) -> Self {
        Self {
            database: database.to_owned(),
            wal: OnceLock::new(),
            committed: AtomicU64::new(0),
            synced: AtomicU64::new(0),
        }
    }

    fn open_wal(&self) -> std::io::Result<()> {
        if self.wal.get().is_none() {
            let mut wal = self.database.as_os_str().to_owned();
            wal.push("-wal");
            // Only a thread that holds the registry gets here.
            let _ = self.wal.set(File::open(wal)?);
        }
        Ok(())
    }

    /// Waits until everything committed so far would survive a power loss,
    /// also what an earlier caller failed to sync or is still syncing.
    ///
    /// SQLite's locks are on the database and its shared memory, so this
    /// descriptor of the log affects none of them. A checkpoint that restarted
    /// the log meanwhile synced it, then the database, before it did.
    fn sync(&self) -> Result<(), String> {
        let committed = self.committed.load(Ordering::Acquire);
        if self.synced.load(Ordering::Acquire) >= committed {
            return Ok(());
        }
        #[cfg(test)]
        super::pause(super::Pause::BeforeSync);
        self.wal
            .get()
            .ok_or("the registry's log is not open")?
            .sync_data()
            .map_err(|error| error.to_string())?;
        self.synced.fetch_max(committed, Ordering::AcqRel);
        Ok(())
    }

    /// Moves the log into the database from a connection of its own, which
    /// blocks neither readers nor writers. Another one at work, or a reader
    /// of an old snapshot, leaves the rest for the next.
    fn checkpoint(&self) -> rusqlite::Result<()> {
        #[cfg(test)]
        super::pause(super::Pause::BeforeCheckpoint);
        Connection::open_with_flags(
            &self.database,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?
        .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))
    }
}

thread_local! {
    /// The log's length in pages after this thread's last commit under a
    /// [`LateSync`].
    static LOG_PAGES: Cell<i64> = const { Cell::new(0) };
}

fn note_log_pages(_: &Wal, pages: std::ffi::c_int) -> rusqlite::Result<()> {
    LOG_PAGES.set(pages.into());
    Ok(())
}

/// A registry locked for writes whose guards lock the host. Its commits
/// don't wait for the disk: SQLite writes them to the write-ahead log, which
/// is synced, and checkpointed when it is due, once this has unlocked the
/// registry, by [`Self::settle`] or when dropped. The host must be unlocked by
/// then, so a slow disk keeps only the thread that wrote waiting, not everyone
/// who needs the host.
///
/// One wait remains: the first commit after a checkpoint emptied the log syncs
/// the log's new header, without which a power loss could mix old pages in.
///
/// Until the sync, a power loss undoes the commits, though never one alone:
/// a later commit, on any connection, that waits for the disk makes those
/// before it durable too. Tell whoever asked, and start what may not run
/// twice, only after it.
pub(in crate::host) struct LateSync<'a> {
    /// `None` once unlocked.
    registry: Option<MutexGuard<'a, Registry>>,
    unsynced: Arc<Unsynced>,
    /// `None` where commits still wait for the disk as they are made.
    relaxed: Option<Relaxed>,
}

/// What a connection is given back when its commits wait for the disk again.
struct Relaxed {
    /// Its changed rows when it was locked.
    changes: u64,
    /// The log's length in pages at which a commit checkpoints it.
    checkpoint_at: i64,
}

impl Relaxed {
    fn new(registry: &Registry) -> Result<Self, String> {
        // Opened first: a commit that can't be synced later must wait itself.
        registry
            .unsynced
            .open_wal()
            .map_err(|error| error.to_string())?;
        Self::relax(&registry.db).map_err(|error| error.to_string())
    }

    fn relax(db: &Connection) -> rusqlite::Result<Self> {
        let checkpoint_at = db.pragma_query_value(None, "wal_autocheckpoint", |row| row.get(0))?;
        db.pragma_update(None, "synchronous", "NORMAL")?;
        // Takes the place of SQLite's own checkpoints.
        LOG_PAGES.set(0);
        db.wal_hook(Some(note_log_pages));
        Ok(Self {
            changes: db.total_changes(),
            checkpoint_at,
        })
    }

    fn restore(&self, db: &Connection) -> rusqlite::Result<()> {
        let synchronous = db.pragma_update(None, "synchronous", "FULL");
        db.pragma_update(None, "wal_autocheckpoint", self.checkpoint_at)?;
        synchronous
    }
}

impl<'a> LateSync<'a> {
    pub(super) fn new(registry: MutexGuard<'a, Registry>) -> Self {
        let relaxed = Relaxed::new(&registry)
            .inspect_err(|error| {
                tracing::warn!(%error, "registry commits still wait for the disk under the host lock");
            })
            .ok();
        Self {
            relaxed,
            unsynced: Arc::clone(&registry.unsynced),
            registry: Some(registry),
        }
    }

    /// Unlocks the registry, then waits until what was committed under this
    /// lock, and any before it, would survive a power loss.
    pub(in crate::host) fn settle(mut self) -> Result<(), String> {
        self.unlock_and_sync()
    }

    fn unlock_and_sync(&mut self) -> Result<(), String> {
        let Some(registry) = self.registry.take() else {
            return Ok(());
        };
        let mut restored = Ok(());
        let mut checkpoint = false;
        if let Some(relaxed) = self.relaxed.take() {
            restored = relaxed.restore(&registry.db);
            if registry.db.total_changes() != relaxed.changes {
                self.unsynced.committed.fetch_add(1, Ordering::AcqRel);
                checkpoint = relaxed.checkpoint_at > 0 && LOG_PAGES.get() >= relaxed.checkpoint_at;
            }
        }
        drop(registry);
        self.unsynced.sync()?;
        if checkpoint && let Err(error) = self.unsynced.checkpoint() {
            tracing::warn!(%error, "could not checkpoint the registry's log");
        }
        restored.map_err(|error| error.to_string())
    }
}

impl Drop for LateSync<'_> {
    fn drop(&mut self) {
        if let Err(error) = self.unlock_and_sync() {
            tracing::error!(%error, "could not sync the registry's last commits");
        }
    }
}

impl std::ops::Deref for LateSync<'_> {
    type Target = Registry;

    fn deref(&self) -> &Registry {
        self.registry.as_ref().expect("unlocked only as it ends")
    }
}

impl std::ops::DerefMut for LateSync<'_> {
    fn deref_mut(&mut self) -> &mut Registry {
        self.registry.as_mut().expect("unlocked only as it ends")
    }
}

impl HostWrites<'_> {
    /// Gives the turn back and unlocks the registry, then waits until what was
    /// committed would survive a power loss. Unlock the host first.
    pub(in crate::host) fn settle(self) -> Result<(), String> {
        let Self {
            _turn: turn,
            registry,
        } = self;
        drop(turn);
        registry.settle()
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, rc::Rc, sync::Mutex};

    use super::super::{Pause, pause_at};
    use super::*;
    use crate::workspace_model::ModelEdit;

    fn registry() -> (Arc<Mutex<Registry>>, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: "/late-sync".into(),
                name: "Fixture".into(),
                kind: Default::default(),
            })
            .unwrap();
        (Arc::new(Mutex::new(registry)), directory)
    }

    fn edit(registry: &mut Registry) {
        let edit = ModelEdit::OpenProject {
            repository: format!("/late-sync/{}", uuid::Uuid::new_v4()).into(),
            name: "Edit".into(),
            kind: Default::default(),
        };
        assert!(registry.apply(&edit).unwrap().changed);
    }

    fn setting(registry: &Registry, pragma: &str) -> i64 {
        registry
            .db
            .pragma_query_value(None, pragma, |row| row.get(0))
            .unwrap()
    }

    /// Counts how often this thread reaches `at`, once per call, and finds the
    /// registry unlocked there.
    fn watch(at: Pause, registry: &Arc<Mutex<Registry>>, reached: &Rc<Cell<usize>>) {
        let (registry, reached) = (registry.clone(), reached.clone());
        pause_at(at, move || {
            assert!(registry.try_lock().is_ok(), "the registry is still locked");
            reached.set(reached.get() + 1);
        });
    }

    /// What is written under the host lock waits for the disk only once the
    /// registry is free, and the connection is afterwards as durable as before.
    #[test]
    fn commits_sync_once_the_registry_is_unlocked() {
        let (registry, _directory) = registry();
        assert_eq!(setting(&registry.lock().unwrap(), "synchronous"), 2);
        let synced = Rc::new(Cell::new(0));

        watch(Pause::BeforeSync, &registry, &synced);
        let mut writes = Registry::lock_for_host_writes(&registry);
        assert_eq!(setting(&writes, "synchronous"), 1);
        edit(&mut writes);
        assert_eq!(synced.get(), 0);
        drop(writes);
        assert_eq!(synced.get(), 1);
        assert_eq!(setting(&registry.lock().unwrap(), "synchronous"), 2);

        // Nothing written, nothing to wait for.
        watch(Pause::BeforeSync, &registry, &synced);
        Registry::lock_syncing_late(&registry).settle().unwrap();
        assert_eq!(synced.get(), 1);

        // A writer that panics leaves the connection as durable as it was, and
        // what it had committed is synced.
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut writes = Registry::lock_syncing_late(&registry);
            edit(&mut writes);
            drop(writes);
            let _writes = Registry::lock_syncing_late(&registry);
            panic!("fixture");
        }));
        assert!(unwound.is_err());
        assert_eq!(synced.get(), 2);
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(setting(&registry, "synchronous"), 2);
    }

    /// A checkpoint waits for the disk twice, so it too leaves the lock first.
    #[test]
    fn a_due_checkpoint_runs_once_the_registry_is_unlocked() {
        let (registry, _directory) = registry();
        registry
            .lock()
            .unwrap()
            .db
            .pragma_update(None, "wal_autocheckpoint", 1)
            .unwrap();
        let checkpointed = Rc::new(Cell::new(0));
        watch(Pause::BeforeCheckpoint, &registry, &checkpointed);
        let mut writes = Registry::lock_syncing_late(&registry);
        edit(&mut writes);
        assert_eq!(checkpointed.get(), 0);
        writes.settle().unwrap();
        assert_eq!(checkpointed.get(), 1);

        // It moved everything, and SQLite checkpoints other commits as before.
        let registry = registry.lock().unwrap();
        assert_eq!(setting(&registry, "wal_autocheckpoint"), 1);
        let (log, moved): (i64, i64) = registry
            .db
            .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
                Ok((row.get(1)?, row.get(2)?))
            })
            .unwrap();
        assert_eq!(log, moved);
    }

    /// An edit that could not be synced is not reported as saved by a retry
    /// that finds it applied and writes nothing.
    #[test]
    fn a_failed_sync_is_not_forgotten_by_the_next_lock() {
        let (registry, _directory) = registry();
        // No device to sync: this refuses as a failing disk does.
        let refuses = File::open("/dev/null").unwrap();
        assert!(refuses.sync_data().is_err());
        assert!(registry.lock().unwrap().unsynced.wal.set(refuses).is_ok());

        let mut writes = Registry::lock_syncing_late(&registry);
        edit(&mut writes);
        writes.settle().unwrap_err();
        Registry::lock_syncing_late(&registry).settle().unwrap_err();
        Registry::lock_for_host_writes(&registry)
            .settle()
            .unwrap_err();
    }
}
