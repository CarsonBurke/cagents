//! Durable steward queue attempts in `candidates.sqlite3`, stored in an
//! additive table alongside the v1 `candidates` and `events` tables so older
//! v1 daemons can still open and edit candidates safely.

use std::path::{Path, PathBuf};

use rusqlite::{OptionalExtension, Row, Transaction, params};
use uuid::Uuid;

use crate::{
    candidates::{
        Candidate, CandidateId, EventKind, State, StewardAttempt, StewardDecision, StewardEvidence,
        StewardMode, StewardStatus,
    },
    host::automations::target,
};

use super::store::{
    Store, candidate_in_tx, commit_change, database, encode, record_event, save_candidate,
    touch_candidate,
};

/// Verified checkout facts captured at queue/retry time so pre-dispatch
/// rechecks can prove the checkout, branch, and reviewed commit have not
/// drifted or been replaced.
#[derive(Debug, Clone)]
pub(super) struct StewardCheckoutSnapshot {
    pub(super) checkout_path: PathBuf,
    pub(super) checkout_identity: Option<target::Identity>,
    pub(super) branch: String,
    pub(super) base_branch: String,
    pub(super) reviewed_commit: String,
    pub(super) reviewed_base: String,
}

#[derive(Debug, Clone)]
pub(super) struct StewardStatusRow {
    pub(super) attempt: StewardAttempt,
    pub(super) candidate_title: String,
    pub(super) candidate_project: PathBuf,
}

/// Additive v1-compatible schema for `candidate_steward_attempts`.
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS candidate_steward_attempts (
             queue_order INTEGER PRIMARY KEY,
             attempt TEXT NOT NULL UNIQUE,
             candidate TEXT NOT NULL REFERENCES candidates(id),
             mode TEXT NOT NULL,
             automation TEXT,
             automation_revision INTEGER,
             checkout_path TEXT NOT NULL,
             checkout_identity TEXT,
             branch TEXT NOT NULL,
             base_branch TEXT NOT NULL,
             reviewed_commit TEXT NOT NULL,
             reviewed_base TEXT NOT NULL,
             status TEXT NOT NULL,
             firing_id TEXT,
             agent_id TEXT,
             run_id TEXT,
             decision TEXT,
             evidence TEXT,
             created_ms INTEGER NOT NULL,
             updated_ms INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS candidate_steward_active
             ON candidate_steward_attempts(queue_order)
             WHERE status IN ('claiming', 'running', 'queued');
         CREATE INDEX IF NOT EXISTS candidate_steward_candidate
             ON candidate_steward_attempts(candidate, queue_order);",
    )
    .map_err(database)?;
    backfill_queued_candidates(tx)
}

/// Backfills any pre-existing `State::Queued` candidates (including rows
/// created by an older v1 daemon) into `candidate_steward_attempts` as
/// `PendingBacklog` so they appear in `Status`, can be cancelled, and can
/// receive explicit user backlog consent.
fn backfill_queued_candidates(tx: &Transaction<'_>) -> Result<(), String> {
    let records: Vec<String> = {
        let mut statement = tx
            .prepare(
                "SELECT c.record
                 FROM candidates c
                 WHERE json_type(c.record, '$.state.Queued') = 'object'
                   AND NOT EXISTS (
                       SELECT 1 FROM candidate_steward_attempts a
                       WHERE a.attempt = json_extract(c.record, '$.state.Queued.attempt')
                   )",
            )
            .map_err(database)?;
        let mapped = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(database)?;
        mapped.collect::<rusqlite::Result<_>>().map_err(database)?
    };
    for record in records {
        let candidate: Candidate = serde_json::from_str(&record).map_err(database)?;
        let State::Queued { mode, attempt } = candidate.state else {
            continue;
        };
        let queue_order = match find_queued_event_sequence(tx, candidate.id, attempt)? {
            Some(seq) => seq,
            None => record_event(
                tx,
                &candidate,
                &EventKind::StewardingQueued { mode, attempt },
                None,
                None,
            )?
            .ok_or("StewardingQueued event was not recorded")?,
        };
        let snapshot = StewardCheckoutSnapshot {
            checkout_path: candidate.worktree.clone(),
            checkout_identity: None,
            branch: candidate.branch.clone(),
            base_branch: candidate.base_branch.clone(),
            reviewed_commit: String::new(),
            reviewed_base: String::new(),
        };
        insert_attempt_row(
            tx,
            queue_order,
            attempt,
            candidate.id,
            mode,
            None,
            &snapshot,
            StewardStatus::PendingBacklog,
            candidate.updated_ms,
        )?;
    }
    Ok(())
}

impl Store {
    /// Atomically transitions `candidate` to `State::Queued { mode, attempt }`,
    /// appends `StewardingQueued` + `StateChanged`, and inserts a durable
    /// `candidate_steward_attempts` row whose `queue_order` equals the
    /// `StewardingQueued` event's `events.sequence`.
    ///
    /// When `automation` is `Some((id, revision))`, the row starts as
    /// `StewardStatus::Queued`; when `None` (legacy `Request::Queue`), it
    /// starts as `StewardStatus::PendingBacklog` until explicit user approval.
    pub(super) fn queue_steward_attempt(
        &mut self,
        candidate_id: CandidateId,
        mode: StewardMode,
        attempt: Uuid,
        automation: Option<(Uuid, u64)>,
        snapshot: &StewardCheckoutSnapshot,
    ) -> Result<(Candidate, StewardAttempt), String> {
        let (tx, revision) = self.begin_tx()?;
        if let Some(existing) = read_attempt_by_uuid(&tx, attempt)? {
            let expected_auto = automation.map(|(id, _)| id);
            if existing.candidate == candidate_id
                && existing.mode == mode
                && existing.automation == expected_auto
            {
                let candidate = candidate_in_tx(&tx, candidate_id)?;
                return Ok((candidate, existing));
            }
            return Err("That stewarding attempt ID already names different work".into());
        }

        let mut candidate = candidate_in_tx(&tx, candidate_id)?;
        if matches!(
            candidate.state,
            State::Queued { attempt: active, mode: status } if active != attempt || status != mode
        ) {
            return Err("The candidate already has a stewarding attempt".into());
        }
        if matches!(candidate.state, State::Promoted { .. } | State::Discarded) {
            return Err(format!(
                "Cannot queue a {} candidate",
                match candidate.state {
                    State::Promoted { .. } => "promoted",
                    State::Discarded => "discarded",
                    _ => unreachable!(),
                }
            ));
        }

        // Legacy idempotent retry where the candidate was already queued before
        // `candidate_steward_attempts` existed.
        let already_same = matches!(
            candidate.state,
            State::Queued { attempt: active, mode: status } if active == attempt && status == mode
        );

        let (queue_order, now_ms) = if already_same {
            // Find the existing StewardingQueued event sequence, or append one.
            match find_queued_event_sequence(&tx, candidate_id, attempt)? {
                Some(seq) => (seq, candidate.updated_ms),
                None => {
                    touch_candidate(&mut candidate);
                    let seq = record_event(
                        &tx,
                        &candidate,
                        &EventKind::StewardingQueued { mode, attempt },
                        None,
                        None,
                    )?
                    .ok_or("StewardingQueued event was not recorded")?;
                    save_candidate(&tx, &candidate)?;
                    (seq, candidate.updated_ms)
                }
            }
        } else {
            touch_candidate(&mut candidate);
            let next_state = State::Queued { mode, attempt };
            candidate.state = next_state.clone();
            let seq = record_event(
                &tx,
                &candidate,
                &EventKind::StewardingQueued { mode, attempt },
                None,
                None,
            )?
            .ok_or("StewardingQueued event was not recorded")?;
            record_event(
                &tx,
                &candidate,
                &EventKind::StateChanged(next_state),
                None,
                None,
            )?;
            save_candidate(&tx, &candidate)?;
            (seq, candidate.updated_ms)
        };

        let status = if automation.is_some() {
            StewardStatus::Queued
        } else {
            StewardStatus::PendingBacklog
        };
        let row = insert_attempt_row(
            &tx,
            queue_order,
            attempt,
            candidate_id,
            mode,
            automation,
            snapshot,
            status,
            now_ms,
        )?;
        commit_change(tx, revision)?;
        Ok((candidate, row))
    }

    /// Cancels a pending, queued, running, or decision-waiting steward attempt.
    /// If the candidate is currently `State::Queued` on this exact attempt,
    /// returns the candidate to `State::Open` and records `StewardingFinished`
    /// so any late result for the cancelled attempt is fenced out.
    pub(super) fn cancel_steward_attempt(
        &mut self,
        candidate_id: CandidateId,
        attempt: Uuid,
    ) -> Result<StewardAttempt, String> {
        let (tx, revision) = self.begin_tx()?;
        let mut row = read_attempt_by_uuid(&tx, attempt)?
            .ok_or_else(|| format!("Steward attempt {attempt} was not found"))?;
        if row.candidate != candidate_id {
            return Err("That stewarding attempt belongs to a different candidate".into());
        }
        if row.status == StewardStatus::Cancelled {
            return Ok(row);
        }
        if matches!(row.status, StewardStatus::Succeeded | StewardStatus::Failed) {
            return Err("Cannot cancel a steward attempt that has already finished".into());
        }

        let mut candidate = candidate_in_tx(&tx, candidate_id)?;
        touch_candidate(&mut candidate);
        let now_ms = candidate.updated_ms;
        row.status = StewardStatus::Cancelled;
        row.updated_ms = now_ms;

        tx.execute(
            "UPDATE candidate_steward_attempts SET status=?2, updated_ms=?3 WHERE attempt=?1",
            params![attempt.to_string(), row.status.as_str(), now_ms],
        )
        .map_err(database)?;

        if matches!(candidate.state, State::Queued { attempt: active, .. } if active == attempt) {
            candidate.state = State::Open;
            record_event(
                &tx,
                &candidate,
                &EventKind::StewardingFinished {
                    attempt,
                    detail: Some("Cancelled by user".into()),
                },
                None,
                None,
            )?;
            record_event(
                &tx,
                &candidate,
                &EventKind::StateChanged(State::Open),
                None,
                None,
            )?;
            save_candidate(&tx, &candidate)?;
        }

        commit_change(tx, revision)?;
        Ok(row)
    }

    /// Retries a failed, cancelled, or decision-waiting attempt as a brand-new
    /// attempt ID with a fresh `queue_order` and fresh verified checkout metadata.
    pub(super) fn retry_steward_attempt(
        &mut self,
        candidate_id: CandidateId,
        previous_attempt: Uuid,
        new_attempt: Uuid,
        automation: (Uuid, u64),
        snapshot: &StewardCheckoutSnapshot,
    ) -> Result<StewardAttempt, String> {
        if previous_attempt.is_nil() || new_attempt.is_nil() {
            return Err("Use nonempty stewarding attempt IDs".into());
        }
        if previous_attempt == new_attempt {
            return Err("Retry requires a new stewarding attempt ID".into());
        }
        let (tx, revision) = self.begin_tx()?;
        let previous = read_attempt_by_uuid(&tx, previous_attempt)?
            .ok_or_else(|| format!("Previous steward attempt {previous_attempt} was not found"))?;
        if previous.candidate != candidate_id {
            return Err("That stewarding attempt belongs to a different candidate".into());
        }
        if let Some(existing) = read_attempt_by_uuid(&tx, new_attempt)? {
            if existing.candidate == candidate_id
                && existing.mode == previous.mode
                && existing.automation == Some(automation.0)
            {
                return Ok(existing);
            }
            return Err("That retry attempt ID already names different work".into());
        }
        if !matches!(
            previous.status,
            StewardStatus::Failed | StewardStatus::NeedsDecision | StewardStatus::Cancelled
        ) {
            return Err(
                "Only a failed, cancelled, or decision-waiting steward attempt can be retried"
                    .into(),
            );
        }

        let mut candidate = candidate_in_tx(&tx, candidate_id)?;
        let supersedes_queued = match &candidate.state {
            State::Open => false,
            State::Queued {
                attempt: active, ..
            } if *active == previous_attempt => true,
            State::Queued { .. } => {
                return Err("The candidate already has a newer stewarding attempt".into());
            }
            State::Promoted { .. } => {
                return Err("Cannot retry a promoted candidate".into());
            }
            State::Discarded => {
                return Err("Cannot retry a discarded candidate".into());
            }
        };

        touch_candidate(&mut candidate);
        let now_ms = candidate.updated_ms;
        if previous.status == StewardStatus::NeedsDecision {
            tx.execute(
                "UPDATE candidate_steward_attempts
                 SET status='cancelled', updated_ms=?2
                 WHERE attempt=?1",
                params![previous_attempt.to_string(), now_ms],
            )
            .map_err(database)?;
        }
        if supersedes_queued {
            record_event(
                &tx,
                &candidate,
                &EventKind::StewardingFinished {
                    attempt: previous_attempt,
                    detail: Some("Superseded by retry".into()),
                },
                None,
                None,
            )?;
        }
        let next_state = State::Queued {
            mode: previous.mode,
            attempt: new_attempt,
        };
        candidate.state = next_state.clone();
        let queue_order = record_event(
            &tx,
            &candidate,
            &EventKind::StewardingQueued {
                mode: previous.mode,
                attempt: new_attempt,
            },
            None,
            None,
        )?
        .ok_or("StewardingQueued event was not recorded")?;
        record_event(
            &tx,
            &candidate,
            &EventKind::StateChanged(next_state),
            None,
            None,
        )?;
        save_candidate(&tx, &candidate)?;

        let row = insert_attempt_row(
            &tx,
            queue_order,
            new_attempt,
            candidate_id,
            previous.mode,
            Some(automation),
            snapshot,
            StewardStatus::Queued,
            now_ms,
        )?;
        commit_change(tx, revision)?;
        Ok(row)
    }

    /// Explicitly binds selected `PendingBacklog` attempts to `(automation, revision)`
    /// after user consent, refreshing verified checkout metadata and moving them
    /// to `StewardStatus::Queued` while preserving their original `queue_order`.
    pub(super) fn apply_automation_to_backlog(
        &mut self,
        automation: (Uuid, u64),
        bindings: &[(CandidateId, StewardCheckoutSnapshot)],
    ) -> Result<Vec<StewardAttempt>, String> {
        let (tx, revision) = self.begin_tx()?;
        let now_ms = crate::chat::now_ms().unwrap_or_default();
        let mut updated = Vec::new();
        for (candidate_id, snapshot) in bindings {
            let candidate = candidate_in_tx(&tx, *candidate_id)?;
            let State::Queued { attempt, .. } = candidate.state else {
                continue;
            };
            let pending: Option<StewardAttempt> = tx
                .query_row(
                    &format!(
                        "SELECT {ATTEMPT_COLUMNS} FROM candidate_steward_attempts
                         WHERE candidate=?1 AND attempt=?2
                           AND status='pending_backlog' AND automation IS NULL"
                    ),
                    params![candidate_id.to_string(), attempt.to_string()],
                    read_attempt_row,
                )
                .optional()
                .map_err(database)?;
            let Some(mut row) = pending else {
                continue;
            };
            let checkout_path = snapshot
                .checkout_path
                .to_str()
                .ok_or("Candidate checkout path must be UTF-8")?;
            let identity_json = snapshot
                .checkout_identity
                .as_ref()
                .map(encode)
                .transpose()?;
            tx.execute(
                "UPDATE candidate_steward_attempts
                 SET automation=?2,
                     automation_revision=?3,
                     checkout_path=?4,
                     checkout_identity=?5,
                     branch=?6,
                     base_branch=?7,
                     reviewed_commit=?8,
                     reviewed_base=?9,
                     status='queued',
                     updated_ms=?10
                 WHERE attempt=?1",
                params![
                    row.attempt.to_string(),
                    automation.0.to_string(),
                    automation.1,
                    checkout_path,
                    identity_json,
                    snapshot.branch,
                    snapshot.base_branch,
                    snapshot.reviewed_commit,
                    snapshot.reviewed_base,
                    now_ms,
                ],
            )
            .map_err(database)?;
            row.automation = Some(automation.0);
            row.automation_revision = Some(automation.1);
            row.checkout_path = snapshot.checkout_path.clone();
            row.checkout_identity = snapshot
                .checkout_identity
                .as_ref()
                .map(|id| id.raw().clone());
            row.branch = snapshot.branch.clone();
            row.base_branch = snapshot.base_branch.clone();
            row.reviewed_commit = snapshot.reviewed_commit.clone();
            row.reviewed_base = snapshot.reviewed_base.clone();
            row.status = StewardStatus::Queued;
            row.updated_ms = now_ms;
            updated.push(row);
        }
        updated.sort_by_key(|row| row.queue_order);
        if !updated.is_empty() {
            commit_change(tx, revision)?;
        }
        Ok(updated)
    }

    pub(super) fn steward_attempt(&self, attempt: Uuid) -> Result<Option<StewardAttempt>, String> {
        read_attempt_by_uuid(self.connection(), attempt)
    }

    /// Returns the candidate if it currently has an active `PendingBacklog`
    /// attempt matching its `State::Queued` attempt ID.
    pub(super) fn pending_backlog_candidate(
        &self,
        candidate_id: CandidateId,
    ) -> Result<Option<Candidate>, String> {
        let candidate = candidate_in_tx(self.connection(), candidate_id)?;
        let State::Queued { attempt, .. } = candidate.state else {
            return Ok(None);
        };
        let exists: bool = self
            .connection()
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM candidate_steward_attempts
                     WHERE candidate=?1 AND attempt=?2
                       AND status='pending_backlog' AND automation IS NULL
                 )",
                params![candidate_id.to_string(), attempt.to_string()],
                |row| row.get(0),
            )
            .map_err(database)?;
        Ok(exists.then_some(candidate))
    }

    /// Active, backlog, and decision-waiting attempts in FIFO `queue_order`
    /// ascending, optionally filtered to one canonical project `.git` path.
    /// Cross-checks `candidates.record` state so a candidate closed or dequeued
    /// by an older v1 daemon never stays stuck in `Status`.
    pub(super) fn steward_status_rows(
        &self,
        project: Option<&Path>,
    ) -> Result<Vec<StewardStatusRow>, String> {
        let project = project
            .map(|path| path.to_str().ok_or("The project path must be UTF-8"))
            .transpose()?;
        let sql = format!(
            "SELECT {ATTEMPT_COLUMNS_QUALIFIED}, json_extract(c.record, '$.title'), c.project
             FROM candidate_steward_attempts a
             JOIN candidates c ON c.id = a.candidate
             WHERE a.status IN ('claiming', 'running', 'queued', 'pending_backlog', 'needs_decision')
               AND (?1 IS NULL OR c.project = ?1)
               AND json_extract(c.record, '$.state') != 'Discarded'
               AND json_type(c.record, '$.state.Promoted') IS NULL
               AND (
                   a.status = 'needs_decision'
                   OR json_extract(c.record, '$.state.Queued.attempt') = a.attempt
               )
             ORDER BY a.queue_order ASC"
        );
        self.connection()
            .prepare(&sql)
            .map_err(database)?
            .query_map([project], |row| {
                let attempt = read_attempt_row(row)?;
                let candidate_title: String = row.get(20)?;
                let candidate_project = PathBuf::from(row.get::<_, String>(21)?);
                Ok(StewardStatusRow {
                    attempt,
                    candidate_title,
                    candidate_project,
                })
            })
            .map_err(database)?
            .collect::<rusqlite::Result<_>>()
            .map_err(database)
    }

    /// All steward attempts for one candidate, newest (`queue_order` DESC) first.
    pub(super) fn steward_history(
        &self,
        candidate_id: CandidateId,
    ) -> Result<Vec<StewardAttempt>, String> {
        let sql = format!(
            "SELECT {ATTEMPT_COLUMNS}
             FROM candidate_steward_attempts
             WHERE candidate=?1
             ORDER BY queue_order DESC"
        );
        self.connection()
            .prepare(&sql)
            .map_err(database)?
            .query_map([candidate_id.to_string()], read_attempt_row)
            .map_err(database)?
            .collect::<rusqlite::Result<_>>()
            .map_err(database)
    }
}

/// Atomically reconciles `candidate_steward_attempts` inside `Store::edit`
/// whenever a candidate transitions out of `State::Queued` or becomes
/// `State::Discarded` / `State::Promoted`.
pub(super) fn reconcile_candidate_transition(
    tx: &Transaction<'_>,
    candidate_id: CandidateId,
    previous: &State,
    next: &State,
    now_ms: u64,
) -> Result<(), String> {
    if previous == next {
        return Ok(());
    }
    match next {
        State::Discarded => {
            tx.execute(
                "UPDATE candidate_steward_attempts
                 SET status='cancelled', updated_ms=?2
                 WHERE candidate=?1
                   AND status NOT IN ('succeeded', 'failed', 'cancelled')",
                params![candidate_id.to_string(), now_ms],
            )
            .map_err(database)?;
        }
        State::Promoted { .. } => {
            if let State::Queued { attempt, .. } = previous {
                tx.execute(
                    "UPDATE candidate_steward_attempts
                     SET status='succeeded', updated_ms=?3
                     WHERE candidate=?1 AND attempt=?2
                       AND status NOT IN ('succeeded', 'failed', 'cancelled')",
                    params![candidate_id.to_string(), attempt.to_string(), now_ms],
                )
                .map_err(database)?;
            }
            tx.execute(
                "UPDATE candidate_steward_attempts
                 SET status='cancelled', updated_ms=?2
                 WHERE candidate=?1
                   AND status NOT IN ('succeeded', 'failed', 'cancelled')",
                params![candidate_id.to_string(), now_ms],
            )
            .map_err(database)?;
        }
        State::Open => {
            if let State::Queued { mode, attempt } = previous {
                let status = match mode {
                    StewardMode::Soft => "succeeded",
                    StewardMode::Merge => "failed",
                };
                tx.execute(
                    "UPDATE candidate_steward_attempts
                     SET status=?3, updated_ms=?4
                     WHERE candidate=?1 AND attempt=?2
                       AND status NOT IN ('succeeded', 'failed', 'cancelled')",
                    params![
                        candidate_id.to_string(),
                        attempt.to_string(),
                        status,
                        now_ms
                    ],
                )
                .map_err(database)?;
            }
        }
        State::Queued { .. } => {}
    }
    Ok(())
}

const ATTEMPT_COLUMNS: &str = "queue_order, attempt, candidate, mode, automation, \
    automation_revision, checkout_path, checkout_identity, branch, base_branch, \
    reviewed_commit, reviewed_base, status, firing_id, agent_id, run_id, \
    decision, evidence, created_ms, updated_ms";

const ATTEMPT_COLUMNS_QUALIFIED: &str = "a.queue_order, a.attempt, a.candidate, a.mode, \
    a.automation, a.automation_revision, a.checkout_path, a.checkout_identity, a.branch, \
    a.base_branch, a.reviewed_commit, a.reviewed_base, a.status, a.firing_id, a.agent_id, \
    a.run_id, a.decision, a.evidence, a.created_ms, a.updated_ms";

#[allow(clippy::too_many_arguments)]
fn insert_attempt_row(
    tx: &Transaction<'_>,
    queue_order: i64,
    attempt: Uuid,
    candidate_id: CandidateId,
    mode: StewardMode,
    automation: Option<(Uuid, u64)>,
    snapshot: &StewardCheckoutSnapshot,
    status: StewardStatus,
    now_ms: u64,
) -> Result<StewardAttempt, String> {
    let checkout_path = snapshot
        .checkout_path
        .to_str()
        .ok_or("Candidate checkout path must be UTF-8")?;
    let identity_json = snapshot
        .checkout_identity
        .as_ref()
        .map(encode)
        .transpose()?;
    tx.execute(
        "INSERT INTO candidate_steward_attempts(
             queue_order, attempt, candidate, mode, automation, automation_revision,
             checkout_path, checkout_identity, branch, base_branch, reviewed_commit,
             reviewed_base, status, firing_id, agent_id, run_id, decision, evidence,
             created_ms, updated_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, NULL, NULL, NULL, NULL, NULL, ?14, ?15)",
        params![
            queue_order,
            attempt.to_string(),
            candidate_id.to_string(),
            mode.as_str(),
            automation.map(|(id, _)| id.to_string()),
            automation.map(|(_, rev)| rev),
            checkout_path,
            identity_json,
            snapshot.branch,
            snapshot.base_branch,
            snapshot.reviewed_commit,
            snapshot.reviewed_base,
            status.as_str(),
            now_ms,
            now_ms,
        ],
    )
    .map_err(database)?;
    Ok(StewardAttempt {
        queue_order,
        attempt,
        candidate: candidate_id,
        mode,
        automation: automation.map(|(id, _)| id),
        automation_revision: automation.map(|(_, rev)| rev),
        checkout_path: snapshot.checkout_path.clone(),
        checkout_identity: snapshot
            .checkout_identity
            .as_ref()
            .map(|id| id.raw().clone()),
        branch: snapshot.branch.clone(),
        base_branch: snapshot.base_branch.clone(),
        reviewed_commit: snapshot.reviewed_commit.clone(),
        reviewed_base: snapshot.reviewed_base.clone(),
        status,
        firing_id: None,
        agent_id: None,
        run_id: None,
        decision: None,
        evidence: None,
        created_ms: now_ms,
        updated_ms: now_ms,
    })
}

fn find_queued_event_sequence(
    tx: &Transaction<'_>,
    candidate_id: CandidateId,
    attempt: Uuid,
) -> Result<Option<i64>, String> {
    tx.query_row(
        "SELECT sequence FROM events
         WHERE candidate=?1
           AND json_extract(kind, '$.StewardingQueued.attempt') = ?2
         ORDER BY sequence DESC LIMIT 1",
        params![candidate_id.to_string(), attempt.to_string()],
        |row| row.get(0),
    )
    .optional()
    .map_err(database)
}

fn read_attempt_by_uuid(
    db: &rusqlite::Connection,
    attempt: Uuid,
) -> Result<Option<StewardAttempt>, String> {
    db.query_row(
        &format!("SELECT {ATTEMPT_COLUMNS} FROM candidate_steward_attempts WHERE attempt=?1"),
        [attempt.to_string()],
        read_attempt_row,
    )
    .optional()
    .map_err(database)
}

fn parse_uuid_col(raw: String, index: usize) -> rusqlite::Result<Uuid> {
    Uuid::parse_str(&raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

fn parse_opt_uuid_col(raw: Option<String>, index: usize) -> rusqlite::Result<Option<Uuid>> {
    raw.map(|value| parse_uuid_col(value, index)).transpose()
}

fn read_attempt_row(row: &Row<'_>) -> rusqlite::Result<StewardAttempt> {
    let mode_raw: String = row.get(3)?;
    let mode = StewardMode::from_str_name(&mode_raw).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            3,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::other(format!(
                "unknown steward mode: {mode_raw}"
            ))),
        )
    })?;
    let status_raw: String = row.get(12)?;
    let status = StewardStatus::from_str_name(&status_raw).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            12,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::other(format!(
                "unknown steward status: {status_raw}"
            ))),
        )
    })?;
    let identity_raw: Option<String> = row.get(7)?;
    let checkout_identity = identity_raw
        .map(|json| {
            serde_json::from_str::<target::Identity>(&json)
                .map(|id| id.raw().clone())
                .map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        7,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })
        })
        .transpose()?;
    let decision: Option<StewardDecision> = row
        .get::<_, Option<String>>(16)?
        .map(|json| {
            serde_json::from_str(&json).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    16,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        })
        .transpose()?;
    let evidence: Option<StewardEvidence> = row
        .get::<_, Option<String>>(17)?
        .map(|json| {
            serde_json::from_str(&json).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    17,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        })
        .transpose()?;
    Ok(StewardAttempt {
        queue_order: row.get(0)?,
        attempt: parse_uuid_col(row.get(1)?, 1)?,
        candidate: parse_uuid_col(row.get(2)?, 2)?,
        mode,
        automation: parse_opt_uuid_col(row.get(4)?, 4)?,
        automation_revision: row.get(5)?,
        checkout_path: PathBuf::from(row.get::<_, String>(6)?),
        checkout_identity,
        branch: row.get(8)?,
        base_branch: row.get(9)?,
        reviewed_commit: row.get(10)?,
        reviewed_base: row.get(11)?,
        status,
        firing_id: parse_opt_uuid_col(row.get(13)?, 13)?,
        agent_id: parse_opt_uuid_col(row.get(14)?, 14)?.map(crate::model::AgentId::from),
        run_id: parse_opt_uuid_col(row.get(15)?, 15)?,
        decision,
        evidence,
        created_ms: row.get(18)?,
        updated_ms: row.get(19)?,
    })
}
