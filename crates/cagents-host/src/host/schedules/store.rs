//! Each lineage's schedule, kept so it outlives the daemon and the agent.

use std::{collections::BTreeMap, path::Path};

use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{agent_execution::Lineage, chat::Schedule};

/// Stage of a durable pre-send scheduled fire stored under `$.pending_fire`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PendingFireStage {
    /// The schedule was consumed/advanced on disk before calling the surviving
    /// helper with `once_name`.
    Sending,
    /// Startup recovery found `once_name` neither taken nor pending and
    /// restored `claimed` into the schedule while preserving `(actor_instance,
    /// once_name)` for the retry.
    Retrying,
}

/// Pre-send intent recorded alongside a lineage's schedule row for surviving
/// `takes_once` retained helpers, enabling exact-once crash recovery across
/// `SIGKILL` in the commit-before-send window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PendingFire {
    pub(super) stage: PendingFireStage,
    pub(super) claimed: super::Claimed,
    pub(super) actor_instance: Uuid,
    pub(super) once_name: String,
}

/// Everything loaded from `schedules.sqlite3` at startup.
pub(super) struct Loaded {
    pub(super) schedules: BTreeMap<Lineage, Schedule>,
    pub(super) pending: BTreeMap<Lineage, PendingFire>,
}

pub(super) struct Store {
    db: Connection,
}

impl Store {
    pub(super) fn open(path: &Path) -> Result<Self, String> {
        let message = |error: std::io::Error| format!("{}: {error}", path.display());
        crate::secure_file::prepare_private_sqlite_file(path).map_err(message)?;
        crate::secure_file::reject_symlink_components(path).map_err(message)?;
        crate::secure_file::validate_private_sqlite_file(path).map_err(message)?;
        let db = Connection::open_with_flags(
            crate::secure_file::sqlite_path(path),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|error| error.to_string())?;
        Self::with(db)
    }

    #[cfg(test)]
    pub(super) fn in_memory() -> Self {
        Self::with(Connection::open_in_memory().unwrap()).unwrap()
    }

    /// Makes every later write fail.
    #[cfg(test)]
    pub(super) fn break_for_test(&self) {
        self.db
            .execute_batch("ALTER TABLE schedules RENAME TO away")
            .unwrap();
    }

    /// Undoes [`Self::break_for_test`].
    #[cfg(test)]
    pub(super) fn mend_for_test(&self) {
        self.db
            .execute_batch("ALTER TABLE away RENAME TO schedules")
            .unwrap();
    }

    fn with(db: Connection) -> Result<Self, String> {
        db.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(|error| error.to_string())?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=FULL;
             CREATE TABLE IF NOT EXISTS schedules(
                 lineage TEXT PRIMARY KEY,
                 record TEXT NOT NULL
             ) STRICT;",
        )
        .map_err(|error| error.to_string())?;
        Ok(Self { db })
    }

    /// Every kept schedule. A record a later version wrote, or one damaged,
    /// is left out rather than failing the rest.
    pub(super) fn load(&self) -> Result<BTreeMap<Lineage, Schedule>, String> {
        Ok(self.load_with_pending()?.schedules)
    }

    /// Every kept schedule and any durable `$.pending_fire` pre-send intent.
    /// An unreadable or future-shaped `$.pending_fire` is ignored fail-closed
    /// without dropping its schedule.
    pub(super) fn load_with_pending(&self) -> Result<Loaded, String> {
        let mut statement = self
            .db
            .prepare("SELECT lineage, record FROM schedules")
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| error.to_string())?;
        let mut schedules = BTreeMap::new();
        let mut pending = BTreeMap::new();
        for row in rows {
            let (key, record) = row.map_err(|error| error.to_string())?;
            let lineage = serde_json::from_value(serde_json::Value::String(key.clone()));
            let schedule = serde_json::from_str::<Schedule>(&record);
            let read = lineage.is_ok() && schedule.is_ok();
            crate::host::try_out::saw("schedules", &key, read);
            match (lineage, schedule) {
                (Ok(lineage), Ok(schedule)) => {
                    if !schedule.is_empty() {
                        // Kept here, whatever a version before `kept` wrote.
                        schedules.insert(
                            lineage,
                            Schedule {
                                kept: true,
                                ..schedule
                            },
                        );
                    }
                    if let Some(fire) = extract_pending_fire(&record) {
                        pending.insert(lineage, fire);
                    }
                }
                _ => tracing::warn!("a kept schedule could not be read and is left out"),
            }
        }
        Ok(Loaded { schedules, pending })
    }

    pub(super) fn save(&self, lineage: Lineage, schedule: &Schedule) -> Result<(), String> {
        self.save_with_pending(lineage, Some(schedule), None)
    }

    /// Atomically persists `schedule` and optional `pending` under `lineage`.
    /// Deletes the row when `schedule` is absent or empty and `pending` is
    /// absent; keeps an empty schedule row alive while `pending` is present.
    /// Always strips any prior `$.pending_fire` before `over_stored` so a
    /// cleared pending fire can never be resurrected as an unknown field.
    pub(super) fn save_with_pending(
        &self,
        lineage: Lineage,
        schedule: Option<&Schedule>,
        pending: Option<&PendingFire>,
    ) -> Result<(), String> {
        let schedule = schedule.filter(|schedule| !schedule.is_empty());
        if schedule.is_none() && pending.is_none() {
            return self.remove(lineage);
        }
        let empty = Schedule::default();
        let to_store = schedule.unwrap_or(&empty);
        let lineage_key = key(lineage)?;
        let base = crate::host::model::records::over_stored(
            &self.db,
            "SELECT json_remove(record, '$.pending_fire') FROM schedules WHERE lineage = ?1",
            &lineage_key,
            to_store,
        )?;
        let record = match pending {
            Some(pending) => {
                let mut object = serde_json::from_str::<serde_json::Value>(&base)
                    .map_err(|error| error.to_string())?;
                let pending_value =
                    serde_json::to_value(pending).map_err(|error| error.to_string())?;
                match object.as_object_mut() {
                    Some(map) => {
                        map.insert("pending_fire".to_owned(), pending_value);
                    }
                    None => return Err("A schedule record is not a JSON object".into()),
                }
                serde_json::to_string(&object).map_err(|error| error.to_string())?
            }
            None => base,
        };
        self.db
            .execute(
                "INSERT INTO schedules(lineage, record) VALUES (?1, ?2)
                 ON CONFLICT(lineage) DO UPDATE SET record = excluded.record",
                params![lineage_key, record],
            )
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    pub(super) fn remove(&self, lineage: Lineage) -> Result<(), String> {
        self.db
            .execute("DELETE FROM schedules WHERE lineage = ?1", [key(lineage)?])
            .map_err(|error| error.to_string())?;
        Ok(())
    }
}

/// Leniently extracts an optional `$.pending_fire` object from a schedule JSON
/// record, ignoring malformed or unknown-future shapes fail-closed.
fn extract_pending_fire(record: &str) -> Option<PendingFire> {
    let value = serde_json::from_str::<serde_json::Value>(record).ok()?;
    let field = value.get("pending_fire")?;
    if field.is_null() {
        return None;
    }
    match serde_json::from_value::<PendingFire>(field.clone()) {
        Ok(pending) => Some(pending),
        Err(error) => {
            tracing::warn!(%error, "ignoring unreadable pending_fire on a kept schedule");
            None
        }
    }
}

/// The lineage as its record reads it back.
fn key(lineage: Lineage) -> Result<String, String> {
    match serde_json::to_value(lineage).map_err(|error| error.to_string())? {
        serde_json::Value::String(key) => Ok(key),
        _ => Err("A lineage is not a string".into()),
    }
}
