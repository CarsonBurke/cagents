//! A workspace registry SQLite can no longer read as a whole.
//!
//! A fault of the disk damages some of its pages. The service couldn't open it,
//! or could write nothing to it, so it is replaced by one that holds every row
//! that can be read. The damaged file stays beside it.

use std::{collections::BTreeSet, path::Path};

use rusqlite::{
    Connection, ErrorCode, OpenFlags, Transaction, TransactionBehavior, params_from_iter,
    types::{Value, ValueRef},
};

use crate::damaged_database::{self, Loss};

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
    let lost = match clone(path, &replacement) {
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
    let mut db = super::schema::open(&replacement)?;
    let now_ms = crate::chat::now_ms().unwrap_or(0);
    let loss = match &lost {
        // Nobody has to know of an index made anew.
        Some(lost) if lost.is_empty() => None,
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
                "messages" | "chat_limit_waits" | "chat_owed_modes" | "chat_accounts_left"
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
/// off could come back, and even be on; they can add one from the list.
fn add_no_builtin(db: &Connection, now_ms: u64) -> rusqlite::Result<()> {
    for key in crate::automations::builtin::KEYS {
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
                 '$.finished_ms', ?1, '$.result.diagnostic', ?2)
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

/// Gives the channels and views of a lost project that project back, by its
/// folder's name, rather than losing them with it.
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

/// Copies the registry at `from` to the empty file at `into` as it is, with the
/// same version, definitions and row IDs. Returns the tables of which rows are
/// missing. Fails with the damage if that is in the list of tables itself.
fn clone(from: &Path, into: &Path) -> rusqlite::Result<Vec<String>> {
    let from = damaged_database::open_read_only(from)?;
    let mut into = Connection::open_with_flags(
        crate::secure_file::sqlite_path(into),
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    // Rows come without those they refer to until all are here.
    into.pragma_update(None, "foreign_keys", false)?;
    let tx = into.transaction_with_behavior(TransactionBehavior::Immediate)?;

    let objects = from
        .prepare(
            "SELECT type, name, sql, rootpage FROM sqlite_schema
             WHERE sql IS NOT NULL AND substr(name, 1, 7) != 'sqlite_' ORDER BY rowid",
        )?
        .query_map([], |row| {
            Ok(Object {
                kind: row.get(0)?,
                name: row.get(1)?,
                sql: row.get(2)?,
                root_page: row.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let of_kind = |kind| objects.iter().filter(move |object| object.kind == kind);

    let damaged_trees = damaged_trees(&from);
    let mut lost = Vec::new();
    // With the indexes, so that a row damage made a second of its kind is one
    // that can't be read.
    for object in of_kind("table").chain(of_kind("index")) {
        tx.execute_batch(&object.sql)?;
    }
    for table in of_kind("table") {
        if !copy_table(&from, &tx, &table.name)? || damaged_trees.contains(&table.root_page) {
            lost.push(table.name.clone());
        }
    }
    if !copy_sequences(&from, &tx)? {
        lost.push("sqlite_sequence".into());
    }
    // A trigger would act on the rows as they are copied.
    for object in ["view", "trigger"].into_iter().flat_map(of_kind) {
        tx.execute_batch(&object.sql)?;
    }
    for value in ["user_version", "application_id"] {
        let stored: i64 = from.pragma_query_value(None, value, |row| row.get(0))?;
        tx.pragma_update(None, value, stored)?;
    }
    tx.commit()?;
    Ok(lost)
}

/// Something the registry's list of tables names.
struct Object {
    kind: String,
    name: String,
    sql: String,
    root_page: i64,
}

/// The first pages of the tables and indexes SQLite finds damaged. A scan
/// needn't notice that a page of a table was replaced by another's.
fn damaged_trees(from: &Connection) -> BTreeSet<i64> {
    let mut trees = BTreeSet::new();
    let Ok(mut check) = from.prepare("PRAGMA quick_check(10000)") else {
        return trees;
    };
    let Ok(mut rows) = check.query([]) else {
        return trees;
    };
    // Fails where the damage is, once it has listed what it found before.
    while let Ok(Some(row)) = rows.next() {
        let Ok(found) = row
            .get_ref(0)
            .map(|found| found.as_str().unwrap_or_default().to_owned())
        else {
            continue;
        };
        trees.extend(found.lines().filter_map(|line| {
            line.strip_prefix("Tree ")?
                .split(' ')
                .next()?
                .parse::<i64>()
                .ok()
        }));
    }
    trees
}

/// The columns that hold JSON, in one table or in any. Damage SQLite can't
/// notice can leave some that isn't, and reading one such row would fail that
/// of all beside it.
const JSON: [(Option<&str>, &str); 6] = [
    (None, "record"),
    (Some("agent_runs"), "request"),
    (Some("automation_revisions"), "definition"),
    (Some("automation_revisions"), "target_identity"),
    (Some("panes"), "descriptor"),
    (Some("native_actor_ownerships"), "ownership"),
];

/// Copies the rows of `table` before the first damage in it, then those after
/// the last. Returns whether that is all of them.
fn copy_table(from: &Connection, into: &Transaction<'_>, table: &str) -> rusqlite::Result<bool> {
    let columns = into
        .prepare("SELECT name, pk FROM pragma_table_xinfo(?1) WHERE hidden = 0 ORDER BY cid")?
        .query_map([table], |row| {
            Ok((quoted(&row.get::<_, String>(0)?), row.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let without_rowid: bool = into.query_row(
        "SELECT wr FROM pragma_table_list(?1) WHERE schema = 'main'",
        [table],
        |row| row.get(0),
    )?;
    let mut names = columns
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>();
    // The order the rows are stored in, so that neither pass needs an index.
    let order = if without_rowid {
        let mut key = columns.iter().filter(|(_, pk)| *pk > 0).collect::<Vec<_>>();
        key.sort_by_key(|(_, pk)| *pk);
        key.into_iter().map(|(name, _)| name.as_str()).collect()
    } else {
        names.insert(0, "rowid");
        vec!["rowid"]
    };
    let table = quoted(table);
    let listed = names.join(", ");
    let mut insert = into.prepare(&format!(
        "INSERT OR IGNORE INTO {table} ({listed}) VALUES ({})",
        vec!["?"; names.len()].join(", ")
    ))?;

    let json = names
        .iter()
        .map(|name| {
            JSON.iter().any(|(of, column)| {
                of.is_none_or(|of| quoted(of) == table) && quoted(column) == *name
            })
        })
        .collect::<Vec<_>>();

    let mut whole = true;
    for direction in ["ASC", "DESC"] {
        let order = order
            .iter()
            .map(|column| format!("{column} {direction}"))
            .collect::<Vec<_>>()
            .join(", ");
        let mut select = match from.prepare(&format!(
            "SELECT {listed} FROM {table} NOT INDEXED ORDER BY {order}"
        )) {
            Ok(select) => select,
            Err(error) if damaged_database::is_damage(&error) => return Ok(false),
            Err(error) => return Err(error),
        };
        let mut rows = select.query([])?;
        let end = loop {
            let row = match rows.next() {
                Ok(Some(row)) => row,
                Ok(None) => break true,
                Err(error) if damaged_database::is_damage(&error) => break false,
                // It may pass, and then more can be read.
                Err(error) => return Err(error),
            };
            let values = (0..names.len())
                .map(|column| row.get_ref(column).map(readable))
                .collect::<rusqlite::Result<Option<Vec<_>>>>()?;
            let values = values.filter(|values| {
                !values.iter().zip(&json).any(|(value, json)| {
                    matches!(value, Value::Text(text) if *json
                        && serde_json::from_str::<serde::de::IgnoredAny>(text).is_err())
                })
            });
            let inserted = match values.map(|values| insert.execute(params_from_iter(values))) {
                Some(Ok(rows)) => rows == 1,
                // A value damage changed into one the column can't hold.
                Some(Err(error))
                    if error.sqlite_error_code() == Some(ErrorCode::ConstraintViolation) =>
                {
                    false
                }
                Some(Err(error)) => return Err(error),
                None => false,
            };
            // The second pass meets rows the first one copied.
            whole &= inserted || direction == "DESC";
        };
        if end {
            break;
        }
        whole = false;
    }
    Ok(whole)
}

/// Copies how far each table that never uses a number again has counted.
fn copy_sequences(from: &Connection, into: &Transaction<'_>) -> rusqlite::Result<bool> {
    let counted = from
        .prepare("SELECT name, seq FROM sqlite_sequence")
        .and_then(|mut select| {
            select
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<(String, i64)>>>()
        });
    let counted = match counted {
        Ok(counted) => counted,
        Err(error) if damaged_database::is_damage(&error) => return Ok(false),
        // An early version had no such table.
        Err(rusqlite::Error::SqliteFailure(_, Some(message)))
            if message.starts_with("no such table") =>
        {
            return Ok(true);
        }
        Err(error) => return Err(error),
    };
    into.execute("DELETE FROM sqlite_sequence", [])?;
    for (table, sequence) in counted {
        into.execute(
            "INSERT INTO sqlite_sequence(name, seq) VALUES (?1, ?2)",
            (table, sequence),
        )?;
    }
    Ok(true)
}

/// A stored value, unless damage SQLite can't notice left text that is none.
fn readable(value: ValueRef<'_>) -> Option<Value> {
    Some(match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(value) => Value::Integer(value),
        ValueRef::Real(value) => Value::Real(value),
        // A page that was lost and reads as zeros leaves some in the text.
        ValueRef::Text(text) if text.contains(&0) => return None,
        ValueRef::Text(text) => Value::Text(std::str::from_utf8(text).ok()?.to_owned()),
        ValueRef::Blob(bytes) => Value::Blob(bytes.to_vec()),
    })
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

#[cfg(test)]
mod tests;
