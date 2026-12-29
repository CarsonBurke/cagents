//! Command receipts share the transaction that accepts the agent's prompt.
//! A caller retries its original request, independent of later GitHub data,
//! project defaults, provider selection, or changes to the saved command.

use crate::digest::sha256_hex;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    Registry,
    commands::require_command_revision,
    execution::{awaits_slot, slot_occupancy_in},
    records::{keep_unknown, readable},
    repository_key,
};
use crate::{
    account::{AccountId, routing::ScoredWindow},
    agent_execution::{
        AcceptanceError, Accepted, Origin, State, agent_label, concurrency::SlotOccupancy,
        permission::StatedCeiling,
    },
    commands::{
        CommandRun, HistoryCursor, MAX_PAGE, RoutingDecision, RoutingReason, Run, RunError,
        RunOutcome, RunRequest, RunSummary, RunWait, Session, Subject, SubjectKind,
    },
    github_identity::GitHubRepoKey,
    model::RunId,
    workspace_model::request_title,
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
    /// As [`RunSummary::unlisted`].
    pub unlisted: Option<&'a str>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unlisted: Option<String>,
    existing_ceilings: Vec<StatedCeiling>,
}

/// Where a command's run is once it left the account it was accepted on.
pub(in crate::host) struct NewAccount<'a> {
    pub account: &'a AccountId,
    /// Why it is there, and the window that was chosen by. `None` keeps what
    /// was said of the account it left, for one with the same login.
    pub reason: Option<(RoutingReason, Option<ScoredWindow>)>,
    /// As [`RunSummary::unlisted`], of the new account.
    pub unlisted: Option<&'a str>,
}

/// The schema that first recorded command runs.
const COMMAND_RUNS_SCHEMA: u32 = 46;

/// A SQL expression for what an agent's first run `r` was of, read by
/// [`run_title`]: null when no saved command started it. A daemon's record
/// from before there were command runs has none.
pub(super) fn run_title_column(version: u32) -> &'static str {
    if version < COMMAND_RUNS_SCHEMA {
        return "NULL";
    }
    "(SELECT json_object('name', json_extract(v.summary, '$.name'),
                         'subject', json_extract(c.record, '$.subject'),
                         'input', json_extract(c.record, '$.input'))
        FROM command_runs c
        JOIN command_revisions v ON v.command = c.command AND v.revision = c.revision
       WHERE c.run = r.id)"
}

/// What an agent started by a saved command is called, from what
/// [`run_title_column`] read. One that can't be read goes by its task, as
/// any agent does, rather than leaving every agent without a name.
pub(super) fn run_title(read: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Ran {
        name: String,
        subject: Option<Subject>,
        input: Option<String>,
    }
    let ran: Ran = serde_json::from_str(read).ok()?;
    Some(title(&ran.name, ran.subject.as_ref(), ran.input.as_deref()))
}

/// The command's name, as it was when the run began, with the pull request or
/// issue it runs on and what was typed for it. The prompt made from those
/// opens the same way in every run.
fn title(name: &str, subject: Option<&Subject>, input: Option<&str>) -> String {
    let Some(subject) = subject else {
        return agent_label(name, input);
    };
    let kind = match subject.kind {
        SubjectKind::PullRequest => "PR",
        SubjectKind::Issue => "Issue",
    };
    let on = format!("{} · {kind} #{}", agent_label(name, None), subject.number);
    match input.and_then(request_title) {
        Some(input) => format!("{on} · {input}"),
        None => on,
    }
}

/// [`title`] of a run about to be accepted, to name what is made for it.
pub(super) fn title_in(tx: &Transaction<'_>, prepared: &Prepared<'_>) -> Result<String, RunError> {
    let name: String = tx
        .prepare_cached(
            "SELECT json_extract(summary, '$.name') FROM command_revisions
             WHERE command = ?1 AND revision = ?2",
        )
        .and_then(|mut query| {
            query.query_row(
                params![
                    prepared.request.command.to_string(),
                    prepared.request.revision
                ],
                |row| row.get(0),
            )
        })
        .map_err(unavailable)?;
    Ok(title(
        &name,
        prepared.subject,
        prepared.request.input.as_deref(),
    ))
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

/// Has the record of `run` say where it is now, if a saved command started it.
pub(super) fn move_in(tx: &Transaction<'_>, run: RunId, to: &NewAccount<'_>) -> Result<(), String> {
    let stored = tx
        .prepare_cached("SELECT record FROM command_runs WHERE run = ?1")
        .and_then(|mut query| {
            query
                .query_row([run.to_string()], |row| row.get::<_, String>(0))
                .optional()
        })
        .map_err(|error| error.to_string())?;
    let Some(stored) = stored else {
        return Ok(());
    };
    let mut record: Record = decode(&stored).map_err(|error| error.to_string())?;
    if let Some(routing) = &mut record.routing {
        routing.account = to.account.clone();
        if let Some((reason, window)) = &to.reason {
            routing.reason = reason.clone();
            routing.window = *window;
        }
        // They were passed over for the account it left.
        routing.refused.clear();
    }
    record.unlisted = to.unlisted.map(str::to_owned);
    tx.execute(
        "UPDATE command_runs SET record = ?2 WHERE run = ?1",
        params![run.to_string(), keep_unknown(&stored, &record)?],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

impl Registry {
    /// Has a command's run say that it goes on under another account.
    pub(in crate::host) fn command_run_went_on(
        &mut self,
        run: RunId,
        to: &NewAccount<'_>,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        move_in(&tx, run, to)?;
        tx.execute(
            "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
            [],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())
    }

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
        replay(
            &self.db,
            origin,
            &encode(origin)?,
            request,
            self.concurrency(),
        )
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
        let slots = self.concurrency();
        let origin_json = encode(origin)?;
        // The common path reads an indexed identity and takes no write lock.
        // The same checks run again while recording the alias or a fresh run.
        if let Some(outcome) = replay(&self.db, origin, &origin_json, request, slots)? {
            return Ok(Some(outcome));
        }
        require_command_revision(&self.db, request.command, request.revision)?;
        let key = subject_key(place, subject, request)?;
        if active(&self.db, origin, &origin_json, request.command, &key, slots)?.is_none() {
            return Ok(None);
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(unavailable)?;
        let outcome = read_or_alias(&tx, origin, &origin_json, request, &key, slots)?;
        tx.commit().map_err(unavailable)?;
        Ok(outcome)
    }

    pub(in crate::host) fn command_run(&self, origin: &Origin, id: RunId) -> Result<Run, RunError> {
        let owner = history_owner(origin)?;
        let slots = self.concurrency();
        let query = format!(
            "SELECT r.id, r.agent, r.state, c.origin, c.accepted_ms, c.record, {waits}, r.record
             FROM command_runs c JOIN agent_runs r ON r.id = c.run
             WHERE c.run = ?1 AND (?2 IS NULL OR c.origin = ?2)",
            waits = wait_column(),
        );
        self.db
            .prepare_cached(&query)
            .and_then(|mut query| {
                query
                    .query_row(params![id.to_string(), owner], |row| {
                        Ok((summary_row(row)?, row.get::<_, String>(7)?))
                    })
                    .optional()
            })
            .map_err(unavailable)?
            .map(|(summary, execution)| -> Result<Run, RunError> {
                let mut summary = summary.decode()?;
                attach_slots(&self.db, origin, slots, &mut summary)?;
                Ok(Run {
                    summary,
                    execution: decode(&execution)?,
                })
            })
            .transpose()?
            .ok_or_else(|| RunError::RunUnreadable("There is no record of this command run".into()))
    }

    pub(in crate::host) fn command_run_history(
        &self,
        origin: &Origin,
        command: Uuid,
        before: Option<HistoryCursor>,
        limit: u32,
    ) -> Result<Vec<RunSummary>, RunError> {
        let owner = history_owner(origin)?;
        let slots = self.concurrency();
        let (before_ms, before_run) = before
            .and_then(|cursor| {
                let accepted_ms = i64::try_from(cursor.accepted_ms).ok()?;
                Some((accepted_ms, cursor.run.to_string()))
            })
            .unwrap_or_else(|| (i64::MAX, "~".into()));
        let waits = wait_column();
        let query = if owner.is_some() {
            format!(
                "SELECT r.id, r.agent, r.state, c.origin, c.accepted_ms, c.record, {waits}
                 FROM command_runs c JOIN agent_runs r ON r.id = c.run
                 WHERE c.command = ?1 AND c.origin = ?2 AND (c.accepted_ms, c.run) < (?3, ?4)
                 ORDER BY c.accepted_ms DESC, c.run DESC"
            )
        } else {
            format!(
                "SELECT r.id, r.agent, r.state, c.origin, c.accepted_ms, c.record, {waits}
                 FROM command_runs c JOIN agent_runs r ON r.id = c.run
                 WHERE c.command = ?1 AND (c.accepted_ms, c.run) < (?3, ?4)
                 ORDER BY c.accepted_ms DESC, c.run DESC"
            )
        };
        let mut query = self.db.prepare_cached(&query).map_err(unavailable)?;
        let rows = query
            .query_map(
                params![command.to_string(), owner, before_ms, before_run],
                summary_row,
            )
            .map_err(unavailable)?;
        let mut summaries: Vec<RunSummary> = rows
            .filter_map(|row| match row {
                Ok(row) => {
                    let run = row.id.clone();
                    readable("command_runs", &run, row.decode()).map(Ok)
                }
                Err(error) => Some(Err(unavailable(error))),
            })
            .take((limit as usize).clamp(1, MAX_PAGE))
            .collect::<Result<_, _>>()?;
        if summaries
            .iter()
            .any(|summary| summary.waits == Some(RunWait::Slot))
        {
            let occupancy = slot_occupancy_in(&self.db, origin, slots).map_err(unavailable)?;
            for summary in &mut summaries {
                if summary.waits == Some(RunWait::Slot) {
                    summary.slots = Some(occupancy);
                }
            }
        }
        Ok(summaries)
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
    slots: usize,
) -> Result<Option<RunOutcome>, RunError> {
    read_or_alias(
        tx,
        origin,
        &encode(origin)?,
        prepared.request,
        &subject_key(prepared.place, prepared.subject, prepared.request)?,
        slots,
    )
}

pub(super) fn record_run_in(
    tx: &Transaction<'_>,
    origin: &Origin,
    prepared: &Prepared<'_>,
    accepted: &Accepted,
    slots: usize,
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
        unlisted: prepared.unlisted.map(str::to_owned),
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
    let waits = run_wait_in(tx, run.id)?;
    let occupancy = if waits == Some(RunWait::Slot) {
        Some(slot_occupancy_in(tx, origin, slots).map_err(unavailable)?)
    } else {
        None
    };
    let summary = record.summary(
        run.id,
        run.agent,
        run.state,
        run.accepted_ms,
        origin.clone(),
        waits,
        occupancy,
    );
    Ok(if prepared.continued_in_background {
        RunOutcome::ContinuedInBackground(summary)
    } else {
        RunOutcome::Started(summary)
    })
}

fn read_or_alias(
    tx: &Transaction<'_>,
    origin: &Origin,
    origin_json: &str,
    request: &RunRequest,
    key: &str,
    slots: usize,
) -> Result<Option<RunOutcome>, RunError> {
    if let Some(outcome) = replay(tx, origin, origin_json, request, slots)? {
        return Ok(Some(outcome));
    }
    require_command_revision(tx, request.command, request.revision)?;
    let Some(run) = active(tx, origin, origin_json, request.command, key, slots)? else {
        return Ok(None);
    };
    save_receipt(tx, origin_json, request, run.id)?;
    Ok(Some(RunOutcome::AlreadyRunning(run)))
}

fn replay(
    db: &Connection,
    origin: &Origin,
    origin_json: &str,
    request: &RunRequest,
    slots: usize,
) -> Result<Option<RunOutcome>, RunError> {
    let query = format!(
        "SELECT r.id, r.agent, r.state, c.origin, c.accepted_ms, c.record, {waits}, receipt.submitted
         FROM command_run_receipts receipt
         JOIN command_runs c ON c.run = receipt.run
         JOIN agent_runs r ON r.id = c.run
         WHERE receipt.origin = ?1 AND receipt.request = ?2",
        waits = wait_column(),
    );
    let mut query = db.prepare_cached(&query).map_err(unavailable)?;
    query
        .query_row(
            params![origin_json, request.idempotency_key.to_string()],
            |row| Ok((summary_row(row)?, row.get::<_, String>(7)?)),
        )
        .optional()
        .map_err(unavailable)?
        .map(|(summary, submitted)| {
            if decode::<RunRequest>(&submitted)? != *request {
                return Err(RunError::IdempotencyConflict);
            }
            let mut summary = summary.decode()?;
            attach_slots(db, origin, slots, &mut summary)?;
            Ok(RunOutcome::Replayed(summary))
        })
        .transpose()
}

fn active(
    db: &Connection,
    origin: &Origin,
    origin_json: &str,
    command: Uuid,
    subject: &str,
    slots: usize,
) -> Result<Option<RunSummary>, RunError> {
    let query = format!(
        "SELECT r.id, r.agent, r.state, c.origin, c.accepted_ms, c.record, {waits}
         FROM command_runs c JOIN agent_runs r ON r.id = c.run
         WHERE c.origin = ?1 AND c.command = ?2 AND c.subject = ?3
           AND c.active = 1
         ORDER BY c.accepted_ms DESC, c.run DESC LIMIT 1",
        waits = wait_column(),
    );
    let mut query = db.prepare_cached(&query).map_err(unavailable)?;
    query
        .query_row(
            params![origin_json, command.to_string(), subject],
            summary_row,
        )
        .optional()
        .map_err(unavailable)?
        .map(|row| {
            let mut summary = row.decode()?;
            attach_slots(db, origin, slots, &mut summary)?;
            Ok(summary)
        })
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

/// SQL expression classifying why an accepted run `r` has not started yet.
fn wait_column() -> String {
    format!(
        "CASE
            WHEN r.state != 'accepted' THEN NULL
            WHEN ({slot}) THEN 'slot'
            WHEN EXISTS(
                SELECT 1 FROM agent_runs e
                WHERE e.agent = r.agent AND e.rowid < r.rowid
                  AND e.state IN ('accepted', 'running', 'waiting')
            ) THEN 'agent'
            ELSE NULL
        END",
        slot = awaits_slot(),
    )
}

fn parse_wait(key: Option<&str>) -> Option<RunWait> {
    match key? {
        "slot" => Some(RunWait::Slot),
        "agent" => Some(RunWait::Agent),
        _ => None,
    }
}

fn run_wait_in(db: &Connection, run: RunId) -> Result<Option<RunWait>, RunError> {
    let query = format!("SELECT {} FROM agent_runs r WHERE r.id = ?1", wait_column());
    let key: Option<String> = db
        .prepare_cached(&query)
        .and_then(|mut query| query.query_row([run.to_string()], |row| row.get(0)))
        .map_err(unavailable)?;
    Ok(parse_wait(key.as_deref()))
}

fn attach_slots(
    db: &Connection,
    origin: &Origin,
    slots: usize,
    summary: &mut RunSummary,
) -> Result<(), RunError> {
    if summary.waits == Some(RunWait::Slot) {
        summary.slots = Some(slot_occupancy_in(db, origin, slots).map_err(unavailable)?);
    }
    Ok(())
}

struct StoredSummary {
    id: String,
    agent: String,
    state: String,
    origin: String,
    accepted_ms: u64,
    record: String,
    waits: Option<String>,
}

fn summary_row(row: &Row<'_>) -> rusqlite::Result<StoredSummary> {
    Ok(StoredSummary {
        id: row.get(0)?,
        agent: row.get(1)?,
        state: row.get(2)?,
        origin: row.get(3)?,
        accepted_ms: row.get(4)?,
        record: row.get(5)?,
        waits: row.get(6)?,
    })
}

impl StoredSummary {
    fn decode(self) -> Result<RunSummary, RunError> {
        let waits = parse_wait(self.waits.as_deref());
        Ok(decode::<Record>(&self.record)?.summary(
            self.id.parse().map_err(unreadable)?,
            self.agent.parse().map_err(unreadable)?,
            State::from_key(&self.state).ok_or_else(|| unreadable("its state is unknown"))?,
            self.accepted_ms,
            decode(&self.origin)?,
            waits,
            None,
        ))
    }
}

impl Record {
    #[allow(clippy::too_many_arguments)]
    fn summary(
        self,
        id: RunId,
        agent: crate::model::AgentId,
        state: State,
        accepted_ms: u64,
        origin: Origin,
        waits: Option<RunWait>,
        slots: Option<SlotOccupancy>,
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
            waits,
            slots,
            unlisted: self.unlisted,
        }
    }
}

fn encode<T: Serialize>(value: &T) -> Result<String, RunError> {
    serde_json::to_string(value).map_err(unavailable)
}

fn decode<T: serde::de::DeserializeOwned>(record: &str) -> Result<T, RunError> {
    serde_json::from_str(record).map_err(unreadable)
}

/// What is stored of a run makes no sense to this daemon, however often it is
/// read.
fn unreadable(error: impl std::fmt::Display) -> RunError {
    RunError::RunUnreadable(format!("Stored command run is unreadable: {error}"))
}

pub(super) fn unavailable(error: impl std::fmt::Display) -> RunError {
    RunError::Unavailable(error.to_string())
}

#[cfg(test)]
mod tests;
