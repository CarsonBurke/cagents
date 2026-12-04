//! The reviewer's own durable record: whether it is on, which reviewer
//! session it reuses, the sessions it is turned off for, and every decision
//! it made. Kept apart from the workspace registry, which it never changes.

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::{
    agent::Provider,
    model::TerminalId,
    permission_review::{DEFAULT_TTL_MS, Decision, Reviewer},
};

/// Decisions kept, newest first; older ones are dropped.
const RETAINED_DECISIONS: usize = 2_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Config {
    pub(super) enabled: bool,
    pub(super) provider: Provider,
    pub(super) ttl_ms: u64,
    /// The reviewer session to reuse while it is fresh.
    pub(super) reviewer: Option<Reviewer>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            // Off until the person turns it on.
            enabled: false,
            provider: Provider::Codex,
            ttl_ms: DEFAULT_TTL_MS,
            reviewer: None,
        }
    }
}

impl Config {
    /// The reviewer session a turn starting at `now_ms` may reuse: one whose
    /// last decision is younger than the TTL.
    pub(super) fn fresh_reviewer(&self, now_ms: u64) -> Option<&Reviewer> {
        self.reviewer
            .as_ref()
            .filter(|reviewer| now_ms.saturating_sub(reviewer.last_decision_ms) < self.ttl_ms)
    }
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

    #[cfg(test)]
    pub(super) fn overwrite_config_record(&self, record: &str) {
        self.db
            .execute(
                "INSERT INTO config(key, record) VALUES (0, ?1)
                 ON CONFLICT(key) DO UPDATE SET record = excluded.record",
                [record],
            )
            .unwrap();
    }

    fn with(db: Connection) -> Result<Self, String> {
        db.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(|error| error.to_string())?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS config(
                 key INTEGER PRIMARY KEY CHECK(key = 0),
                 record TEXT NOT NULL
             ) STRICT;
             CREATE TABLE IF NOT EXISTS opt_outs(session TEXT PRIMARY KEY) STRICT;
             CREATE TABLE IF NOT EXISTS decisions(
                 id TEXT PRIMARY KEY,
                 session TEXT NOT NULL,
                 at_ms INTEGER NOT NULL,
                 record TEXT NOT NULL
             ) STRICT;
             CREATE INDEX IF NOT EXISTS decisions_by_time ON decisions(at_ms DESC);
             CREATE INDEX IF NOT EXISTS decisions_by_session ON decisions(session, at_ms DESC);",
        )
        .map_err(|error| error.to_string())?;
        Ok(Self { db })
    }

    pub(super) fn config(&self) -> Result<Config, String> {
        let record: Option<String> = self
            .db
            .query_row("SELECT record FROM config WHERE key = 0", [], |row| {
                row.get(0)
            })
            .optional()
            .map_err(|error| error.to_string())?;
        // A record a later version wrote, or one damaged, reads as off.
        Ok(record
            .and_then(|record| serde_json::from_str(&record).ok())
            .unwrap_or_default())
    }

    /// Changes the configuration as `change` says, read and written in one
    /// transaction.
    pub(super) fn update_config(
        &mut self,
        change: impl FnOnce(&mut Config),
    ) -> Result<Config, String> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let record: Option<String> = tx
            .query_row("SELECT record FROM config WHERE key = 0", [], |row| {
                row.get(0)
            })
            .optional()
            .map_err(|error| error.to_string())?;
        let mut config: Config = record
            .and_then(|record| serde_json::from_str(&record).ok())
            .unwrap_or_default();
        change(&mut config);
        tx.execute(
            "INSERT INTO config(key, record) VALUES (0, ?1)
             ON CONFLICT(key) DO UPDATE SET record = excluded.record",
            [serde_json::to_string(&config).map_err(|error| error.to_string())?],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(config)
    }

    pub(super) fn set_opted_out(&self, session: TerminalId, out: bool) -> Result<(), String> {
        let statement = if out {
            "INSERT OR IGNORE INTO opt_outs(session) VALUES (?1)"
        } else {
            "DELETE FROM opt_outs WHERE session = ?1"
        };
        self.db
            .execute(statement, [session.to_string()])
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    pub(super) fn opt_outs(&self) -> Result<Vec<TerminalId>, String> {
        self.db
            .prepare("SELECT session FROM opt_outs ORDER BY session")
            .map_err(|error| error.to_string())?
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| error.to_string())?
            .filter_map(|session| session.ok()?.parse().ok())
            .map(Ok)
            .collect()
    }

    pub(super) fn record(&self, decision: &Decision) -> Result<(), String> {
        let record = serde_json::to_string(decision).map_err(|error| error.to_string())?;
        self.db
            .execute(
                "INSERT OR REPLACE INTO decisions(id, session, at_ms, record) VALUES (?1, ?2, ?3, ?4)",
                params![
                    decision.id.to_string(),
                    decision.session.to_string(),
                    decision.at_ms as i64,
                    record
                ],
            )
            .map_err(|error| error.to_string())?;
        self.db
            .execute(
                "DELETE FROM decisions WHERE id NOT IN
                     (SELECT id FROM decisions ORDER BY at_ms DESC, id DESC LIMIT ?1)",
                [RETAINED_DECISIONS as i64],
            )
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Newest first.
    pub(super) fn history(
        &self,
        session: Option<TerminalId>,
        limit: usize,
    ) -> Result<Vec<Decision>, String> {
        let limit = limit.min(crate::permission_review::MAX_HISTORY) as i64;
        let records: Vec<String> = match session {
            Some(session) => self
                .db
                .prepare(
                    "SELECT record FROM decisions WHERE session = ?1
                     ORDER BY at_ms DESC, id DESC LIMIT ?2",
                )
                .map_err(|error| error.to_string())?
                .query_map(params![session.to_string(), limit], |row| row.get(0))
                .map_err(|error| error.to_string())?
                .collect::<rusqlite::Result<_>>(),
            None => self
                .db
                .prepare("SELECT record FROM decisions ORDER BY at_ms DESC, id DESC LIMIT ?1")
                .map_err(|error| error.to_string())?
                .query_map([limit], |row| row.get(0))
                .map_err(|error| error.to_string())?
                .collect::<rusqlite::Result<_>>(),
        }
        .map_err(|error| error.to_string())?;
        Ok(records
            .iter()
            .filter_map(|record| serde_json::from_str(record).ok())
            .collect())
    }
}
