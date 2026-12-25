//! The service's own databases once SQLite can no longer read all of one.
//!
//! The [registry](super::model) needs more than a copy of its rows, since they
//! refer to each other. The smaller stores are whole with those that are left.

use std::{collections::BTreeSet, path::Path};

use rusqlite::{
    Connection, ErrorCode, OpenFlags, Transaction, TransactionBehavior, params_from_iter,
    types::{Value, ValueRef},
};

use crate::damaged_database;

/// Opens the store at `path` as `open` does, which best reads what it needs
/// too, since damage shows only where something is read. One that is damaged,
/// or was when last [looked](look) at, is first replaced by what can still be
/// read of it. Nothing may write to it meanwhile.
///
/// `settle` changes what the rows that are left would do without the others.
/// It is given the tables of which some are lost.
pub(super) fn open_or_repair<T, E: From<String> + std::fmt::Display>(
    path: &Path,
    settle: impl Fn(&Connection, &[String]) -> rusqlite::Result<()>,
    open: impl Fn(&Path) -> Result<T, E>,
) -> Result<T, E> {
    let repair = |path| repair(path, &settle);
    let finish = || damaged_database::finish(path).map_err(|error| E::from(error.to_string()));
    finish()?;
    if damaged_database::noted(path).is_some()
        && let Err(error) = repair(path)
    {
        // It may have worked until now, unless its replacement began.
        tracing::error!(%error, database = %path.display(), "a damaged database could not be replaced");
        finish()?;
    }
    open(path).or_else(|error| {
        let repaired = path.exists()
            && repair(path).unwrap_or_else(|repair| {
                tracing::error!(error = %repair, database = %path.display(), "a database that can't be opened could not be looked at or replaced");
                false
            });
        if repaired { open(path) } else { Err(error) }
    })
}

/// [`open_or_repair`] for a store of which each row stands by itself.
pub(super) fn open_or_copy(
    path: &Path,
    open: fn(&Path) -> Result<Connection, String>,
) -> Result<Connection, String> {
    open_or_repair(path, |_, _| Ok(()), open)
}

/// Has the next [`open_or_repair`] of the database at `path` repair it, if it
/// is damaged where nothing may have read yet.
pub(super) fn look(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }
    if let Some(damage) = damaged_database::find(path).map_err(|error| error.to_string())? {
        tracing::error!(%damage, database = %path.display(), "a database is damaged; the next start repairs it");
        damaged_database::note(path);
    }
    Ok(())
}

/// Replaces the store at `path` by what can be read of it, if it is damaged.
/// Returns whether it was.
fn repair(
    path: &Path,
    settle: impl Fn(&Connection, &[String]) -> rusqlite::Result<()>,
) -> Result<bool, String> {
    let Some(damage) = damaged_database::find(path).map_err(|error| error.to_string())? else {
        return Ok(false);
    };
    tracing::error!(%damage, database = %path.display(), "a database is damaged; copying what can be read of it");
    let replacement = damaged_database::replacement(path);
    let create = || {
        damaged_database::remove(&replacement)
            .and_then(|()| crate::secure_file::prepare_private_sqlite_file(&replacement))
            .map_err(|error| error.to_string())
    };
    create()?;
    match copy(path, &replacement) {
        Ok(lost) => {
            Connection::open(&replacement)
                .and_then(|db| {
                    settle(&db, &lost)?;
                    db.close().map_err(|(_, error)| error)
                })
                .map_err(|error| error.to_string())?;
            tracing::warn!(tables = ?lost, database = %path.display(), "copied a damaged database but for rows of these tables");
        }
        // Without its list of tables nothing in it can be found. The store
        // makes its own in an empty file.
        Err(error) if damaged_database::is_damage(&error) => {
            tracing::error!(%error, database = %path.display(), "nothing of a database can be read");
            create()?;
        }
        Err(error) => return Err(error.to_string()),
    }
    let kept = damaged_database::replace(path, None).map_err(|error| error.to_string())?;
    tracing::warn!(kept = %kept.display(), "replaced a damaged database");
    Ok(true)
}

/// Copies the database at `from` to the empty file at `into` as it is, with the
/// same version, definitions and row IDs. Returns the tables of which rows are
/// missing. Fails with the damage if that is in the list of tables itself.
pub(super) fn copy(from: &Path, into: &Path) -> rusqlite::Result<Vec<String>> {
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

/// Deletes every row of those of `tables` that are there.
pub(super) fn empty(db: &Connection, tables: &[&str]) -> rusqlite::Result<()> {
    for table in tables {
        let there = db
            .prepare("SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1")?
            .exists([table])?;
        if there {
            db.execute(&format!("DELETE FROM {}", quoted(table)), [])?;
        }
    }
    Ok(())
}

/// Something a database's list of tables names.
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
const JSON: [(Option<&str>, &str); 11] = [
    (None, "record"),
    (Some("agent_runs"), "request"),
    (Some("automation_revisions"), "definition"),
    (Some("automation_revisions"), "target_identity"),
    (Some("panes"), "descriptor"),
    (Some("native_actor_ownerships"), "ownership"),
    (Some("notices"), "event"),
    (Some("attention_notices"), "event"),
    (Some("review_notice_points"), "point"),
    (Some("review_censuses"), "census"),
    (Some("review_census_stamps"), "stamp"),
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
    // Only a database with such a table has the list.
    if !into
        .prepare("SELECT 1 FROM sqlite_schema WHERE name = 'sqlite_sequence'")?
        .exists([])?
    {
        return Ok(true);
    }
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

pub(super) fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

#[cfg(test)]
pub(super) mod tests;
