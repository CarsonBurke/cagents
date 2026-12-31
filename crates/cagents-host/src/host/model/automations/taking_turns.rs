//! Bots on a store that releases take turns on. One from before a trigger is
//! kept from meeting it, and what it left out of date is put right once this
//! release has the store again.

use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::Value;

use super::{
    DEFINITIONS, NEVER, channel_in_project, decode, encode, keep_execution_revision, last_state,
    project_is_open, require_one_builtin, row_exists, stop_with_project, write_automation,
};
use crate::{
    automations::{Automation, Definition, Summary},
    host::model::records::keep_unknown,
};

/// The triggers that no release from before schema 73 knows. One saved
/// automation such a release can't read stops it listing or starting any.
const TRIGGERS: [&str; 3] = ["external", "shell_command", "new_candidates"];

/// Which of `automations`, as `a`, one of [`TRIGGERS`] starts.
pub(in crate::host::model) const TRIGGERED: &str =
    "(json_type(a.record, '$.definition.external') = 'object'
      OR json_type(a.record, '$.definition.shell_command') = 'object'
      OR json_type(a.record, '$.definition.new_candidates') = 'object')";

/// Hides what one of [`TRIGGERS`] starts from an older daemon: an automation
/// becomes a removed one, its history kept, on a schedule it never runs on, and
/// a request waits unlisted. What each was is set aside in the same record,
/// where that daemon neither reads nor changes it, for [`resume`].
pub(in crate::host::model) fn set_aside(tx: &Transaction<'_>) -> Result<(), String> {
    // Removed as of now, so its history stays as long as that of any other.
    let now_ms =
        crate::chat::now_ms().map_or_else(|| "updated_ms".to_owned(), |now| now.to_string());
    let mut batch = String::new();
    for trigger in TRIGGERS {
        batch.push_str(&format!(
            "UPDATE automations SET enabled = 0, next_due_ms = NULL, active_firing = NULL,
                 deleted_ms = {now_ms},
                 record = json_remove(json_set(record,
                     '$.set_aside', json_object(
                         'enabled', json(record -> '$.enabled'),
                         'next', json(record -> '$.next'),
                         'active_firing', json(record -> '$.active_firing'),
                         'also_active', json(COALESCE(record -> '$.also_active', '[]'))),
                     '$.enabled', json('false'), '$.next', NULL, '$.active_firing', NULL),
                     '$.also_active'),
                 summary = CASE WHEN json_valid(summary) THEN json_set(summary,
                     '$.enabled', json('false'), '$.next', NULL, '$.active_firing', NULL)
                     ELSE summary END
                 WHERE deleted_ms IS NULL AND json_valid(record)
                   AND json_type(record, '$.definition.{trigger}') = 'object';
             UPDATE automations SET summary = json_remove(summary, '$.event')
                 WHERE json_valid(summary)
                   AND json_type(summary, '$.event.{trigger}') IS NOT NULL;
             UPDATE automation_proposals SET pending = 0
                 WHERE pending = 1 AND json_valid(record)
                   AND json_type(record, '$.definition.{trigger}') = 'object';"
        ));
        for (table, column, path) in DEFINITIONS {
            batch.push_str(&format!(
                "UPDATE {table} SET {column} = json_remove(json_set({column},
                     '{path}.schedule', json('{NEVER}'),
                     '{path}.set_aside', json_object('{trigger}',
                         json({column} -> '{path}.{trigger}'))), '{path}.{trigger}')
                     WHERE json_valid({column})
                       AND json_type({column}, '{path}.{trigger}') = 'object';"
            ));
        }
    }
    tx.execute_batch(&batch).map_err(|error| error.to_string())
}

/// Puts right what other releases left, once one of them may have had the
/// store: [`bring_back`] and [`refresh`].
pub(in crate::host::model) fn resume(tx: &Transaction<'_>) -> Result<(), String> {
    bring_back(tx)?;
    refresh(tx)
}

/// Undoes [`set_aside`]. An automation is again on or off and holds the runs it
/// held, which are then settled as after any restart. The older daemon didn't
/// see it to turn it off with its project, so that is done here.
fn bring_back(tx: &Transaction<'_>) -> Result<(), String> {
    let mut batch = String::from(
        "UPDATE automation_proposals SET pending = 1
             WHERE pending = 0 AND json_valid(record)
               AND json_type(record, '$.definition.set_aside') = 'object'
               AND json_extract(record, '$.state') = 'Pending';",
    );
    for trigger in TRIGGERS {
        for (table, column, path) in DEFINITIONS {
            batch.push_str(&format!(
                "UPDATE {table} SET {column} = json_remove(json_set({column}, '{path}.{trigger}',
                     json({column} -> '{path}.set_aside.{trigger}')),
                     '{path}.schedule', '{path}.set_aside')
                     WHERE json_valid({column})
                       AND json_type({column}, '{path}.set_aside.{trigger}') = 'object';"
            ));
        }
    }
    tx.execute_batch(&batch)
        .map_err(|error| error.to_string())?;
    let hidden = tx
        .prepare(
            "SELECT id, record FROM automations
             WHERE json_valid(record) AND json_type(record, '$.set_aside') = 'object'",
        )
        .and_then(|mut query| {
            query
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|error| error.to_string())?;
    for (id, record) in hidden {
        let (record, mut automation) = match as_it_was(&record) {
            Ok(was) => was,
            Err(error) => {
                tracing::warn!(id, %error, "a bot an older version couldn't show can't be read");
                continue;
            }
        };
        tx.execute(
            "UPDATE automations SET deleted_ms = NULL, builtin = NULL, record = ?2 WHERE id = ?1",
            params![id, record],
        )
        .map_err(|error| error.to_string())?;
        for firing in automation.held().collect::<Vec<_>>() {
            if !row_exists(
                tx,
                "SELECT 1 FROM automation_firings WHERE id=?1",
                [firing.to_string()],
            )? {
                automation.release(firing);
            }
        }
        if automation.active_firing.is_none() {
            // Only a run it holds could lift it.
            automation.blocked = None;
        }
        if let Some(agent) = automation.reuse_agent
            && !row_exists(tx, "SELECT 1 FROM agents WHERE id=?1", [agent.to_string()])?
        {
            automation.reuse_agent = None;
        }
        let repository = automation.definition.agent.target.repository.clone();
        if let Some(channel) = automation.channel
            && !channel_in_project(tx, channel, &repository)?
        {
            automation.channel = None;
        }
        // The person may have added the built-in again meanwhile.
        if require_one_builtin(tx, &automation).is_err() {
            automation.definition.builtin = None;
        }
        keep_execution_revision(tx, &automation)?;
        write_automation(tx, &automation)?;
        if automation.enabled
            && !automation.definition.is_project_agnostic()
            && !project_is_open(tx, &repository)?
        {
            let now_ms = crate::chat::now_ms().unwrap_or(automation.updated_ms);
            stop_with_project(tx, &mut automation, now_ms)?;
        }
    }
    Ok(())
}

/// The automation whose `record` was set aside, and its record, as they were.
fn as_it_was(record: &str) -> Result<(String, Automation), String> {
    let mut value: Value = decode(record)?;
    let record = value.as_object_mut().ok_or("not an object")?;
    if let Some(Value::Object(was)) = record.remove("set_aside") {
        record.extend(was);
    }
    let record = value.to_string();
    let automation = decode(&record)?;
    Ok((record, automation))
}

/// A release from before bots keeps what it doesn't know in an automation's
/// record alone, or, before 0.2.22, not even there. It writes the summary that
/// lists read, and the revision that a run which waited starts from, without: a
/// bot would look unpinned, and such a run take it for one of a project.
fn refresh(tx: &Transaction<'_>) -> Result<(), String> {
    let saved = tx
        .prepare("SELECT id, record, summary FROM automations WHERE deleted_ms IS NULL")
        .and_then(|mut query| {
            query
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|error| error.to_string())?;
    for (id, record, summary) in saved {
        // Lists say which can't be read.
        let Ok(mut automation) = decode::<Automation>(&record) else {
            continue;
        };
        if agree_with_execution_revision(tx, &mut automation)? {
            tx.execute(
                "UPDATE automations SET record = ?2 WHERE id = ?1",
                params![id, keep_unknown(&record, &automation)?],
            )
            .map_err(|error| error.to_string())?;
        }
        let stored = decode::<Summary>(&summary).ok();
        let state = match &stored {
            Some(stored) => stored.last_state,
            None => last_state(tx, &automation)?,
        };
        let current = automation.summary(state);
        if stored.as_ref() != Some(&current) {
            tx.execute(
                "UPDATE automations SET summary = ?2 WHERE id = ?1",
                params![id, encode(&current)?],
            )
            .map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

/// Every change of where a bot runs or what starts it makes an execution
/// revision, so the record and the revision it is at say the same of both. One
/// that says neither was written by a release that doesn't know them, and is
/// told by the other: the revision here, and `automation` for its record to be
/// written, which this returns. Whether it is pinned makes no such revision.
fn agree_with_execution_revision(
    tx: &Transaction<'_>,
    automation: &mut Automation,
) -> Result<bool, String> {
    let stored: Option<String> = tx
        .query_row(
            "SELECT definition FROM automation_revisions WHERE automation=?1 AND revision=?2",
            params![automation.id.to_string(), automation.execution_revision],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let Some(stored) = stored else {
        return Ok(false);
    };
    let Ok(mut definition) = decode::<Definition>(&stored) else {
        return Ok(false);
    };
    let (bot, saved) = (&mut automation.definition.bot, &mut definition.bot);
    if saved.project_agnostic == bot.project_agnostic && saved.extra_triggers == bot.extra_triggers
    {
        return Ok(false);
    }
    if !bot.project_agnostic && bot.extra_triggers.is_empty() {
        bot.project_agnostic = saved.project_agnostic;
        bot.extra_triggers = std::mem::take(&mut saved.extra_triggers);
        bot.trigger_ids = std::mem::take(&mut saved.trigger_ids);
        bot.last_trigger_id = saved.last_trigger_id;
        return Ok(true);
    }
    saved.project_agnostic = bot.project_agnostic;
    saved.extra_triggers = bot.extra_triggers.clone();
    saved.trigger_ids = bot.trigger_ids.clone();
    saved.last_trigger_id = bot.last_trigger_id;
    tx.execute(
        "UPDATE automation_revisions SET definition=?3 WHERE automation=?1 AND revision=?2",
        params![
            automation.id.to_string(),
            automation.execution_revision,
            keep_unknown(&stored, &definition)?
        ],
    )
    .map_err(|error| error.to_string())?;
    Ok(false)
}

#[cfg(test)]
mod tests;
