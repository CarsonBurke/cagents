//! The Work board's own durable facts, independent of the workspace model:
//! when an agent last worked in each worktree, the user's pins, the last forge
//! listing per repository and the Linear tickets cards name.
//! Everything else on a card is re-read from Git.
use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsStr,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

use diesel::{connection::SimpleConnection, prelude::*, sqlite::SqliteConnection};

use crate::work::Column;

// The next migration must use version 3. Version 2 identifies the old forge activity layout.
const SCHEMA_VERSION: i32 = 1;
/// Previously shipped for the additive forge column. Normalize it to v1
/// so older daemons can still open the store.
const FORGE_ACTIVITY_SCHEMA_VERSION: i32 = 2;
/// Keep a warm snapshot for recently active checkouts that might reopen.
pub(super) const INACTIVE_FORGE_SNAPSHOTS: i64 = 64;

mod schema {
    diesel::table! {
        session_activity (worktree) {
            worktree -> Binary,
            at_unix_ms -> BigInt,
        }
    }
    diesel::table! {
        pins (repository, item) {
            repository -> Binary,
            item -> Text,
            placement -> Text,
        }
    }
    diesel::table! {
        forge (repository) {
            repository -> Binary,
            synced_at_unix_ms -> BigInt,
            snapshot -> Text,
            last_used_at_unix_ms -> BigInt,
        }
    }
    diesel::table! {
        tickets (reference) {
            reference -> Text,
            identifier -> Text,
            title -> Text,
            url -> Text,
        }
    }
}
use schema::{forge, pins, session_activity, tickets};

/// What a Linear reference, a linked issue's id or a branch name's
/// identifier, resolved to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Ticket {
    pub identifier: String,
    pub title: String,
    pub url: String,
}

#[derive(diesel::QueryableByName)]
struct SchemaVersion {
    #[diesel(sql_type = diesel::sql_types::Integer)]
    user_version: i32,
}

fn has_forge_column(connection: &mut SqliteConnection, name: &str) -> QueryResult<bool> {
    use diesel::sql_types::{Bool, Text};

    diesel::select(
        diesel::dsl::sql::<Bool>("EXISTS (SELECT 1 FROM pragma_table_info('forge') WHERE name = ")
            .bind::<Text, _>(name)
            .sql(")"),
    )
    .get_result(connection)
}

pub(super) struct Store(SqliteConnection);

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

impl Store {
    pub(super) fn open(path: &Path) -> Result<Self, String> {
        drop(crate::secure_file::open_private_append_file(path).map_err(failed)?);
        // A URI keeps non-UTF-8 names intact and quotes SQLite's URI syntax.
        let absolute = std::path::absolute(path).map_err(failed)?;
        let uri = url::Url::from_file_path(absolute)
            .map_err(|()| failed("the path cannot be represented as a file URI"))?;
        let mut connection = SqliteConnection::establish(uri.as_str()).map_err(failed)?;
        let schema_version = |connection: &mut SqliteConnection| {
            diesel::sql_query("PRAGMA user_version")
                .get_result::<SchemaVersion>(connection)
                .map(|version| version.user_version)
        };
        let version = schema_version(&mut connection).map_err(failed)?;
        let newer = || failed("it was created by a newer cagents version");
        if version > FORGE_ACTIVITY_SCHEMA_VERSION {
            return Err(newer());
        }
        // Losing the last write to a power cut costs at most one pin or one
        // activity stamp; every other fact is re-read from Git.
        connection
            .batch_execute(
                "PRAGMA busy_timeout=1000;
                 PRAGMA journal_mode=WAL;
                 PRAGMA synchronous=NORMAL;",
            )
            .map_err(failed)?;
        if version != SCHEMA_VERSION
            || !has_forge_column(&mut connection, "last_used_at_unix_ms").map_err(failed)?
        {
            let supported = connection
            .immediate_transaction(|connection| {
                let version = schema_version(connection)?;
                if version > FORGE_ACTIVITY_SCHEMA_VERSION {
                    return Ok::<_, diesel::result::Error>(false);
                }
                if version < SCHEMA_VERSION {
                    connection.batch_execute(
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
                    )?;
                }
                let has_used = has_forge_column(connection, "last_used_at_unix_ms")?;
                let has_legacy = has_forge_column(connection, "last_active_at_unix_ms")?;
                // Leave the v2 column name free for the v2 daemon's migration.
                // An intervening v2 run may have stamped its own column again.
                match (has_used, has_legacy) {
                    (false, false) => connection.batch_execute(
                        "ALTER TABLE forge ADD COLUMN last_used_at_unix_ms INTEGER NOT NULL DEFAULT 0;
                         UPDATE forge SET last_used_at_unix_ms = synced_at_unix_ms;",
                    )?,
                    (false, true) => connection.batch_execute(
                        "ALTER TABLE forge RENAME COLUMN last_active_at_unix_ms TO last_used_at_unix_ms;",
                    )?,
                    (true, true) => connection.batch_execute(
                        "UPDATE forge SET last_used_at_unix_ms = last_active_at_unix_ms
                         WHERE last_active_at_unix_ms > last_used_at_unix_ms;
                         ALTER TABLE forge DROP COLUMN last_active_at_unix_ms;",
                    )?,
                    (true, false) => {}
                }
                if version != SCHEMA_VERSION {
                    connection.batch_execute(&format!("PRAGMA user_version={SCHEMA_VERSION};"))?;
                }
                Ok(true)
            })
            .map_err(failed)?;
            if !supported {
                return Err(newer());
            }
        }
        Ok(Self(connection))
    }

    /// When an agent last worked in each worktree.
    pub(super) fn session_activity(&mut self) -> Result<HashMap<PathBuf, u64>, String> {
        Ok(session_activity::table
            .select((session_activity::worktree, session_activity::at_unix_ms))
            .load::<(Vec<u8>, i64)>(&mut self.0)
            .map_err(failed)?
            .into_iter()
            .map(|(worktree, at)| (path(worktree), millis(at)))
            .collect())
    }

    /// Records activity stamps, never moving one backwards, and forgets those
    /// older than `forget_before_unix_ms`: past every stale window, a stamp no
    /// longer changes any card.
    pub(super) fn record_session_activity(
        &mut self,
        stamps: &[(PathBuf, u64)],
        forget_before_unix_ms: u64,
    ) -> Result<(), String> {
        self.0
            .transaction::<_, diesel::result::Error, _>(|connection| {
                for (worktree, at) in stamps {
                    diesel::sql_query(
                        "INSERT INTO session_activity (worktree, at_unix_ms) VALUES (?, ?)
                         ON CONFLICT (worktree) DO UPDATE
                         SET at_unix_ms = max(at_unix_ms, excluded.at_unix_ms)",
                    )
                    .bind::<diesel::sql_types::Binary, _>(bytes(worktree))
                    .bind::<diesel::sql_types::BigInt, _>(stored(*at))
                    .execute(connection)?;
                }
                diesel::delete(
                    session_activity::table
                        .filter(session_activity::at_unix_ms.lt(stored(forget_before_unix_ms))),
                )
                .execute(connection)?;
                Ok(())
            })
            .map_err(failed)
    }

    /// Every pin, by repository and item storage key.
    pub(super) fn pins(&mut self) -> Result<BTreeMap<(PathBuf, String), Column>, String> {
        let rows = pins::table
            .select((pins::repository, pins::item, pins::placement))
            .load::<(Vec<u8>, String, String)>(&mut self.0)
            .map_err(failed)?;
        // A column a newer version added is ignored rather than failing the
        // whole board; the pin stays stored for that version.
        Ok(rows
            .into_iter()
            .filter_map(|(repository, item, placement)| {
                Some(((path(repository), item), placement.parse().ok()?))
            })
            .collect())
    }

    pub(super) fn set_pin(
        &mut self,
        repository: &Path,
        item: &str,
        column: Option<Column>,
    ) -> Result<(), String> {
        let key = (pins::repository.eq(bytes(repository)), pins::item.eq(item));
        match column {
            Some(column) => diesel::insert_into(pins::table)
                .values((key.0, key.1, pins::placement.eq(column.as_str())))
                .on_conflict((pins::repository, pins::item))
                .do_update()
                .set(pins::placement.eq(column.as_str()))
                .execute(&mut self.0),
            None => diesel::delete(pins::table.filter(key.0).filter(key.1)).execute(&mut self.0),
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
        let items = pins::table
            .filter(pins::repository.eq(bytes(repository)))
            .select(pins::item)
            .load::<String>(&mut self.0)
            .map_err(failed)?;
        let gone = items
            .into_iter()
            .filter(|item| !keep(item))
            .collect::<Vec<_>>();
        if !gone.is_empty() {
            diesel::delete(
                pins::table
                    .filter(pins::repository.eq(bytes(repository)))
                    .filter(pins::item.eq_any(&gone)),
            )
            .execute(&mut self.0)
            .map_err(failed)?;
        }
        Ok(gone)
    }

    /// Reads just the checkout being tracked, without loading inactive payloads.
    pub(super) fn forge_snapshot(
        &mut self,
        repository: &Path,
    ) -> Result<Option<(u64, String)>, String> {
        forge::table
            .find(bytes(repository))
            .select((forge::synced_at_unix_ms, forge::snapshot))
            .first::<(i64, String)>(&mut self.0)
            .optional()
            .map(|row| row.map(|(at, snapshot)| (millis(at), snapshot)))
            .map_err(failed)
    }

    pub(super) fn prune_forge_snapshots<'a>(
        &mut self,
        active: impl Iterator<Item = &'a Path>,
    ) -> Result<(), String> {
        let inactive = diesel::alias!(forge as inactive_forge);
        let repository = inactive.field(forge::repository);
        let overflow = inactive
            .filter(repository.ne_all(active.map(bytes)))
            .select(repository)
            .order((
                // A downgraded daemon can write a listing without stamping
                // activity. Its listing timestamp still counts as activity.
                diesel::dsl::sql::<diesel::sql_types::BigInt>(
                    "max(inactive_forge.last_used_at_unix_ms, inactive_forge.synced_at_unix_ms)",
                )
                .desc(),
                repository.asc(),
            ))
            .limit(i64::MAX)
            .offset(INACTIVE_FORGE_SNAPSHOTS);
        diesel::delete(forge::table.filter(forge::repository.eq_any(overflow)))
            .execute(&mut self.0)
            .map(drop)
            .map_err(failed)
    }

    pub(super) fn mark_forge_snapshots_active<'a>(
        &mut self,
        repositories: impl Iterator<Item = &'a Path>,
        at_unix_ms: u64,
    ) -> Result<(), String> {
        diesel::update(forge::table.filter(forge::repository.eq_any(repositories.map(bytes))))
            .filter(forge::last_used_at_unix_ms.lt(stored(at_unix_ms)))
            .set(forge::last_used_at_unix_ms.eq(stored(at_unix_ms)))
            .execute(&mut self.0)
            .map(drop)
            .map_err(failed)
    }

    pub(super) fn save_forge_snapshot(
        &mut self,
        repository: &Path,
        synced_at_unix_ms: u64,
        snapshot: &str,
    ) -> Result<(), String> {
        diesel::insert_into(forge::table)
            .values((
                forge::repository.eq(bytes(repository)),
                forge::synced_at_unix_ms.eq(stored(synced_at_unix_ms)),
                forge::snapshot.eq(snapshot),
                forge::last_used_at_unix_ms.eq(stored(synced_at_unix_ms)),
            ))
            .on_conflict(forge::repository)
            .do_update()
            .set((
                forge::synced_at_unix_ms.eq(stored(synced_at_unix_ms)),
                forge::snapshot.eq(snapshot),
                forge::last_used_at_unix_ms.eq(diesel::dsl::sql::<diesel::sql_types::BigInt>(
                    "max(forge.last_used_at_unix_ms, excluded.last_used_at_unix_ms)",
                )),
            ))
            .execute(&mut self.0)
            .map(drop)
            .map_err(failed)
    }
}

impl Store {
    pub(super) fn tickets(&mut self) -> Result<BTreeMap<String, Ticket>, String> {
        Ok(tickets::table
            .select((
                tickets::reference,
                tickets::identifier,
                tickets::title,
                tickets::url,
            ))
            .load::<(String, String, String, String)>(&mut self.0)
            .map_err(failed)?
            .into_iter()
            .map(|(reference, identifier, title, url)| {
                (
                    reference,
                    Ticket {
                        identifier,
                        title,
                        url,
                    },
                )
            })
            .collect())
    }

    pub(super) fn save_ticket(&mut self, reference: &str, ticket: &Ticket) -> Result<(), String> {
        let values = (
            tickets::identifier.eq(&ticket.identifier),
            tickets::title.eq(&ticket.title),
            tickets::url.eq(&ticket.url),
        );
        diesel::insert_into(tickets::table)
            .values((tickets::reference.eq(reference), values))
            .on_conflict(tickets::reference)
            .do_update()
            .set(values)
            .execute(&mut self.0)
            .map(drop)
            .map_err(failed)
    }

    /// Forgets a reference Linear no longer answers with an issue.
    pub(super) fn forget_ticket(&mut self, reference: &str) -> Result<(), String> {
        diesel::delete(tickets::table.filter(tickets::reference.eq(reference)))
            .execute(&mut self.0)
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
        let mut connection = SqliteConnection::establish(file.to_str().unwrap()).unwrap();
        connection
            .batch_execute(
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
        let activity = forge::table
            .find(bytes(repository))
            .select(forge::last_used_at_unix_ms)
            .first::<i64>(&mut store.0)
            .unwrap();
        assert_eq!(activity, 7);
        let version = diesel::sql_query("PRAGMA user_version")
            .get_result::<SchemaVersion>(&mut store.0)
            .unwrap();
        assert_eq!(version.user_version, 1);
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
            .batch_execute(
                "ALTER TABLE forge RENAME COLUMN last_used_at_unix_ms TO last_active_at_unix_ms;
                 PRAGMA user_version=2;",
            )
            .unwrap();
        drop(store);

        drop(Store::open(&file).unwrap());
        let legacy = rusqlite::Connection::open(&file).unwrap();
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
        let activity = |store: &mut Store, repository| {
            forge::table
                .find(bytes(repository))
                .select(forge::last_used_at_unix_ms)
                .first::<i64>(&mut store.0)
                .unwrap()
        };
        assert_eq!(activity(&mut store, v2), 30);
        assert_eq!(activity(&mut store, Path::new("/downgraded")), 40);
        assert!(!has_forge_column(&mut store.0, "last_active_at_unix_ms").unwrap());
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
        let mut connection = SqliteConnection::establish(file.to_str().unwrap()).unwrap();
        connection.batch_execute("PRAGMA user_version=3;").unwrap();
        drop(connection);
        assert!(
            Store::open(&file)
                .err()
                .unwrap()
                .contains("newer cagents version")
        );
    }
}
