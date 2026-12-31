//! Candidate records and their timeline share a transaction. The database is
//! independent of the workspace registry so older daemons leave it intact.

use std::{collections::HashMap, io, path::Path, time::Duration};

use rusqlite::{
    Connection, ErrorCode, OptionalExtension, Row, Transaction, TransactionBehavior, params,
    types::Type,
};
use serde::{Serialize, de::DeserializeOwned};
use uuid::Uuid;

use crate::{
    agent_execution::Lineage,
    candidates::{
        AuthorIdentity, Candidate, CandidateId, DiffStat, Event, EventKind, FeedbackDelivery,
        FeedbackReceipt, ListFilter, ListPage, ListState, State, TimelinePage,
    },
    model::{ChannelId, TerminalId},
};

use super::{Reviewer, git::Observation};
use crate::host::model::PragmaOverride;

const SCHEMA_VERSION: u32 = 1;
const OPEN: &str = "json_extract(record, '$.state') = 'Open'";
const QUEUED: &str = "json_type(record, '$.state.Queued') IS NOT NULL";
const ACTIVE: &str =
    "json_extract(record, '$.state') = 'Open' OR json_type(record, '$.state.Queued') IS NOT NULL";
const PROMOTED: &str = "json_type(record, '$.state.Promoted') IS NOT NULL";
const DISCARDED: &str = "json_extract(record, '$.state') = 'Discarded'";

type Result<T> = std::result::Result<T, String>;

pub(super) struct Store(Connection, u64);

#[derive(Debug)]
pub(in crate::host) struct OpenError {
    pub(in crate::host) message: String,
    pub(in crate::host) retryable: bool,
}

impl OpenError {
    pub(super) fn permanent(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
        }
    }

    fn from_io(error: io::Error) -> Self {
        let retryable = !matches!(
            error.kind(),
            io::ErrorKind::PermissionDenied
                | io::ErrorKind::InvalidInput
                | io::ErrorKind::ReadOnlyFilesystem
        );
        Self {
            message: database(error),
            retryable,
        }
    }

    fn from_sqlite(error: rusqlite::Error) -> Self {
        let retryable = matches!(
            error.sqlite_error_code(),
            Some(
                ErrorCode::DatabaseBusy
                    | ErrorCode::DatabaseLocked
                    | ErrorCode::SystemIoFailure
                    | ErrorCode::DiskFull
                    | ErrorCode::CannotOpen
                    | ErrorCode::OutOfMemory
                    | ErrorCode::OperationInterrupted
                    | ErrorCode::FileLockingProtocolFailed
            )
        );
        Self {
            message: database(error),
            retryable,
        }
    }

    fn from_migration(message: String) -> Self {
        let retryable = [
            "database is locked",
            "database table is locked",
            "disk I/O error",
            "database or disk is full",
            "out of memory",
        ]
        .iter()
        .any(|needle| message.contains(needle));
        Self { message, retryable }
    }
}

fn write_tx(db: &mut Connection) -> Result<Transaction<'_>> {
    db.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(database)
}

pub(super) fn commit_change(tx: Transaction<'_>, revision: &mut u64) -> Result<()> {
    tx.commit().map_err(database)?;
    *revision += 1;
    Ok(())
}

pub(super) struct RowMetadata {
    pub(super) author_identity: Option<AuthorIdentity>,
    pub(super) tips: Option<(String, String)>,
    /// A lookup may have found an uncomputable comparison, recorded as None.
    pub(super) diff_checked: bool,
    pub(super) diff_stat: Option<DiffStat>,
}

pub(super) fn database(error: impl std::fmt::Display) -> String {
    format!("Candidate store: {error}")
}

fn decode<T: DeserializeOwned>(row: &Row<'_>, index: usize) -> rusqlite::Result<T> {
    let json: String = row.get(index)?;
    serde_json::from_str(&json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(index, Type::Text, Box::new(error))
    })
}

pub(super) fn encode(value: &impl Serialize) -> Result<String> {
    serde_json::to_string(value).map_err(database)
}

impl Store {
    pub(super) fn open(path: &Path) -> Result<Self> {
        Self::open_detailed(path).map_err(|error| error.message)
    }

    pub(super) fn open_detailed(path: &Path) -> std::result::Result<Self, OpenError> {
        crate::secure_file::prepare_private_sqlite_file(path).map_err(OpenError::from_io)?;
        let mut db = Connection::open(path).map_err(OpenError::from_sqlite)?;
        db.busy_timeout(Duration::from_secs(1))
            .map_err(OpenError::from_sqlite)?;
        // Check before changing journal mode or touching any rows. A downgrade
        // can operate the rest of the daemon with the candidate store closed.
        let version = |db: &Connection| {
            db.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .map_err(OpenError::from_sqlite)
        };
        let newer = || {
            let message = database("this database requires a newer version of cagents");
            OpenError::permanent(message)
        };
        if version(&db)? > SCHEMA_VERSION {
            return Err(newer());
        }
        let mode: String = db
            .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
            .map_err(OpenError::from_sqlite)?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(OpenError::permanent(database(format!(
                "SQLite journal mode is `{mode}`, but WAL is required"
            ))));
        }
        db.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")
            .map_err(OpenError::from_sqlite)?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(OpenError::from_sqlite)?;
        match version(&tx)? {
            0 => {
                tx.execute_batch(
                    "CREATE TABLE candidates (
                        sequence INTEGER PRIMARY KEY,
                        id TEXT NOT NULL UNIQUE,
                        project TEXT NOT NULL,
                        record TEXT NOT NULL,
                        create_key TEXT NOT NULL,
                        channel TEXT UNIQUE,
                        head TEXT,
                        base TEXT
                    );
                    CREATE INDEX candidates_project ON candidates(project, sequence);
                    CREATE TABLE events (
                        sequence INTEGER PRIMARY KEY,
                        candidate TEXT NOT NULL REFERENCES candidates(id),
                        at_ms INTEGER NOT NULL,
                        kind TEXT NOT NULL,
                        commit_oid TEXT,
                        feedback_id TEXT UNIQUE,
                        UNIQUE(candidate, commit_oid)
                    );
                    CREATE INDEX events_candidate ON events(candidate, sequence);",
                )
                .map_err(OpenError::from_sqlite)?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)
                    .map_err(OpenError::from_sqlite)?;
            }
            SCHEMA_VERSION => {}
            _ => return Err(newer()),
        }
        // Index the existing JSON shape. A v1 daemon can still read and write
        // the same records, and SQLite keeps both indexes current for it.
        tx.execute_batch(&format!(
            "CREATE INDEX IF NOT EXISTS candidates_active
                 ON candidates(sequence) WHERE {ACTIVE};
             CREATE INDEX IF NOT EXISTS candidates_active_project
                 ON candidates(project, sequence) WHERE {ACTIVE};"
        ))
        .map_err(OpenError::from_sqlite)?;
        // These additions are independent of the v1 layout. Older daemons
        // can still read and edit records. Author identity lives outside the
        // record JSON so an older writer cannot erase fields it cannot decode.
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS candidate_author_identity (
                 candidate TEXT PRIMARY KEY REFERENCES candidates(id),
                 identity TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS candidate_diff_stats (
                 candidate TEXT PRIMARY KEY REFERENCES candidates(id),
                 head TEXT,
                 base TEXT,
                 stat TEXT NOT NULL
             );
             -- The feedback an agent sent. Any other is the person's.
             CREATE TABLE IF NOT EXISTS candidate_feedback_agents (
                 event INTEGER PRIMARY KEY REFERENCES events(sequence),
                 lineage TEXT NOT NULL,
                 session TEXT NOT NULL
             );",
        )
        .map_err(OpenError::from_sqlite)?;
        reopen_queued(&tx).map_err(OpenError::from_migration)?;
        super::item_store::migrate(&tx).map_err(OpenError::from_migration)?;
        tx.commit().map_err(OpenError::from_sqlite)?;
        Ok(Self(db, 0))
    }

    pub(super) fn revision(&self) -> u64 {
        self.1
    }

    pub(super) fn begin_tx(&mut self) -> Result<(Transaction<'_>, &mut u64)> {
        let tx = write_tx(&mut self.0)?;
        Ok((tx, &mut self.1))
    }

    pub(super) fn connection(&self) -> &Connection {
        &self.0
    }

    pub(super) fn invalidate(&mut self) {
        self.1 += 1;
    }

    pub(super) fn author_lineages(&self) -> Result<std::collections::BTreeSet<String>> {
        self.0
            .prepare(
                "SELECT DISTINCT json_extract(record, '$.author.lineage') FROM candidates
             WHERE json_extract(record, '$.author.lineage') IS NOT NULL",
            )
            .map_err(database)?
            .query_map([], |row| row.get(0))
            .map_err(database)?
            .collect::<rusqlite::Result<_>>()
            .map_err(database)
    }

    pub(super) fn candidate(&self, id: CandidateId) -> Result<Candidate> {
        candidate(&self.0, id)
    }

    pub(super) fn created(&self, id: CandidateId, key: &str) -> Result<Option<Candidate>> {
        created(&self.0, id, key)
    }

    pub(super) fn create(&mut self, candidate: Candidate, key: &str) -> Result<Candidate> {
        let tx = write_tx(&mut self.0)?;
        if let Some(existing) = created(&tx, candidate.id, key)? {
            return Ok(existing);
        }
        tx.execute(
            "INSERT INTO candidates(id, project, record, create_key) VALUES (?1, ?2, ?3, ?4)",
            params![
                candidate.id.to_string(),
                candidate
                    .project
                    .to_str()
                    .ok_or("The project path must be UTF-8")?,
                encode(&candidate)?,
                key
            ],
        )
        .map_err(database)?;
        if let Some(identity) = candidate
            .author
            .as_ref()
            .and_then(|author| author.identity.as_ref())
        {
            tx.execute(
                "INSERT INTO candidate_author_identity(candidate, identity) VALUES (?1, ?2)",
                params![candidate.id.to_string(), encode(identity)?],
            )
            .map_err(database)?;
        }
        event(&tx, &candidate, &EventKind::Created, None, None)?;
        if let Some(author) = &candidate.author {
            event(
                &tx,
                &candidate,
                &EventKind::SessionLinked {
                    agent: None,
                    session: Some(author.session),
                    status: crate::candidates::SessionStatus::Running,
                },
                None,
                None,
            )?;
        }
        commit_change(tx, &mut self.1)?;
        Ok(candidate)
    }

    pub(super) fn list(
        &self,
        project: Option<&Path>,
        before: Option<i64>,
        limit: usize,
    ) -> Result<ListPage> {
        self.list_filtered(
            &ListFilter {
                project: project.map(Path::to_owned),
                ..ListFilter::default()
            },
            before,
            limit,
            &[],
        )
    }

    pub(super) fn list_filtered(
        &self,
        filter: &ListFilter,
        before: Option<i64>,
        limit: usize,
        pull_request_worktrees: &[(std::path::PathBuf, std::path::PathBuf, String)],
    ) -> Result<ListPage> {
        let project = filter
            .project
            .as_ref()
            .map(|path| path.to_str().ok_or("The project path must be UTF-8"))
            .transpose()?;
        let mut sql =
            String::from("SELECT sequence, id, record FROM candidates WHERE sequence < :before");
        let mut bindings: Vec<(&str, &dyn rusqlite::ToSql)> = Vec::new();
        let before = before.unwrap_or(i64::MAX);
        bindings.push((":before", &before as &dyn rusqlite::ToSql));
        if let Some(project) = &project {
            sql.push_str(" AND project = :project");
            bindings.push((":project", project));
        }
        match filter.state {
            Some(ListState::Active) => sql.push_str(&format!(" AND ({ACTIVE})")),
            Some(ListState::Closed) => sql.push_str(&format!(" AND NOT ({ACTIVE})")),
            Some(ListState::Open) => sql.push_str(&format!(" AND ({OPEN})")),
            Some(ListState::Queued) => sql.push_str(&format!(" AND ({QUEUED})")),
            Some(ListState::Promoted) => sql.push_str(&format!(" AND ({PROMOTED})")),
            Some(ListState::Discarded) => sql.push_str(&format!(" AND ({DISCARDED})")),
            None => {}
        }
        let worktrees;
        if let Some(has_pr) = filter.has_pull_request {
            worktrees = encode(&pull_request_worktrees)?;
            bindings.push((":pr_worktrees", &worktrees));
            sql.push_str(if has_pr { " AND (" } else { " AND NOT (" });
            sql.push_str(&format!("{PROMOTED} OR
                (project, json_extract(record,'$.worktree'), json_extract(record,'$.branch')) IN (
                    SELECT json_extract(value,'$[0]'), json_extract(value,'$[1]'), json_extract(value,'$[2]')
                    FROM json_each(:pr_worktrees)
                ))"));
        }
        sql.push_str(" ORDER BY sequence DESC");
        let mut statement = self.0.prepare_cached(&sql).map_err(database)?;
        let raw = statement
            .query_map(bindings.as_slice(), |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(database)?;
        let mut rows = Vec::new();
        for row in raw {
            let (sequence, id, record) = row.map_err(database)?;
            if let Some(candidate) = crate::host::model::records::readable(
                "candidates",
                &id,
                serde_json::from_str::<Candidate>(&record),
            ) {
                rows.push((sequence, candidate));
                if rows.len() > limit {
                    break;
                }
            }
        }
        let earlier = earlier(&mut rows, limit, |(cursor, _)| *cursor);
        Ok(ListPage {
            candidates: rows.into_iter().map(|(_, record)| record).collect(),
            earlier,
        })
    }

    pub(super) fn active(&self) -> Result<Vec<Candidate>> {
        let mut statement = self
            .0
            .prepare_cached(&format!("SELECT id, record FROM candidates WHERE {ACTIVE}"))
            .map_err(database)?;
        let raw = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(database)?;
        let mut candidates = Vec::new();
        for row in raw {
            let (id, record) = row.map_err(database)?;
            if let Some(candidate) = crate::host::model::records::readable(
                "candidates",
                &id,
                serde_json::from_str::<Candidate>(&record),
            ) {
                candidates.push(candidate);
            }
        }
        Ok(candidates)
    }

    pub(super) fn timeline(
        &self,
        id: CandidateId,
        before: Option<i64>,
        limit: usize,
    ) -> Result<TimelinePage> {
        let candidate = self.candidate(id)?;
        let mut statement = self
            .0
            .prepare_cached(
                "SELECT sequence, at_ms, kind FROM events
                 WHERE candidate=?1 AND sequence < ?2 ORDER BY sequence DESC",
            )
            .map_err(database)?;
        let raw = statement
            .query_map(params![id.to_string(), before.unwrap_or(i64::MAX)], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, u64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(database)?;
        let mut events = Vec::new();
        for row in raw {
            let (sequence, at_ms, kind) = row.map_err(database)?;
            if let Some(kind) = crate::host::model::records::readable(
                "candidate_events",
                &sequence.to_string(),
                serde_json::from_str::<EventKind>(&kind),
            ) {
                events.push(Event {
                    sequence,
                    at_ms,
                    kind,
                });
                if events.len() > limit {
                    break;
                }
            }
        }
        let earlier = earlier(&mut events, limit, |event| event.sequence);
        events.reverse();
        Ok(TimelinePage {
            events,
            earlier,
            through_ms: before.is_none().then_some(candidate.updated_ms),
        })
    }

    /// Apply a record change and append its events together. Only new activity
    /// advances the timestamp used by the last-viewed indicator.
    pub(super) fn edit(
        &mut self,
        id: CandidateId,
        edit: impl FnOnce(&mut Candidate) -> Result<Vec<EventKind>>,
    ) -> Result<Candidate> {
        let tx = write_tx(&mut self.0)?;
        let mut candidate = candidate(&tx, id)?;
        let original = candidate.clone();
        let events = edit(&mut candidate)?;
        if events.is_empty() && candidate == original {
            return Ok(candidate);
        }
        if !events.is_empty() {
            touch(&mut candidate);
            for kind in &events {
                event(&tx, &candidate, kind, None, None)?;
            }
        }
        save(&tx, &candidate)?;
        commit_change(tx, &mut self.1)?;
        Ok(candidate)
    }

    pub(super) fn row_metadata(
        &self,
        ids: impl Iterator<Item = CandidateId>,
    ) -> Result<HashMap<CandidateId, RowMetadata>> {
        let ids = encode(&ids.collect::<Vec<_>>())?;
        let mut statement = self
            .0
            .prepare_cached(
                "SELECT c.id, a.identity, c.head, c.base, d.stat
                 FROM json_each(?1) i JOIN candidates c ON c.id = i.value
                 LEFT JOIN candidate_author_identity a ON a.candidate = c.id
                 LEFT JOIN candidate_diff_stats d
                    ON d.candidate = c.id AND d.head IS c.head AND d.base IS c.base",
            )
            .map_err(database)?;
        statement
            .query_map([ids], |row| {
                let id: String = row.get(0)?;
                let decode_error = |index, error: Box<dyn std::error::Error + Send + Sync>| {
                    rusqlite::Error::FromSqlConversionFailure(index, Type::Text, error)
                };
                let id = id
                    .parse()
                    .map_err(|error| decode_error(0, Box::new(error)))?;
                let identity: Option<String> = row.get(1)?;
                let stat: Option<String> = row.get(4)?;
                Ok((
                    id,
                    RowMetadata {
                        author_identity: identity
                            .map(|json| serde_json::from_str(&json))
                            .transpose()
                            .map_err(|error| decode_error(1, Box::new(error)))?,
                        tips: Option::zip(row.get(2)?, row.get(3)?),
                        diff_checked: stat.is_some(),
                        diff_stat: stat
                            .map(|json| serde_json::from_str(&json))
                            .transpose()
                            .map_err(|error| decode_error(4, Box::new(error)))?
                            .flatten(),
                    },
                ))
            })
            .map_err(database)?
            .collect::<rusqlite::Result<_>>()
            .map_err(database)
    }

    #[cfg(test)]
    pub(super) fn branch_tips(&self, id: CandidateId) -> Result<Option<(String, String)>> {
        branch_tips(&self.0, id)
    }

    pub(super) fn observe(
        &mut self,
        id: CandidateId,
        previous: Option<&(String, String)>,
        observed: Observation,
    ) -> Result<bool> {
        // When no timeline commit events are being recorded, this write only
        // refreshes cached branch tips and/or diff stats, both of which are
        // reconstructible from Git. Commits stay under WAL synchronous=FULL.
        let normal_sync = observed.commits.is_empty();
        let revision = &mut self.1;
        let run = |db: &mut Connection| {
            let tx = write_tx(db)?;
            if branch_tips(&tx, id)?.as_ref() != previous {
                return Ok(false);
            }
            let mut candidate = candidate(&tx, id)?;
            touch(&mut candidate);
            let mut changed = false;
            for oid in observed.commits {
                let kind = EventKind::Commit { oid: oid.clone() };
                changed |= event(&tx, &candidate, &kind, Some(&oid), None)?.is_some();
            }
            if changed {
                save(&tx, &candidate)?;
            }
            let tips = (observed.head, observed.base);
            if previous != Some(&tips) {
                changed = true;
                tx.execute(
                    "UPDATE candidates SET head=?2, base=?3 WHERE id=?1",
                    params![id.to_string(), tips.0, tips.1],
                )
                .map_err(database)?;
            }
            // Active comparisons are retried at the next observation if Git
            // timed out or an object was temporarily unavailable.
            if let Some(stat) = observed.diff_stat {
                changed |= write_diff_stat(&tx, id, Some(&tips), Some(stat))?;
            }
            if changed {
                commit_change(tx, revision)?;
            }
            Ok(changed)
        };
        if normal_sync {
            let mut db =
                PragmaOverride::set(&mut self.0, "synchronous", "NORMAL").map_err(database)?;
            let result = run(&mut db);
            let restored = db.restore().map_err(database);
            result.and_then(|changed| restored.map(|()| changed))
        } else {
            run(&mut self.0)
        }
    }

    pub(super) fn cache_diff_stat(
        &mut self,
        id: CandidateId,
        tips: Option<&(String, String)>,
        stat: Option<DiffStat>,
    ) -> Result<bool> {
        let mut db = PragmaOverride::set(&mut self.0, "synchronous", "NORMAL").map_err(database)?;
        let revision = &mut self.1;
        let result = (|| {
            let tx = write_tx(&mut db)?;
            if branch_tips(&tx, id)?.as_ref() != tips {
                return Ok(false);
            }
            let changed = write_diff_stat(&tx, id, tips, stat)?;
            if changed {
                commit_change(tx, revision)?;
            }
            Ok(changed)
        })();
        let restored = db.restore().map_err(database);
        result.and_then(|changed| restored.map(|()| changed))
    }

    pub(super) fn by_channel(&self, channel: ChannelId) -> Result<Option<Candidate>> {
        self.0
            .query_row(
                "SELECT record FROM candidates WHERE channel=?1",
                [channel.to_string()],
                |row| decode(row, 0),
            )
            .optional()
            .map_err(database)
    }

    pub(super) fn reserve_channel(&mut self, id: CandidateId, channel: ChannelId) -> Result<()> {
        let tx = write_tx(&mut self.0)?;
        let mut candidate = candidate(&tx, id)?;
        candidate.channel = Some(channel);
        let record = crate::host::model::records::over_stored(
            &tx,
            "SELECT record FROM candidates WHERE id=?1",
            id,
            &candidate,
        )?;
        tx.execute(
            "UPDATE candidates SET channel=?2, record=?3 WHERE id=?1",
            params![id.to_string(), channel.to_string(), record],
        )
        .map_err(database)?;
        commit_change(tx, &mut self.1)
    }

    pub(super) fn pending_feedback(&self) -> Result<Vec<(String, i64)>> {
        self.0
            .prepare(
                "SELECT candidate, sequence FROM events WHERE feedback_id IS NOT NULL
                 AND json_extract(kind, '$.Feedback.delivery') = 'Pending'",
            )
            .map_err(database)?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(database)?
            .collect::<rusqlite::Result<_>>()
            .map_err(database)
    }

    pub(super) fn feedback_event(&self, sequence: i64) -> Result<Event> {
        self.0
            .query_row(
                "SELECT sequence, at_ms, kind FROM events WHERE sequence=?1",
                [sequence],
                read_event,
            )
            .map_err(database)
    }

    /// The agent that sent the feedback of the event `sequence`, or `None`
    /// where the person did.
    pub(super) fn feedback_agent(&self, sequence: i64) -> Result<Option<Reviewer>> {
        feedback_agent(&self.0, sequence)
    }

    /// The agents that sent feedback among `events`, by its event.
    pub(super) fn feedback_agents(&self, events: &[Event]) -> Result<HashMap<i64, Reviewer>> {
        let mut agents = HashMap::new();
        for event in events {
            if matches!(event.kind, EventKind::Feedback { .. })
                && let Some(agent) = self.feedback_agent(event.sequence)?
            {
                agents.insert(event.sequence, agent);
            }
        }
        Ok(agents)
    }

    pub(super) fn has_feedback(&self, feedback_id: Uuid) -> Result<bool> {
        self.0
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM events WHERE feedback_id=?1)",
                [feedback_id.to_string()],
                |row| row.get(0),
            )
            .map_err(database)
    }

    /// Records feedback before it is handed over, `by` an agent or the person.
    /// The same again finds the first.
    pub(super) fn begin_feedback(
        &mut self,
        id: CandidateId,
        feedback_id: Uuid,
        kind: EventKind,
        by: Option<Reviewer>,
    ) -> Result<Event> {
        let tx = write_tx(&mut self.0)?;
        let mut candidate = candidate(&tx, id)?;
        let existing = tx
            .query_row(
                "SELECT candidate, sequence, at_ms, kind FROM events WHERE feedback_id=?1",
                [feedback_id.to_string()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        Event {
                            sequence: row.get(1)?,
                            at_ms: row.get(2)?,
                            kind: decode(row, 3)?,
                        },
                    ))
                },
            )
            .optional()
            .map_err(database)?;
        if let Some((owner, existing)) = existing {
            let mut comparable = existing.kind.clone();
            if let EventKind::Feedback { delivery, .. } = &mut comparable {
                *delivery = FeedbackDelivery::Pending;
            }
            let sender = feedback_agent(&tx, existing.sequence)?;
            return if owner == id.to_string()
                && comparable == kind
                && sender.map(|agent| agent.lineage) == by.map(|agent| agent.lineage)
            {
                Ok(existing)
            } else {
                Err("That feedback ID already names different feedback".into())
            };
        }
        if by.is_some() {
            touch(&mut candidate);
        } else {
            touch_seen(&mut candidate);
        }
        let sequence = event(&tx, &candidate, &kind, None, Some(feedback_id))?
            .ok_or("The feedback event was not recorded")?;
        if let Some(agent) = by {
            tx.execute(
                "INSERT INTO candidate_feedback_agents(event, lineage, session)
                 VALUES (?1, ?2, ?3)",
                params![
                    sequence,
                    agent.lineage.to_string(),
                    agent.session.to_string()
                ],
            )
            .map_err(database)?;
        }
        save(&tx, &candidate)?;
        commit_change(tx, &mut self.1)?;
        Ok(Event {
            sequence,
            at_ms: candidate.updated_ms,
            kind,
        })
    }

    pub(super) fn finish_feedback(
        &mut self,
        id: CandidateId,
        mut written: Event,
        delivery: FeedbackDelivery,
    ) -> Result<FeedbackReceipt> {
        let tx = write_tx(&mut self.0)?;
        let mut candidate = candidate(&tx, id)?;
        let EventKind::Feedback {
            delivery: previous, ..
        } = &mut written.kind
        else {
            return Err("The saved event is not feedback".into());
        };
        if *previous != delivery {
            *previous = delivery.clone();
            // Feedback that didn't arrive is news to whoever sent it, and an
            // agent's is news to the person.
            if matches!(
                delivery,
                FeedbackDelivery::Failed(_) | FeedbackDelivery::FailedToStart { .. }
            ) || feedback_agent(&tx, written.sequence)?.is_some()
            {
                touch(&mut candidate);
            } else {
                touch_seen(&mut candidate);
            }
            let kind = crate::host::model::records::over_stored(
                &tx,
                "SELECT kind FROM events WHERE sequence=?1",
                written.sequence,
                &written.kind,
            )?;
            tx.execute(
                "UPDATE events SET kind=?2 WHERE sequence=?1",
                params![written.sequence, kind],
            )
            .map_err(database)?;
            use crate::candidates::SessionStatus;
            let link = match &delivery {
                FeedbackDelivery::Started { agent, session } => {
                    Some((*agent, *session, SessionStatus::Pending))
                }
                FeedbackDelivery::FailedToStart { agent, .. } => {
                    Some((*agent, None, SessionStatus::Ended))
                }
                _ => None,
            };
            if let Some((agent, session, status)) = link {
                event(
                    &tx,
                    &candidate,
                    &EventKind::SessionLinked {
                        agent: Some(agent),
                        session,
                        status,
                    },
                    None,
                    None,
                )?;
            }
            save(&tx, &candidate)?;
            commit_change(tx, &mut self.1)?;
        }
        Ok(FeedbackReceipt {
            event: written,
            delivery,
        })
    }
}

fn earlier<T>(rows: &mut Vec<T>, limit: usize, cursor: impl FnOnce(&T) -> i64) -> Option<i64> {
    if rows.len() <= limit {
        return None;
    }
    rows.pop();
    rows.last().map(cursor)
}

fn write_diff_stat(
    db: &Connection,
    id: CandidateId,
    tips: Option<&(String, String)>,
    stat: Option<DiffStat>,
) -> Result<bool> {
    let (head, base) = tips.map_or((None, None), |(head, base)| (Some(head), Some(base)));
    db.execute(
        "INSERT INTO candidate_diff_stats(candidate, head, base, stat) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(candidate) DO UPDATE SET head=excluded.head, base=excluded.base, stat=excluded.stat
         WHERE head IS NOT excluded.head OR base IS NOT excluded.base OR stat IS NOT excluded.stat",
        params![id.to_string(), head, base, encode(&stat)?],
    )
    .map(|updated| updated > 0)
    .map_err(database)
}

/// The agent that sent the feedback, or `None` for the person. One whose
/// damaged IDs can't be read stays an agent nobody knows, so that it neither
/// hides the timeline nor reads as the person's.
fn feedback_agent(db: &Connection, sequence: i64) -> Result<Option<Reviewer>> {
    let id = |id: String| {
        id.parse()
            .unwrap_or_else(|_| TerminalId::from_uuid(Uuid::nil()))
    };
    let agent = db
        .prepare_cached("SELECT lineage, session FROM candidate_feedback_agents WHERE event=?1")
        .map_err(database)?
        .query_row([sequence], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .optional()
        .map_err(database)?;
    Ok(agent.map(|(lineage, session)| Reviewer {
        lineage: Lineage(id(lineage)),
        session: id(session),
    }))
}

fn read_event(row: &Row<'_>) -> rusqlite::Result<Event> {
    Ok(Event {
        sequence: row.get(0)?,
        at_ms: row.get(1)?,
        kind: decode(row, 2)?,
    })
}

/// Opens every candidate that was queued for an agent to steward, which nothing
/// does any more, and drops what the queue kept of them. An older daemon can
/// have queued more since this last ran. Its history says so now, while the
/// candidate keeps when it last changed: its work is as old as it was, so it
/// neither moves up the list nor reads as unseen.
fn reopen_queued(tx: &Transaction<'_>) -> Result<()> {
    let queued = {
        let mut statement = tx
            .prepare(&format!("SELECT id, record FROM candidates WHERE {QUEUED}"))
            .map_err(database)?;
        let raw = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(database)?;
        let mut rows = Vec::new();
        for row in raw {
            let (id, record) = row.map_err(database)?;
            if let Some(candidate) = crate::host::model::records::readable(
                "candidates",
                &id,
                serde_json::from_str::<Candidate>(&record),
            ) {
                rows.push(candidate);
            }
        }
        rows
    };
    for mut candidate in queued {
        let State::Queued { attempt, .. } = candidate.state else {
            continue;
        };
        candidate.state = State::Open;
        save(tx, &candidate)?;
        touch(&mut candidate);
        for kind in [
            EventKind::StewardingFinished {
                attempt,
                detail: Some("the queue was removed before an agent took it".into()),
            },
            EventKind::StateChanged(State::Open),
        ] {
            event(tx, &candidate, &kind, None, None)?;
        }
    }
    tx.execute_batch("DROP TABLE IF EXISTS candidate_steward_attempts;")
        .map_err(database)
}

fn created(db: &Connection, id: CandidateId, key: &str) -> Result<Option<Candidate>> {
    db.query_row(
        "SELECT record, create_key FROM candidates WHERE id=?1",
        [id.to_string()],
        |row| Ok((decode(row, 0)?, row.get::<_, String>(1)?)),
    )
    .optional()
    .map_err(database)?
    .map(|(candidate, saved)| {
        if key == saved {
            Ok(candidate)
        } else {
            Err("That candidate ID already names different work".into())
        }
    })
    .transpose()
}

fn branch_tips(db: &Connection, id: CandidateId) -> Result<Option<(String, String)>> {
    db.query_row(
        "SELECT head, base FROM candidates WHERE id=?1",
        [id.to_string()],
        |row| Ok(Option::zip(row.get(0)?, row.get(1)?)),
    )
    .map_err(database)
}

fn candidate(db: &Connection, id: CandidateId) -> Result<Candidate> {
    db.query_row(
        "SELECT record FROM candidates WHERE id=?1",
        [id.to_string()],
        |row| decode(row, 0),
    )
    .optional()
    .map_err(database)?
    .ok_or_else(|| format!("Candidate {id} was not found"))
}

fn save(tx: &Transaction<'_>, candidate: &Candidate) -> Result<()> {
    let record = crate::host::model::records::over_stored(
        tx,
        "SELECT record FROM candidates WHERE id=?1",
        candidate.id,
        candidate,
    )?;
    tx.execute(
        "UPDATE candidates SET record=?2 WHERE id=?1",
        params![candidate.id.to_string(), record],
    )
    .map_err(database)?;
    Ok(())
}

fn touch(candidate: &mut Candidate) {
    candidate.updated_ms = crate::chat::now_ms()
        .unwrap_or_default()
        .max(candidate.updated_ms.saturating_add(1));
}

/// As [`touch`], for the person's own feedback: it leaves the candidate seen,
/// unless something they haven't looked at came before it.
fn touch_seen(candidate: &mut Candidate) {
    let seen = candidate
        .last_viewed_ms
        .is_some_and(|viewed| viewed >= candidate.updated_ms);
    touch(candidate);
    if seen {
        candidate.last_viewed_ms = Some(candidate.updated_ms);
    }
}

fn event(
    tx: &Transaction<'_>,
    candidate: &Candidate,
    kind: &EventKind,
    oid: Option<&str>,
    feedback: Option<Uuid>,
) -> Result<Option<i64>> {
    let inserted = tx
        .prepare_cached(
            "INSERT INTO events(candidate, at_ms, kind, commit_oid, feedback_id)
             VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(candidate, commit_oid) DO NOTHING",
        )
        .map_err(database)?
        .execute(params![
            candidate.id.to_string(),
            candidate.updated_ms,
            encode(kind)?,
            oid,
            feedback.map(|id| id.to_string())
        ])
        .map_err(database)?;
    Ok((inserted > 0).then(|| tx.last_insert_rowid()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_candidate(id: CandidateId) -> Candidate {
        Candidate {
            id,
            title: "Initial".into(),
            description: "before".into(),
            project: "/repo/.git".into(),
            worktree: "/repo".into(),
            branch: "work".into(),
            base_branch: "main".into(),
            author: None,
            created_ms: 1,
            updated_ms: 1,
            state: State::Open,
            channel: None,
            last_viewed_ms: None,
            worktree_gone: false,
            session_ended: false,
        }
    }

    #[test]
    fn open_enables_wal_synchronous_full_and_foreign_keys_and_spares_newer_schema() {
        let temp = tempfile::Builder::new()
            .prefix("cagents-candidate-store-")
            .tempdir_in("/var/tmp")
            .unwrap();
        let path = temp.path().join("candidates.sqlite3");
        let store = Store::open_detailed(&path).unwrap();
        let mode: String = store
            .connection()
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        let sync: i64 = store
            .connection()
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .unwrap();
        let foreign_keys: i64 = store
            .connection()
            .pragma_query_value(None, "foreign_keys", |row| row.get(0))
            .unwrap();
        assert!(mode.eq_ignore_ascii_case("wal"), "journal_mode={mode}");
        assert_eq!(sync, 2, "expected PRAGMA synchronous = FULL (2)");
        assert_eq!(foreign_keys, 1, "expected PRAGMA foreign_keys = ON (1)");
        assert!(
            store
                .connection()
                .execute(
                    "INSERT INTO events(candidate, at_ms, kind) VALUES (?1, 1, '{}')",
                    [Uuid::new_v4().to_string()],
                )
                .is_err(),
            "foreign_keys=ON must reject events referencing a missing candidate"
        );
        drop(store);

        let newer = temp.path().join("newer.sqlite3");
        let db = Connection::open(&newer).unwrap();
        let delete_mode: String = db
            .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
            .unwrap();
        assert!(delete_mode.eq_ignore_ascii_case("delete"));
        db.execute_batch(
            "PRAGMA user_version=19;
             CREATE TABLE future(data TEXT);
             INSERT INTO future VALUES ('keep');",
        )
        .unwrap();
        let error = Store::open_detailed(&newer).err().unwrap();
        assert!(!error.retryable, "{error:?}");
        assert!(error.message.contains("newer version"), "{error:?}");
        let mode_after: String = db
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert!(
            mode_after.eq_ignore_ascii_case("delete"),
            "newer-schema DB must not have its journal_mode altered"
        );
    }

    #[test]
    fn open_classifies_locked_database_as_retryable() {
        let temp = tempfile::Builder::new()
            .prefix("cagents-candidate-open-busy-")
            .tempdir_in("/var/tmp")
            .unwrap();
        let path = temp.path().join("candidates.sqlite3");
        drop(Store::open(&path).unwrap());

        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();
        let error = Store::open_detailed(&path).err().unwrap();
        assert!(error.retryable, "{error:?}");
        blocker.execute_batch("ROLLBACK;").unwrap();
        assert!(Store::open_detailed(&path).is_ok());
    }

    #[test]
    fn write_transactions_wait_instead_of_failing_busy_snapshot_under_concurrent_writer() {
        let temp = tempfile::Builder::new()
            .prefix("cagents-candidate-immediate-")
            .tempdir_in("/var/tmp")
            .unwrap();
        let path = temp.path().join("candidates.sqlite3");
        let mut store = Store::open(&path).unwrap();
        let id = Uuid::new_v4();
        let initial = sample_candidate(id);
        store.create(initial.clone(), "initial").unwrap();

        let mut updated_by_other = initial;
        updated_by_other.description = "from other".into();
        let updated_json = encode(&updated_by_other).unwrap();

        let (locked_tx, locked_rx) = std::sync::mpsc::sync_channel(1);
        std::thread::scope(|scope| {
            let writer_path = &path;
            let writer_json = &updated_json;
            scope.spawn(move || {
                let other = Connection::open(writer_path).unwrap();
                other.execute_batch("BEGIN IMMEDIATE;").unwrap();
                other
                    .execute(
                        "UPDATE candidates SET record=?2 WHERE id=?1",
                        params![id.to_string(), writer_json],
                    )
                    .unwrap();
                locked_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(150));
                other.execute_batch("COMMIT;").unwrap();
            });
            locked_rx.recv().unwrap();
            let edited = store
                .edit(id, |candidate| {
                    candidate.title = "from store".into();
                    Ok(vec![EventKind::Edited])
                })
                .unwrap();
            assert_eq!(edited.title, "from store");
            assert_eq!(edited.description, "from other");
        });
    }

    #[test]
    fn reconstructible_candidate_caches_use_normal_sync_and_restore_full() {
        let temp = tempfile::Builder::new()
            .prefix("cagents-candidate-sync-")
            .tempdir_in("/var/tmp")
            .unwrap();
        let path = temp.path().join("candidates.sqlite3");
        let mut store = Store::open(&path).unwrap();
        let id = Uuid::new_v4();

        let sync_level = |store: &Store| -> i64 {
            store
                .connection()
                .pragma_query_value(None, "synchronous", |row| row.get(0))
                .unwrap()
        };

        // Durable creation stays FULL.
        let before = crate::host::model::normal_sync_overrides();
        store.create(sample_candidate(id), "initial").unwrap();
        assert_eq!(crate::host::model::normal_sync_overrides(), before);
        assert_eq!(sync_level(&store), 2);

        // Tip-only observation (no timeline commits) uses NORMAL and restores FULL.
        let before = crate::host::model::normal_sync_overrides();
        let changed = store
            .observe(
                id,
                None,
                Observation {
                    head: "head-1".into(),
                    base: "base-1".into(),
                    commits: Vec::new(),
                    diff_stat: Some(DiffStat {
                        files: 2,
                        additions: 10,
                        deletions: 3,
                    }),
                },
            )
            .unwrap();
        assert!(changed);
        assert_eq!(crate::host::model::normal_sync_overrides(), before + 1);
        assert_eq!(sync_level(&store), 2);

        // Diff-stat caching uses NORMAL and restores FULL.
        let tips = ("head-1".to_owned(), "base-1".to_owned());
        let before = crate::host::model::normal_sync_overrides();
        let changed = store
            .cache_diff_stat(
                id,
                Some(&tips),
                Some(DiffStat {
                    files: 3,
                    additions: 12,
                    deletions: 4,
                }),
            )
            .unwrap();
        assert!(changed);
        assert_eq!(crate::host::model::normal_sync_overrides(), before + 1);
        assert_eq!(sync_level(&store), 2);

        // Observation recording a timeline commit stays strictly FULL.
        let before = crate::host::model::normal_sync_overrides();
        let changed = store
            .observe(
                id,
                Some(&tips),
                Observation {
                    head: "head-2".into(),
                    base: "base-1".into(),
                    commits: vec!["commit-2".into()],
                    diff_stat: None,
                },
            )
            .unwrap();
        assert!(changed);
        assert_eq!(crate::host::model::normal_sync_overrides(), before);
        assert_eq!(sync_level(&store), 2);

        // Durable edits stay strictly FULL.
        let before = crate::host::model::normal_sync_overrides();
        store
            .edit(id, |candidate| {
                candidate.title = "updated".into();
                Ok(vec![EventKind::Edited])
            })
            .unwrap();
        assert_eq!(crate::host::model::normal_sync_overrides(), before);
        assert_eq!(sync_level(&store), 2);
    }

    #[test]
    #[ignore = "measurement benchmark for #12118 candidate WAL NORMAL vs FULL commits"]
    fn measure_candidate_cache_diff_stat_full_vs_normal() {
        let temp = tempfile::Builder::new()
            .prefix("cagents-measure-candidates-")
            .tempdir_in("/var/tmp")
            .unwrap();
        let path = temp.path().join("candidates.sqlite3");
        let mut store = Store::open(&path).unwrap();
        let id = Uuid::new_v4();
        store.create(sample_candidate(id), "initial").unwrap();
        let tips = ("head-1".to_owned(), "base-1".to_owned());
        store
            .observe(
                id,
                None,
                Observation {
                    head: tips.0.clone(),
                    base: tips.1.clone(),
                    commits: Vec::new(),
                    diff_stat: None,
                },
            )
            .unwrap();

        let full_start = std::time::Instant::now();
        for i in 0..40u64 {
            let tx = write_tx(&mut store.0).unwrap();
            write_diff_stat(
                &tx,
                id,
                Some(&tips),
                Some(DiffStat {
                    files: i + 1,
                    additions: i,
                    deletions: 0,
                }),
            )
            .unwrap();
            commit_change(tx, &mut store.1).unwrap();
        }
        let full_ms = full_start.elapsed().as_secs_f64() * 1000.0;

        let normal_start = std::time::Instant::now();
        for i in 40..80u64 {
            store
                .cache_diff_stat(
                    id,
                    Some(&tips),
                    Some(DiffStat {
                        files: i + 1,
                        additions: i,
                        deletions: 0,
                    }),
                )
                .unwrap();
        }
        let normal_ms = normal_start.elapsed().as_secs_f64() * 1000.0;

        eprintln!(
            "candidates cache_diff_stat x40 (WAL on /var/tmp): FULL={full_ms:.1}ms | NORMAL={normal_ms:.1}ms ({:.1}x)",
            full_ms / normal_ms
        );
    }
}
