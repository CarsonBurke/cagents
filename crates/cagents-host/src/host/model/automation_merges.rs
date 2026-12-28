//! What automations started by a pull request merging keep: when each was
//! last turned on, so a merge from before then starts nothing, and the merges
//! each has started for, so none starts it twice, however long its history
//! is kept.

use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use uuid::Uuid;

use super::Registry;
use crate::automations::{
    Automation, Definition, Firing, PromptScope, Trigger, TriggerId, When, builtin, merges,
};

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
    /// Its trigger. One with several is listed once for each.
    pub(crate) trigger: TriggerId,
    /// Its own project.
    pub(crate) repository: std::path::PathBuf,
    pub(crate) scope: PromptScope,
    /// When it was last turned on with this trigger, other than after it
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

/// Keeps `automation`, as it was just written, armed since `armed_ms`, or from
/// that write if it began to listen by it. The triggers of the table see only
/// the first trigger of a bot.
pub(super) fn keep_armed(
    db: &Connection,
    automation: &Automation,
    armed_ms: Option<i64>,
) -> Result<(), String> {
    match armed_ms {
        Some(armed_ms) => keep_arm(db, automation.id, armed_ms),
        None if automation.enabled && automation.definition.has_pull_request_merged() => {
            let now = i64::try_from(automation.updated_ms).unwrap_or(i64::MAX);
            keep_arm(db, automation.id, now)
        }
        None => Ok(()),
    }
}

/// Has `automation` listen only from when it is next turned on.
pub(super) fn disarm(db: &Connection, automation: Uuid) -> Result<(), String> {
    db.execute(
        "DELETE FROM automation_merge_arms WHERE automation = ?1",
        [automation.to_string()],
    )
    .map_err(|error| error.to_string())?;
    keep_later(db, automation, &Later::new())
}

/// The merge triggers of a bot that listen from later than the bot does, which
/// was armed already when they were added or changed: from when, or `None` until
/// the bot is next turned on.
type Later = BTreeMap<TriggerId, Option<u64>>;

/// Where a record has them. No release that doesn't know them removes them.
const LATER: &str = "$.merge_arms";

fn later(db: &Connection, automation: Uuid) -> Result<Later, String> {
    let kept: Option<String> = db
        .prepare_cached("SELECT json_extract(record, ?2) FROM automations WHERE id = ?1")
        .and_then(|mut query| query.query_row([&automation.to_string(), LATER], |row| row.get(0)))
        .map_err(|error| error.to_string())?;
    read_later(kept.as_deref())
}

fn read_later(kept: Option<&str>) -> Result<Later, String> {
    kept.map_or_else(
        || Ok(Later::new()),
        |kept| {
            serde_json::from_str(kept).map_err(|error| {
                format!("Since when a bot listens for merges can't be read: {error}")
            })
        },
    )
}

fn keep_later(db: &Connection, automation: Uuid, later: &Later) -> Result<(), String> {
    let id = automation.to_string();
    if later.is_empty() {
        db.prepare_cached(
            "UPDATE automations SET record = json_remove(record, ?2)
             WHERE id = ?1 AND json_type(record, ?2) IS NOT NULL",
        )
        .and_then(|mut update| update.execute([&id, LATER]))
    } else {
        let later = serde_json::to_string(later).map_err(|error| error.to_string())?;
        db.prepare_cached(
            "UPDATE automations SET record = json_set(record, ?2, json(?3)) WHERE id = ?1",
        )
        .and_then(|mut update| update.execute([&id, LATER, &later]))
    }
    .map(drop)
    .map_err(|error| error.to_string())
}

/// Has `automation`, edited from `previous`, still owe the merges that the
/// triggers it kept are armed for, and those of a new or changed one only from
/// when it is next turned on.
pub(super) fn edited(
    db: &Connection,
    automation: &Automation,
    previous: &Definition,
) -> Result<(), String> {
    let definition = &automation.definition;
    // One started by its own project's merges never listened to those of the
    // project it moves to.
    let moved = previous.agent.target.repository != definition.agent.target.repository;
    let (kept, new): (Vec<_>, Vec<_>) = merge_triggers(definition).partition(|(id, scope)| {
        previous.trigger(*id) == definition.trigger(*id)
            && !(moved && *scope == PromptScope::Project)
    });
    if kept.is_empty() {
        return disarm(db, automation.id);
    }
    let mut later = later(db, automation.id)?;
    later.retain(|id, _| kept.iter().any(|(kept, _)| kept == id));
    later.extend(new.into_iter().map(|(id, _)| (id, None)));
    keep_later(db, automation.id, &later)
}

/// Has the triggers that waited for `automation` to be turned on listen from
/// `now_ms`.
pub(super) fn arm_new(db: &Connection, automation: Uuid, now_ms: u64) -> Result<(), String> {
    let mut later = later(db, automation)?;
    if later.values().all(Option::is_some) {
        return Ok(());
    }
    for armed in later.values_mut() {
        armed.get_or_insert(now_ms);
    }
    keep_later(db, automation, &later)
}

fn merge_triggers(definition: &Definition) -> impl Iterator<Item = (TriggerId, PromptScope)> + '_ {
    definition.triggers().filter_map(|(id, when)| match when {
        When::PullRequestMerged { scope } => Some((id, *scope)),
        _ => None,
    })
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
    /// Every automation a merge starts now, with each trigger that has it.
    pub(crate) fn merge_listeners(&self) -> Result<Vec<Listener>, String> {
        type Row = (String, Option<i64>, Option<String>);
        let rows: Vec<Row> = self
            .db
            .prepare_cached(&format!(
                "SELECT a.record, m.armed_ms, json_extract(a.record, '{LATER}')
                 FROM automations a
                 LEFT JOIN automation_merge_arms m ON m.automation = a.id
                 WHERE a.deleted_ms IS NULL AND a.enabled = 1 AND {}",
                super::automations::has_trigger("a.record", "pull_request_merged")
            ))
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                    .collect::<rusqlite::Result<_>>()
            })
            .map_err(|error| error.to_string())?;
        let mut listeners = Vec::new();
        for (record, armed_ms, later) in rows {
            let Ok(automation) = serde_json::from_str::<Automation>(&record) else {
                continue;
            };
            let later = read_later(later.as_deref())?;
            // One turned on by a release that doesn't look for it past a bot's
            // first trigger isn't armed. It listens from its last change.
            let armed_ms = armed_ms.map_or(automation.updated_ms, |armed| armed.max(0) as u64);
            for (trigger, scope) in merge_triggers(&automation.definition) {
                let armed_ms = match later.get(&trigger) {
                    None => armed_ms,
                    Some(Some(later)) => armed_ms.max(*later),
                    // As above: turned on by one that doesn't know of it.
                    Some(None) => armed_ms.max(automation.updated_ms),
                };
                listeners.push(Listener {
                    id: automation.id,
                    execution_revision: automation.execution_revision,
                    trigger,
                    repository: automation.definition.agent.target.repository.clone(),
                    scope,
                    armed_ms,
                    busy: automation.active_firing.is_some() || automation.blocked.is_some(),
                });
            }
        }
        // As for a prompt, one for the project itself before one for them all.
        listeners.sort_by_key(|listener| (listener.id, listener.scope, listener.trigger));
        Ok(listeners)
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
