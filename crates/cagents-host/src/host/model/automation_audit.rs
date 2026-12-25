//! Lifecycle receipts share the exact state transaction. No inferred history,
//! user-supplied actor, diagnostic, prompt or environment enters this table.
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use uuid::Uuid;

use super::Registry;
use crate::agent_execution::Lineage;
use crate::automations::{
    Automation, Firing, LifecycleCause, LifecycleEvent, LifecyclePage, MAX_HISTORY_PAGE,
    MAX_LIFECYCLE_EVENTS, StartProblem,
};

/// When a change is made, and the agent that makes it, where the person
/// doesn't. A time alone is the person's change, or the system's.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Change {
    pub at_ms: u64,
    pub by: Option<Lineage>,
}

impl From<u64> for Change {
    fn from(at_ms: u64) -> Self {
        Self { at_ms, by: None }
    }
}

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<(), String> {
    // Deliberately do not manufacture events for existing definitions.
    tx.execute_batch(
        "CREATE TABLE automation_lifecycle (
            sequence INTEGER PRIMARY KEY AUTOINCREMENT,
            automation TEXT NOT NULL REFERENCES automations(id),
            repository TEXT NOT NULL,
            record TEXT NOT NULL
         ) STRICT;
         CREATE INDEX automation_lifecycle_pages ON automation_lifecycle(automation, sequence DESC);
         CREATE INDEX automation_lifecycle_scoped ON automation_lifecycle(automation, repository, sequence DESC);",
    )
    .map_err(|error| error.to_string())
}

pub(super) fn record(
    tx: &Transaction<'_>,
    automation: &Automation,
    cause: LifecycleCause,
    firing: Option<Uuid>,
) -> Result<(), String> {
    record_by(tx, automation, cause, firing, None)
}

/// As [`record`], for a change that `by_agent` made where it is an agent's.
pub(super) fn record_by(
    tx: &Transaction<'_>,
    automation: &Automation,
    cause: LifecycleCause,
    firing: Option<Uuid>,
    by_agent: Option<Lineage>,
) -> Result<(), String> {
    let event = LifecycleEvent {
        sequence: 0, // The committed row supplies its unique monotonic sequence.
        automation: automation.id,
        revision: automation.revision,
        occurred_ms: automation.updated_ms,
        cause,
        actor: cause.actor(),
        enabled: automation.enabled,
        blocked: automation.blocked.is_some(),
        firing,
        by_agent,
    };
    tx.execute(
        "INSERT INTO automation_lifecycle(automation,repository,record) VALUES(?1,?2,?3)",
        params![
            automation.id.to_string(),
            super::repository_key(&automation.definition.agent.target.repository)?,
            serde_json::to_string(&event).map_err(|e| e.to_string())?
        ],
    )
    .map_err(|error| error.to_string())?;
    if super::automation_notifications::resolves_retired_attention(cause) {
        super::automation_notifications::retire_before(tx, automation.id, tx.last_insert_rowid())?;
    }
    tx.execute(
        "DELETE FROM automation_lifecycle WHERE automation=?1 AND sequence NOT IN
         (SELECT sequence FROM automation_lifecycle WHERE automation=?1 ORDER BY sequence DESC LIMIT ?2)",
        params![automation.id.to_string(), MAX_LIFECYCLE_EVENTS],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

/// Why the system paused automation `id`, which is off, and what to do about
/// it. None where its owner paused it, where what is wrong now isn't what
/// paused it, where a run has started since, or where its definition changed
/// since the run that couldn't start. What it was `blocked` over is done with
/// once no run is `held` either.
pub(super) fn why_paused(
    db: &Connection,
    id: Uuid,
    blocked: bool,
    held: bool,
) -> Result<Option<String>, String> {
    let mut query = db
        .prepare_cached(
            "SELECT record FROM automation_lifecycle WHERE automation=?1 ORDER BY sequence DESC",
        )
        .map_err(|error| error.to_string())?;
    let mut receipts = query
        .query([id.to_string()])
        .map_err(|error| error.to_string())?;
    // The pause is nearly always the newest receipt, or the one before it.
    let mut unreadable = None;
    let pause = crate::automations::system_pause(std::iter::from_fn(|| {
        let receipt = match receipts.next() {
            Ok(None) => return None,
            Ok(Some(row)) => row
                .get::<_, String>(0)
                .map_err(|error| error.to_string())
                .and_then(|record| {
                    serde_json::from_str::<LifecycleEvent>(&record)
                        .map_err(|error| error.to_string())
                }),
            Err(error) => Err(error.to_string()),
        };
        receipt.map_err(|error| unreadable = Some(error)).ok()
    }));
    if let Some(error) = unreadable {
        return Err(error);
    }
    let Some(pause) = pause else {
        return Ok(None);
    };
    if !blocked && ran_since(db, &pause)? {
        return Ok(None);
    }
    let why = match (blocked, pause.cause.blocks()) {
        (true, false) => None,
        (false, true) if held => None,
        (false, true) => Some(crate::automations::NOTHING_HOLDS_IT),
        _ if pause.cause == LifecycleCause::StartPaused => {
            let Some(stopped_by) = current_start_problem(db, &pause)? else {
                return Ok(None);
            };
            pause.cause.why_paused(stopped_by)
        }
        _ => pause.cause.why_paused(None),
    };
    Ok(why.map(str::to_owned))
}

/// Whether a run accepted after `pause`, as one started by hand, got to work.
fn ran_since(db: &Connection, pause: &LifecycleEvent) -> Result<bool, String> {
    db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM automation_firings WHERE automation=?1 AND created_ms>?2
         AND json_extract(record,'$.started_ms') IS NOT NULL)",
    )
    .and_then(|mut query| {
        query.query_row(
            params![pause.automation.to_string(), pause.occurred_ms],
            |row| row.get(0),
        )
    })
    .map_err(|error| error.to_string())
}

/// What kept the run named by `pause` from starting, itself None for a run
/// from before that was recorded. None if the run is gone from the history, or
/// the automation no longer runs what it ran then.
fn current_start_problem(
    db: &Connection,
    pause: &LifecycleEvent,
) -> Result<Option<Option<StartProblem>>, String> {
    let Some(firing) = pause.firing else {
        return Ok(None);
    };
    let record: Option<String> = db
        .query_row(
            "SELECT f.record FROM automation_firings f JOIN automations a ON a.id=f.automation
             WHERE f.id=?1
               AND json_extract(f.record,'$.revision')=json_extract(a.record,'$.execution_revision')",
            [firing.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    record
        .map(|record| {
            serde_json::from_str::<Firing>(&record)
                .map(|firing| firing.start_problem())
                .map_err(|error| error.to_string())
        })
        .transpose()
}

impl Registry {
    /// Includes tombstones, allowing same-project audit after removal without
    /// returning the removed definition or any launch configuration.
    pub(crate) fn automation_audit_repository(
        &self,
        id: Uuid,
    ) -> Result<std::path::PathBuf, String> {
        self.db
            .query_row(
                "SELECT repository FROM automations WHERE id=?1",
                [id.to_string()],
                |row| row.get::<_, String>(0).map(std::path::PathBuf::from),
            )
            .map_err(|_| "Automation was not found".to_owned())
    }

    pub(crate) fn automation_audit(
        &self,
        id: Uuid,
        before: Option<u64>,
        limit: usize,
    ) -> Result<LifecyclePage, String> {
        // A consistent read transaction keeps retention/creation evidence and
        // this page at one snapshot across independent writer connections.
        let tx = self.db.unchecked_transaction().map_err(|e| e.to_string())?;
        self.automation_audit_repository(id)?;
        let page = read_page(&tx, id, before, limit, None)?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(page)
    }

    /// Historical receipts retain their project scope when a management edit
    /// moves the definition. A caller may inspect its own retained history,
    /// never receipts that were committed in the destination/source project.
    pub(in crate::host) fn project_automation_audit(
        &self,
        repository: &std::path::Path,
        id: Uuid,
        before: Option<u64>,
        limit: usize,
    ) -> Result<LifecyclePage, super::AuthorityError> {
        let repository = super::repository_key(repository)?;
        let tx = self.db.unchecked_transaction().map_err(|e| e.to_string())?;
        let allowed: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM automations WHERE id=?1 AND repository=?2)
             OR EXISTS(SELECT 1 FROM automation_lifecycle WHERE automation=?1 AND repository=?2)",
                params![id.to_string(), repository],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        if !allowed {
            return Err(super::AuthorityError::Denied(
                "Hosted conversations can inspect automations only in their own project".into(),
            ));
        }
        let page = read_page(&tx, id, before, limit, Some(repository))?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(page)
    }
}

fn read_page(
    db: &Connection,
    id: Uuid,
    before: Option<u64>,
    limit: usize,
    repository: Option<&str>,
) -> Result<LifecyclePage, String> {
    let before = before
        .map(i64::try_from)
        .transpose()
        .map_err(|_| "Invalid lifecycle cursor")?;
    let limit = limit.clamp(1, MAX_HISTORY_PAGE);
    let mut query = db
        .prepare(
            "SELECT sequence,record FROM automation_lifecycle WHERE automation=?1
         AND (?2 IS NULL OR sequence < ?2) AND (?4 IS NULL OR repository=?4)
         ORDER BY sequence DESC LIMIT ?3",
        )
        .map_err(|e| e.to_string())?;
    let rows = query
        .query_map(
            params![id.to_string(), before, limit + 1, repository],
            |row| Ok((row.get::<_, u64>(0)?, row.get::<_, String>(1)?)),
        )
        .map_err(|e| e.to_string())?;
    let mut events = rows
        .map(|row| {
            let (sequence, record) = row.map_err(|e| e.to_string())?;
            let mut event: LifecycleEvent =
                serde_json::from_str(&record).map_err(|e| e.to_string())?;
            if event.automation != id || event.actor != event.cause.actor() {
                return Err("Stored lifecycle receipt identity is invalid".into());
            }
            event.sequence = sequence;
            Ok(event)
        })
        .collect::<Result<Vec<_>, String>>()?;
    let more = events.len() > limit;
    events.truncate(limit);
    let next = more.then(|| events.last().unwrap().sequence);
    let creation_recorded: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM automation_lifecycle WHERE automation=?1
         AND json_extract(record,'$.cause')='created' AND (?2 IS NULL OR repository=?2))",
            params![id.to_string(), repository],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    Ok(LifecyclePage {
        events,
        next,
        earlier_events_unavailable: !creation_recorded,
    })
}
