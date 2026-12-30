//! Single-writer durable attention, independent of workspace/card persistence.
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use rusqlite::{
    Connection, OpenFlags, OptionalExtension, TransactionBehavior, params, params_from_iter,
};
use uuid::Uuid;

use crate::{
    host::model::PragmaOverride,
    model::TerminalId,
    notifications::{
        Content, Event, Evidence, Notice, Target,
        review::{Census, ScanPoint},
    },
};

pub(super) const MAX_SESSIONS: i64 = 2048;
pub(super) const QUERY_BATCH: usize = 512;
const KEYS_PER_SESSION: i64 = 32;
const HAS_PREVIEW: &str =
    "CASE WHEN json_valid(event) THEN json_type(event, '$.content') = 'object' ELSE 0 END";

/// The saved `event` with only what it may say while previews are off, or None
/// if it says no more than that. Fields only a later release knows stay on the
/// event, but not on its content, which they might quote.
fn unquoted(event: &str) -> serde_json::Result<Option<String>> {
    let mut event: serde_json::Value = serde_json::from_str(event)?;
    let Some(fields) = event.as_object_mut() else {
        return Ok(None);
    };
    let Some(content) = fields.get_mut("content") else {
        return Ok(None);
    };
    let kept = serde_json::from_value::<Content>(content.clone())
        .ok()
        .and_then(Content::unquoted);
    if let Some(kept) = kept {
        let kept = serde_json::to_value(kept)?;
        if *content == kept {
            return Ok(None);
        }
        *content = kept;
    } else {
        fields.remove("content");
    }
    Ok(Some(event.to_string()))
}

/// How long a notice that no desktop or phone showed is worth telling of after
/// a restart. The list in the app keeps it either way.
pub(super) const NEWS: Duration = Duration::from_secs(60 * 60);

/// Whether the notice `id` was recorded recently enough to be [`NEWS`]. Those
/// of earlier releases don't say when they were, and are not.
pub(super) fn is_news(id: Uuid) -> bool {
    id.get_timestamp().is_some_and(|recorded| {
        let (seconds, nanos) = recorded.to_unix();
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .is_ok_and(|now| now.saturating_sub(Duration::new(seconds, nanos)) <= NEWS)
    })
}

mod rollback;

/// A journal connection, with the notices it last decoded and the durable
/// lineage identifier of the file it opened, if initialized.
pub(super) struct Journal(Connection, Option<Listed>, Option<String>);

/// Whether a journal's `current` lineage disagrees with a previously observed
/// or persisted `known` lineage. Adopting a lineage from `None` (legacy DB or
/// pre-lineage persisted state) does not indicate a replacement.
pub(super) fn lineage_changed(known: Option<&str>, current: Option<&str>) -> bool {
    known.is_some_and(|known| current != Some(known))
}

fn read_lineage(db: &Connection) -> rusqlite::Result<Option<String>> {
    let has_table: bool = db.query_row(
        "SELECT EXISTS (SELECT 1 FROM main.sqlite_schema WHERE name = 'attention_lineage')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(None);
    }
    db.query_row(
        "SELECT id FROM attention_lineage WHERE singleton = 1",
        [],
        |row| row.get(0),
    )
    .optional()
}

#[derive(Debug, thiserror::Error)]
pub(super) enum OpenError {
    #[error("{0}")]
    Retryable(String),
    #[error("{0}")]
    Permanent(&'static str),
}

impl OpenError {
    fn retryable(error: impl std::fmt::Display) -> Self {
        Self::Retryable(error.to_string())
    }

    fn message(&self) -> &str {
        match self {
            Self::Retryable(message) => message,
            Self::Permanent(message) => message,
        }
    }
}

/// What `list` decoded at one revision of the database.
struct Listed {
    revision: Revision,
    notices: Vec<Notice>,
}

/// Every committed write changes this: `total_changes` counts rows this
/// connection modified, and `data_version` changes when another connection
/// commits. A rolled-back write still counts, which only costs a reread.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Revision {
    changes: i64,
    data_version: i64,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Admission {
    pub superseded: bool,
    pub retained: Option<(Uuid, u64)>,
    pub resolved_waiting: bool,
    pub withdraw_previous: bool,
}

fn placeholders(count: usize) -> String {
    assert!(count > 0);
    let mut sql = String::with_capacity(count * 2 - 1);
    for index in 0..count {
        if index > 0 {
            sql.push(',');
        }
        sql.push('?');
    }
    sql
}

impl From<String> for OpenError {
    fn from(error: String) -> Self {
        Self::Retryable(error)
    }
}

impl Journal {
    /// As [`Self::open`] for the broker, which alone writes to it. Who keeps it
    /// open to read does so with a [`Reader`], which finds the repaired file.
    pub(super) fn open_or_repair(path: &Path) -> Result<Self, OpenError> {
        crate::host::damaged::open_or_repair(path, |db, _| rollback::count_on(db), Self::open)
    }

    pub fn open(path: &Path) -> Result<Self, OpenError> {
        crate::secure_file::prepare_private_sqlite_file(path).map_err(OpenError::retryable)?;
        // A URI preserves non-UTF8 filesystem names and quotes SQLite's URI
        // metacharacters. A lossy display path could open a different database.
        let absolute = std::path::absolute(path).map_err(OpenError::retryable)?;
        let uri = url::Url::from_file_path(absolute).map_err(|()| {
            OpenError::Permanent("Notification journal path cannot be represented as a file URI")
        })?;
        let mut connection = Connection::open_with_flags(
            uri.as_str(),
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(OpenError::retryable)?;
        // Even the first read can contend with a WAL checkpoint on close.
        connection
            .execute_batch("PRAGMA busy_timeout=1000;")
            .map_err(OpenError::retryable)?;
        let version: i32 = connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(|error| {
                OpenError::retryable(format!("Read notification journal schema version: {error}"))
            })?;
        if version > 3 {
            return Err(OpenError::Permanent(
                "Notification journal was created by a newer cagents version",
            ));
        }
        connection
            .execute_batch("PRAGMA journal_mode=WAL;")
            .map_err(OpenError::retryable)?;
        connection
            .execute_batch("PRAGMA synchronous=FULL;")
            .map_err(OpenError::retryable)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(OpenError::retryable)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS notices (
                session TEXT PRIMARY KEY, id TEXT NOT NULL, event TEXT NOT NULL,
                delivered INTEGER NOT NULL, acknowledged INTEGER NOT NULL,
                ordinal INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS seen (
                session TEXT NOT NULL, evidence TEXT NOT NULL, ordinal INTEGER PRIMARY KEY AUTOINCREMENT,
                UNIQUE(session, evidence));
            CREATE TABLE IF NOT EXISTS owners (session TEXT PRIMARY KEY, window TEXT NOT NULL, ordinal INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS review_requests_seen (identity TEXT PRIMARY KEY);
            CREATE TABLE IF NOT EXISTS portal_group_withdrawals (id TEXT PRIMARY KEY);
            CREATE TABLE IF NOT EXISTS device_toasts (id TEXT PRIMARY KEY);
            CREATE TABLE IF NOT EXISTS review_watches (repository TEXT PRIMARY KEY, watched INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS review_notice_points (id TEXT PRIMARY KEY, point TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS review_censuses (repository TEXT NOT NULL, viewer TEXT NOT NULL,
                sequence INTEGER NOT NULL, census TEXT NOT NULL, PRIMARY KEY(repository,viewer));
            CREATE INDEX IF NOT EXISTS review_census_sequence ON review_censuses(sequence);
            CREATE TABLE IF NOT EXISTS review_census_stamps (repository TEXT NOT NULL, viewer TEXT NOT NULL,
                stamp TEXT NOT NULL, PRIMARY KEY(repository,viewer));
            INSERT OR IGNORE INTO review_census_stamps (repository,viewer,stamp)
                SELECT repository,viewer,json_extract(census,'$.start') FROM review_censuses
                WHERE CASE WHEN json_valid(census) THEN json_type(census,'$.start') = 'object' ELSE 0 END;
            CREATE TABLE IF NOT EXISTS retained_attention_turns (
                session TEXT PRIMARY KEY, actor TEXT NOT NULL, generation INTEGER NOT NULL,
                outcome_through INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS attention_lineage (
                singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                id TEXT NOT NULL);
            PRAGMA user_version=3;",
        )
        .map_err(OpenError::retryable)?;
        tx.execute(
            "INSERT OR IGNORE INTO attention_lineage (singleton, id) VALUES (1, ?1)",
            [Uuid::new_v4().to_string()],
        )
        .map_err(OpenError::retryable)?;
        let lineage = read_lineage(&tx).map_err(OpenError::retryable)?;
        rollback::install(&tx).map_err(OpenError::retryable)?;
        prune_acknowledged(&tx, 0).map_err(OpenError::retryable)?;
        tx.commit().map_err(OpenError::retryable)?;
        // What is committed from here on outlasts a crash of the daemon. See
        // `flushed` for what has to outlast a power cut too.
        connection
            .execute_batch("PRAGMA synchronous=NORMAL;")
            .map_err(OpenError::retryable)?;
        Ok(Self(connection, None, lineage))
    }

    /// The connection for what must not be lost or come back after a power cut:
    /// what an agent has to say, and previews a person turned off. The disk has
    /// what it commits, and all that was committed before. Without the rest,
    /// some notices that were read or shown are unread or shown once more.
    fn flushed(&mut self) -> rusqlite::Result<PragmaOverride<'_>> {
        PragmaOverride::set(&mut self.0, "synchronous", "FULL")
    }

    /// The broker remains the sole writer. A reader can observe committed
    /// identities while that broker works on presentation and desktop delivery.
    pub(super) fn open_reader(path: &Path) -> Result<Self, String> {
        crate::secure_file::validate_private_sqlite_file(path)
            .map_err(|error| error.to_string())?;
        let absolute = std::path::absolute(path).map_err(|error| error.to_string())?;
        let mut url = url::Url::from_file_path(absolute)
            .map_err(|()| "Notification journal path cannot be represented as a file URI")?;
        url.query_pairs_mut().append_pair("mode", "ro");
        let connection = Connection::open_with_flags(
            url.as_str(),
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|error| error.to_string())?;
        if !rollback::has_durable_notices(&connection).map_err(|error| error.to_string())? {
            // A reader can arrive before the broker has upgraded the journal.
            connection
                .execute_batch("CREATE TEMP VIEW attention_notices AS SELECT * FROM main.notices")
                .map_err(|error| error.to_string())?;
        }
        connection
            .execute_batch("PRAGMA query_only=ON; PRAGMA busy_timeout=100;")
            .map_err(|error| error.to_string())?;
        let lineage = read_lineage(&connection).map_err(|error| error.to_string())?;
        Ok(Self(connection, None, lineage))
    }

    pub(super) fn unread_predecessor_ids(
        &mut self,
        cutoffs: &BTreeMap<TerminalId, i64>,
    ) -> Result<BTreeMap<Uuid, TerminalId>, String> {
        if cutoffs.is_empty() {
            return Ok(BTreeMap::new());
        }
        // Probe the primary keys. An acknowledged filter in SQL can lead
        // SQLite to scan the full attention index for this small page.
        let keys: Vec<String> = cutoffs.keys().map(ToString::to_string).collect();
        let mut ids = BTreeMap::new();
        for batch in keys.chunks(QUERY_BATCH) {
            let sql = format!(
                "SELECT session, id, acknowledged, ordinal FROM attention_notices \
                 WHERE session IN ({})",
                placeholders(batch.len())
            );
            let mut stmt = self.0.prepare(&sql).map_err(|error| error.to_string())?;
            let rows = stmt
                .query_map(params_from_iter(batch.iter()), |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, bool>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                })
                .map_err(|error| error.to_string())?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|error| error.to_string())?;
            for (session, id, acknowledged, ordinal) in rows {
                if acknowledged {
                    continue;
                }
                let session = session
                    .parse::<TerminalId>()
                    .map_err(|error| error.to_string())?;
                if ordinal <= cutoffs[&session] {
                    let id = id.parse::<Uuid>().map_err(|error| error.to_string())?;
                    ids.insert(id, session);
                }
            }
        }
        Ok(ids)
    }

    pub(super) fn acknowledge_predecessor_ids(
        &mut self,
        ids: &BTreeMap<Uuid, TerminalId>,
    ) -> Result<(), String> {
        if ids.is_empty() {
            return Ok(());
        }
        let keys: Vec<String> = ids.keys().map(ToString::to_string).collect();
        let tx = self.0.transaction().map_err(|error| error.to_string())?;
        for batch in keys.chunks(QUERY_BATCH) {
            let sql = format!(
                "UPDATE attention_notices SET acknowledged = 1, delivered = 1 \
                 WHERE id IN ({}) RETURNING session, id",
                placeholders(batch.len())
            );
            let rows = {
                let mut stmt = tx.prepare(&sql).map_err(|error| error.to_string())?;
                stmt.query_map(params_from_iter(batch.iter()), |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|error| error.to_string())?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|error| error.to_string())?
            };
            for (session, id) in rows {
                remember_notice_withdrawal(&tx, &session, &id)
                    .map_err(|error| error.to_string())?;
            }
        }
        prune_acknowledged(&tx, 0).map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())
    }

    /// Lifecycle reconciliation walks oldest-first pages independently of the snapshot.
    pub(super) fn unread_session_page(
        &mut self,
        after: i64,
        through: i64,
    ) -> Result<Vec<(i64, TerminalId, Uuid)>, String> {
        let mut stmt = self
            .0
            .prepare(
                "SELECT ordinal, session, id FROM attention_notices \
                 WHERE acknowledged = 0 AND ordinal > ?1 AND ordinal <= ?2 \
                   AND instr(session, ':') = 0 \
                 ORDER BY ordinal ASC LIMIT ?3",
            )
            .map_err(|error| error.to_string())?;
        let rows = stmt
            .query_map(params![after, through, MAX_SESSIONS], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|error| error.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| error.to_string())?;
        rows.into_iter()
            .map(|(ordinal, session, id)| {
                let session = session
                    .parse::<TerminalId>()
                    .map_err(|error| error.to_string())?;
                let id = id.parse::<Uuid>().map_err(|error| error.to_string())?;
                Ok((ordinal, session, id))
            })
            .collect()
    }

    pub(super) fn visit_unread_sessions(
        &mut self,
        sessions: &[TerminalId],
        mut visit: impl FnMut(TerminalId, Event),
    ) -> Result<(), String> {
        for batch in sessions.chunks(QUERY_BATCH) {
            let keys: Vec<String> = batch.iter().map(ToString::to_string).collect();
            let sql = format!(
                "SELECT session, event, acknowledged FROM attention_notices \
                 WHERE session IN ({})",
                placeholders(keys.len())
            );
            let mut stmt = self.0.prepare(&sql).map_err(|error| error.to_string())?;
            let rows = stmt
                .query_map(params_from_iter(keys.iter()), |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, bool>(2)?,
                    ))
                })
                .map_err(|error| error.to_string())?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|error| error.to_string())?;
            for (session_key, event, acknowledged) in rows {
                if !acknowledged {
                    let session = session_key
                        .parse::<TerminalId>()
                        .map_err(|error| error.to_string())?;
                    let Some(event) = readable_event(&session_key, &event)? else {
                        continue;
                    };
                    if event.target == Target::Session(session) {
                        visit(session, event);
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn committed_notices(path: &Path) -> Result<Vec<Notice>, String> {
        Self::open_reader(path)?.list()
    }

    /// The durable lineage identifier of this journal file, if initialized.
    /// Once assigned on a file, the lineage does not change; if opened on a
    /// legacy file before the broker created `attention_lineage`, later reads
    /// pick it up once present.
    pub(super) fn lineage(&mut self) -> rusqlite::Result<Option<String>> {
        if self.2.is_none() {
            self.2 = read_lineage(&self.0)?;
        }
        Ok(self.2.clone())
    }

    fn cached_lineage(&self) -> Option<&str> {
        self.2.as_deref()
    }

    pub(super) fn latest_ordinal(&mut self) -> rusqlite::Result<i64> {
        self.0
            .query_row("SELECT max(ordinal) FROM attention_notices", [], |row| {
                row.get::<_, Option<i64>>(0)
            })
            .map(Option::unwrap_or_default)
    }

    /// The highest ordinal ever allocated by this journal, or the highest
    /// remaining notice ordinal if higher. Unlike [`Self::latest_ordinal`],
    /// retiring the newest notice does not lower this watermark.
    pub(super) fn sequence_watermark(&mut self) -> rusqlite::Result<i64> {
        let has_sequence: bool = self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM main.sqlite_schema WHERE name = 'sqlite_sequence')",
            [],
            |row| row.get(0),
        )?;
        let seq: i64 = if has_sequence {
            self.0.query_row(
                "SELECT coalesce(max(seq), 0) FROM sqlite_sequence WHERE name = 'seen'",
                [],
                |row| row.get(0),
            )?
        } else {
            0
        };
        let latest = self.latest_ordinal()?;
        Ok(seq.max(latest))
    }

    pub(super) fn unread_events_since(
        &mut self,
        after: i64,
        through: i64,
    ) -> rusqlite::Result<Vec<String>> {
        let mut stmt = self.0.prepare(
            "SELECT event FROM attention_notices \
             WHERE acknowledged = 0 AND ordinal > ?1 AND ordinal <= ?2 \
             ORDER BY ordinal DESC LIMIT ?3",
        )?;
        stmt.query_map(params![after, through, MAX_SESSIONS], |row| row.get(0))?
            .collect()
    }

    /// The latest unread notice after `after` that is no longer [`NEWS`], or
    /// `after`. Only what came later is worth telling of after a restart.
    pub(super) fn old_through(&mut self, after: i64) -> rusqlite::Result<i64> {
        let mut stmt = self.0.prepare(
            "SELECT ordinal, id FROM attention_notices \
             WHERE acknowledged = 0 AND ordinal > ?1 ORDER BY ordinal DESC",
        )?;
        let mut rows = stmt.query([after])?;
        while let Some(row) = rows.next()? {
            if !row.get::<_, String>(1)?.parse::<Uuid>().is_ok_and(is_news) {
                return row.get(0);
            }
        }
        Ok(after)
    }

    /// Like [`Self::unread_events_since`], with each notice's ordinal.
    pub(super) fn unread_notices_since(
        &mut self,
        after: i64,
        through: i64,
    ) -> rusqlite::Result<Vec<(i64, String)>> {
        let mut stmt = self.0.prepare(
            "SELECT ordinal, event FROM attention_notices \
             WHERE acknowledged = 0 AND ordinal > ?1 AND ordinal <= ?2 \
             ORDER BY ordinal DESC LIMIT ?3",
        )?;
        stmt.query_map(params![after, through, MAX_SESSIONS], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect()
    }

    /// Which of `ordinals` are notices still unread. A retired notice is
    /// gone, so it is not among them.
    pub(super) fn unread_among(
        &mut self,
        ordinals: &std::collections::BTreeSet<i64>,
    ) -> rusqlite::Result<std::collections::BTreeSet<i64>> {
        let mut unread = std::collections::BTreeSet::new();
        let ordinals: Vec<i64> = ordinals.iter().copied().collect();
        // Within SQLite's bound-parameter limit.
        for chunk in ordinals.chunks(500) {
            let sql = format!(
                "SELECT ordinal FROM attention_notices \
                 WHERE acknowledged = 0 AND ordinal IN ({})",
                placeholders(chunk.len())
            );
            let mut stmt = self.0.prepare(&sql)?;
            for ordinal in stmt.query_map(params_from_iter(chunk.iter()), |row| row.get(0))? {
                unread.insert(ordinal?);
            }
        }
        Ok(unread)
    }

    pub fn remember_review_watch(&mut self, repository: &str, seconds: i64) -> Result<(), String> {
        self.0
            .execute(
                "INSERT INTO review_watches(repository,watched) VALUES (?1,?2)
                 ON CONFLICT(repository) DO UPDATE SET watched=MAX(watched,excluded.watched)",
                params![repository, seconds],
            )
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    pub fn last_review_watch(&mut self, repository: &str) -> Result<Option<i64>, String> {
        self.0
            .query_row(
                "SELECT watched FROM review_watches WHERE repository = ?1",
                [repository],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())
    }

    pub fn review_census(
        &mut self,
        repository: &str,
        viewer: &str,
    ) -> Result<Option<Census>, String> {
        self.0
            .query_row(
                "SELECT census FROM review_censuses WHERE repository = ?1 AND viewer = ?2",
                params![repository, viewer],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?
            .map(|value| serde_json::from_str(&value).map_err(|error| error.to_string()))
            .transpose()
    }

    /// The small ordering fence survives eviction of the full membership map.
    pub fn review_census_stamp(
        &mut self,
        repository: &str,
        viewer: &str,
    ) -> Result<Option<ScanPoint>, String> {
        self.0
            .query_row(
                "SELECT stamp FROM review_census_stamps WHERE repository = ?1 AND viewer = ?2",
                params![repository, viewer],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?
            .map(|value| serde_json::from_str(&value).map_err(|error| error.to_string()))
            .transpose()
    }

    /// Accept the census and retire its exact notices together. Replaying a
    /// committed census must leave legacy observations accepted after it alone.
    pub fn commit_review_reconciliation(
        &mut self,
        acceptance: Option<(&str, &Census)>,
        ids: Vec<Uuid>,
    ) -> Result<Vec<Uuid>, String> {
        if acceptance.is_none() && ids.is_empty() {
            return Ok(ids);
        }
        let acceptance = acceptance
            .map(|(repository, census)| {
                Ok::<_, serde_json::Error>((
                    repository,
                    &census.viewer,
                    serde_json::to_string(&census.start)?,
                    serde_json::to_string(census)?,
                ))
            })
            .transpose()
            .map_err(|error| error.to_string())?;
        let tx = self.0.transaction().map_err(|error| error.to_string())?;
        if let Some((repository, viewer, stamp, value)) = acceptance {
            tx.execute(
                "INSERT INTO review_census_stamps(repository, viewer, stamp)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(repository, viewer) DO UPDATE SET stamp = excluded.stamp",
                params![repository, viewer, &stamp],
            )
            .map_err(|error| error.to_string())?;
            tx.execute(
                "INSERT INTO review_censuses(repository,viewer,sequence,census)
                 VALUES (?1,?2,(SELECT coalesce(max(sequence),0)+1 FROM review_censuses),?3)
                 ON CONFLICT(repository,viewer) DO UPDATE
                 SET sequence=excluded.sequence,census=excluded.census",
                params![repository, viewer, value],
            )
            .map_err(|error| error.to_string())?;
            tx.execute(
                "DELETE FROM review_censuses WHERE sequence IN
                 (SELECT sequence FROM review_censuses ORDER BY sequence DESC LIMIT -1 OFFSET 256)",
                [],
            )
            .map_err(|error| error.to_string())?;
        }
        let mut committed = Vec::with_capacity(ids.len());
        for id in ids {
            if acknowledge_notice(&tx, id)
                .map_err(|error| error.to_string())?
                .is_some()
            {
                committed.push(id);
            }
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(committed)
    }

    pub fn review_points(&mut self) -> Result<std::collections::HashMap<Uuid, ScanPoint>, String> {
        let mut stmt = self
            .0
            .prepare("SELECT id, point FROM review_notice_points")
            .map_err(|error| error.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| error.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| error.to_string())?;
        rows.into_iter()
            .map(|(id, point)| {
                Ok((
                    Uuid::parse_str(&id).map_err(|error| error.to_string())?,
                    serde_json::from_str(&point).map_err(|error| error.to_string())?,
                ))
            })
            .collect()
    }

    pub fn record_review(
        &mut self,
        event: Event,
        point: &ScanPoint,
        suppressed: bool,
    ) -> Result<Option<Notice>, String> {
        let key = event.target.storage_key();
        let result =
            self.record_with_review_point(event, suppressed, Admission::default(), Some(point))?;
        if result.is_none() {
            // The same immutable request can receive newer positive evidence
            // without resetting its existing delivery or acknowledgement.
            let id = self
                .0
                .query_row(
                    "SELECT id FROM attention_notices WHERE session = ?1",
                    [&key],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(|error| error.to_string())?;
            if let Some(id) = id {
                let previous = self
                    .0
                    .query_row(
                        "SELECT point FROM review_notice_points WHERE id = ?1",
                        [&id],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(|error| error.to_string())?
                    .map(|stored| serde_json::from_str::<ScanPoint>(&stored))
                    .transpose()
                    .map_err(|error| error.to_string())?;
                if previous
                    .as_ref()
                    .is_none_or(|old| old != point && old.precedes_census(point))
                {
                    let value = serde_json::to_string(point).map_err(|error| error.to_string())?;
                    self.0
                        .execute(
                            "INSERT INTO review_notice_points(id, point) VALUES (?1, ?2)
                             ON CONFLICT(id) DO UPDATE SET point = excluded.point",
                            params![&id, &value],
                        )
                        .map_err(|error| error.to_string())?;
                }
            }
        }
        Ok(result)
    }

    /// Coalesce latest attention without resurrecting dismissed duplicates.
    pub fn record(&mut self, event: Event, suppressed: bool) -> Result<Option<Notice>, String> {
        self.record_admitted(event, suppressed, Admission::default())
    }

    pub fn record_admitted(
        &mut self,
        event: Event,
        suppressed: bool,
        admission: Admission,
    ) -> Result<Option<Notice>, String> {
        self.record_with_review_point(event, suppressed, admission, None)
    }

    fn record_with_review_point(
        &mut self,
        event: Event,
        suppressed: bool,
        admission: Admission,
        point: Option<&ScanPoint>,
    ) -> Result<Option<Notice>, String> {
        event.validate()?;
        let point = point
            .map(serde_json::to_string)
            .transpose()
            .map_err(|error| error.to_string())?;
        let acknowledged = admission.superseded || admission.resolved_waiting;
        let retained = admission
            .retained
            .map(|(actor, sequence)| {
                i64::try_from(sequence).map(|sequence| (actor.to_string(), sequence))
            })
            .transpose()
            .map_err(|error| error.to_string())?;
        let session = event.target().storage_key();
        let evidence =
            serde_json::to_string(&event.evidence.boundary()).map_err(|error| error.to_string())?;
        let serialized = serde_json::to_string(&event).map_err(|error| error.to_string())?;
        let mut db = self.flushed().map_err(|error| error.to_string())?;
        let tx = db.transaction().map_err(|error| error.to_string())?;
        if let Some((actor, sequence)) = &retained
            && tx
                .query_row(
                    "SELECT generation FROM retained_attention_turns \
                     WHERE session = ?1 AND actor = ?2 AND outcome_through >= ?3",
                    params![&session, actor, *sequence],
                    |row| row.get::<_, i64>(0),
                )
                .optional()
                .map_err(|error| error.to_string())?
                .is_some()
        {
            return Ok(None);
        }
        if let Target::PullRequest(request) = &event.target {
            // Immutable review identity outlives bounded payloads and
            // dismissal; every new request node receives its own alert.
            debug_assert!(request.validate().is_ok());
            let inserted = tx
                .execute(
                    "INSERT INTO review_requests_seen(identity) VALUES (?1) ON CONFLICT DO NOTHING",
                    [&session],
                )
                .map_err(|error| error.to_string())?;
            if inserted == 0 {
                return Ok(None);
            }
        }
        let ordinal = tx
            .query_row(
                "INSERT INTO seen(session, evidence) VALUES (?1, ?2) \
                 ON CONFLICT DO NOTHING RETURNING ordinal",
                params![&session, &evidence],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some(ordinal) = ordinal else {
            if matches!(
                event.target,
                Target::SessionInbox(_) | Target::MergedWorktree(_)
            ) {
                // Same arrival, potentially a successor terminal, or a merged
                // worktree back in a state it was in before. Keep
                // notice identity/dismissal/delivery; refresh routing
                // metadata and words without publishing the backlog again.
                let refreshed = event_over_stored(
                    &tx,
                    "SELECT event FROM attention_notices WHERE session = ?1",
                    &session,
                    &event,
                )?;
                tx.execute(
                    "UPDATE attention_notices SET event = ?1 \
                     WHERE session = ?2 AND event <> ?1",
                    params![&refreshed, &session],
                )
                .map_err(|error| error.to_string())?;
                if let Some(source) = event.source_session()
                    && let Some(window) = tx
                        .query_row(
                            "SELECT window FROM owners WHERE session = ?1",
                            [source.to_string()],
                            |row| row.get::<_, String>(0),
                        )
                        .optional()
                        .map_err(|error| error.to_string())?
                {
                    keep_owner(&tx, &session, &window).map_err(|error| error.to_string())?;
                }
                tx.commit().map_err(|error| error.to_string())?;
            }
            return Ok(None);
        };
        // The failure or saved request may be from an earlier batch, or from
        // before a restart, so the queue alone can't keep it.
        let acknowledged = acknowledged
            || matches!(event.target, Target::Session(_))
                && tx
                    .query_row(
                        "SELECT event FROM attention_notices WHERE session = ?1 AND NOT acknowledged",
                        [&session],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(|error| error.to_string())?
                    .and_then(|unread| serde_json::from_str::<Event>(&unread).ok())
                    .is_some_and(|unread| super::outlasts(&unread, &event));
        if admission.withdraw_previous
            && !acknowledged
            && let Some(previous) = tx
                .query_row(
                    "SELECT id FROM attention_notices WHERE session = ?1",
                    [&session],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(|error| error.to_string())?
        {
            remember_notice_withdrawal(&tx, &session, &previous)
                .map_err(|error| error.to_string())?;
        }
        let owner = event
            .source_session()
            .map(|id| id.to_string())
            .unwrap_or_else(|| session.clone());
        let window = tx
            .query_row(
                "SELECT window FROM owners WHERE session = ?1",
                [&owner],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        if let Some(window) = &window {
            remember_owner(&tx, &session, window).map_err(|error| error.to_string())?;
        }
        let notice = Notice {
            // Which says when it was recorded.
            id: Uuid::now_v7(),
            event,
            delivered: suppressed || acknowledged,
            acknowledged,
            window,
        };
        let desktop_group = super::batching::desktop_id_for_key(&session).to_string();
        let notice_id = notice.id.to_string();
        let written = if acknowledged {
            // Keep settled evidence without replacing a newer notice.
            tx.execute(
                "INSERT INTO attention_notices(session, id, event, delivered, acknowledged, ordinal, desktop_group) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) ON CONFLICT DO NOTHING",
                params![
                    &session,
                    &notice_id,
                    &serialized,
                    notice.delivered,
                    notice.acknowledged,
                    ordinal,
                    &desktop_group,
                ],
            )
            .map_err(|error| error.to_string())?
        } else {
            tx.execute(
                "INSERT INTO attention_notices(session, id, event, delivered, acknowledged, ordinal, desktop_group) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
                 ON CONFLICT(session) DO UPDATE SET \
                    id = excluded.id, \
                    event = excluded.event, \
                    delivered = excluded.delivered, \
                    acknowledged = excluded.acknowledged, \
                    ordinal = excluded.ordinal, \
                    desktop_group = excluded.desktop_group",
                params![
                    &session,
                    &notice_id,
                    &serialized,
                    notice.delivered,
                    notice.acknowledged,
                    ordinal,
                    &desktop_group,
                ],
            )
            .map_err(|error| error.to_string())?
        };
        if let Some(point) = point.filter(|_| written != 0) {
            tx.execute(
                "INSERT INTO review_notice_points(id, point) VALUES (?1, ?2)",
                params![&notice_id, point],
            )
            .map_err(|error| error.to_string())?;
        }
        prune_other_targets(&tx, admission.withdraw_previous).map_err(|error| error.to_string())?;
        if acknowledged && written != 0 {
            prune_acknowledged(&tx, 0).map_err(|error| error.to_string())?;
        }
        prune_owners(&tx).map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok((written != 0 && !admission.superseded).then_some(notice))
    }

    /// A bounded projection of attention, newest first. The broker lists after each batch
    /// of work, usually with nothing written since the previous list, so an
    /// unchanged database reuses the notices already decoded.
    pub fn list(&mut self) -> Result<Vec<Notice>, String> {
        // Read the revision first. A commit that lands during the load then
        // forces another read rather than being attributed to this one.
        let revision = self
            .0
            .query_row(
                "SELECT total_changes() AS changes, data_version FROM pragma_data_version",
                [],
                |row| {
                    Ok(Revision {
                        changes: row.get(0)?,
                        data_version: row.get(1)?,
                    })
                },
            )
            .map_err(|error| error.to_string())?;
        if let Some(listed) = &self.1
            && listed.revision == revision
        {
            return Ok(listed.notices.clone());
        }
        self.1 = None;
        let notices = self.load()?;
        self.1 = Some(Listed {
            revision,
            notices: notices.clone(),
        });
        Ok(notices)
    }

    fn load(&mut self) -> Result<Vec<Notice>, String> {
        // Unread notices get snapshot space first. Acknowledged history fills
        // the remaining slots, and display order stays chronological.
        let mut stmt = self
            .0
            .prepare(
                "SELECT n.id, n.event, n.delivered, n.acknowledged, o.window, n.ordinal \
                 FROM attention_notices n \
                 LEFT JOIN owners o ON o.session = n.session \
                 ORDER BY n.acknowledged ASC, n.ordinal DESC \
                 LIMIT ?1",
            )
            .map_err(|error| error.to_string())?;
        let mut rows = stmt
            .query_map([MAX_SESSIONS], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                    row.get::<_, bool>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            })
            .map_err(|error| error.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| error.to_string())?;
        rows.sort_unstable_by_key(|row| Reverse(row.5));
        let mut notices = Vec::with_capacity(rows.len());
        for (id_str, event, delivered, acknowledged, window, _) in rows {
            let id = id_str
                .parse()
                .map_err(|error: uuid::Error| error.to_string())?;
            let Some(event) = readable_event(&id_str, &event)? else {
                continue;
            };
            notices.push(Notice {
                id,
                event,
                delivered,
                acknowledged,
                window,
            });
        }
        Ok(notices)
    }

    pub(super) fn merged_worktree_targets(&mut self) -> Result<Vec<Target>, String> {
        let mut stmt = self
            .0
            .prepare(
                "SELECT session, event FROM attention_notices \
                 WHERE session LIKE 'merged-worktree:%'",
            )
            .map_err(|error| error.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| error.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| error.to_string())?;
        let mut targets = Vec::with_capacity(rows.len());
        for (session, serialized) in rows {
            let Some(event) = readable_event(&session, &serialized)? else {
                continue;
            };
            if matches!(event.target, Target::MergedWorktree(_)) {
                targets.push(event.target);
            }
        }
        Ok(targets)
    }

    pub fn automation_notice(&mut self, automation: Uuid) -> Result<Option<(Uuid, u64)>, String> {
        let serialized = self
            .0
            .query_row(
                "SELECT id, event FROM attention_notices WHERE session = ?1",
                [format!("automation:{automation}")],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some((notice, serialized)) = serialized else {
            return Ok(None);
        };
        let Some(event) = readable_event(&notice, &serialized)? else {
            return Ok(None);
        };
        match event.target {
            Target::Automation { id, sequence } if id == automation => {
                let notice = notice.parse::<Uuid>().map_err(|error| error.to_string())?;
                Ok(Some((notice, sequence)))
            }
            _ => Err("Notification journal contains the wrong automation identity".into()),
        }
    }

    pub fn remember_notice_withdrawal(&mut self, target: &Target, id: Uuid) -> Result<(), String> {
        let tx = self.0.transaction().map_err(|error| error.to_string())?;
        remember_notice_withdrawal(&tx, &target.storage_key(), &id.to_string())
            .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())
    }

    #[cfg(test)]
    pub fn group_withdrawals(&mut self) -> Result<Vec<Uuid>, String> {
        self.group_withdrawals_for(&[])
            .map(|groups| groups.into_iter().collect())
    }

    /// Drain a bounded page. A group that could be posted now is always
    /// looked up even when older withdrawals fill that page.
    pub fn group_withdrawals_for(&mut self, current: &[Uuid]) -> Result<BTreeSet<Uuid>, String> {
        let mut ids: Vec<String> = {
            let mut stmt = self
                .0
                .prepare("SELECT id FROM portal_group_withdrawals ORDER BY id LIMIT ?1")
                .map_err(|error| error.to_string())?;
            stmt.query_map([MAX_SESSIONS], |row| row.get(0))
                .map_err(|error| error.to_string())?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|error| error.to_string())?
        };
        for batch in current.chunks(QUERY_BATCH) {
            let keys: Vec<String> = batch.iter().map(Uuid::to_string).collect();
            let sql = format!(
                "SELECT id FROM portal_group_withdrawals WHERE id IN ({})",
                placeholders(keys.len())
            );
            let mut stmt = self.0.prepare(&sql).map_err(|error| error.to_string())?;
            let found = stmt
                .query_map(params_from_iter(keys.iter()), |row| row.get::<_, String>(0))
                .map_err(|error| error.to_string())?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|error| error.to_string())?;
            ids.extend(found);
        }
        ids.into_iter()
            .map(|id| id.parse().map_err(|error: uuid::Error| error.to_string()))
            .collect()
    }

    pub fn finish_group_withdrawal(&mut self, id: Uuid) -> Result<(), String> {
        self.0
            .execute(
                "DELETE FROM portal_group_withdrawals WHERE id=?1",
                [id.to_string()],
            )
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    /// Whether any of `sessions` has had a notice of `evidence`, read or not.
    /// A notice that later ones left in place can outlive its evidence.
    pub fn has_told(&self, sessions: &[TerminalId], evidence: &Evidence) -> Result<bool, String> {
        let evidence = serde_json::to_string(evidence).map_err(|error| error.to_string())?;
        for session in sessions {
            let told: bool = self
                .0
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM attention_evidence
                     WHERE session = ?1 AND evidence = ?2)
                     OR EXISTS(SELECT 1 FROM attention_notices
                     WHERE session = ?1 AND CASE WHEN json_valid(event)
                     THEN json_extract(event, '$.evidence') = ?2 ELSE 0 END)",
                    params![session.to_string(), evidence],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            if told {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The toasts of devices' notices that may be on this desktop.
    pub fn device_toasts(&self) -> Result<BTreeSet<Uuid>, String> {
        let mut stmt = self
            .0
            .prepare("SELECT id FROM device_toasts")
            .map_err(|error| error.to_string())?;
        stmt.query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| error.to_string())?
            .map(|id| {
                id.map_err(|error| error.to_string())?
                    .parse()
                    .map_err(|error: uuid::Error| error.to_string())
            })
            .collect()
    }

    /// Notes the toasts of devices' notices about to be shown, so that a later
    /// daemon can take them off the desktop.
    pub fn remember_device_toasts(
        &mut self,
        ids: impl IntoIterator<Item = Uuid>,
    ) -> Result<(), String> {
        let tx = self.0.transaction().map_err(|error| error.to_string())?;
        for id in ids {
            tx.execute(
                "INSERT OR IGNORE INTO device_toasts(id) VALUES (?1)",
                [id.to_string()],
            )
            .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(|error| error.to_string())
    }

    pub fn forget_device_toast(&mut self, id: Uuid) -> Result<(), String> {
        self.0
            .execute("DELETE FROM device_toasts WHERE id = ?1", [id.to_string()])
            .map(drop)
            .map_err(|error| error.to_string())
    }

    pub fn acknowledge_sessions(
        &mut self,
        sessions: &std::collections::BTreeSet<crate::model::TerminalId>,
    ) -> Result<Vec<(String, String)>, String> {
        let tx = self.0.transaction().map_err(|error| error.to_string())?;
        let rows = acknowledge_sessions(&tx, sessions).map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(rows)
    }

    pub fn acknowledge_retained_turn(
        &mut self,
        session: crate::model::TerminalId,
        actor: Uuid,
        generation: u64,
        through: u64,
        predecessors: &std::collections::BTreeSet<crate::model::TerminalId>,
    ) -> Result<Option<Vec<(String, String)>>, String> {
        let generation = i64::try_from(generation).map_err(|error| error.to_string())?;
        let through = i64::try_from(through).map_err(|error| error.to_string())?;
        let mut sessions = predecessors.clone();
        sessions.insert(session);
        let tx = self.0.transaction().map_err(|error| error.to_string())?;
        let started = tx
            .execute(
                "INSERT INTO retained_attention_turns(session,actor,generation,outcome_through)
                 VALUES (?1,?2,?3,?4)
                 ON CONFLICT(session) DO UPDATE SET actor=excluded.actor,
                    generation=excluded.generation,outcome_through=excluded.outcome_through
                 WHERE retained_attention_turns.actor!=excluded.actor
                    OR retained_attention_turns.generation<excluded.generation",
                params![session.to_string(), actor.to_string(), generation, through],
            )
            .map_err(|error| error.to_string())?;
        if started == 0 {
            return Ok(None);
        }
        let rows = acknowledge_sessions(&tx, &sessions).map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(Some(rows))
    }

    pub fn delivered(&mut self, id: Uuid) -> Result<(), String> {
        self.0
            .execute(
                "UPDATE attention_notices SET delivered = 1 WHERE id = ?1",
                [id.to_string()],
            )
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    /// Clear previews and durably withdraw their toasts, including notices
    /// that have aged out of the bounded snapshot.
    pub fn clear_content(&mut self) -> Result<(), String> {
        let format_error = |error: &dyn std::fmt::Display| {
            format!("Could not clear private notification previews: {error}")
        };
        let mut db = self.flushed().map_err(|error| format_error(&error))?;
        let tx = db.transaction().map_err(|error| format_error(&error))?;
        let mut after = String::new();
        let select_sql = format!(
            "SELECT session, id, event FROM attention_notices \
             WHERE session > ?1 AND {HAS_PREVIEW} \
             ORDER BY session ASC LIMIT ?2"
        );
        loop {
            let rows = {
                let mut stmt = tx
                    .prepare(&select_sql)
                    .map_err(|error| format_error(&error))?;
                stmt.query_map(params![&after, QUERY_BATCH as i64], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
                .map_err(|error| format_error(&error))?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|error| format_error(&error))?
            };
            let Some((last, ..)) = rows.last() else {
                break;
            };
            after.clone_from(last);
            for (target, id, event) in rows {
                let Some(event) = unquoted(&event).map_err(|error| format_error(&error))? else {
                    continue;
                };
                remember_notice_withdrawal(&tx, &target, &id)
                    .map_err(|error| format_error(&error))?;
                tx.execute(
                    "UPDATE attention_notices SET event = ?2 WHERE session = ?1",
                    [&target, &event],
                )
                .map_err(|error| format_error(&error))?;
            }
        }
        tx.commit().map_err(|error| format_error(&error))
    }

    /// Replaces what `notice` says with its event as it is now, and durably
    /// withdraws the toast that said otherwise. It stays as read as it was.
    pub fn restate(&mut self, notice: &Notice) -> Result<(), String> {
        let id = notice.id.to_string();
        let tx = self.0.transaction().map_err(|error| error.to_string())?;
        let event = event_over_stored(
            &tx,
            "SELECT event FROM attention_notices WHERE id = ?1",
            &id,
            &notice.event,
        )?;
        tx.execute(
            "UPDATE attention_notices SET event = ?1 WHERE id = ?2",
            params![event, id],
        )
        .map_err(|error| error.to_string())?;
        if notice.delivered {
            remember_notice_withdrawal(&tx, &notice.event.target.storage_key(), &id)
                .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(|error| error.to_string())
    }

    pub fn acknowledge(&mut self, id: Uuid) -> Result<Option<String>, String> {
        let tx = self.0.transaction().map_err(|error| error.to_string())?;
        let key = acknowledge_notice(&tx, id).map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(key)
    }

    /// Keep replay evidence and ownership. Only the request that still
    /// supplies this target's attention may lose its unread state.
    pub fn acknowledge_waiting(
        &mut self,
        target: &Target,
        matches_source: impl FnOnce(&Event) -> bool,
    ) -> Result<Option<Uuid>, String> {
        let key = target.storage_key();
        let tx = self.0.transaction().map_err(|error| error.to_string())?;
        let row = tx
            .query_row(
                "SELECT id, event FROM attention_notices \
                 WHERE session = ?1 AND acknowledged = 0",
                [&key],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some((id, event)) = row else {
            return Ok(None);
        };
        let Some(event) = readable_event(&id, &event)? else {
            return Ok(None);
        };
        if event.evidence.kind != crate::notifications::Kind::Waiting || !matches_source(&event) {
            return Ok(None);
        }
        let parsed = id.parse().map_err(|error: uuid::Error| error.to_string())?;
        // Withdraw both identities in the same transaction that acknowledges the notice.
        remember_notice_withdrawal(&tx, &key, &id).map_err(|error| error.to_string())?;
        prune_acknowledged(&tx, 1).map_err(|error| error.to_string())?;
        tx.execute(
            "UPDATE attention_notices SET acknowledged = 1, delivered = 1 \
             WHERE session = ?1 AND acknowledged = 0",
            [&key],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(Some(parsed))
    }

    /// Acknowledges unread sandbox-approval waiting notices left behind by a
    /// previous daemon. Pending sandbox approvals exist only in daemon memory
    /// and fail closed on termination, so any unread `sandbox:` waiting row
    /// present when this daemon first opens the journal is stale.
    pub fn acknowledge_sandbox_waiting(&mut self) -> Result<Vec<(String, String)>, String> {
        let prefix = super::SANDBOX_WAIT_PREFIX;
        let prefix_len = prefix.chars().count() as i64;
        let tx = self.0.transaction().map_err(|error| error.to_string())?;
        let stale: Vec<String> = {
            let mut stmt = tx
                .prepare(
                    "SELECT session, event FROM attention_notices \
                     WHERE acknowledged = 0 AND instr(session, ':') = 0 \
                       AND CASE WHEN json_valid(event) \
                           THEN json_extract(event, '$.evidence.kind') = 'Waiting' \
                            AND json_type(event, '$.evidence.key') = 'text' \
                            AND substr(json_extract(event, '$.evidence.key'), 1, ?1) = ?2 \
                           ELSE 0 END",
                )
                .map_err(|error| error.to_string())?;
            stmt.query_map(params![prefix_len, prefix], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| error.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| error.to_string())?
            .into_iter()
            .filter_map(|(session, serialized)| {
                let event = Event::from_journal(&serialized).ok()?;
                (event.evidence.kind == crate::notifications::Kind::Waiting
                    && event.evidence.key.starts_with(prefix))
                .then_some(session)
            })
            .collect()
        };
        if stale.is_empty() {
            return Ok(Vec::new());
        }
        let mut acknowledged = Vec::with_capacity(stale.len());
        for batch in stale.chunks(QUERY_BATCH) {
            let sql = format!(
                "UPDATE attention_notices SET acknowledged = 1, delivered = 1 \
                 WHERE session IN ({}) AND acknowledged = 0 \
                 RETURNING session, id",
                placeholders(batch.len())
            );
            let rows = {
                let mut stmt = tx.prepare(&sql).map_err(|error| error.to_string())?;
                stmt.query_map(params_from_iter(batch.iter()), |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|error| error.to_string())?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|error| error.to_string())?
            };
            for (session, id) in &rows {
                remember_notice_withdrawal(&tx, session, id).map_err(|error| error.to_string())?;
            }
            acknowledged.extend(rows);
        }
        prune_acknowledged(&tx, 0).map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(acknowledged)
    }

    pub fn retire(&mut self, target: Target) -> Result<(), String> {
        let key = target.storage_key();
        let tx = self.0.transaction().map_err(|error| error.to_string())?;
        if let Some(id) = tx
            .query_row(
                "SELECT id FROM attention_notices WHERE session = ?1",
                [&key],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?
        {
            remember_notice_withdrawal(&tx, &key, &id).map_err(|error| error.to_string())?;
            delete_notice(&tx, &key, &id).map_err(|error| error.to_string())?;
        } else {
            tx.execute("DELETE FROM attention_evidence WHERE session = ?1", [&key])
                .map_err(|error| error.to_string())?;
        }
        tx.execute("DELETE FROM owners WHERE session = ?1", [&key])
            .map_err(|error| error.to_string())?;
        tx.execute(
            "DELETE FROM retained_attention_turns WHERE session=?1",
            [&key],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())
    }

    pub fn remember_window(
        &mut self,
        sessions: impl IntoIterator<Item = crate::model::TerminalId>,
        window: &str,
    ) -> Result<(), String> {
        let tx = self.0.transaction().map_err(|error| error.to_string())?;
        for session in sessions {
            keep_owner(&tx, &session.to_string(), window).map_err(|error| error.to_string())?;
        }
        prune_owners(&tx).map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())
    }
}

/// Maximum attempts to pair an opened reader connection with a stable
/// `(dev, ino)` identity when `path` is renamed concurrently mid-open.
const MAX_OPEN_RETRIES: usize = 4;

/// An open read-only journal returned by [`Reader::at`].
pub(super) struct Opened<'a> {
    pub(super) journal: &'a mut Journal,
    /// Whether a different file took the place of the one this reader last
    /// opened, or the opened file's lineage changed.
    pub(super) replaced: bool,
    /// Whether the opened journal has a different lineage than the one this
    /// reader previously opened.
    pub(super) lineage_changed: bool,
}

/// The journal, kept open only to read it. A repair puts another file in its
/// place, which is read from then on.
#[derive(Default)]
pub(super) struct Reader {
    /// The `(dev, ino)` identity of the file last opened, retained across
    /// transient read errors so a replacement while closed is still noticed.
    last_identity: Option<(u64, u64)>,
    /// The durable lineage of the file last opened, retained across transient
    /// read errors so a lineage change is noticed even across inode recycling.
    last_lineage: Option<String>,
    /// The open read-only connection for `last_identity`, if any.
    journal: Option<Journal>,
}

impl Reader {
    /// Drops the open connection so the next [`Self::at`] reopens it, while
    /// keeping the last opened `(dev, ino)` identity and lineage.
    pub(super) fn reset(&mut self) {
        self.journal = None;
    }

    /// The journal at `path` as it is now.
    pub(super) fn at(&mut self, path: &Path) -> Result<Opened<'_>, String> {
        let stat = || {
            std::fs::symlink_metadata(path)
                .map(|file| (file.dev(), file.ino()))
                .map_err(|error| error.to_string())
        };
        let mut file = match stat() {
            Ok(file) => file,
            Err(error) => {
                self.journal = None;
                return Err(error);
            }
        };
        // Closed before the next is opened: SQLite names its logs by the path.
        let current = if self.last_identity == Some(file) {
            self.journal.take()
        } else {
            self.journal = None;
            None
        };
        let (opened, replaced, lineage_changed) = match current {
            Some(journal) => {
                if self.last_lineage.is_none()
                    && let Some(lineage) = journal.cached_lineage()
                {
                    self.last_lineage = Some(lineage.to_owned());
                }
                (journal, false, false)
            }
            None => {
                let mut opened = None;
                for _ in 0..MAX_OPEN_RETRIES {
                    let candidate = Journal::open_reader(path)?;
                    // Re-check the path after opening so a rename between
                    // `symlink_metadata` and `open_reader` cannot pair the old
                    // identity with the replacement file.
                    let after = stat()?;
                    if after == file {
                        opened = Some(candidate);
                        break;
                    }
                    // Close before opening the replacement at the same path.
                    drop(candidate);
                    file = after;
                }
                let Some(opened) = opened else {
                    return Err("Notification journal kept changing while opening".into());
                };
                let identity_changed = self
                    .last_identity
                    .replace(file)
                    .is_some_and(|previous| previous != file);
                let changed =
                    lineage_changed(self.last_lineage.as_deref(), opened.cached_lineage());
                if let Some(lineage) = opened.cached_lineage() {
                    self.last_lineage = Some(lineage.to_owned());
                } else if identity_changed || changed {
                    self.last_lineage = None;
                }
                (opened, identity_changed || changed, changed)
            }
        };
        Ok(Opened {
            journal: self.journal.insert(opened),
            replaced,
            lineage_changed,
        })
    }
}

fn acknowledge_notice(connection: &Connection, id: Uuid) -> rusqlite::Result<Option<String>> {
    let id = id.to_string();
    let row = connection
        .query_row(
            "SELECT session, acknowledged FROM attention_notices WHERE id = ?1",
            [&id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
        )
        .optional()?;
    let Some((key, acknowledged)) = row else {
        return Ok(None);
    };
    if !acknowledged {
        remember_notice_withdrawal(connection, &key, &id)?;
        prune_acknowledged(connection, 1)?;
        connection.execute(
            "UPDATE attention_notices SET acknowledged = 1, delivered = 1 WHERE id = ?1",
            [&id],
        )?;
    }
    Ok(Some(key))
}

fn remember_notice_withdrawal(
    connection: &Connection,
    key: &str,
    id: &str,
) -> rusqlite::Result<()> {
    let group = super::batching::desktop_id_for_key(key);
    connection
        .execute(
            "INSERT OR IGNORE INTO portal_group_withdrawals(id) VALUES (?1), (?2)",
            params![group.to_string(), id],
        )
        .map(|_| ())
}

fn acknowledge_sessions(
    db: &Connection,
    sessions: &BTreeSet<TerminalId>,
) -> rusqlite::Result<Vec<(String, String)>> {
    let keys: Vec<_> = sessions.iter().map(ToString::to_string).collect();
    let mut acknowledged = Vec::new();
    for batch in keys.chunks(QUERY_BATCH) {
        let select_sql = format!(
            "SELECT session, acknowledged, event FROM attention_notices WHERE session IN ({})",
            placeholders(batch.len())
        );
        let unread: Vec<String> = {
            let mut stmt = db.prepare(&select_sql)?;
            stmt.query_map(params_from_iter(batch.iter()), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter_map(|(session, acknowledged, event)| {
                // A saved request waits to be decided, whatever turns start.
                let settled = !acknowledged
                    && !Event::from_journal(&event)
                        .is_ok_and(|event| super::is_saved_request(&event));
                settled.then_some(session)
            })
            .collect()
        };
        if unread.is_empty() {
            continue;
        }
        prune_acknowledged(db, unread.len() as i64)?;
        let update_sql = format!(
            "UPDATE attention_notices SET acknowledged = 1, delivered = 1 \
             WHERE session IN ({}) RETURNING session, id",
            placeholders(unread.len())
        );
        let rows = {
            let mut stmt = db.prepare(&update_sql)?;
            stmt.query_map(params_from_iter(unread.iter()), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (session, id) in &rows {
            remember_notice_withdrawal(db, session, id)?;
        }
        acknowledged.extend(rows);
    }
    Ok(acknowledged)
}

// All non-session storage keys are namespaced with a colon. Their existing
// recency limit keeps unresolved non-session notices in the broker snapshot
// for review, automation, and inbox reconciliation.
fn prune_other_targets(db: &Connection, withdraw: bool) -> rusqlite::Result<()> {
    let evicted = {
        let mut stmt = db.prepare(
            "SELECT session, id FROM attention_notices \
             WHERE instr(session, ':') > 0 \
               AND ordinal < ( \
                   SELECT ordinal FROM attention_notices \
                   ORDER BY ordinal DESC LIMIT 1 OFFSET ?1 \
               )",
        )?;
        stmt.query_map([MAX_SESSIONS - 1], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (key, id) in evicted {
        // Resolved automations and merged worktree alerts can still have a toast in the portal.
        if withdraw || key.starts_with("automation:") || key.starts_with("merged-worktree:") {
            remember_notice_withdrawal(db, &key, &id)?;
        }
        delete_notice(db, &key, &id)?;
    }
    Ok(())
}

// Keep recent replay evidence for acknowledged sessions even when their
// unread notice was old enough to be outside the snapshot.
fn prune_acknowledged(db: &Connection, reserve: i64) -> rusqlite::Result<()> {
    let evicted = {
        let mut stmt = db.prepare(
            "SELECT session, id FROM attention_notices \
             WHERE acknowledged = 1 \
               AND ordinal < ( \
                   SELECT ordinal FROM attention_notices \
                   WHERE acknowledged = 1 \
                   ORDER BY ordinal DESC LIMIT 1 OFFSET ?1 \
               )",
        )?;
        stmt.query_map([MAX_SESSIONS - reserve - 1], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (key, id) in evicted {
        delete_notice(db, &key, &id)?;
    }
    Ok(())
}

fn delete_notice(db: &Connection, key: &str, id: &str) -> rusqlite::Result<()> {
    db.execute("DELETE FROM attention_notices WHERE session = ?1", [key])?;
    db.execute("DELETE FROM attention_evidence WHERE session = ?1", [key])?;
    db.execute("DELETE FROM review_notice_points WHERE id = ?1", [id])?;
    Ok(())
}

fn remember_owner(connection: &Connection, session: &str, window: &str) -> rusqlite::Result<()> {
    let ordinal = connection
        .query_row("SELECT max(ordinal) FROM owners", [], |row| {
            row.get::<_, Option<i64>>(0)
        })?
        .unwrap_or(0)
        + 1;
    connection
        .execute(
            "INSERT INTO owners(session, window, ordinal) VALUES (?1, ?2, ?3) \
             ON CONFLICT(session) DO UPDATE SET window = excluded.window, ordinal = excluded.ordinal",
            params![session, window, ordinal],
        )
        .map(|_| ())
}

/// As [`remember_owner`], for what is told again and again: an arrival in every
/// pass of the courier while it waits, the chat in focus whenever any window
/// says what it shows. The row is written only for another window, or once
/// enough others came after it that [`prune_owners`] could reach it before long.
fn keep_owner(connection: &Connection, session: &str, window: &str) -> rusqlite::Result<()> {
    let kept: bool = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM owners WHERE session = ?1 AND window = ?2 \
             AND ordinal > (SELECT max(ordinal) FROM owners) - ?3)",
        params![session, window, MAX_SESSIONS / 2],
        |row| row.get(0),
    )?;
    if kept {
        return Ok(());
    }
    remember_owner(connection, session, window)
}

fn prune_owners(connection: &Connection) -> rusqlite::Result<()> {
    connection
        .execute(
            "DELETE FROM owners WHERE session NOT IN ( \
                 SELECT session FROM owners ORDER BY ordinal DESC LIMIT ?1 \
             )",
            [MAX_SESSIONS],
        )
        .map(|_| ())
}

/// The first wait before reopening a journal that failed to open.
const FIRST_REOPEN: Duration = Duration::from_secs(1);
/// The longest wait between attempts, so a journal that comes back, such as
/// a database another daemon held locked through an update, is in use again
/// within a minute.
const LAST_REOPEN: Duration = Duration::from_secs(60);

/// The broker's journal, or why it could not be opened and when to try again.
/// A failure to open is often temporary: a lock still held by the daemon this
/// one replaced, or a full or briefly unavailable data directory.
pub(super) struct Reopening {
    path: Option<PathBuf>,
    journal: Result<Journal, OpenError>,
    next_attempt: Instant,
    delay: Duration,
}

impl Reopening {
    /// Opens the journal at `path`, or records why it is unavailable; with no
    /// path there is nothing to retry.
    pub(super) fn open(path: Option<PathBuf>, now: Instant) -> Self {
        let journal = path
            .as_deref()
            .ok_or(OpenError::Permanent(
                "Notification data directory is unavailable",
            ))
            .and_then(Journal::open_or_repair);
        Self {
            path,
            journal,
            next_attempt: now + FIRST_REOPEN,
            delay: FIRST_REOPEN,
        }
    }

    pub(super) fn journal(&mut self) -> Result<&mut Journal, &str> {
        self.journal.as_mut().map_err(|error| error.message())
    }

    pub(super) fn is_open(&self) -> bool {
        self.journal.is_ok()
    }

    /// Preserve work that reached an open journal but failed to write.
    pub(super) fn retry_failed_write(&mut self, error: String, now: Instant) -> Instant {
        self.journal = Err(OpenError::Retryable(error));
        self.delay = FIRST_REOPEN;
        self.next_attempt = now + self.delay;
        self.next_attempt
    }

    /// Keep later broker writes fenced behind a failed ordered write.
    pub(super) fn suspend(&mut self, error: String, now: Instant) {
        self.journal = Err(OpenError::Retryable(error));
        self.next_attempt = now + self.delay;
        self.delay = (self.delay * 2).min(LAST_REOPEN);
    }

    /// Finish previously accepted settlement at shutdown, once.
    pub(super) fn journal_for_shutdown(&mut self) -> Result<&mut Journal, &str> {
        if self.retry_at().is_some()
            && let Some(path) = &self.path
        {
            self.journal = Journal::open(path);
        }
        self.journal()
    }

    /// When a failed journal is next tried, if it can be.
    pub(super) fn retry_at(&self) -> Option<Instant> {
        matches!(self.journal, Err(OpenError::Retryable(_))).then_some(self.next_attempt)
    }

    /// Tries a failed journal again once its wait has passed, doubling the
    /// wait after each failure. Returns the error the journal recovered from,
    /// when this attempt opened it.
    pub(super) fn reopen_if_due(&mut self, now: Instant) -> Option<String> {
        let path = self.path.as_deref()?;
        if now < self.retry_at()? {
            return None;
        }
        match Journal::open_or_repair(path) {
            Ok(journal) => match std::mem::replace(&mut self.journal, Ok(journal)) {
                Err(OpenError::Retryable(error)) => Some(error),
                _ => unreachable!("a reopen deadline requires a retryable failure"),
            },
            Err(error @ OpenError::Permanent(_)) => {
                self.journal = Err(error);
                None
            }
            // Keep the first error: it is the one the broker reported.
            Err(error) => {
                tracing::debug!(%error, "the notification journal is still unavailable");
                self.delay = (self.delay * 2).min(LAST_REOPEN);
                self.next_attempt = now + self.delay;
                None
            }
        }
    }
}

/// Reads a saved notification event, skipping valid JSON whose variant or
/// shape only a newer release knows while still failing on malformed JSON.
fn readable_event(id: &str, raw: &str) -> Result<Option<Event>, String> {
    match Event::from_journal(raw) {
        Ok(event) => Ok(crate::host::model::records::readable(
            "notices",
            id,
            Ok::<_, &str>(event),
        )),
        Err(error) if error.is_data() => Ok(crate::host::model::records::readable(
            "notices",
            id,
            Err::<Event, _>(error),
        )),
        Err(error) => Err(error.to_string()),
    }
}

/// `new` as the JSON to write over the stored `event` selected by `query` for
/// `key`, keeping any fields a newer release added.
fn event_over_stored(
    db: &Connection,
    query: &str,
    key: &str,
    new: &Event,
) -> Result<String, String> {
    let stored: Option<String> = db
        .prepare_cached(query)
        .and_then(|mut statement| statement.query_row([key], |row| row.get(0)).optional())
        .map_err(|error| error.to_string())?;
    let Some(stored) = stored else {
        return serde_json::to_string(new).map_err(|error| error.to_string());
    };
    let parsed: serde_json::Value = serde_json::from_str(&stored)
        .map_err(|error| format!("The saved notification can't be read: {error}"))?;
    if parsed.get("target").is_none() {
        // Legacy pre-target shape carries no future fields to preserve.
        let _ = Event::from_journal(&stored)
            .map_err(|error| format!("The saved notification can't be read: {error}"))?;
        return serde_json::to_string(new).map_err(|error| error.to_string());
    }
    crate::host::model::records::keep_unknown(&stored, new)
}

#[cfg(test)]
mod tests;
