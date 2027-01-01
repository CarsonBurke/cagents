//! A workspace registry SQLite can no longer read as a whole.
//!
//! A fault of the disk damages some of its pages. The service couldn't open it,
//! or could write nothing to it, so it is replaced by one that holds every row
//! that can be read. The damaged file stays beside it.

use std::path::Path;

use rusqlite::{Connection, Transaction, TransactionBehavior};

use crate::{
    damaged_database::{self, Loss},
    host::damaged::{copy, quoted},
};

/// Replaces the registry at `path`, which nothing has open, if it is damaged,
/// and leaves word of it for a window. Returns whether it was. Stopped or
/// failed at any point, it has either not begun to replace the file or is
/// [finished](damaged_database::finish) later.
pub(super) fn repair(path: &Path) -> Result<bool, String> {
    let Some(damage) = damaged_database::find(path).map_err(|error| error.to_string())? else {
        return Ok(false);
    };
    tracing::error!(%damage, "the workspace registry is damaged; copying what can be read of it");
    let replacement = damaged_database::replacement(path);
    damaged_database::remove(&replacement).map_err(|error| error.to_string())?;
    super::schema::prepare_file(&replacement)?;
    let lost = match copy(path, &replacement) {
        Ok(lost) => Some(lost),
        // Without its list of tables nothing in it can be found.
        Err(error) if damaged_database::is_damage(&error) => {
            tracing::error!(%error, "nothing of the workspace registry can be read");
            damaged_database::remove(&replacement).map_err(|error| error.to_string())?;
            None
        }
        Err(error) => return Err(error.to_string()),
    };
    // Brings a registry of an earlier version up to this one's, and refuses
    // one whose layout isn't what its version says.
    let (mut db, _) = super::schema::open(&replacement)?;
    let now_ms = crate::chat::now_ms().unwrap_or(0);
    let loss = match &lost {
        // Nobody has to know of an index made anew, nor that it isn't known
        // which build opened the registry last.
        Some(lost) if lost.iter().all(|table| table == "last_opened") => None,
        Some(lost) => {
            tracing::error!(tables = ?lost, "rows of the workspace registry could not be read");
            Some(settle(&mut db, lost, now_ms)?)
        }
        None => {
            add_no_builtin(&db, now_ms).map_err(|error| error.to_string())?;
            Some(Loss::Everything)
        }
    };
    db.close().map_err(|(_, error)| error.to_string())?;
    let kept = damaged_database::replace(path, loss).map_err(|error| error.to_string())?;
    tracing::warn!(kept = %kept.display(), ?loss, "replaced the damaged workspace registry");
    Ok(true)
}

/// What the person reads of a run that ended because the registry was damaged.
const ENDED: &str = "cagents lost part of its records to a damaged file and can't tell how far this got. Its effects may have occurred; look at the conversation before you ask for it again.";

/// Leaves a registry that lacks rows of the tables in `lost` one a service can
/// start with, which does nothing again that may have been done.
fn settle(db: &mut Connection, lost: &[String], now_ms: u64) -> Result<Loss, String> {
    // A row whose parent is lost has to go in any order.
    db.pragma_update(None, "foreign_keys", false)
        .map_err(|error| error.to_string())?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    restore_projects(&tx).map_err(|error| error.to_string())?;
    remove_unowned_views(&tx).map_err(|error| error.to_string())?;
    remove_orphans(&tx).map_err(|error| error.to_string())?;

    let lost = |of: fn(&str) -> bool| lost.iter().any(|table| of(table));
    let automations = lost(|table| {
        // The only tables that count are automations'.
        table.starts_with("automation") || table == "sqlite_sequence"
    });
    let work = lost(|table| {
        table.starts_with("agent")
            || table.starts_with("mailbox")
            || matches!(
                table,
                "messages"
                    | "chat_limit_waits"
                    | "chat_owed_modes"
                    | "chat_accounts_left"
                    // A run that waited for a later version would start.
                    | "holds"
            )
    });
    if work || automations {
        end_runs(&tx, now_ms).map_err(|error| error.to_string())?;
        super::automations::end_after_damage(&tx, ENDED, automations, now_ms)?;
    }
    if lost(|table| table == "agent_runs") {
        // One without the run that took it reads as never handed over.
        tx.execute(
            "UPDATE messages SET state = 'read', delivery_claim = NULL, settled_ms = ?1
             WHERE state = 'pending' AND recipient_lineage IS NOT NULL",
            [now_ms],
        )
        .and_then(|_| tx.execute("DELETE FROM mailbox_attention_heads", []))
        .map_err(|error| error.to_string())?;
    }
    if lost(|table| table == "automation_builtins_added") {
        add_no_builtin(&tx, now_ms).map_err(|error| error.to_string())?;
    }
    renew(&tx).map_err(|error| error.to_string())?;
    tx.commit().map_err(|error| error.to_string())?;
    Ok(if automations {
        Loss::Automations
    } else if work {
        Loss::Work
    } else {
        Loss::Arrangement
    })
}

/// Has no built-in automation added by itself. One the person removed or turned
/// off could come back, and even be on; they can add one from the list. Nor
/// are the rules added again that they may have taken out of an automation.
fn add_no_builtin(db: &Connection, now_ms: u64) -> rusqlite::Result<()> {
    use crate::automations::{
        builtin,
        prompts::{FORMER_RULES_KEY, FORMER_TASK_RULES_KEY},
    };

    let rules = [FORMER_RULES_KEY, FORMER_TASK_RULES_KEY];
    let retired = builtin::RETIRED
        .iter()
        .flat_map(|key| [(*key).to_owned(), builtin::retirement(key)]);
    let kept = builtin::KEYS.iter().chain(&rules).map(|key| (*key).into());
    for key in kept.chain(retired) {
        db.execute(
            "INSERT OR IGNORE INTO automation_builtins_added(key, added_ms) VALUES (?1, ?2)",
            (key, now_ms),
        )?;
    }
    Ok(())
}

/// Ends every run that isn't over, and what would have one go on.
/// The permission mode a chat is still to get back stays: it has nothing go on.
fn end_runs(tx: &Transaction<'_>, now_ms: u64) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE agent_runs SET state = 'interrupted', revision = revision + 1,
             record = json_set(record, '$.state', 'Interrupted', '$.revision', revision + 1,
                 '$.finished_ms', ?1, '$.result.diagnostic', ?2),
             request = CASE WHEN json_valid(request)
                       THEN json_remove(request, '$.pre_launch_claim', '$.retained_send_attempt')
                       ELSE request END
         WHERE state IN ('accepted', 'running', 'waiting')",
        (now_ms, ENDED),
    )?;
    tx.execute_batch(
        "DELETE FROM agent_dispatches;
         DELETE FROM agent_run_limits;
         DELETE FROM agent_run_update_resumptions;
         DELETE FROM agent_run_update_suspensions;
         DELETE FROM agent_run_update_forgone;
         DELETE FROM chat_limit_waits;
         DELETE FROM chat_accounts_left;",
    )
}

/// Gives the channels and views of a lost project that project back, by the name
/// the person gave it or else its folder's, rather than losing them with it.
fn restore_projects(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    let lost = tx
        .prepare(
            "SELECT repository FROM (
                 SELECT repository FROM channels
                 UNION SELECT repository FROM view_scopes WHERE repository IS NOT NULL
             ) WHERE repository NOT IN (SELECT repository FROM projects)
               AND repository NOT IN (SELECT repository FROM closed_projects)
             ORDER BY repository",
        )?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for repository in lost {
        let path = Path::new(&repository);
        let name = path.file_name().unwrap_or(path.as_os_str());
        let kind = if path.join(".git").exists() {
            "git"
        } else {
            "folder"
        };
        tx.execute(
            "INSERT INTO projects(repository, name, ordinal, kind)
             SELECT ?1, ?2, coalesce(max(ordinal), 0) + 1, ?3 FROM projects",
            (&repository, name.to_string_lossy(), kind),
        )?;
    }
    super::project_names::name_as_given(tx)?;
    Ok(())
}

/// Removes the views whose channel or project is lost, and what is left of lost
/// ones. What was closed in them stays closed, but not what was open: a window
/// that has it offers it again. A view has only one of the two, and SQLite finds
/// NULL to be not in a table without rows.
fn remove_unowned_views(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "INSERT OR IGNORE INTO scope_retired_panes(pane)
             SELECT pane FROM retired_panes
             WHERE scope NOT IN (SELECT id FROM view_scopes)
               AND pane NOT IN (SELECT id FROM panes);
         INSERT OR IGNORE INTO detached_view_operations(operation)
             SELECT operation FROM view_operations
             WHERE scope NOT IN (SELECT id FROM view_scopes);
         CREATE TEMP TABLE open_unowned AS
             SELECT id FROM panes WHERE scope IN (
                 SELECT id FROM view_scopes
                 WHERE (channel IS NOT NULL AND channel NOT IN (SELECT id FROM channels))
                    OR (repository IS NOT NULL
                        AND repository NOT IN (SELECT repository FROM projects))
             ) AND id NOT IN (SELECT pane FROM scope_retired_panes);
         -- Its triggers retire every pane of the view, as when a person
         -- deletes a channel.
         DELETE FROM view_scopes
             WHERE (channel IS NOT NULL AND channel NOT IN (SELECT id FROM channels))
                OR (repository IS NOT NULL
                    AND repository NOT IN (SELECT repository FROM projects));
         DELETE FROM scope_retired_panes WHERE pane IN (SELECT id FROM open_unowned);
         DROP TABLE open_unowned;",
    )
}

/// Removes the rows whose parent couldn't be read, and then theirs.
fn remove_orphans(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    loop {
        // The table, the one it refers to, and which of its references that is.
        let orphans = tx
            .prepare("SELECT DISTINCT \"table\", parent, fkid FROM pragma_foreign_key_check")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<Vec<(String, String, i64)>>>()?;
        if orphans.is_empty() {
            return Ok(());
        }
        let mut removed = 0;
        for (table, parent, reference) in orphans {
            let columns = tx
                .prepare(
                    "SELECT \"from\", \"to\" FROM pragma_foreign_key_list(?1)
                     WHERE id = ?2 ORDER BY seq",
                )?
                .query_map((&table, reference), |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<(String, String)>>>()?;
            let set = columns
                .iter()
                .map(|(from, _)| format!("child.{} IS NOT NULL", quoted(from)))
                .collect::<Vec<_>>()
                .join(" AND ");
            let found = columns
                .iter()
                .map(|(from, to)| format!("parent.{} = child.{}", quoted(to), quoted(from)))
                .collect::<Vec<_>>()
                .join(" AND ");
            removed += tx.execute(
                &format!(
                    "DELETE FROM {} AS child WHERE {set}
                     AND NOT EXISTS (SELECT 1 FROM {} AS parent WHERE {found})",
                    quoted(&table),
                    quoted(&parent)
                ),
                [],
            )?;
        }
        if removed == 0 {
            return Err(rusqlite::Error::StatementChangedRows(0));
        }
    }
}

/// Restores the rows a registry always has, and makes it another one to every
/// window: each then offers what it has open, rather than closing what this
/// one lacks.
fn renew(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        // Above every revision a window may have seen.
        "INSERT OR IGNORE INTO view_revision_clock(id, last)
             SELECT 1, coalesce(max(revision), 0) + 1000000 FROM view_scopes;
         INSERT OR IGNORE INTO mailbox_key(key, secret) VALUES (0, randomblob(32));
         UPDATE metadata SET sequence = sequence + 1,
             next_project_ordinal = max(next_project_ordinal,
                 (SELECT coalesce(max(ordinal), 0) + 1 FROM projects)),
             next_channel_ordinal = max(next_channel_ordinal,
                 (SELECT coalesce(max(ordinal), 0) + 1 FROM channels));",
    )?;
    tx.execute(
        "UPDATE metadata SET identity = ?1",
        [uuid::Uuid::new_v4().to_string()],
    )
    .map(drop)
}

#[cfg(test)]
mod tests;
