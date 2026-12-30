//! What Git last said of each worktree, so that a daemon which starts asks only
//! about those whose index, `HEAD` or settings are others since. A worktree
//! without a row is read again.
use std::path::{Path, PathBuf};

use rusqlite::{TransactionBehavior, params, params_from_iter};

use super::{Store, bytes, failed, millis, path, placeholders, stored};
use crate::{host::model::PragmaOverride, work::Dirty};

/// Its rows hold for as long as nothing changes in their worktrees, whichever
/// version of cagents wrote them. Give the table another name when a status
/// comes to say something else, as by counting other files.
pub(super) const TABLES: &str = "CREATE TABLE IF NOT EXISTS statuses (
         repository BLOB NOT NULL, worktree BLOB NOT NULL,
         asked_at_unix_ms INTEGER NOT NULL, evidence INTEGER NOT NULL,
         branch TEXT, head TEXT,
         paths INTEGER NOT NULL, conflicted INTEGER NOT NULL,
         newest_modified_at_unix_ms INTEGER,
         PRIMARY KEY (repository, worktree)) WITHOUT ROWID;";

/// A worktree's status, and what it can be told by that it still holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host::work) struct Status {
    pub worktree: PathBuf,
    /// When Git was asked for it.
    pub asked_at_unix_ms: u64,
    /// The digest of the files Git read it from.
    pub evidence: u64,
    pub branch: Option<String>,
    /// The commit checked out.
    pub head: Option<String>,
    pub dirty: Dirty,
}

impl Store {
    /// The statuses kept for the worktrees of `repository`.
    pub(in crate::host::work) fn statuses(
        &mut self,
        repository: &Path,
    ) -> Result<Vec<Status>, String> {
        let count = |count: i64| u32::try_from(count).unwrap_or(u32::MAX);
        let mut statement = self
            .0
            .prepare(
                "SELECT worktree, asked_at_unix_ms, evidence, branch, head, paths, conflicted,
                     newest_modified_at_unix_ms
                 FROM statuses WHERE repository = ?1",
            )
            .map_err(failed)?;
        let rows = statement
            .query_map([bytes(repository)], |row| {
                Ok(Status {
                    worktree: path(row.get(0)?),
                    asked_at_unix_ms: millis(row.get(1)?),
                    evidence: row.get::<_, i64>(2)?.cast_unsigned(),
                    branch: row.get(3)?,
                    head: row.get(4)?,
                    dirty: Dirty {
                        paths: count(row.get(5)?),
                        conflicted: count(row.get(6)?),
                        newest_modified_at_unix_ms: row.get::<_, Option<i64>>(7)?.map(millis),
                    },
                })
            })
            .map_err(failed)?;
        rows.collect::<rusqlite::Result<_>>().map_err(failed)
    }

    /// Keeps `read` for `repository`, in place of what is kept for those
    /// worktrees, and forgets those `gone`. With `all`, nothing else is kept
    /// for it. One that was `edited` is still kept as clean until this is on
    /// the disk, so then this waits for that.
    pub(in crate::host::work) fn keep_statuses(
        &mut self,
        repository: &Path,
        read: &[Status],
        gone: &[PathBuf],
        all: bool,
        edited: bool,
    ) -> Result<(), String> {
        let repository = bytes(repository);
        let synchronous = if edited { "FULL" } else { "NORMAL" };
        let mut db =
            PragmaOverride::set(&mut self.0, "synchronous", synchronous).map_err(failed)?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failed)?;
        if all {
            tx.execute("DELETE FROM statuses WHERE repository = ?1", [repository])
                .map_err(failed)?;
        }
        {
            let mut forget = tx
                .prepare("DELETE FROM statuses WHERE repository = ?1 AND worktree = ?2")
                .map_err(failed)?;
            for worktree in gone {
                forget
                    .execute(params![repository, bytes(worktree)])
                    .map_err(failed)?;
            }
            let mut keep = tx
                .prepare(
                    "INSERT OR REPLACE INTO statuses (repository, worktree, asked_at_unix_ms,
                         evidence, branch, head, paths, conflicted, newest_modified_at_unix_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                )
                .map_err(failed)?;
            for status in read {
                keep.execute(params![
                    repository,
                    bytes(&status.worktree),
                    stored(status.asked_at_unix_ms),
                    status.evidence.cast_signed(),
                    status.branch,
                    status.head,
                    status.dirty.paths,
                    status.dirty.conflicted,
                    status.dirty.newest_modified_at_unix_ms.map(stored),
                ])
                .map_err(failed)?;
            }
        }
        tx.commit().map_err(failed)
    }

    /// Forgets the statuses of every repository but those `open`.
    pub(in crate::host::work) fn prune_statuses<'a>(
        &mut self,
        open: impl Iterator<Item = &'a Path>,
    ) -> Result<(), String> {
        let open = open.map(bytes).collect::<Vec<_>>();
        self.0
            .execute(
                &format!(
                    "DELETE FROM statuses WHERE repository NOT IN ({})",
                    placeholders(open.len())
                ),
                params_from_iter(open),
            )
            .map(drop)
            .map_err(failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    fn status(worktree: &[u8], at: u64) -> Status {
        Status {
            worktree: OsStr::from_bytes(worktree).into(),
            asked_at_unix_ms: at,
            // Above what SQLite's integers can say without a sign.
            evidence: u64::MAX - at,
            branch: Some("feature".into()),
            head: Some("a".repeat(40)),
            dirty: Dirty {
                paths: 3,
                conflicted: 1,
                newest_modified_at_unix_ms: Some(at),
            },
        }
    }

    fn kept(store: &mut Store, repository: &str) -> Vec<Status> {
        store.statuses(Path::new(repository)).unwrap()
    }

    #[test]
    fn statuses_are_kept_as_read_until_read_again_or_gone() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("work.sqlite3");
        let mut store = Store::open(&file).unwrap();
        let (one, two) = (Path::new("/one/.git"), Path::new("/two/.git"));
        let detached = Status {
            branch: None,
            dirty: Dirty::default(),
            ..status(b"/one/\xff", 5)
        };
        store
            .keep_statuses(
                one,
                &[status(b"/one", 1), detached.clone()],
                &[],
                true,
                false,
            )
            .unwrap();
        store
            .keep_statuses(two, &[status(b"/two", 2)], &[], true, false)
            .unwrap();
        drop(store);

        let mut store = Store::open(&file).unwrap();
        assert_eq!(
            kept(&mut store, "/one/.git"),
            [status(b"/one", 1), detached.clone()]
        );

        // One read again, one that came, and one that went.
        let read = [status(b"/one", 7), status(b"/one/new", 8)];
        store
            .keep_statuses(one, &read, &[detached.worktree], false, true)
            .unwrap();
        assert_eq!(kept(&mut store, "/one/.git"), read);

        // A daemon's first look at a project drops what an earlier one had of
        // worktrees that are gone.
        store
            .keep_statuses(one, &[status(b"/one", 9)], &[], true, false)
            .unwrap();
        assert_eq!(kept(&mut store, "/one/.git"), [status(b"/one", 9)]);
        assert_eq!(kept(&mut store, "/two/.git"), [status(b"/two", 2)]);

        store.prune_statuses([two].into_iter()).unwrap();
        assert_eq!(kept(&mut store, "/one/.git"), []);
        assert_eq!(kept(&mut store, "/two/.git"), [status(b"/two", 2)]);
        store.prune_statuses(std::iter::empty()).unwrap();
        assert_eq!(kept(&mut store, "/two/.git"), []);
    }
}
