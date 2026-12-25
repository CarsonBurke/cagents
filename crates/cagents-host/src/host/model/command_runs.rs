//! Command receipts share the transaction that accepts the agent's prompt.
//! A caller retries its original request, independent of later GitHub data,
//! project defaults, provider selection, or changes to the saved command.

use crate::digest::sha256_hex;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{Registry, commands::require_command_revision, execution::awaits_slot, repository_key};
use crate::{
    agent_execution::{
        AcceptanceError, Accepted, Origin, State, WAITS_FOR_SLOT, permission::StatedCeiling,
    },
    commands::{
        CommandRun, HistoryCursor, MAX_PAGE, RoutingDecision, Run, RunError, RunOutcome,
        RunRequest, RunSummary, Session, Subject, SubjectKind,
    },
    github_identity::GitHubRepoKey,
    model::RunId,
};

/// The daemon owns these submission keys. The command receipt retains the
/// caller's independent retry key.
pub(in crate::host) const COMMAND_RUN_KEY: &str = "cagents-command:";

pub(in crate::host) struct Prepared<'a> {
    pub request: &'a RunRequest,
    pub subject: Option<&'a Subject>,
    pub project: &'a Path,
    /// The checkout in it that the run works in: the project itself, or one
    /// of its linked worktrees.
    pub place: &'a Path,
    pub session: Session,
    pub routing: Option<&'a RoutingDecision>,
    pub continued_in_background: bool,
    pub remember_project: Option<&'a GitHubRepoKey>,
    pub existing_ceilings: &'a [StatedCeiling],
}

#[derive(Debug)]
pub(in crate::host) struct AcceptedCommand {
    pub outcome: RunOutcome,
    /// Only a new receipt owns dispatch. Duplicate requests can open the run.
    pub accepted: Option<Accepted>,
}

#[derive(Debug, thiserror::Error)]
pub(in crate::host) enum SubmissionError {
    #[error(transparent)]
    Run(#[from] RunError),
    #[error(transparent)]
    Execution(#[from] AcceptanceError),
}

#[derive(Serialize, Deserialize)]
struct Record {
    provenance: CommandRun,
    subject: Option<Subject>,
    input: Option<String>,
    project: PathBuf,
    session: Session,
    routing: Option<RoutingDecision>,
    existing_ceilings: Vec<StatedCeiling>,
}

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "CREATE TABLE command_runs (
             run TEXT PRIMARY KEY REFERENCES agent_runs(id),
             command TEXT NOT NULL,
             revision INTEGER NOT NULL,
             origin TEXT NOT NULL,
             subject TEXT NOT NULL,
             accepted_ms INTEGER NOT NULL CHECK(accepted_ms >= 0),
             active INTEGER NOT NULL DEFAULT 1 CHECK(active IN (0, 1)),
             record TEXT NOT NULL,
             FOREIGN KEY(command, revision) REFERENCES command_revisions(command, revision)
         ) STRICT;
         CREATE INDEX command_run_history ON command_runs(command, accepted_ms DESC, run DESC);
         CREATE INDEX owned_command_run_history
             ON command_runs(origin, command, accepted_ms DESC, run DESC);
         CREATE INDEX active_command_runs_by_subject
             ON command_runs(origin, command, subject, accepted_ms DESC, run DESC) WHERE active = 1;
         CREATE TRIGGER command_run_activity AFTER UPDATE OF state ON agent_runs
             WHEN (OLD.state IN ('accepted', 'running', 'waiting')) !=
                  (NEW.state IN ('accepted', 'running', 'waiting'))
             BEGIN
                 UPDATE command_runs SET active = NEW.state IN ('accepted', 'running', 'waiting')
                 WHERE run = NEW.id;
             END;
         CREATE TABLE command_run_receipts (
             origin TEXT NOT NULL,
             request TEXT NOT NULL,
             run TEXT NOT NULL REFERENCES command_runs(run),
             submitted TEXT NOT NULL,
             PRIMARY KEY(origin, request)
         ) STRICT;",
    )
    .map_err(|error| error.to_string())
}

pub(super) fn downgrade(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "DROP TRIGGER command_run_activity;
         DROP TABLE command_run_receipts;
         DROP TABLE command_runs;",
    )
    .map_err(|error| error.to_string())
}

impl Registry {
    /// Before dispatching an existing agent, recheck the live mode against
    /// the same ceilings that applied when the run was accepted.
    pub(in crate::host) fn command_existing_ceilings(
        &self,
        run: RunId,
    ) -> Result<Option<Vec<StatedCeiling>>, String> {
        self.db
            .prepare_cached("SELECT json_extract(record, '$.existing_ceilings') FROM command_runs WHERE run = ?1")
            .and_then(|mut query| query.query_row([run.to_string()], |row| row.get::<_, String>(0)).optional())
            .map_err(|error| error.to_string())?
            .map(|value| decode(&value).map_err(|error| error.to_string()))
            .transpose()
    }

    /// Check for an exact retry before selecting a target or reading GitHub.
    pub(in crate::host) fn replay_command_run(
        &self,
        origin: &Origin,
        request: &RunRequest,
    ) -> Result<Option<RunOutcome>, RunError> {
        replay(&self.db, &encode(origin)?, request)
    }

    /// Record this retry key as an alias of the caller's active run, if any.
    /// A later retry still resolves there after that run ends.
    pub(in crate::host) fn in_progress_command_run(
        &mut self,
        origin: &Origin,
        request: &RunRequest,
        place: &Path,
        subject: Option<&Subject>,
    ) -> Result<Option<RunOutcome>, RunError> {
        let origin = encode(origin)?;
        // The common path reads an indexed identity and takes no write lock.
        // The same checks run again while recording the alias or a fresh run.
        if let Some(outcome) = replay(&self.db, &origin, request)? {
            return Ok(Some(outcome));
        }
        require_command_revision(&self.db, request.command, request.revision)?;
        let key = subject_key(place, subject, request)?;
        if active(&self.db, &origin, request.command, &key)?.is_none() {
            return Ok(None);
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(unavailable)?;
        let outcome = read_or_alias(&tx, &origin, request, &key)?;
        tx.commit().map_err(unavailable)?;
        Ok(outcome)
    }

    pub(in crate::host) fn command_run(&self, origin: &Origin, id: RunId) -> Result<Run, RunError> {
        let owner = history_owner(origin)?;
        let waits = awaits_slot();
        self.db
            .prepare_cached(
                &format!(
                    "SELECT r.id, r.agent, r.state, c.origin, c.accepted_ms, c.record, {waits}, r.record
                     FROM command_runs c JOIN agent_runs r ON r.id = c.run
                     WHERE c.run = ?1 AND (?2 IS NULL OR c.origin = ?2)"
                ),
            )
            .and_then(|mut query| {
                query
                    .query_row(params![id.to_string(), owner], |row| {
                        Ok((summary_row(row)?, row.get::<_, String>(7)?))
                    })
                    .optional()
            })
            .map_err(unavailable)?
            .map(|(summary, execution)| -> Result<Run, RunError> {
                Ok(Run {
                    summary: summary.decode()?,
                    execution: decode(&execution)?,
                })
            })
            .transpose()?
            .ok_or_else(|| RunError::Unavailable("The command run is unavailable".into()))
    }

    pub(in crate::host) fn command_run_history(
        &self,
        origin: &Origin,
        command: Uuid,
        before: Option<HistoryCursor>,
        limit: u32,
    ) -> Result<Vec<RunSummary>, RunError> {
        let owner = history_owner(origin)?;
        let (before_ms, before_run) = before
            .and_then(|cursor| {
                let accepted_ms = i64::try_from(cursor.accepted_ms).ok()?;
                Some((accepted_ms, cursor.run.to_string()))
            })
            .unwrap_or_else(|| (i64::MAX, "~".into()));
        let owned = if owner.is_some() {
            "AND c.origin = ?2"
        } else {
            ""
        };
        let waits = awaits_slot();
        let mut query = self
            .db
            .prepare_cached(&format!(
                "SELECT r.id, r.agent, r.state, c.origin, c.accepted_ms, c.record, {waits}
                 FROM command_runs c JOIN agent_runs r ON r.id = c.run
                 WHERE c.command = ?1 {owned} AND (c.accepted_ms, c.run) < (?3, ?4)
                 ORDER BY c.accepted_ms DESC, c.run DESC LIMIT ?5"
            ))
            .map_err(unavailable)?;
        let rows = query
            .query_map(
                params![
                    command.to_string(),
                    owner,
                    before_ms,
                    before_run,
                    (limit as usize).clamp(1, MAX_PAGE)
                ],
                summary_row,
            )
            .map_err(unavailable)?;
        rows.map(|row| row.map_err(unavailable)?.decode()).collect()
    }
}

fn history_owner(origin: &Origin) -> Result<Option<String>, RunError> {
    if matches!(origin, Origin::User) {
        Ok(None)
    } else {
        encode(origin).map(Some)
    }
}

pub(super) fn previous_or_running_in(
    tx: &Transaction<'_>,
    origin: &Origin,
    prepared: &Prepared<'_>,
) -> Result<Option<RunOutcome>, RunError> {
    read_or_alias(
        tx,
        &encode(origin)?,
        prepared.request,
        &subject_key(prepared.place, prepared.subject, prepared.request)?,
    )
}

pub(super) fn record_run_in(
    tx: &Transaction<'_>,
    origin: &Origin,
    prepared: &Prepared<'_>,
    accepted: &Accepted,
) -> Result<RunOutcome, RunError> {
    let request = prepared.request;
    let record = Record {
        provenance: CommandRun {
            command: request.command,
            revision: request.revision,
            hook: None,
            cause_chain: Default::default(),
        },
        subject: prepared.subject.cloned(),
        input: request.input.clone(),
        project: prepared.project.to_owned(),
        session: prepared.session,
        routing: prepared.routing.cloned(),
        existing_ceilings: prepared.existing_ceilings.to_vec(),
    };
    let origin_json = encode(origin)?;
    let run = &accepted.run;
    tx.execute(
        "INSERT INTO command_runs(run, command, revision, origin, subject, accepted_ms, record)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            run.id.to_string(),
            request.command.to_string(),
            request.revision,
            origin_json,
            subject_key(prepared.place, prepared.subject, request)?,
            run.accepted_ms,
            encode(&record)?,
        ],
    )
    .map_err(unavailable)?;
    save_receipt(tx, &origin_json, request, run.id)?;
    let summary = RunSummary {
        waits_for_slot: run.result.diagnostic.as_deref() == Some(WAITS_FOR_SLOT),
        ..record.summary(
            run.id,
            run.agent,
            run.state,
            run.accepted_ms,
            origin.clone(),
        )
    };
    Ok(if prepared.continued_in_background {
        RunOutcome::ContinuedInBackground(summary)
    } else {
        RunOutcome::Started(summary)
    })
}

fn read_or_alias(
    tx: &Transaction<'_>,
    origin: &str,
    request: &RunRequest,
    key: &str,
) -> Result<Option<RunOutcome>, RunError> {
    if let Some(outcome) = replay(tx, origin, request)? {
        return Ok(Some(outcome));
    }
    require_command_revision(tx, request.command, request.revision)?;
    let Some(run) = active(tx, origin, request.command, key)? else {
        return Ok(None);
    };
    save_receipt(tx, origin, request, run.id)?;
    Ok(Some(RunOutcome::AlreadyRunning(run)))
}

fn replay(
    db: &Connection,
    origin: &str,
    request: &RunRequest,
) -> Result<Option<RunOutcome>, RunError> {
    let waits = awaits_slot();
    let mut query = db
        .prepare_cached(&format!(
            "SELECT r.id, r.agent, r.state, c.origin, c.accepted_ms, c.record, {waits}, receipt.submitted
             FROM command_run_receipts receipt
             JOIN command_runs c ON c.run = receipt.run
             JOIN agent_runs r ON r.id = c.run
             WHERE receipt.origin = ?1 AND receipt.request = ?2"
        ))
        .map_err(unavailable)?;
    query
        .query_row(
            params![origin, request.idempotency_key.to_string()],
            |row| Ok((summary_row(row)?, row.get::<_, String>(7)?)),
        )
        .optional()
        .map_err(unavailable)?
        .map(|(summary, submitted)| {
            if decode::<RunRequest>(&submitted)? != *request {
                return Err(RunError::IdempotencyConflict);
            }
            summary.decode().map(RunOutcome::Replayed)
        })
        .transpose()
}

fn active(
    db: &Connection,
    origin: &str,
    command: Uuid,
    subject: &str,
) -> Result<Option<RunSummary>, RunError> {
    let waits = awaits_slot();
    let mut query = db
        .prepare_cached(&format!(
            "SELECT r.id, r.agent, r.state, c.origin, c.accepted_ms, c.record, {waits}
             FROM command_runs c JOIN agent_runs r ON r.id = c.run
             WHERE c.origin = ?1 AND c.command = ?2 AND c.subject = ?3
               AND c.active = 1
             ORDER BY c.accepted_ms DESC, c.run DESC LIMIT 1"
        ))
        .map_err(unavailable)?;
    query
        .query_row(params![origin, command.to_string(), subject], summary_row)
        .optional()
        .map_err(unavailable)?
        .map(StoredSummary::decode)
        .transpose()
}

fn save_receipt(
    tx: &Transaction<'_>,
    origin: &str,
    request: &RunRequest,
    run: RunId,
) -> Result<(), RunError> {
    tx.execute(
        "INSERT INTO command_run_receipts(origin, request, run, submitted) VALUES (?1, ?2, ?3, ?4)",
        params![
            origin,
            request.idempotency_key.to_string(),
            run.to_string(),
            encode(request)?
        ],
    )
    .map_err(unavailable)?;
    Ok(())
}

/// Keep each subject stable across names and SSH/HTTPS remote spellings. A
/// subjectless command can run in different projects, and in different
/// worktrees of one, at the same time.
fn subject_key(
    place: &Path,
    subject: Option<&Subject>,
    request: &RunRequest,
) -> Result<String, RunError> {
    let subject = match (subject, request.agent) {
        (None, Some(agent)) => format!("agent:{agent}"),
        (None, None) => format!("project:{}", repository_key(place).map_err(unavailable)?),
        (Some(subject), _) => {
            let repository = subject.repository.as_ref().ok_or_else(|| {
                RunError::InvalidRequest(
                    "Resolve the subject's repository before accepting it".into(),
                )
            })?;
            let kind = match subject.kind {
                SubjectKind::PullRequest => "pull",
                SubjectKind::Issue => "issues",
            };
            format!(
                "forge:{}/{}/{}/{kind}/{}",
                repository.authority().to_ascii_lowercase(),
                repository.owner.to_ascii_lowercase(),
                repository.name.to_ascii_lowercase(),
                subject.number,
            )
        }
    };
    // Run input is validated against the command definition before admission.
    // A label requires input, and commands without a label take none.
    match request.input.as_deref() {
        Some(input) => Ok(format!("input:{}:{subject}", sha256_hex(input))),
        None => Ok(subject),
    }
}

struct StoredSummary {
    id: String,
    agent: String,
    state: String,
    origin: String,
    accepted_ms: u64,
    record: String,
    waits_for_slot: bool,
}

fn summary_row(row: &Row<'_>) -> rusqlite::Result<StoredSummary> {
    Ok(StoredSummary {
        id: row.get(0)?,
        agent: row.get(1)?,
        state: row.get(2)?,
        origin: row.get(3)?,
        accepted_ms: row.get(4)?,
        record: row.get(5)?,
        waits_for_slot: row.get(6)?,
    })
}

impl StoredSummary {
    fn decode(self) -> Result<RunSummary, RunError> {
        let summary = decode::<Record>(&self.record)?.summary(
            self.id.parse().map_err(unavailable)?,
            self.agent.parse().map_err(unavailable)?,
            State::from_key(&self.state)
                .ok_or_else(|| unavailable("Stored command run state is invalid"))?,
            self.accepted_ms,
            decode(&self.origin)?,
        );
        Ok(RunSummary {
            waits_for_slot: self.waits_for_slot,
            ..summary
        })
    }
}

impl Record {
    fn summary(
        self,
        id: RunId,
        agent: crate::model::AgentId,
        state: State,
        accepted_ms: u64,
        origin: Origin,
    ) -> RunSummary {
        RunSummary {
            id,
            agent,
            provenance: self.provenance,
            origin,
            subject: self.subject,
            input: self.input,
            project: self.project,
            session: self.session,
            routing: self.routing,
            accepted_ms,
            state,
            waits_for_slot: false,
        }
    }
}

fn encode<T: Serialize>(value: &T) -> Result<String, RunError> {
    serde_json::to_string(value).map_err(unavailable)
}

fn decode<T: serde::de::DeserializeOwned>(record: &str) -> Result<T, RunError> {
    serde_json::from_str(record).map_err(|error| {
        RunError::Unavailable(format!("Stored command run is unreadable: {error}"))
    })
}

pub(super) fn unavailable(error: impl std::fmt::Display) -> RunError {
    RunError::Unavailable(error.to_string())
}

#[cfg(test)]
mod tests;
