//! What automations started by a pull request merging keep: when each was
//! last turned on, so a merge from before then starts nothing, and the merges
//! each has started for, so none starts it twice, however long its history
//! is kept.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use uuid::Uuid;

use super::Registry;
use crate::automations::{Automation, Firing, PromptScope, Trigger, When, builtin, merges};

/// Whether a row of `automations`, as `row`, is listening for merges now.
const LISTENING: &str = "{row}.enabled = 1 AND {row}.deleted_ms IS NULL
    AND json_type({row}.record, '$.definition.pull_request_merged') = 'object'";

fn listening(row: &str) -> String {
    LISTENING.replace("{row}", row)
}

/// Schema 63. An automation is armed from the moment it starts listening:
/// it is turned on as one a merge starts, or one already on becomes one.
/// Triggers keep this beside every write of `automations`, so no path that
/// turns one on can forget it. They can't tell who turned one off, which
/// [`keep_arm`] makes up for. A start is kept until its automation is gone,
/// as a merge happens once.
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<(), String> {
    let (new, old) = (listening("NEW"), listening("OLD"));
    tx.execute_batch(&format!(
        "CREATE TABLE automation_merge_arms (
             automation TEXT PRIMARY KEY REFERENCES automations(id) ON DELETE CASCADE,
             armed_ms INTEGER NOT NULL
         ) STRICT;
         CREATE TABLE automation_merge_starts (
             automation TEXT NOT NULL REFERENCES automations(id) ON DELETE CASCADE,
             occurrence TEXT NOT NULL,
             PRIMARY KEY(automation, occurrence)
         ) STRICT, WITHOUT ROWID;
         CREATE TRIGGER automation_merge_arm_added AFTER INSERT ON automations
             WHEN {new}
         BEGIN
             INSERT OR REPLACE INTO automation_merge_arms(automation, armed_ms)
                 VALUES (NEW.id, NEW.updated_ms);
         END;
         CREATE TRIGGER automation_merge_arm AFTER UPDATE OF enabled, deleted_ms, record
             ON automations WHEN ({new}) AND NOT ({old})
         BEGIN
             INSERT OR REPLACE INTO automation_merge_arms(automation, armed_ms)
                 VALUES (NEW.id, NEW.updated_ms);
         END;
         CREATE TRIGGER automation_merge_disarm AFTER UPDATE OF enabled, deleted_ms, record
             ON automations WHEN ({old}) AND NOT ({new})
         BEGIN
             DELETE FROM automation_merge_arms WHERE automation = NEW.id;
         END;"
    ))
    .map_err(|error| error.to_string())
}

/// Undoes [`migrate`] for an older daemon, which knows no merges: like
/// schema 60's conversion of an automation an event started, each one a
/// merge starts becomes a removed one, its history kept, with a schedule it
/// never runs on, and its runs read as runs started by hand. The built-in
/// the older daemon doesn't know is forgotten, so it is offered again after
/// an upgrade.
pub(super) fn downgrade(tx: &Transaction<'_>) -> Result<(), String> {
    let key = builtin::MERGED_WORKTREES;
    let merged = |column: &str, path: &str| {
        format!(
            "json_valid({column}) AND json_type({column}, '{path}.pull_request_merged') = 'object'"
        )
    };
    let mut batch = format!(
        "DROP TRIGGER automation_merge_arm_added;
         DROP TRIGGER automation_merge_arm;
         DROP TRIGGER automation_merge_disarm;
         DROP TABLE automation_merge_starts;
         DROP TABLE automation_merge_arms;
         UPDATE automation_firings SET record = json_set(json_remove(record, '$.trigger'),
             '$.trigger', json_object('manual', json_object('request',
                 json_extract(record, '$.trigger.pull_request_merged.request'))))
             WHERE json_valid(record)
               AND json_type(record, '$.trigger.pull_request_merged') IS NOT NULL;
         UPDATE automations SET enabled = 0, next_due_ms = NULL, active_firing = NULL,
             deleted_ms = COALESCE(deleted_ms, updated_ms),
             record = json_set(record, '$.enabled', json('false'), '$.next', NULL,
                 '$.active_firing', NULL),
             summary = CASE WHEN json_valid(summary) THEN json_set(summary,
                 '$.enabled', json('false'), '$.next', NULL, '$.active_firing', NULL)
                 ELSE summary END
             WHERE {};
         UPDATE automations SET summary = json_remove(summary, '$.event')
             WHERE json_valid(summary)
               AND json_type(summary, '$.event.pull_request_merged') IS NOT NULL;
         UPDATE automations SET builtin = NULL WHERE builtin = '{key}';
         UPDATE automations SET summary = json_remove(summary, '$.builtin')
             WHERE json_valid(summary) AND json_extract(summary, '$.builtin.key') = '{key}';
         DELETE FROM automation_builtins_added WHERE key = '{key}';",
        merged("record", "$.definition"),
    );
    for (table, column, path) in super::automations::DEFINITIONS {
        batch.push_str(&format!(
            "UPDATE {table} SET {column} = json_remove(json_set({column}, '{path}.schedule',
                 json('{never}')), '{path}.pull_request_merged')
                 WHERE {};
             UPDATE {table} SET {column} = json_remove({column}, '{path}.builtin')
                 WHERE json_valid({column})
                   AND json_extract({column}, '{path}.builtin.key') = '{key}';",
            merged(column, path),
            never = super::automations::NEVER,
        ));
    }
    tx.execute_batch(&batch).map_err(|error| error.to_string())
}

/// An automation a merge starts now: on, started by
/// [`When::PullRequestMerged`], and not removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Listener {
    pub(crate) id: Uuid,
    pub(crate) execution_revision: u64,
    /// Its own project.
    pub(crate) repository: std::path::PathBuf,
    pub(crate) scope: PromptScope,
    /// When it was last turned on as one a merge starts, other than after it
    /// stopped by itself.
    pub(crate) armed_ms: u64,
    /// A run of it is still active or interrupted, so a merge waits.
    pub(crate) busy: bool,
}

impl Listener {
    /// Whether a merge in `project` starts it.
    pub(crate) fn covers(&self, project: &std::path::Path) -> bool {
        match self.scope {
            PromptScope::Everywhere => true,
            PromptScope::Project => project == self.repository,
        }
    }
}

/// When `automation` was armed, whether or not it listens now.
pub(super) fn armed(db: &Connection, automation: Uuid) -> Result<Option<i64>, String> {
    db.query_row(
        "SELECT armed_ms FROM automation_merge_arms WHERE automation = ?1",
        [automation.to_string()],
        |row| row.get(0),
    )
    .optional()
    .map_err(|error| error.to_string())
}

/// Keeps `automation` armed since `armed_ms` over a write that stopped it or
/// turned it on again. One that stopped at a run it can't go on from still
/// owes the merges since then, so they start it once it is on again. The
/// person turning it off, or changing what starts it, [disarms](disarm) it.
pub(super) fn keep_arm(db: &Connection, automation: Uuid, armed_ms: i64) -> Result<(), String> {
    db.execute(
        "INSERT OR REPLACE INTO automation_merge_arms(automation, armed_ms) VALUES (?1, ?2)",
        params![automation.to_string(), armed_ms],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

/// Has `automation` listen only from when it is next turned on.
pub(super) fn disarm(db: &Connection, automation: Uuid) -> Result<(), String> {
    db.execute(
        "DELETE FROM automation_merge_arms WHERE automation = ?1",
        [automation.to_string()],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

/// Whether the merge `occurrence` already started `automation`.
pub(super) fn started(
    tx: &Transaction<'_>,
    automation: Uuid,
    occurrence: &str,
) -> Result<bool, String> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM automation_merge_starts
             WHERE automation = ?1 AND occurrence = ?2)",
        params![automation.to_string(), occurrence],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

/// Records that the merge `occurrence` started `automation`, in the
/// transaction that claims its run.
pub(super) fn start(
    tx: &Transaction<'_>,
    automation: Uuid,
    occurrence: &str,
) -> Result<(), String> {
    tx.execute(
        "INSERT INTO automation_merge_starts(automation, occurrence) VALUES (?1, ?2)",
        params![automation.to_string(), occurrence],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

/// Forgets that the merge `firing` is about started its automation, which
/// stopped before anything was sent, so that merge starts it once it is on
/// again.
pub(super) fn unstart(tx: &Transaction<'_>, firing: &Firing) -> Result<(), String> {
    let Trigger::PullRequestMerged {
        repository, number, ..
    } = &firing.trigger
    else {
        return Ok(());
    };
    tx.execute(
        "DELETE FROM automation_merge_starts WHERE automation = ?1 AND occurrence = ?2",
        params![
            firing.automation.to_string(),
            merges::occurrence(repository, *number)
        ],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

impl Registry {
    /// Every automation a merge starts now.
    pub(crate) fn merge_listeners(&self) -> Result<Vec<Listener>, String> {
        let rows: Vec<(String, i64)> = self
            .db
            .prepare_cached(
                "SELECT a.record, m.armed_ms FROM automations a
                 JOIN automation_merge_arms m ON m.automation = a.id
                 WHERE a.deleted_ms IS NULL AND a.enabled = 1",
            )
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()
            })
            .map_err(|error| error.to_string())?;
        Ok(rows
            .into_iter()
            .filter_map(|(record, armed_ms)| {
                let automation = serde_json::from_str::<Automation>(&record).ok()?;
                let When::PullRequestMerged { scope } = automation.definition.when else {
                    return None;
                };
                Some(Listener {
                    id: automation.id,
                    execution_revision: automation.execution_revision,
                    repository: automation.definition.agent.target.repository,
                    scope,
                    armed_ms: u64::try_from(armed_ms).ok()?,
                    busy: automation.active_firing.is_some() || automation.blocked.is_some(),
                })
            })
            .collect())
    }

    /// Which of `occurrences` `automation` has already started for.
    pub(crate) fn merges_started(
        &self,
        automation: Uuid,
        occurrences: &[String],
    ) -> Result<std::collections::BTreeSet<String>, String> {
        let occurrences = serde_json::to_string(occurrences).map_err(|error| error.to_string())?;
        self.db
            .prepare_cached(
                "SELECT occurrence FROM automation_merge_starts
                 WHERE automation = ?1 AND occurrence IN (SELECT value FROM json_each(?2))",
            )
            .and_then(|mut statement| {
                statement
                    .query_map(params![automation.to_string(), occurrences], |row| {
                        row.get(0)
                    })?
                    .collect::<rusqlite::Result<_>>()
            })
            .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests;
