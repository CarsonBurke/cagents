//! Each lineage's schedule, kept so it outlives the daemon and the agent.

use std::{collections::BTreeMap, path::Path};

use rusqlite::{Connection, params};

use crate::{agent_execution::Lineage, chat::Schedule};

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
        for row in rows {
            let (key, record) = row.map_err(|error| error.to_string())?;
            let lineage = serde_json::from_value(serde_json::Value::String(key.clone()));
            let schedule = serde_json::from_str::<Schedule>(&record);
            let read = lineage.is_ok() && schedule.is_ok();
            crate::host::try_out::saw("schedules", &key, read);
            match (lineage, schedule) {
                (Ok(lineage), Ok(schedule)) if !schedule.is_empty() => {
                    // Kept here, whatever a version before `kept` wrote.
                    schedules.insert(
                        lineage,
                        Schedule {
                            kept: true,
                            ..schedule
                        },
                    );
                }
                (Ok(_), Ok(_)) => {}
                _ => tracing::warn!("a kept schedule could not be read and is left out"),
            }
        }
        Ok(schedules)
    }

    pub(super) fn save(&self, lineage: Lineage, schedule: &Schedule) -> Result<(), String> {
        let lineage_key = key(lineage)?;
        let record = crate::host::model::records::over_stored(
            &self.db,
            "SELECT record FROM schedules WHERE lineage = ?1",
            &lineage_key,
            schedule,
        )?;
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

/// The lineage as its record reads it back.
fn key(lineage: Lineage) -> Result<String, String> {
    match serde_json::to_value(lineage).map_err(|error| error.to_string())? {
        serde_json::Value::String(key) => Ok(key),
        _ => Err("A lineage is not a string".into()),
    }
}
