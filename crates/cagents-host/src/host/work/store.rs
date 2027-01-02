//! The Work board's own durable facts, independent of the workspace model:
//! when an agent last worked in each worktree, the user's pins, the last forge
//! listing per repository and the Linear tickets cards name.
//! What conversations did to pull requests is in [`holders`], what was sent
//! back to their agents in [`send_back`], and what Git said of each worktree in
//! [`statuses`].
//! Everything else on a card is re-read from Git.
use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsStr,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

use rusqlite::{
    Connection, OpenFlags, OptionalExtension, TransactionBehavior, params, params_from_iter,
};

use crate::{host::model::PragmaOverride, work::Column};

mod holders;
mod send_back;
mod statuses;
pub(super) use holders::{Conversation, Position, Source, Span, Touch, Worked};
pub(super) use send_back::{CONFLICT, Sending, Told};
pub(super) use statuses::Status;

// The next migration must use version 3. Version 2 identifies the old forge activity layout.
const SCHEMA_VERSION: i32 = 1;
/// Previously shipped for the additive forge column. Normalize it to v1
/// so older daemons can still open the store.
const FORGE_ACTIVITY_SCHEMA_VERSION: i32 = 2;
/// Keep a warm snapshot for recently active checkouts that might reopen.
pub(super) const INACTIVE_FORGE_SNAPSHOTS: i64 = 64;

/// What a Linear reference, a linked issue's id or a branch name's
/// identifier, resolved to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Ticket {
    pub identifier: String,
    pub title: String,
    pub url: String,
}

fn has_forge_column(connection: &Connection, name: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('forge') WHERE name = ?1)",
        [name],
        |row| row.get(0),
    )
}

fn placeholders(count: usize) -> String {
    let mut out = String::with_capacity(count.saturating_mul(2));
    for index in 0..count {
        if index > 0 {
            out.push(',');
        }
        out.push('?');
    }
    out
}

pub(super) struct Store(Connection);

fn bytes(path: &Path) -> &[u8] {
    path.as_os_str().as_bytes()
}

fn path(bytes: Vec<u8>) -> PathBuf {
    PathBuf::from(OsStr::from_bytes(&bytes))
}

fn millis(value: i64) -> u64 {
    u64::try_from(value).unwrap_or_default()
}

fn stored(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn failed(error: impl std::fmt::Display) -> String {
    format!("Work board store: {error}")
}

/// Takes back what the rows that are left of a damaged store would do wrong
/// without those of the tables in `lost`.
fn settle(db: &Connection, lost: &[String]) -> rusqlite::Result<()> {
    let lost = |tables: &[&str]| lost.iter().any(|table| tables.contains(&table.as_str()));
    // The others refer to a conversation by a number that a new one would be
    // given again. All of it is read from the transcripts once more.
    if lost(&holders::NAMES) {
        crate::host::damaged::empty(db, &holders::NAMES)?;
    }
    // An agent would be told again of what it already was.
    if lost(&["sent_back", "sent_back_causes"]) {
        crate::host::damaged::empty(db, &["handed_over"])?;
    }
    Ok(())
}

impl Store {
    /// As [`Self::open`], but repairs a damaged store.
    pub(super) fn open_or_repair(path: &Path) -> Result<Self, String> {
        crate::host::damaged::open_or_repair(path, settle, Self::open)
    }

    pub(super) fn open(path: &Path) -> Result<Self, String> {
        drop(crate::secure_file::open_private_append_file(path).map_err(failed)?);
        // A URI keeps non-UTF-8 names intact and quotes SQLite's URI syntax.
        let absolute = std::path::absolute(path).map_err(failed)?;
        let uri = url::Url::from_file_path(absolute)
            .map_err(|()| failed("the path cannot be represented as a file URI"))?;
        let mut connection = Connection::open_with_flags(
            uri.as_str(),
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_URI,
        )
        .map_err(failed)?;
        let schema_version = |connection: &Connection| -> rusqlite::Result<i32> {
            connection.query_row("PRAGMA user_version", [], |row| row.get(0))
        };
        let version = schema_version(&connection).map_err(failed)?;
        let newer = || failed("it was created by a newer cagents version");
        if version > FORGE_ACTIVITY_SCHEMA_VERSION {
            return Err(newer());
        }
        // Most of what is here can be read again where it came from, so a
        // commit doesn't wait for the disk: that writes a multiple of the few
        // rows it is for. Nothing is lost if the daemon crashes. For the rest
        // there is `flushed`.
        connection
            .execute_batch(
                "PRAGMA busy_timeout=1000;
                 PRAGMA journal_mode=WAL;
                 PRAGMA synchronous=NORMAL;
                 PRAGMA temp_store=MEMORY;
                 PRAGMA cache_size=-16000;",
            )
            .map_err(failed)?;
        if version != SCHEMA_VERSION
            || !has_forge_column(&connection, "last_used_at_unix_ms").map_err(failed)?
        {
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(failed)?;
            let version = schema_version(&tx).map_err(failed)?;
            if version > FORGE_ACTIVITY_SCHEMA_VERSION {
                return Err(newer());
            }
            if version < SCHEMA_VERSION {
                tx.execute_batch(
                    "CREATE TABLE IF NOT EXISTS session_activity (
                         worktree BLOB PRIMARY KEY, at_unix_ms INTEGER NOT NULL);
                     CREATE TABLE IF NOT EXISTS pins (
                         repository BLOB NOT NULL, item TEXT NOT NULL, placement TEXT NOT NULL,
                         PRIMARY KEY (repository, item));
                     CREATE TABLE IF NOT EXISTS forge (
                         repository BLOB PRIMARY KEY, synced_at_unix_ms INTEGER NOT NULL,
                         snapshot TEXT NOT NULL);
                     CREATE TABLE IF NOT EXISTS tickets (
                         reference TEXT PRIMARY KEY, identifier TEXT NOT NULL, title TEXT NOT NULL,
                         url TEXT NOT NULL);",
                )
                .map_err(failed)?;
            }
            let has_used = has_forge_column(&tx, "last_used_at_unix_ms").map_err(failed)?;
            let has_legacy = has_forge_column(&tx, "last_active_at_unix_ms").map_err(failed)?;
            // Leave the v2 column name free for the v2 daemon's migration.
            // An intervening v2 run may have stamped its own column again.
            match (has_used, has_legacy) {
                (false, false) => tx
                    .execute_batch(
                        "ALTER TABLE forge ADD COLUMN last_used_at_unix_ms INTEGER NOT NULL DEFAULT 0;
                         UPDATE forge SET last_used_at_unix_ms = synced_at_unix_ms;",
                    )
                    .map_err(failed)?,
                (false, true) => tx
                    .execute_batch(
                        "ALTER TABLE forge RENAME COLUMN last_active_at_unix_ms TO last_used_at_unix_ms;",
                    )
                    .map_err(failed)?,
                (true, true) => tx
                    .execute_batch(
                        "UPDATE forge SET last_used_at_unix_ms = last_active_at_unix_ms
                         WHERE last_active_at_unix_ms > last_used_at_unix_ms;
                         ALTER TABLE forge DROP COLUMN last_active_at_unix_ms;",
                    )
                    .map_err(failed)?,
                (true, false) => {}
            }
            if version != SCHEMA_VERSION {
                tx.execute_batch(&format!("PRAGMA user_version={SCHEMA_VERSION};"))
                    .map_err(failed)?;
            }
            tx.commit().map_err(failed)?;
        }
        // Tables an older daemon ignores need no new version.
        for tables in [holders::TABLES, send_back::TABLES, statuses::TABLES] {
            connection.execute_batch(tables).map_err(failed)?;
        }
        Ok(Self(connection))
    }

    /// The connection for what has to outlast a power cut: what nothing else
    /// could tell, and what the next daemon would go wrong without. The disk
    /// has what it commits, and all that was committed before.
    fn flushed(&mut self) -> Result<PragmaOverride<'_>, String> {
        PragmaOverride::set(&mut self.0, "synchronous", "FULL").map_err(failed)
    }

    /// When an agent last worked in each worktree.
    pub(super) fn session_activity(&mut self) -> Result<HashMap<PathBuf, u64>, String> {
        let mut statement = self
            .0
            .prepare("SELECT worktree, at_unix_ms FROM session_activity")
            .map_err(failed)?;
        let rows = statement
            .query_map([], |row| {
                let worktree: Vec<u8> = row.get(0)?;
                let at: i64 = row.get(1)?;
                Ok((path(worktree), millis(at)))
            })
            .map_err(failed)?;
        rows.collect::<rusqlite::Result<HashMap<_, _>>>()
            .map_err(failed)
    }

    /// Records activity stamps, never moving one backwards, and forgets those
    /// older than `forget_before_unix_ms`: past every stale window, a stamp no
    /// longer changes any card.
    pub(super) fn record_session_activity(
        &mut self,
        stamps: &[(PathBuf, u64)],
        forget_before_unix_ms: u64,
    ) -> Result<(), String> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failed)?;
        {
            let mut upsert = tx
                .prepare(
                    "INSERT INTO session_activity (worktree, at_unix_ms) VALUES (?1, ?2)
                     ON CONFLICT (worktree) DO UPDATE
                     SET at_unix_ms = max(at_unix_ms, excluded.at_unix_ms)",
                )
                .map_err(failed)?;
            for (worktree, at) in stamps {
                upsert
                    .execute(params![bytes(worktree), stored(*at)])
                    .map_err(failed)?;
            }
        }
        tx.execute(
            "DELETE FROM session_activity WHERE at_unix_ms < ?1",
            params![stored(forget_before_unix_ms)],
        )
        .map_err(failed)?;
        tx.commit().map_err(failed)
    }

    /// Every pin, by repository and item storage key.
    pub(super) fn pins(&mut self) -> Result<BTreeMap<(PathBuf, String), Column>, String> {
        let mut statement = self
            .0
            .prepare("SELECT repository, item, placement FROM pins")
            .map_err(failed)?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(failed)?;
        // A column a newer version added is ignored rather than failing the
        // whole board; the pin stays stored for that version.
        let mut pins = BTreeMap::new();
        for row in rows {
            let (repository, item, placement) = row.map_err(failed)?;
            let column = placement.parse();
            crate::host::try_out::saw(
                "pins",
                &format!("{}\n{item}", String::from_utf8_lossy(&repository)),
                column.is_ok(),
            );
            if let Ok(column) = column {
                pins.insert((path(repository), item), column);
            }
        }
        Ok(pins)
    }

    pub(super) fn set_pin(
        &mut self,
        repository: &Path,
        item: &str,
        column: Option<Column>,
    ) -> Result<(), String> {
        let db = self.flushed()?;
        match column {
            Some(column) => db.execute(
                "INSERT INTO pins (repository, item, placement) VALUES (?1, ?2, ?3)
                 ON CONFLICT (repository, item) DO UPDATE SET placement = excluded.placement",
                params![bytes(repository), item, column.as_str()],
            ),
            None => db.execute(
                "DELETE FROM pins WHERE repository = ?1 AND item = ?2",
                params![bytes(repository), item],
            ),
        }
        .map(drop)
        .map_err(failed)
    }

    /// Forgets the pins of cards that no longer exist in `repository`, so a
    /// branch recreated under an old name does not inherit an old placement.
    pub(super) fn retain_pins(
        &mut self,
        repository: &Path,
        keep: impl Fn(&str) -> bool,
    ) -> Result<Vec<String>, String> {
        let items = {
            let mut statement = self
                .0
                .prepare("SELECT item FROM pins WHERE repository = ?1")
                .map_err(failed)?;
            let rows = statement
                .query_map([bytes(repository)], |row| row.get::<_, String>(0))
                .map_err(failed)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(failed)?
        };
        let gone = items
            .into_iter()
            .filter(|item| !keep(item))
            .collect::<Vec<_>>();
        if !gone.is_empty() {
            let mut db = self.flushed()?;
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(failed)?;
            {
                let mut delete = tx
                    .prepare("DELETE FROM pins WHERE repository = ?1 AND item = ?2")
                    .map_err(failed)?;
                for item in &gone {
                    delete
                        .execute(params![bytes(repository), item])
                        .map_err(failed)?;
                }
            }
            tx.commit().map_err(failed)?;
        }
        Ok(gone)
    }

    /// Reads just the checkout being tracked, without loading inactive payloads.
    pub(super) fn forge_snapshot(
        &mut self,
        repository: &Path,
    ) -> Result<Option<(u64, String)>, String> {
        self.0
            .query_row(
                "SELECT synced_at_unix_ms, snapshot FROM forge WHERE repository = ?1",
                [bytes(repository)],
                |row| Ok((millis(row.get::<_, i64>(0)?), row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(failed)
    }

    pub(super) fn prune_forge_snapshots<'a>(
        &mut self,
        active: impl Iterator<Item = &'a Path>,
    ) -> Result<(), String> {
        let active: Vec<&[u8]> = active.map(bytes).collect();
        // A downgraded daemon can write a listing without stamping activity.
        // Its listing timestamp still counts as activity.
        if active.is_empty() {
            self.0
                .execute(
                    "DELETE FROM forge WHERE repository IN (
                         SELECT repository FROM forge
                         ORDER BY max(last_used_at_unix_ms, synced_at_unix_ms) DESC, repository ASC
                         LIMIT -1 OFFSET ?1
                     )",
                    params![INACTIVE_FORGE_SNAPSHOTS],
                )
                .map(drop)
                .map_err(failed)
        } else {
            let sql = format!(
                "DELETE FROM forge WHERE repository IN (
                     SELECT repository FROM forge
                     WHERE repository NOT IN ({})
                     ORDER BY max(last_used_at_unix_ms, synced_at_unix_ms) DESC, repository ASC
                     LIMIT -1 OFFSET ?
                 )",
                placeholders(active.len()),
            );
            let mut bound: Vec<rusqlite::types::Value> = active
                .into_iter()
                .map(|repo| rusqlite::types::Value::Blob(repo.to_vec()))
                .collect();
            bound.push(rusqlite::types::Value::Integer(INACTIVE_FORGE_SNAPSHOTS));
            self.0
                .execute(&sql, params_from_iter(bound))
                .map(drop)
                .map_err(failed)
        }
    }

    pub(super) fn mark_forge_snapshots_active<'a>(
        &mut self,
        repositories: impl Iterator<Item = &'a Path>,
        at_unix_ms: u64,
    ) -> Result<(), String> {
        let repositories: Vec<&[u8]> = repositories.map(bytes).collect();
        if repositories.is_empty() {
            return Ok(());
        }
        let at = stored(at_unix_ms);
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failed)?;
        {
            let mut update = tx
                .prepare(
                    "UPDATE forge SET last_used_at_unix_ms = ?1
                     WHERE repository = ?2 AND last_used_at_unix_ms < ?1",
                )
                .map_err(failed)?;
            for repository in repositories {
                update.execute(params![at, repository]).map_err(failed)?;
            }
        }
        tx.commit().map_err(failed)
    }

    pub(super) fn save_forge_snapshot(
        &mut self,
        repository: &Path,
        synced_at_unix_ms: u64,
        snapshot: &str,
    ) -> Result<(), String> {
        let synced = stored(synced_at_unix_ms);
        self.flushed()?
            .execute(
                "INSERT INTO forge (repository, synced_at_unix_ms, snapshot, last_used_at_unix_ms)
                 VALUES (?1, ?2, ?3, ?2)
                 ON CONFLICT (repository) DO UPDATE SET
                     synced_at_unix_ms = excluded.synced_at_unix_ms,
                     snapshot = excluded.snapshot,
                     last_used_at_unix_ms = max(forge.last_used_at_unix_ms, excluded.last_used_at_unix_ms)",
                params![bytes(repository), synced, snapshot],
            )
            .map(drop)
            .map_err(failed)
    }
}

impl Store {
    pub(super) fn tickets(&mut self) -> Result<BTreeMap<String, Ticket>, String> {
        let mut statement = self
            .0
            .prepare("SELECT reference, identifier, title, url FROM tickets")
            .map_err(failed)?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    Ticket {
                        identifier: row.get(1)?,
                        title: row.get(2)?,
                        url: row.get(3)?,
                    },
                ))
            })
            .map_err(failed)?;
        rows.collect::<rusqlite::Result<BTreeMap<_, _>>>()
            .map_err(failed)
    }

    pub(super) fn save_ticket(&mut self, reference: &str, ticket: &Ticket) -> Result<(), String> {
        self.0
            .execute(
                "INSERT INTO tickets (reference, identifier, title, url) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (reference) DO UPDATE SET
                     identifier = excluded.identifier,
                     title = excluded.title,
                     url = excluded.url",
                params![reference, &ticket.identifier, &ticket.title, &ticket.url],
            )
            .map(drop)
            .map_err(failed)
    }

    /// Forgets a reference Linear no longer answers with an issue.
    pub(super) fn forget_ticket(&mut self, reference: &str) -> Result<(), String> {
        self.0
            .execute("DELETE FROM tickets WHERE reference = ?1", [reference])
            .map(drop)
            .map_err(failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn facts_survive_reopening_and_activity_never_moves_backwards() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("work.sqlite3");
        let repository = PathBuf::from(OsStr::from_bytes(b"/repo/\xff/.git"));
        let worktree = PathBuf::from("/repo/.worktrees/a");
        {
            let mut store = Store::open(&file).unwrap();
            store
                .record_session_activity(&[(worktree.clone(), 2_000)], 0)
                .unwrap();
            store
                .record_session_activity(&[(worktree.clone(), 1_000)], 0)
                .unwrap();
            store
                .set_pin(&repository, "branch:feature", Some(Column::InReview))
                .unwrap();
            store
                .set_pin(&repository, "branch:other", Some(Column::Stale))
                .unwrap();
            store
                .save_forge_snapshot(&repository, 5, "{\"first\":1}")
                .unwrap();
            store
                .save_forge_snapshot(&repository, 6, "{\"second\":2}")
                .unwrap();
        }
        let mut store = Store::open(&file).unwrap();
        assert_eq!(store.session_activity().unwrap()[&worktree], 2_000);
        assert_eq!(
            store.pins().unwrap(),
            BTreeMap::from([
                (
                    (repository.clone(), "branch:feature".to_owned()),
                    Column::InReview
                ),
                (
                    (repository.clone(), "branch:other".to_owned()),
                    Column::Stale
                ),
            ])
        );
        assert_eq!(
            store.forge_snapshot(&repository).unwrap(),
            Some((6, "{\"second\":2}".to_owned()))
        );

        store.set_pin(&repository, "branch:other", None).unwrap();
        assert_eq!(
            store
                .retain_pins(&repository, |item| item != "branch:feature")
                .unwrap(),
            vec!["branch:feature".to_owned()]
        );
        assert!(store.pins().unwrap().is_empty());

        store.record_session_activity(&[], 3_000).unwrap();
        assert!(store.session_activity().unwrap().is_empty());

        let ticket = |identifier: &str| Ticket {
            identifier: identifier.into(),
            title: "Fix it".into(),
            url: format!("https://linear.app/team/issue/{identifier}"),
        };
        store.save_ticket("uuid", &ticket("MAIN-1")).unwrap();
        store.save_ticket("uuid", &ticket("CORE-2")).unwrap();
        assert_eq!(
            store.tickets().unwrap(),
            BTreeMap::from([("uuid".to_owned(), ticket("CORE-2"))])
        );
        store.save_ticket("TEAM-1", &ticket("TEAM-1")).unwrap();
        store.forget_ticket("TEAM-1").unwrap();
        assert_eq!(
            store.tickets().unwrap(),
            BTreeMap::from([("uuid".to_owned(), ticket("CORE-2"))])
        );
    }

    #[test]
    fn only_what_must_outlast_a_power_cut_waits_for_the_disk() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(&directory.path().join("work.sqlite3")).unwrap();
        let synchronous = |db: &Connection| -> i64 {
            db.pragma_query_value(None, "synchronous", |row| row.get(0))
                .unwrap()
        };
        let (normal, full) = (1, 2);
        assert_eq!(synchronous(&store.0), normal);
        assert_eq!(synchronous(&store.flushed().unwrap()), full);
        assert_eq!(synchronous(&store.0), normal);
    }

    #[test]
    fn a_damaged_store_opens_with_what_can_be_read() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join(crate::host::work::FILE_NAME);
        let repository = PathBuf::from("/repo/.git");
        let mut store = Store::open(&file).unwrap();
        store
            .record_session_activity(&[(PathBuf::from("/repo/a"), 2_000)], 0)
            .unwrap();
        store.hand_over(crate::model::AgentId::new(), 1).unwrap();
        store
            .0
            .execute(
                "INSERT INTO conversation_files (conversation, file, read_to, before)
                 VALUES (1, 'transcript', 1, x'00')",
                [],
            )
            .unwrap();
        store
            .set_pin(&repository, "branch:feature", Some(Column::InReview))
            .unwrap();
        drop(store);
        crate::host::damaged::tests::with_each_part_damaged(&file, |part, file| {
            let mut store = Store::open_or_repair(file)
                .unwrap_or_else(|error| panic!("{part} is damaged: {error}"));
            let left = (
                store.pins().unwrap().len(),
                store.session_activity().unwrap().len(),
            );
            let expected = match part {
                "pins" => (0, 1),
                "session_activity" => (1, 0),
                "sqlite_schema" => (0, 0),
                _ => (1, 1),
            };
            assert_eq!(left, expected, "{part}");
            // Agents are told of nothing twice, and no conversation is taken
            // for another.
            let resends = matches!(part, "handed_over" | "sent_back" | "sent_back_causes");
            assert_eq!(
                store.handed_over().unwrap().is_empty(),
                resends || part == "sqlite_schema",
                "{part}"
            );
            let conversations: i64 = store
                .0
                .query_row("SELECT count(*) FROM conversation_files", [], |row| {
                    row.get(0)
                })
                .unwrap();
            let read_again = holders::NAMES.contains(&part) || part == "sqlite_schema";
            assert_eq!(conversations == 0, read_again, "{part}");
            store
                .set_pin(&repository, "branch:other", Some(Column::Stale))
                .unwrap();
        });
    }

    #[test]
    fn pruning_with_no_open_checkouts_keeps_at_most_64_with_deterministic_ties() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(&directory.path().join("work.sqlite3")).unwrap();
        let repositories = (0..INACTIVE_FORGE_SNAPSHOTS + 3)
            .map(|ordinal| PathBuf::from(format!("/repo/{ordinal:02}")))
            .collect::<Vec<_>>();
        for repository in repositories.iter().rev() {
            store.save_forge_snapshot(repository, 10, "{}").unwrap();
        }

        store.prune_forge_snapshots(std::iter::empty()).unwrap();

        for (ordinal, repository) in (0..).zip(&repositories) {
            assert_eq!(
                store.forge_snapshot(repository).unwrap().is_some(),
                ordinal < INACTIVE_FORGE_SNAPSHOTS,
                "{}",
                repository.display()
            );
        }
    }

    #[test]
    fn pruning_uses_activity_instead_of_the_listing_timestamp() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(&directory.path().join("work.sqlite3")).unwrap();
        let open = Path::new("/open");
        let recently_closed = Path::new("/recently-closed");
        store.save_forge_snapshot(open, 1, "{}").unwrap();
        store.save_forge_snapshot(recently_closed, 1, "{}").unwrap();
        for ordinal in 0..INACTIVE_FORGE_SNAPSHOTS {
            let repository = PathBuf::from(format!("/inactive/{ordinal:02}"));
            store.save_forge_snapshot(&repository, 10, "{}").unwrap();
        }
        for at in [20, 5] {
            store
                .mark_forge_snapshots_active(std::iter::once(recently_closed), at)
                .unwrap();
        }

        store.prune_forge_snapshots(std::iter::once(open)).unwrap();

        assert_eq!(store.forge_snapshot(open).unwrap(), Some((1, "{}".into())));
        assert_eq!(
            store.forge_snapshot(recently_closed).unwrap(),
            Some((1, "{}".into()))
        );
        let oldest = PathBuf::from(format!("/inactive/{:02}", INACTIVE_FORGE_SNAPSHOTS - 1));
        assert!(store.forge_snapshot(&oldest).unwrap().is_none());
    }

    #[test]
    fn migrating_v1_uses_the_listing_timestamp_as_initial_activity() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("work.sqlite3");
        let connection = Connection::open(&file).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE forge (repository BLOB PRIMARY KEY, synced_at_unix_ms INTEGER NOT NULL,
                    snapshot TEXT NOT NULL);
                 INSERT INTO forge VALUES (CAST('/legacy' AS BLOB), 7, '{}');
                 PRAGMA user_version=1;",
            )
            .unwrap();
        drop(connection);

        let mut store = Store::open(&file).unwrap();
        let repository = Path::new("/legacy");
        assert_eq!(
            store.forge_snapshot(repository).unwrap(),
            Some((7, "{}".into()))
        );
        let activity: i64 = store
            .0
            .query_row(
                "SELECT last_used_at_unix_ms FROM forge WHERE repository = ?1",
                [bytes(repository)],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(activity, 7);
        let version: i32 = store
            .0
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 1);
        drop(store);
        assert!(Store::open(&file).is_ok());
    }

    #[test]
    fn v2_becomes_writable_by_an_older_daemon_and_its_listings_stay_recent() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("work.sqlite3");
        let mut store = Store::open(&file).unwrap();
        let v2 = Path::new("/v2");
        store.save_forge_snapshot(v2, 1, "{}").unwrap();
        store
            .mark_forge_snapshots_active(std::iter::once(v2), 30)
            .unwrap();
        store
            .0
            .execute_batch(
                "ALTER TABLE forge RENAME COLUMN last_used_at_unix_ms TO last_active_at_unix_ms;
                 PRAGMA user_version=2;",
            )
            .unwrap();
        drop(store);

        drop(Store::open(&file).unwrap());
        let legacy = Connection::open(&file).unwrap();
        let version: i32 = legacy
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 1);
        // These writes use the columns known to the v1 daemon.
        legacy
            .execute_batch(
                "INSERT INTO forge (repository, synced_at_unix_ms, snapshot)
                 VALUES (CAST('/downgraded' AS BLOB), 20, '{}');
             INSERT INTO pins VALUES (CAST('/v2' AS BLOB), 'branch:feature', 'in_review');
             INSERT INTO session_activity VALUES (CAST('/v2' AS BLOB), 11);",
            )
            .unwrap();
        // The v2 daemon runs this migration when it opens a v1 database.
        legacy
            .execute_batch(
                "BEGIN IMMEDIATE;
                 ALTER TABLE forge ADD COLUMN last_active_at_unix_ms INTEGER NOT NULL DEFAULT 0;
                 UPDATE forge SET last_active_at_unix_ms = synced_at_unix_ms;
                 PRAGMA user_version=2;
                 COMMIT;
                 UPDATE forge SET last_active_at_unix_ms = 40
                     WHERE repository = CAST('/downgraded' AS BLOB);",
            )
            .unwrap();
        drop(legacy);

        let mut store = Store::open(&file).unwrap();
        let activity = |store: &Store, repository| -> i64 {
            store
                .0
                .query_row(
                    "SELECT last_used_at_unix_ms FROM forge WHERE repository = ?1",
                    [bytes(repository)],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(activity(&store, v2), 30);
        assert_eq!(activity(&store, Path::new("/downgraded")), 40);
        assert!(!has_forge_column(&store.0, "last_active_at_unix_ms").unwrap());
        for ordinal in 0..INACTIVE_FORGE_SNAPSHOTS {
            let older = PathBuf::from(format!("/older/{ordinal:02}"));
            store.save_forge_snapshot(&older, 10, "{}").unwrap();
        }
        store.prune_forge_snapshots(std::iter::empty()).unwrap();
        assert_eq!(store.forge_snapshot(v2).unwrap(), Some((1, "{}".into())));
        assert_eq!(
            store.forge_snapshot(Path::new("/downgraded")).unwrap(),
            Some((20, "{}".into()))
        );
        assert_eq!(store.session_activity().unwrap()[v2], 11);
        assert_eq!(
            store.pins().unwrap()[&(v2.into(), "branch:feature".into())],
            Column::InReview
        );
    }

    #[test]
    fn a_newer_schema_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("work.sqlite3");
        let connection = Connection::open(&file).unwrap();
        connection.execute_batch("PRAGMA user_version=3;").unwrap();
        drop(connection);
        assert!(
            Store::open(&file)
                .err()
                .unwrap()
                .contains("newer cagents version")
        );
    }
}
