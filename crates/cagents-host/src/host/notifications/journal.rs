//! Single-writer durable attention, independent of workspace/card persistence.
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use rusqlite::{
    Connection, OpenFlags, OptionalExtension, TransactionBehavior, params, params_from_iter,
};
use uuid::Uuid;

use crate::{
    model::TerminalId,
    notifications::{
        Event, Notice, Target,
        review::{Census, ScanPoint},
    },
};

pub(super) const MAX_SESSIONS: i64 = 2048;
pub(super) const QUERY_BATCH: usize = 512;
const KEYS_PER_SESSION: i64 = 32;
const HAS_PREVIEW: &str =
    "CASE WHEN json_valid(event) THEN json_type(event, '$.content') = 'object' ELSE 0 END";

mod rollback;

/// A journal connection, with the notices it last decoded.
pub(super) struct Journal(Connection, Option<Listed>);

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

impl Journal {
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
            PRAGMA user_version=3;",
        )
        .map_err(OpenError::retryable)?;
        rollback::install(&tx).map_err(OpenError::retryable)?;
        prune_acknowledged(&tx, 0).map_err(OpenError::retryable)?;
        tx.commit().map_err(OpenError::retryable)?;
        Ok(Self(connection, None))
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
        Ok(Self(connection, None))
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
            for (session, event, acknowledged) in rows {
                if !acknowledged {
                    let session = session
                        .parse::<TerminalId>()
                        .map_err(|error| error.to_string())?;
                    let event = Event::from_journal(&event).map_err(|error| error.to_string())?;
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

    pub(super) fn latest_ordinal(&mut self) -> rusqlite::Result<i64> {
        self.0
            .query_row("SELECT max(ordinal) FROM attention_notices", [], |row| {
                row.get::<_, Option<i64>>(0)
            })
            .map(Option::unwrap_or_default)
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
        let evidence = serde_json::to_string(&event.evidence).map_err(|error| error.to_string())?;
        let serialized = serde_json::to_string(&event).map_err(|error| error.to_string())?;
        let tx = self.0.transaction().map_err(|error| error.to_string())?;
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
            if matches!(event.target, Target::SessionInbox(_)) {
                // Same arrival, potentially a successor terminal. Keep
                // notice identity/dismissal/delivery; refresh routing
                // metadata without publishing the backlog again.
                tx.execute(
                    "UPDATE attention_notices SET event = ?1 WHERE session = ?2",
                    params![&serialized, &session],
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
                    remember_owner(&tx, &session, &window).map_err(|error| error.to_string())?;
                }
                tx.commit().map_err(|error| error.to_string())?;
            }
            return Ok(None);
        };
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
            id: Uuid::new_v4(),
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
        rows.into_iter()
            .map(|(id, event, delivered, acknowledged, window, _)| {
                Ok(Notice {
                    id: id.parse().map_err(|error: uuid::Error| error.to_string())?,
                    event: Event::from_journal(&event).map_err(|error| error.to_string())?,
                    delivered,
                    acknowledged,
                    window,
                })
            })
            .collect()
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
        serialized
            .map(|(notice, serialized)| {
                let event = Event::from_journal(&serialized).map_err(|error| error.to_string())?;
                match event.target {
                    Target::Automation { id, sequence } if id == automation => {
                        let notice = notice.parse::<Uuid>().map_err(|error| error.to_string())?;
                        Ok((notice, sequence))
                    }
                    _ => Err("Notification journal contains the wrong automation identity".into()),
                }
            })
            .transpose()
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
        let tx = self.0.transaction().map_err(|error| format_error(&error))?;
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
            let Some((last, _, _)) = rows.last() else {
                break;
            };
            after.clone_from(last);
            for (target, id, serialized) in rows {
                let mut event =
                    Event::from_journal(&serialized).map_err(|error| format_error(&error))?;
                if event.content.take().is_none() {
                    continue;
                }
                let serialized =
                    serde_json::to_string(&event).map_err(|error| format_error(&error))?;
                remember_notice_withdrawal(&tx, &target, &id)
                    .map_err(|error| format_error(&error))?;
                tx.execute(
                    "UPDATE attention_notices SET event = ?1 WHERE session = ?2",
                    params![serialized, target],
                )
                .map_err(|error| format_error(&error))?;
            }
        }
        tx.commit().map_err(|error| format_error(&error))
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
        let event = Event::from_journal(&event).map_err(|error| error.to_string())?;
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
            remember_owner(&tx, &session.to_string(), window).map_err(|error| error.to_string())?;
        }
        prune_owners(&tx).map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())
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
            "SELECT session, acknowledged FROM attention_notices WHERE session IN ({})",
            placeholders(batch.len())
        );
        let unread: Vec<String> = {
            let mut stmt = db.prepare(&select_sql)?;
            stmt.query_map(params_from_iter(batch.iter()), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter_map(|(session, acknowledged)| (!acknowledged).then_some(session))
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
        // Resolved automations can still have a toast in the portal.
        if withdraw || key.starts_with("automation:") {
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
            .and_then(Journal::open);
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
        match Journal::open(path) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_retained_turn_acknowledgement_does_not_replay_over_its_new_outcome() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("attention.sqlite3");
        let mut journal = Journal::open(&path).unwrap();
        let session = TerminalId::new();
        let predecessor = TerminalId::new();
        let actor = Uuid::new_v4();
        // Commit the predecessor's event without any notification publication.
        let prior = journal
            .record(event(predecessor, "predecessor"), false)
            .unwrap()
            .unwrap();
        let unrelated = journal
            .record(event(TerminalId::new(), "unrelated"), false)
            .unwrap()
            .unwrap();
        let old = journal
            .record(event(session, "prior-turn"), false)
            .unwrap()
            .unwrap();
        let cleared = journal
            .acknowledge_retained_turn(session, actor, 7, 41, &[predecessor].into())
            .unwrap()
            .unwrap();
        assert_eq!(
            cleared
                .into_iter()
                .map(|(_, notice)| notice)
                .collect::<std::collections::BTreeSet<_>>(),
            [prior.id.to_string(), old.id.to_string()].into(),
        );
        let admission = |sequence| Admission {
            retained: Some((actor, sequence)),
            ..Admission::default()
        };
        let current = journal
            .record_admitted(event(session, "current-turn"), false, admission(42))
            .unwrap()
            .unwrap();
        drop(journal);
        let mut journal = Journal::open(&path).unwrap();
        assert!(
            journal
                .acknowledge_retained_turn(session, actor, 7, 41, &Default::default())
                .unwrap()
                .is_none()
        );
        assert!(
            journal
                .record_admitted(event(session, "late-prior-turn"), false, admission(41))
                .unwrap()
                .is_none()
        );
        assert_eq!(
            journal
                .list()
                .unwrap()
                .iter()
                .filter(|notice| !notice.acknowledged)
                .map(|notice| notice.id)
                .collect::<std::collections::BTreeSet<_>>(),
            [unrelated.id, current.id].into(),
        );
    }
    use crate::{
        agent::Provider,
        model::TerminalId,
        notifications::{Evidence, Kind},
    };
    use rusqlite::Connection;

    #[test]
    fn listing_reads_again_after_any_committed_write() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("attention.sqlite3");
        let mut journal = Journal::open(&path).unwrap();
        let session = TerminalId::new();
        let notice = journal
            .record(event(session, "done"), false)
            .unwrap()
            .unwrap();
        assert_eq!(journal.list().unwrap(), std::slice::from_ref(&notice));
        assert_eq!(journal.list().unwrap(), std::slice::from_ref(&notice));

        // Writes through this connection.
        journal.remember_window([session], "primary").unwrap();
        assert_eq!(
            journal.list().unwrap()[0].window.as_deref(),
            Some("primary")
        );
        journal.acknowledge(notice.id).unwrap();
        assert!(journal.list().unwrap()[0].acknowledged);

        // Another connection's commit changes only its data_version.
        let other = Connection::open(&path).unwrap();
        other
            .execute("UPDATE notices SET event = 'unreadable'", [])
            .unwrap();
        assert!(journal.list().is_err());
        other
            .execute(
                "UPDATE notices SET event = ?1",
                [serde_json::to_string(&notice.event).unwrap()],
            )
            .unwrap();
        assert_eq!(journal.list().unwrap()[0].id, notice.id);
    }

    #[test]
    fn a_journal_that_failed_to_open_is_reopened_after_a_bounded_wait() {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().join("data");
        // The data directory is not yet usable, as a full disk or a mount that
        // has not appeared leaves it.
        std::fs::write(&data, b"").unwrap();
        let path = data.join("agent-attention.sqlite3");
        let start = Instant::now();
        let mut slot = Reopening::open(Some(path.clone()), start);
        assert!(slot.journal().is_err());
        assert_eq!(slot.retry_at(), Some(start + FIRST_REOPEN));

        assert_eq!(slot.reopen_if_due(start + FIRST_REOPEN), None);
        assert!(slot.journal().is_err());
        let doubled = start + FIRST_REOPEN + FIRST_REOPEN * 2;
        assert_eq!(slot.retry_at(), Some(doubled));

        std::fs::remove_file(&data).unwrap();
        std::fs::create_dir(&data).unwrap();
        assert_eq!(slot.reopen_if_due(doubled - Duration::from_millis(1)), None);
        assert!(slot.journal().is_err(), "a wait is not cut short");
        let recovered = slot.reopen_if_due(doubled).expect("the journal reopens");
        assert!(!recovered.is_empty());
        assert!(slot.journal().unwrap().list().unwrap().is_empty());
        assert_eq!(slot.retry_at(), None);
        assert_eq!(slot.reopen_if_due(doubled + LAST_REOPEN), None);

        let mut waits = Vec::new();
        let blocked = directory.path().join("blocked");
        std::fs::write(&blocked, b"").unwrap();
        let mut never = Reopening::open(Some(blocked.join("journal")), start);
        let mut now = start;
        for _ in 0..10 {
            let next = never.retry_at().unwrap();
            waits.push(next - now);
            now = next;
            never.reopen_if_due(now);
        }
        assert_eq!(
            waits[..3],
            [FIRST_REOPEN, FIRST_REOPEN * 2, FIRST_REOPEN * 4]
        );
        assert_eq!(*waits.last().unwrap(), LAST_REOPEN, "the wait is bounded");

        let mut unplaced = Reopening::open(None, start);
        assert!(unplaced.journal().is_err());
        assert_eq!(
            unplaced.retry_at(),
            None,
            "without a path nothing is retried"
        );
    }

    #[test]
    fn an_incompatible_schema_disables_retries_even_at_shutdown() {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().join("data");
        let path = data.join("attention.sqlite3");
        std::fs::write(&data, b"").unwrap();
        let start = Instant::now();
        let mut recovering = Reopening::open(Some(path.clone()), start);
        let due = recovering.retry_at().unwrap();

        std::fs::remove_file(&data).unwrap();
        std::fs::create_dir(&data).unwrap();
        let connection = Connection::open(&path).unwrap();
        connection.pragma_update(None, "user_version", 4).unwrap();

        let mut startup = Reopening::open(Some(path), start);
        assert_eq!(recovering.reopen_if_due(due), None);
        let diagnostic = "Notification journal was created by a newer cagents version";
        for slot in [&mut startup, &mut recovering] {
            assert_eq!(slot.journal().err(), Some(diagnostic));
            assert_eq!(slot.retry_at(), None);
        }

        // If either path tries the file again, it can now open it.
        connection.pragma_update(None, "user_version", 3).unwrap();
        for slot in [&mut startup, &mut recovering] {
            assert_eq!(slot.reopen_if_due(due + LAST_REOPEN), None);
            assert_eq!(slot.journal_for_shutdown().err(), Some(diagnostic));
        }
    }

    #[test]
    fn disabling_previews_clears_retained_text_without_changing_acknowledgement() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("notifications.sqlite3");
        let mut journal = Journal::open(&path).unwrap();
        let mut original = event(TerminalId::new(), "one");
        original.content = Some(crate::notifications::Content {
            conversation: "Private conversation".into(),
            preview: "Private response".into(),
            request: None,
        });
        let notice = journal.record(original, false).unwrap().unwrap();
        journal.delivered(notice.id).unwrap();
        journal.acknowledge(notice.id).unwrap();
        journal.clear_content().unwrap();
        assert_eq!(
            journal
                .group_withdrawals()
                .unwrap()
                .into_iter()
                .collect::<BTreeSet<_>>(),
            [
                notice.id,
                super::super::batching::desktop_id(&notice.event.target)
            ]
            .into()
        );
        drop(journal);
        let mut reopened = Journal::open(&path).unwrap();
        let retained = reopened.list().unwrap();
        assert_eq!(retained[0].id, notice.id);
        assert!(retained[0].acknowledged && retained[0].delivered);
        assert!(retained[0].event.content.is_none());
    }

    #[test]
    fn an_acknowledged_or_evicted_notice_keeps_its_portal_cleanup_after_reopening() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("attention.sqlite");
        let mut journal = Journal::open(&path).unwrap();
        let automation = Uuid::new_v4();
        let target = Target::Automation {
            id: automation,
            sequence: 1,
        };
        let notice = journal
            .record(
                Event {
                    target: target.clone(),
                    source_session: None,
                    provider: None,
                    directory: None,
                    destination: None,
                    evidence: Evidence {
                        key: format!("automation:{automation}:lifecycle:1"),
                        kind: Kind::AutomationPaused,
                    },
                    content: None,
                },
                false,
            )
            .unwrap()
            .unwrap();
        journal.delivered(notice.id).unwrap();
        let mut expected = vec![notice.id, super::super::batching::desktop_id(&target)];
        expected.sort();

        journal.acknowledge(notice.id).unwrap();
        let read_back = |journal: &mut Journal| {
            let mut ids = journal.group_withdrawals().unwrap();
            ids.sort();
            ids
        };
        assert_eq!(read_back(&mut journal), expected);
        for id in &expected {
            journal.finish_group_withdrawal(*id).unwrap();
        }

        // An unrelated admission evicts the old row. The same transaction
        // must remember the portal cleanup even if reconciliation runs later.
        journal
            .0
            .execute(
                "WITH RECURSIVE rows(n) AS (
                    VALUES(1) UNION ALL SELECT n+1 FROM rows WHERE n < ?1-1
                 )
                 INSERT INTO notices(session,id,event,delivered,acknowledged,ordinal)
                 SELECT 'fixture:' || n, 'fixture:' || n, '', 0, 0, n+1 FROM rows",
                [MAX_SESSIONS],
            )
            .unwrap();
        journal
            .0
            .execute(
                "UPDATE notices SET ordinal=0 WHERE session=?1",
                [target.storage_key()],
            )
            .unwrap();
        let newer = Event {
            target: Target::Session(TerminalId::new()),
            source_session: None,
            provider: None,
            directory: None,
            destination: None,
            evidence: Evidence {
                key: "unrelated completion".into(),
                kind: Kind::Succeeded,
            },
            content: None,
        };
        journal.record(newer, false).unwrap().unwrap();
        assert!(journal.automation_notice(automation).unwrap().is_none());
        drop(journal);
        let mut reopened = Journal::open(&path).unwrap();
        assert_eq!(read_back(&mut reopened), expected);
    }

    #[test]
    fn acknowledgement_of_first_question_cannot_swallow_the_next_waiting_request() {
        let directory = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(&directory.path().join("notifications.sqlite3")).unwrap();
        let session = TerminalId::new();
        let mut first = event(session, "turn:waiting:1");
        first.evidence.kind = Kind::Waiting;
        let first = journal.record(first, false).unwrap().unwrap();
        let mut second = event(session, "turn:waiting:2");
        second.evidence.kind = Kind::Waiting;
        let second = journal.record(second, false).unwrap().unwrap();
        assert_ne!(first.id, second.id);
        assert!(journal.acknowledge(first.id).unwrap().is_none());
        let notices = journal.list().unwrap();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].id, second.id);
        assert!(!notices[0].acknowledged);
    }

    #[test]
    fn settling_a_request_clears_waiting_without_retiring_replay_evidence_or_outcomes() {
        let directory = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(&directory.path().join("notifications.sqlite3")).unwrap();
        let session = TerminalId::new();
        let mut waiting = event(session, "turn:waiting:1");
        waiting.evidence.kind = Kind::Waiting;
        let first = journal.record(waiting.clone(), false).unwrap().unwrap();
        let target = Target::Session(session);
        assert_eq!(
            journal.acknowledge_waiting(&target, |_| true).unwrap(),
            Some(first.id)
        );
        assert!(journal.list().unwrap()[0].acknowledged);
        assert!(journal.record(waiting, false).unwrap().is_none());

        let finished = journal
            .record(event(session, "turn:finished"), false)
            .unwrap()
            .unwrap();
        assert_eq!(
            journal.acknowledge_waiting(&target, |_| true).unwrap(),
            None
        );
        assert_eq!(journal.list().unwrap(), [finished]);
    }

    #[test]
    fn an_already_resolved_request_is_acknowledged_when_its_evidence_is_first_committed() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("notifications.sqlite3");
        let mut journal = Journal::open(&path).unwrap();
        let mut waiting = event(TerminalId::new(), "turn:waiting:1");
        waiting.evidence.kind = Kind::Waiting;
        let notice = journal
            .record_admitted(
                waiting.clone(),
                false,
                Admission {
                    resolved_waiting: true,
                    ..Admission::default()
                },
            )
            .unwrap()
            .unwrap();
        assert!(notice.acknowledged);
        assert!(notice.delivered);
        drop(journal);
        let mut journal = Journal::open(&path).unwrap();
        assert_eq!(journal.list().unwrap(), [notice]);
        assert!(journal.record(waiting, false).unwrap().is_none());
    }

    #[test]
    fn a_superseded_wait_does_not_publish_or_overwrite_newer_attention() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("notifications.sqlite3");
        let mut journal = Journal::open(&path).unwrap();
        let session = TerminalId::new();
        let mut waiting = event(session, "turn:waiting:1");
        waiting.evidence.kind = Kind::Waiting;
        let admission = Admission {
            superseded: true,
            resolved_waiting: true,
            ..Admission::default()
        };
        assert!(
            journal
                .record_admitted(waiting.clone(), false, admission)
                .unwrap()
                .is_none()
        );
        assert!(journal.list().unwrap()[0].acknowledged);
        let newer = journal
            .record(event(session, "next-turn:finished"), false)
            .unwrap()
            .unwrap();
        waiting.evidence.key = "turn:waiting:2".into();
        assert!(
            journal
                .record_admitted(waiting.clone(), false, admission)
                .unwrap()
                .is_none()
        );
        drop(journal);
        let mut journal = Journal::open(&path).unwrap();
        assert!(journal.record(waiting, false).unwrap().is_none());
        assert_eq!(journal.list().unwrap(), [newer]);
    }

    fn seed_owners(journal: &mut Journal) {
        let tx = journal.0.transaction().unwrap();
        {
            let mut stmt = tx
                .prepare("INSERT INTO owners(session, window, ordinal) VALUES (?1, ?2, ?3)")
                .unwrap();
            for i in 1..MAX_SESSIONS {
                stmt.execute(params![format!("old-{i}"), "other", 10000 + i])
                    .unwrap();
            }
        }
        tx.commit().unwrap();
    }

    fn inbox_event(
        lineage: crate::agent_execution::Lineage,
        session: TerminalId,
        message: crate::model::MessageId,
    ) -> Event {
        Event {
            content: None,
            target: Target::SessionInbox(lineage),
            source_session: Some(session),
            provider: None,
            directory: None,
            destination: None,
            evidence: Evidence {
                key: message.to_string(),
                kind: Kind::MessageReceived,
            },
        }
    }

    #[test]
    fn a_reply_read_during_its_hold_never_replaces_dismissed_older_attention() {
        use crate::agent_execution::{
            Lineage,
            mailbox::{Message, Party, Receipt, State},
        };
        let directory = tempfile::tempdir().unwrap();
        let mut registry =
            crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let mut journal = Journal::open(&directory.path().join("attention.sqlite3")).unwrap();
        let lineage = Lineage(TerminalId::new());
        let other = Lineage(TerminalId::new());
        let party = |lineage: Lineage| Party {
            lineage: Some(lineage),
            session: Some(lineage.0),
            title: None,
            device: None,
        };
        let message = |from, to, created_ms| Message {
            id: crate::model::MessageId::new(),
            from,
            to,
            reply_to: None,
            body: "private message".into(),
            wait_until_ms: None,
            state: State::Pending,
            created_ms,
        };
        let older = message(Party::user(), party(lineage), 1000);
        registry.post_message(&older).unwrap();
        let notice = journal
            .record(
                inbox_event(
                    lineage,
                    lineage.0,
                    registry.reconcile_message_attention(50).unwrap()[&lineage],
                ),
                false,
            )
            .unwrap()
            .unwrap();
        journal.acknowledge(notice.id).unwrap();
        let mut ask = message(party(lineage), party(other), 1);
        ask.wait_until_ms = Some(100);
        registry.post_message(&ask).unwrap();
        let mut held = message(party(other), party(lineage), 3);
        held.reply_to = Some(ask.id);
        registry.post_message(&held).unwrap();
        // The real ask path peeks replies and acknowledges a receipt during
        // their hold, independently of the older unread inbox message.
        registry
            .acknowledge_messages(Some(lineage), None, &Receipt { ids: vec![held.id] }, 50)
            .unwrap();
        for now in [50, 100] {
            let head = registry.reconcile_message_attention(now).unwrap()[&lineage];
            assert_eq!(head, older.id);
            assert!(
                journal
                    .record(inbox_event(lineage, lineage.0, head), false)
                    .unwrap()
                    .is_none()
            );
        }
        // Expiring the original ask cannot turn its already-read reply into
        // an arrival either; the eligible head remains durable.
        registry.prune_messages(2).unwrap();
        assert_eq!(
            registry.reconcile_message_attention(200).unwrap()[&lineage],
            older.id
        );
        let current = journal.list().unwrap().pop().unwrap();
        assert_eq!(current.id, notice.id);
        assert!(current.acknowledged && current.delivered);
    }

    #[test]
    fn held_reply_release_does_not_reannounce_a_dismissed_later_arrival() {
        use crate::agent_execution::{
            Lineage,
            mailbox::{Message, Party, Receipt, State},
        };
        let directory = tempfile::tempdir().unwrap();
        let mut registry =
            crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let mut journal = Journal::open(&directory.path().join("attention.sqlite3")).unwrap();
        let lineage = Lineage(TerminalId::new());
        let other = Lineage(TerminalId::new());
        let party = |lineage: Lineage| Party {
            lineage: Some(lineage),
            session: Some(lineage.0),
            title: None,
            device: None,
        };
        let message = |from, to| Message {
            id: crate::model::MessageId::new(),
            from,
            to,
            reply_to: None,
            body: "private message".into(),
            wait_until_ms: None,
            state: State::Pending,
            created_ms: 1,
        };
        let mut ask = message(party(lineage), party(other));
        ask.wait_until_ms = Some(100);
        registry.post_message(&ask).unwrap();
        let mut held = message(party(other), party(lineage));
        held.reply_to = Some(ask.id);
        registry.post_message(&held).unwrap();
        assert!(
            !registry
                .reconcile_message_attention(50)
                .unwrap()
                .contains_key(&lineage)
        );
        let ordinary = message(Party::user(), party(lineage));
        registry.post_message(&ordinary).unwrap();
        let notice = journal
            .record(
                inbox_event(
                    lineage,
                    lineage.0,
                    registry.reconcile_message_attention(50).unwrap()[&lineage],
                ),
                false,
            )
            .unwrap()
            .unwrap();
        journal.acknowledge(notice.id).unwrap();
        // Dismissing the alert does not acknowledge either message.
        assert!(
            registry
                .pending_message_lineages()
                .unwrap()
                .contains(&lineage)
        );
        registry
            .acknowledge_messages(
                Some(lineage),
                None,
                &Receipt {
                    ids: vec![ordinary.id],
                },
                50,
            )
            .unwrap();
        assert!(
            !registry
                .reconcile_message_attention(50)
                .unwrap()
                .contains_key(&lineage)
        );
        assert!(
            journal
                .record(
                    inbox_event(
                        lineage,
                        lineage.0,
                        registry.reconcile_message_attention(100).unwrap()[&lineage]
                    ),
                    false
                )
                .unwrap()
                .is_none()
        );
        let current = journal.list().unwrap().pop().unwrap();
        assert_eq!(current.id, notice.id);
        assert!(current.acknowledged && current.delivered);
    }

    #[test]
    fn inbox_dismissal_survives_restart_and_successor_but_new_arrival_reactivates() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("attention.sqlite3");
        let mut journal = Journal::open(&path).unwrap();
        let session = TerminalId::new();
        let lineage = crate::agent_execution::Lineage(session);
        let message = crate::model::MessageId::new();
        let original = journal
            .record(inbox_event(lineage, session, message), false)
            .unwrap()
            .unwrap();
        journal.acknowledge(original.id).unwrap();
        let lifecycle = journal
            .record(event(session, "finished"), false)
            .unwrap()
            .unwrap();
        drop(journal);
        let mut journal = Journal::open(&path).unwrap();
        let successor = TerminalId::new();
        journal.remember_window([successor], "successor").unwrap();
        assert!(
            journal
                .record(inbox_event(lineage, successor, message), false)
                .unwrap()
                .is_none()
        );
        let inbox = journal
            .list()
            .unwrap()
            .into_iter()
            .find(|notice| notice.event.target == Target::SessionInbox(lineage))
            .unwrap();
        assert_eq!(inbox.id, original.id);
        assert!(inbox.acknowledged && inbox.delivered);
        assert_eq!(inbox.event.source_session(), Some(successor));
        assert_eq!(inbox.window.as_deref(), Some("successor"));
        let next = journal
            .record(
                inbox_event(lineage, successor, crate::model::MessageId::new()),
                false,
            )
            .unwrap()
            .unwrap();
        assert_ne!(next.id, original.id);
        assert!(!next.acknowledged && !next.delivered);
        journal.retire(Target::SessionInbox(lineage)).unwrap();
        assert_eq!(journal.list().unwrap()[0].id, lifecycle.id);
    }

    #[test]
    fn failed_notice_write_rolls_back_replay_and_owner_changes() {
        let directory = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(&directory.path().join("attention.sqlite3")).unwrap();
        let session = TerminalId::new();
        journal.remember_window([session], "owned").unwrap();
        journal.0.execute_batch("CREATE TRIGGER reject_notice BEFORE INSERT ON notices BEGIN SELECT RAISE(ABORT, 'injected write failure'); END;").unwrap();
        let mut run = event(session, "run");
        run.target = Target::AgentRun(crate::model::RunId::new());
        assert!(journal.record(run.clone(), false).is_err());
        assert_eq!(
            journal
                .0
                .query_row("SELECT count(*) FROM attention_evidence", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap(),
            0
        );
        assert_eq!(
            journal
                .0
                .query_row("SELECT count(*) FROM owners", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap(),
            1
        );
        journal
            .0
            .execute_batch("DROP TRIGGER reject_notice;")
            .unwrap();
        assert!(journal.record(run, false).unwrap().is_some());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn journal_opens_keep_posix_locks() {
        use std::{fs::File, os::fd::AsRawFd, process::Command};

        const VISITOR: &str = "CAGENTS_ATTENTION_JOURNAL_LOCK_TEST_VISITOR";
        let probe = |file: &File, command, kind| {
            // SAFETY: flock consists of integer fields and accepts zero start.
            let mut lock: libc::flock = unsafe { std::mem::zeroed() };
            lock.l_type = kind as libc::c_short;
            lock.l_whence = libc::SEEK_SET as libc::c_short;
            lock.l_len = 1;
            // SAFETY: file and flock remain live for this lock operation.
            let result = unsafe { libc::fcntl(file.as_raw_fd(), command, &mut lock) };
            assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
            i32::from(lock.l_type)
        };
        if let Some(path) = std::env::var_os(VISITOR) {
            let file = File::open(path).unwrap();
            assert_eq!(probe(&file, libc::F_GETLK, libc::F_WRLCK), libc::F_RDLCK);
            println!("journal lock verified");
            return;
        }

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("attention.sqlite3");
        let writer = Journal::open(&path).unwrap();
        // SQLite leaves this byte alone. A raw close still clears its lock,
        // which the later SQLite connection cannot silently reacquire.
        let lock_file = File::open(&path).unwrap();
        probe(&lock_file, libc::F_SETLK, libc::F_RDLCK);
        let reader = Journal::open_reader(&path).unwrap();
        let reopened = Journal::open(&path).unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "host::notifications::journal::tests::journal_opens_keep_posix_locks",
                "--nocapture",
            ])
            .env(VISITOR, &path)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("journal lock verified"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        drop((reopened, reader, writer, lock_file));
    }

    #[test]
    fn database_uri_preserves_unusual_file_names_and_uri_metacharacters() {
        #[cfg(target_os = "linux")]
        use std::os::unix::ffi::OsStringExt;
        let directory = tempfile::tempdir().unwrap();
        #[cfg(target_os = "linux")]
        let name = std::ffi::OsString::from_vec(b"attention-\xff?#%.sqlite3".to_vec());
        #[cfg(target_os = "macos")] // APFS requires valid UTF-8.
        let name = std::ffi::OsString::from("attention-雪?#%.sqlite3");
        let path = directory.path().join(name);
        let mut journal = Journal::open(&path).unwrap();
        let notice = journal
            .record(event(TerminalId::new(), "uri"), false)
            .unwrap()
            .unwrap();
        drop(journal);
        assert_eq!(Journal::open(&path).unwrap().list().unwrap(), vec![notice]);
        assert!(path.is_file());
        assert!(
            !directory
                .path()
                .join("attention-\u{fffd}?#%.sqlite3")
                .exists()
        );
    }

    #[test]
    fn typed_schema_matches_existing_sqlite_columns_and_durability() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("attention.sqlite3");
        let mut journal = Journal::open(&path).unwrap();
        assert_eq!(
            journal
                .0
                .pragma_query_value(None, "synchronous", |row| row.get::<_, i32>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            journal
                .0
                .pragma_query_value(None, "busy_timeout", |row| row.get::<_, i32>(0))
                .unwrap(),
            1000
        );
        assert_eq!(
            journal
                .0
                .pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))
                .unwrap(),
            "wal"
        );
        // Read through the old driver: no format conversion or new ledger.
        let legacy = Connection::open(&path).unwrap();
        for (table, expected) in [
            (
                "notices",
                vec![
                    ("session", "TEXT"),
                    ("id", "TEXT"),
                    ("event", "TEXT"),
                    ("delivered", "INTEGER"),
                    ("acknowledged", "INTEGER"),
                    ("ordinal", "INTEGER"),
                ],
            ),
            (
                "seen",
                vec![
                    ("session", "TEXT"),
                    ("evidence", "TEXT"),
                    ("ordinal", "INTEGER"),
                ],
            ),
            (
                "owners",
                vec![
                    ("session", "TEXT"),
                    ("window", "TEXT"),
                    ("ordinal", "INTEGER"),
                ],
            ),
            ("review_requests_seen", vec![("identity", "TEXT")]),
        ] {
            let actual: Vec<(String, String)> = legacy
                .prepare("SELECT name,type FROM pragma_table_info(?1) ORDER BY cid")
                .unwrap()
                .query_map([table], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(
                actual,
                expected
                    .into_iter()
                    .map(|(name, kind)| (name.to_owned(), kind.to_owned()))
                    .collect::<Vec<_>>()
            );
        }
        assert_eq!(
            legacy
                .pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))
                .unwrap(),
            3
        );
        let notice = journal
            .record(event(TerminalId::new(), "compatible"), false)
            .unwrap()
            .unwrap();
        assert_eq!(
            legacy
                .query_row("SELECT id FROM notices", [], |row| row.get::<_, String>(0))
                .unwrap(),
            notice.id.to_string()
        );
    }

    fn event(session: TerminalId, key: &str) -> Event {
        Event {
            content: None,
            target: crate::notifications::Target::Session(session),
            source_session: Some(session),
            provider: Some(Provider::Codex),
            directory: Some("/project".into()),
            destination: None,
            evidence: Evidence {
                key: key.into(),
                kind: Kind::Succeeded,
            },
        }
    }

    #[test]
    fn run_attention_survives_source_retirement_and_replay_keeps_dismissal() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("attention.sqlite3");
        let session = TerminalId::new();
        let mut journal = Journal::open(&path).unwrap();
        journal.remember_window([session], "owned").unwrap();
        let mut run = event(session, "accepted-run");
        run.target = Target::AgentRun(crate::model::RunId::from_uuid(session.as_uuid()));
        let notice = journal.record(run.clone(), false).unwrap().unwrap();
        journal
            .record(event(session, "provider-turn"), false)
            .unwrap();
        journal.retire(Target::Session(session)).unwrap();
        assert_eq!(journal.list().unwrap(), vec![notice.clone()]);
        assert_eq!(notice.window.as_deref(), Some("owned"));
        journal.acknowledge(notice.id).unwrap();
        drop(journal);
        let mut journal = Journal::open(&path).unwrap();
        assert!(journal.record(run, false).unwrap().is_none());
        let stored = journal.list().unwrap();
        assert_eq!(stored.len(), 1);
        assert!(stored[0].acknowledged);
        assert_eq!(stored[0].event.target(), notice.event.target());
    }

    #[test]
    fn new_run_owner_uses_owner_recency_even_when_attention_is_infrequent() {
        let directory = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(&directory.path().join("attention.sqlite3")).unwrap();
        let session = TerminalId::new();
        seed_owners(&mut journal);
        journal.remember_window([session], "chosen").unwrap();
        let mut run = event(session, "first-attention");
        run.target = Target::AgentRun(crate::model::RunId::new());
        journal.record(run, false).unwrap();
        assert_eq!(journal.list().unwrap()[0].window.as_deref(), Some("chosen"));
    }

    #[test]
    fn review_identity_survives_notice_eviction_restart_and_new_request() {
        use crate::notifications::{Target, review::ReviewRequest};
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("attention.sqlite3");
        let request = ReviewRequest {
            host: "github.com".into(),
            port: None,
            owner: "owner".into(),
            repository: "repo".into(),
            number: 51,
            viewer: "viewer".into(),
            request: "request-one".into(),
        };
        let make = |request: ReviewRequest| Event {
            content: None,
            evidence: Evidence {
                key: request.request.clone(),
                kind: Kind::ReviewRequested,
            },
            target: Target::PullRequest(request),
            source_session: None,
            provider: None,
            directory: None,
            destination: Some(crate::notifications::Destination {
                application: crate::notifications::Application::Ceditor,
                window: "review".into(),
            }),
        };
        let mut journal = Journal::open(&path).unwrap();
        let first = journal
            .record(make(request.clone()), false)
            .unwrap()
            .unwrap();
        journal.acknowledge(first.id).unwrap();
        // Notice payload compaction/removal is independent of this identity.
        journal
            .retire(Target::PullRequest(request.clone()))
            .unwrap();
        drop(journal);
        let mut journal = Journal::open(&path).unwrap();
        // The acknowledgement and both portal identities survived after
        // the notice row was removed and before any desktop withdrawal ran.
        let withdrawals = journal.group_withdrawals_for(&[]).unwrap();
        assert_eq!(
            withdrawals,
            [
                first.id,
                crate::host::notifications::batching::desktop_id(&first.event.target()),
            ]
            .into()
        );
        assert!(
            journal
                .record(make(request.clone()), false)
                .unwrap()
                .is_none()
        );
        let mut renamed = request.clone();
        renamed.repository = "renamed".into();
        assert!(journal.record(make(renamed), false).unwrap().is_none());
        let mut again = request;
        again.request = "request-two".into();
        assert!(journal.record(make(again), false).unwrap().is_some());
    }

    #[test]
    fn version_one_journal_keeps_legacy_attention_and_owner() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("attention.sqlite3");
        let session = TerminalId::new();
        let mut journal = Journal::open(&path).unwrap();
        journal.remember_window([session], "saved").unwrap();
        let notice = journal
            .record(event(session, "old"), true)
            .unwrap()
            .unwrap();
        let legacy = serde_json::json!({"session":session,"provider":Provider::Codex,"directory":"/project","evidence":{"key":"old","kind":"Succeeded"}});
        journal
            .0
            .execute(
                "UPDATE attention_notices SET event = ?1",
                [legacy.to_string()],
            )
            .unwrap();
        journal.0.execute_batch("PRAGMA user_version=1").unwrap();
        drop(journal);
        let mut journal = Journal::open(&path).unwrap();
        assert_eq!(journal.list().unwrap(), vec![notice]);
    }

    #[test]
    fn owner_recency_survives_infrequent_attention() {
        let directory = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(&directory.path().join("attention.sqlite3")).unwrap();
        let session = TerminalId::new();
        seed_owners(&mut journal);
        journal.remember_window([session], "chosen").unwrap();
        journal
            .record(event(session, "first-attention"), false)
            .unwrap();
        journal
            .remember_window([TerminalId::new()], "other")
            .unwrap();
        assert_eq!(journal.list().unwrap()[0].window.as_deref(), Some("chosen"));
    }

    #[test]
    fn newer_journal_schema_is_rejected_without_schema_changes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("attention.sqlite3");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch("PRAGMA user_version=4; CREATE TABLE future(value TEXT);")
            .unwrap();
        drop(connection);
        assert!(matches!(
            Journal::open(&path),
            Err(OpenError::Permanent(message)) if message.contains("newer")
        ));
        let connection = Connection::open(&path).unwrap();
        let version: u32 = connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 4);
        let notices: i32 = connection
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name='notices'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(notices, 0);
    }

    #[test]
    fn focus_suppression_and_owner_identity_survive_reconnect_without_resurrection() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("attention.sqlite3");
        let session = TerminalId::new();
        let mut journal = Journal::open(&path).unwrap();
        journal.remember_window([session], "named").unwrap();
        let notice = journal
            .record(event(session, "turn"), true)
            .unwrap()
            .unwrap();
        assert!(notice.delivered);
        assert_eq!(notice.window.as_deref(), Some("named"));
        drop(journal);
        let mut journal = Journal::open(&path).unwrap();
        assert!(
            journal
                .record(event(session, "turn"), false)
                .unwrap()
                .is_none()
        );
        assert_eq!(journal.list().unwrap(), vec![notice]);
        journal.retire(Target::Session(session)).unwrap();
        assert!(journal.list().unwrap().is_empty());
    }

    #[test]
    fn replay_after_restart_never_resurrects_delivered_or_acknowledged_attention() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("attention.sqlite3");
        let session = TerminalId::new();
        let mut journal = Journal::open(&path).unwrap();
        let notice = journal
            .record(event(session, "first"), false)
            .unwrap()
            .unwrap();
        journal.delivered(notice.id).unwrap();
        journal.acknowledge(notice.id).unwrap();
        drop(journal);
        let mut journal = Journal::open(&path).unwrap();
        assert!(
            journal
                .record(event(session, "first"), false)
                .unwrap()
                .is_none()
        );
        assert!(journal.list().unwrap()[0].acknowledged);
        let next = journal
            .record(event(session, "second"), false)
            .unwrap()
            .unwrap();
        assert_ne!(next.id, notice.id);
        assert!(
            journal
                .record(event(session, "first"), false)
                .unwrap()
                .is_none()
        );
        assert_eq!(journal.list().unwrap(), vec![next]);
        journal.retire(Target::Session(session)).unwrap();
        assert!(journal.list().unwrap().is_empty());
    }

    // Seed through SQLite so the test crosses the real cap with a single
    // production admission, without thousands of synchronous journal writes.
    fn fill_session_notices(journal: &mut Journal, acknowledged: bool) {
        let template = serde_json::to_string(&event(TerminalId::new(), "fixture")).unwrap();
        journal
            .0
            .execute(
                "WITH RECURSIVE rows(n) AS (
                    VALUES(2) UNION ALL SELECT n+1 FROM rows WHERE n < ?1
                 ), fixture AS (
                    SELECT printf('10000000-0000-0000-0000-%012x', n) AS session,
                           printf('20000000-0000-0000-0000-%012x', n) AS id, n
                    FROM rows
                 )
                 INSERT INTO notices(session,id,event,delivered,acknowledged,ordinal)
                 SELECT session, id, json_set(?2,'$.target.Session',session,'$.source_session',session),
                        1, ?3, n
                 FROM fixture",
                params![MAX_SESSIONS, template, acknowledged],
            )
            .unwrap();
        journal
            .0
            .execute(
                "INSERT INTO seen(session,evidence,ordinal)
                 SELECT session, json_extract(event,'$.evidence'), ordinal FROM notices WHERE ordinal > 1",
                [],
            )
            .unwrap();
    }

    #[test]
    fn predecessor_read_uses_the_same_cutoff_across_every_page() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("attention.sqlite3");
        let mut journal = Journal::open(&path).unwrap();
        let first = TerminalId::from_uuid(Uuid::from_u128(1));
        let replaced = TerminalId::from_uuid(Uuid::from_u128(u128::MAX));
        journal
            .record(event(first, "first"), false)
            .unwrap()
            .unwrap();
        fill_session_notices(&mut journal, false);
        journal
            .record(event(TerminalId::new(), "past the projection"), false)
            .unwrap()
            .unwrap();
        journal
            .record(event(replaced, "before the read"), false)
            .unwrap()
            .unwrap();
        let mut reader = Journal::open_reader(&path).unwrap();
        let through = reader.latest_ordinal().unwrap();
        let sessions = reader
            .0
            .prepare("SELECT session FROM attention_notices")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(sessions.len() > MAX_SESSIONS as usize);
        let mut pending = super::super::Pending::default();
        pending.read_predecessors(
            sessions
                .into_iter()
                .map(|session| (session.parse().unwrap(), through)),
        );
        let mut delivery = BTreeMap::new();
        let mut writer = Journal::open(&path).unwrap();
        let mut later = None;
        super::super::apply_predecessor_reads(
            &mut journal,
            &mut pending.predecessor_reads,
            &mut delivery,
            |_, session| {
                assert_ne!(session, replaced);
                if later.is_none() {
                    later = writer
                        .record(event(replaced, "after the read"), false)
                        .unwrap();
                }
            },
        )
        .unwrap();
        let later = later.unwrap();
        assert!(pending.predecessor_reads.is_empty());
        assert_eq!(
            journal
                .0
                .prepare("SELECT id FROM attention_notices WHERE acknowledged = 0")
                .unwrap()
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap(),
            vec![later.id.to_string()]
        );
    }

    #[test]
    fn predecessor_read_preserves_newer_acknowledged_replay_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("attention.sqlite3");
        let mut journal = Journal::open(&path).unwrap();
        let old = TerminalId::new();
        let previous = journal
            .record(event(old, "older unread"), false)
            .unwrap()
            .unwrap();
        fill_session_notices(&mut journal, true);
        let latest = TerminalId::new();
        let latest_notice = journal
            .record(event(latest, "newest"), false)
            .unwrap()
            .unwrap();
        journal.acknowledge(latest_notice.id).unwrap();
        let limit = journal.latest_ordinal().unwrap();
        let ids = journal
            .unread_predecessor_ids(&[(old, limit)].into())
            .unwrap();
        assert_eq!(ids, [(previous.id, old)].into());
        journal.acknowledge_predecessor_ids(&ids).unwrap();
        let evicted: bool = journal
            .0
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM attention_notices WHERE session = ?1)",
                [old.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!evicted);
        let oldest_recent = "10000000-0000-0000-0000-000000000002";
        let replay_retained: bool = journal
            .0
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM attention_evidence WHERE session = ?1)",
                [oldest_recent],
                |row| row.get(0),
            )
            .unwrap();
        assert!(replay_retained);
    }

    #[test]
    fn v3_global_prune_preserves_unread_identity_and_replay_across_rollback() {
        use rusqlite::{Connection, OptionalExtension, params};

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("attention.sqlite3");
        let first_session = TerminalId::new();
        let mut first = event(first_session, "initially outside the projection");
        first.content = Some(crate::notifications::Content {
            conversation: "Private conversation".into(),
            preview: "Private response".into(),
            request: None,
        });
        let first_id = Uuid::new_v4();
        crate::secure_file::prepare_private_sqlite_file(&path).unwrap();
        let legacy = Connection::open(&path).unwrap();
        legacy
            .execute_batch(
                "PRAGMA user_version=3;
                 CREATE TABLE notices (
                    session TEXT PRIMARY KEY, id TEXT NOT NULL, event TEXT NOT NULL,
                    delivered INTEGER NOT NULL, acknowledged INTEGER NOT NULL, ordinal INTEGER NOT NULL
                 );
                 CREATE TABLE seen (
                    session TEXT NOT NULL, evidence TEXT NOT NULL, ordinal INTEGER PRIMARY KEY AUTOINCREMENT,
                    UNIQUE(session, evidence)
                 );",
            )
            .unwrap();
        let serialized = serde_json::to_string(&first).unwrap();
        legacy
            .execute(
                "INSERT INTO notices VALUES (?1, ?2, ?3, 1, 0, 1)",
                params![first_session.to_string(), first_id.to_string(), serialized],
            )
            .unwrap();
        legacy
            .execute(
                "WITH RECURSIVE numbers(n) AS (VALUES(2) UNION ALL SELECT n+1 FROM numbers WHERE n <= ?1)
                 INSERT INTO notices
                 SELECT printf('10000000-0000-0000-0000-%012x', n),
                        printf('20000000-0000-0000-0000-%012x', n),
                        json_set(?2, '$.target.Session', printf('10000000-0000-0000-0000-%012x', n),
                                    '$.source_session', printf('10000000-0000-0000-0000-%012x', n)),
                        1, 0, n
                 FROM numbers",
                params![MAX_SESSIONS, serialized],
            )
            .unwrap();
        legacy
            .execute(
                "INSERT INTO seen SELECT session, json_extract(event, '$.evidence'), ordinal FROM notices",
                [],
            )
            .unwrap();
        drop(legacy);
        let second_session: TerminalId = "10000000-0000-0000-0000-000000000002".parse().unwrap();
        let second_id: Uuid = "20000000-0000-0000-0000-000000000002".parse().unwrap();
        let sessions = [(first_session, i64::MAX), (second_session, i64::MAX)].into();
        let ids = [(first_id, first_session), (second_id, second_session)].into();
        let mut reader = Journal::open_reader(&path).unwrap();
        assert_eq!(reader.unread_predecessor_ids(&sessions).unwrap(), ids);
        drop(reader);
        drop(Journal::open(&path).unwrap());

        // Use a separate connection with only the legacy statements, including
        // the projection trim on the first admission after rolling back.
        let mut legacy = Connection::open(&path).unwrap();
        let tx = legacy.transaction().unwrap();
        let projection = |db: &Connection| {
            db.query_row("SELECT count(*) FROM notices", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
        };
        assert_eq!(projection(&tx), MAX_SESSIONS);
        let recent = event(TerminalId::new(), "written by the rollback daemon");
        let recent_session = recent.target.storage_key();
        let recent_id = Uuid::new_v4();
        let admission = |session: &str, event: &Event| {
            tx.query_row(
                "INSERT INTO seen(session,evidence) VALUES (?1,?2)
                 ON CONFLICT DO NOTHING RETURNING ordinal",
                params![session, serde_json::to_string(&event.evidence).unwrap()],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .unwrap()
        };
        assert_eq!(admission(&first_session.to_string(), &first), None);
        let ordinal = admission(&recent_session, &recent).unwrap();
        assert!(ordinal > MAX_SESSIONS + 1);
        tx.execute(
            "INSERT INTO notices VALUES (?1, ?2, ?3, 0, 0, ?4)",
            params![
                recent_session,
                recent_id.to_string(),
                serde_json::to_string(&recent).unwrap(),
                ordinal
            ],
        )
        .unwrap();
        let evicted: String = tx
            .query_row(
                "SELECT session FROM notices ORDER BY ordinal DESC LIMIT 1 OFFSET ?1",
                [MAX_SESSIONS],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(evicted, second_session.to_string());
        tx.execute("DELETE FROM notices WHERE session=?1", [&evicted])
            .unwrap();
        tx.execute(
            "DELETE FROM seen WHERE session NOT IN (SELECT session FROM notices)",
            [],
        )
        .unwrap();
        assert_eq!(admission(&evicted, &first), None);
        tx.execute(
            "UPDATE notices SET delivered=1, acknowledged=1 WHERE session=?1",
            [&recent_session],
        )
        .unwrap();
        tx.commit().unwrap();
        assert_eq!(projection(&legacy), MAX_SESSIONS);
        assert_eq!(
            legacy
                .query_row(
                    "SELECT count(*) FROM attention_notices WHERE session IN (?1,?2) AND json_type(event, '$.content') = 'object'",
                    params![first_session.to_string(), second_session.to_string()],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            0
        );
        let withdrawals = |id: Uuid| {
            legacy
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM portal_group_withdrawals WHERE id=?1)",
                    [id.to_string()],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap()
        };
        for (id, session) in &ids {
            assert!(withdrawals(*id));
            assert!(withdrawals(super::super::batching::desktop_id_for_key(
                &session.to_string()
            )));
        }
        let retired = "10000000-0000-0000-0000-000000000003";
        legacy
            .execute("DELETE FROM notices WHERE session=?1", [retired])
            .unwrap();
        legacy
            .execute("DELETE FROM seen WHERE session=?1", [retired])
            .unwrap();
        drop(legacy);

        let mut journal = Journal::open(&path).unwrap();
        assert_eq!(journal.unread_predecessor_ids(&sessions).unwrap(), ids);
        assert!(journal.record(first, false).unwrap().is_none());
        assert!(journal.record(recent, false).unwrap().is_none());
        assert_eq!(
            journal
                .0
                .query_row(
                    "SELECT id, acknowledged, delivered FROM attention_notices WHERE session = ?1",
                    [recent_session],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, bool>(1)?,
                            row.get::<_, bool>(2)?,
                        ))
                    },
                )
                .unwrap(),
            (recent_id.to_string(), true, true)
        );
        assert_eq!(
            journal.acknowledge(first_id).unwrap(),
            Some(first_session.to_string())
        );
        let retired_key = event(retired.parse().unwrap(), "initially outside the projection");
        assert!(journal.record(retired_key, false).unwrap().is_some());
        assert_eq!(projection(&Connection::open(&path).unwrap()), MAX_SESSIONS);
        drop(journal);

        // The older retire path must also work after the notice and its
        // evidence have left v3. It deletes the exact retained-turn key.
        let mut legacy = Connection::open(&path).unwrap();
        let tx = legacy.transaction().unwrap();
        let key = second_session.to_string();
        for table in ["notices", "seen", "owners", "retained_attention_turns"] {
            let deleted = tx
                .execute(&format!("DELETE FROM {table} WHERE session=?1"), [&key])
                .unwrap();
            if table == "notices" {
                assert_eq!(deleted, 0);
            }
        }
        tx.commit().unwrap();
        drop(legacy);
        let mut journal = Journal::open(&path).unwrap();
        assert!(
            journal
                .unread_predecessor_ids(&sessions)
                .unwrap()
                .is_empty()
        );
        let replay = event(second_session, "initially outside the projection");
        assert_ne!(
            journal.record(replay, false).unwrap().unwrap().id,
            second_id
        );
    }

    #[test]
    fn unread_session_survives_snapshot_overflow_and_can_be_read_by_exact_id_after_restart() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("attention.sqlite3");
        let session = TerminalId::new();
        let mut original = event(session, "old completion");
        original.content = Some(crate::notifications::Content {
            conversation: "Private conversation".into(),
            preview: "Private response".into(),
            request: None,
        });
        let mut journal = Journal::open(&path).unwrap();
        let old = journal.record(original.clone(), true).unwrap().unwrap();
        fill_session_notices(&mut journal, false);
        let recent = journal
            .record(event(TerminalId::new(), "new completion"), true)
            .unwrap()
            .unwrap();
        drop(journal);

        let mut journal = Journal::open(&path).unwrap();
        let snapshot = journal.list().unwrap();
        assert_eq!(snapshot.len(), MAX_SESSIONS as usize);
        assert_eq!(snapshot[0], recent);
        assert!(snapshot.iter().all(|notice| notice.id != old.id));
        let mut reader = Journal::open_reader(&path).unwrap();
        let through = reader.latest_ordinal().unwrap();
        let sessions: BTreeMap<_, _> = (1..QUERY_BATCH)
            .map(|n| Uuid::from_u128(n as u128).to_string().parse().unwrap())
            .chain([session])
            .map(|session| (session, through))
            .collect();
        assert_eq!(
            reader.unread_predecessor_ids(&sessions).unwrap(),
            [(old.id, session)].into()
        );
        assert!(journal.record(original.clone(), true).unwrap().is_none());

        let through = reader.latest_ordinal().unwrap();
        let page = reader.unread_session_page(0, through - 1).unwrap();
        assert_eq!(page.len(), MAX_SESSIONS as usize);
        assert_eq!(page[0], (1, session, old.id));
        let after = page.last().unwrap().0;
        assert!(
            reader
                .unread_session_page(after, through - 1)
                .unwrap()
                .is_empty()
        );
        let next = reader.unread_session_page(after, through).unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].2, recent.id);

        let mut events = Vec::new();
        reader
            .visit_unread_sessions(&[session], |id, event| events.push((id, event)))
            .unwrap();
        let mut retained = original.clone();
        retained.content = None;
        assert_eq!(events, [(session, retained)]);

        journal.clear_content().unwrap();
        assert_eq!(
            journal.group_withdrawals_for(&[]).unwrap(),
            [
                old.id,
                super::super::batching::desktop_id(&old.event.target)
            ]
            .into()
        );
        assert_eq!(
            journal.acknowledge(old.id).unwrap(),
            Some(session.to_string())
        );
        assert!(reader.unread_predecessor_ids(&sessions).unwrap().is_empty());
        assert!(journal.record(original, true).unwrap().is_none());
    }

    #[test]
    fn unread_session_displaces_read_history_in_snapshot_and_retirement_removes_its_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("attention.sqlite3");
        let session = TerminalId::new();
        let mut journal = Journal::open(&path).unwrap();
        let old = journal
            .record(event(session, "old"), true)
            .unwrap()
            .unwrap();
        fill_session_notices(&mut journal, true);
        for kind in ["first", "second"] {
            let recent = journal
                .record(event(TerminalId::new(), kind), true)
                .unwrap()
                .unwrap();
            journal.acknowledge(recent.id).unwrap();
        }
        let snapshot = journal.list().unwrap();
        assert_eq!(snapshot.len(), MAX_SESSIONS as usize);
        assert_eq!(snapshot.last(), Some(&old));
        let history: i64 = journal
            .0
            .query_row(
                "SELECT count(*) FROM attention_notices WHERE acknowledged = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(history, MAX_SESSIONS);
        let oldest_history = "10000000-0000-0000-0000-000000000002";
        assert_eq!(
            journal
                .0
                .query_row(
                    "SELECT count(*) FROM attention_evidence WHERE session = ?1",
                    [oldest_history],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            0
        );
        assert_eq!(
            journal.acknowledge(old.id).unwrap(),
            Some(session.to_string())
        );
        assert!(
            journal
                .record(event(session, "old"), true)
                .unwrap()
                .is_none()
        );
        let replacement = journal
            .record(event(session, "replacement"), true)
            .unwrap()
            .unwrap();
        journal.retire(Target::Session(session)).unwrap();
        assert!(journal.acknowledge(replacement.id).unwrap().is_none());
        assert_eq!(
            journal
                .0
                .query_row(
                    "SELECT count(*) FROM attention_evidence WHERE session = ?1",
                    [session.to_string()],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            0
        );
    }

    #[test]
    fn ledger_and_session_storage_are_bounded() {
        let directory = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(&directory.path().join("attention.sqlite3")).unwrap();
        let session = TerminalId::new();
        for number in 0..KEYS_PER_SESSION + 5 {
            journal
                .record(event(session, &number.to_string()), true)
                .unwrap();
        }
        let count: i64 = journal
            .0
            .query_row("SELECT count(*) FROM attention_evidence", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, KEYS_PER_SESSION);
        assert_eq!(journal.list().unwrap().len(), 1);
        assert!(journal.list().unwrap()[0].delivered);
    }

    #[test]
    fn automation_lifecycle_replay_keeps_latest_notice_and_actor_retirement_separate() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("automation.sqlite3");
        let id = Uuid::new_v4();
        let make = |sequence, kind| Event {
            target: Target::Automation { id, sequence },
            source_session: None,
            provider: None,
            directory: None,
            destination: None,
            evidence: Evidence {
                key: format!("automation:{id}:lifecycle:{sequence}"),
                kind,
            },
            content: None,
        };
        let old = make(17, Kind::AutomationPaused);
        let current = make(18, Kind::AutomationBlocked);
        let mut journal = Journal::open(&path).unwrap();
        let first = journal.record(old.clone(), false).unwrap().unwrap();
        journal.acknowledge(first.id).unwrap();
        let second = journal.record(current.clone(), false).unwrap().unwrap();
        assert_ne!(first.id, second.id);
        journal
            .retire(Target::Session(TerminalId::from_uuid(id)))
            .unwrap();
        journal
            .retire(Target::AgentRun(crate::model::RunId::from_uuid(id)))
            .unwrap();
        assert_eq!(
            journal.list().unwrap(),
            vec![second.clone()],
            "actor predecessor retirement cannot own automation history"
        );
        journal.acknowledge(first.id).unwrap();
        assert!(!journal.list().unwrap()[0].acknowledged);
        drop(journal);
        let mut reopened = Journal::open(&path).unwrap();
        assert!(
            reopened.record(old, false).unwrap().is_none(),
            "older durable duplicate cannot restore its earlier target or kind"
        );
        assert_eq!(reopened.list().unwrap(), vec![second.clone()]);
        reopened.acknowledge(second.id).unwrap();
        assert!(reopened.record(current, false).unwrap().is_none());
        let final_notice = reopened.list().unwrap().pop().unwrap();
        assert_eq!(final_notice.id, second.id);
        assert!(final_notice.acknowledged);
    }
}
