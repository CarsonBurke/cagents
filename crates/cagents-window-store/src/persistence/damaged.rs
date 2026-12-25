//! A window database SQLite can no longer read as a whole.
//!
//! A fault of the disk or a copy cut short damages some of its pages. Everything on
//! the others can still be read, and the window could save nothing until the
//! file is replaced, so it is replaced by one that holds what can be read. The
//! damaged file stays beside it.

use rusqlite::types::{Value, ValueRef};

use super::*;
use crate::damaged_database;

/// Whether SQLite found the file itself damaged, rather than something wrong
/// with what is stored in it.
pub(crate) fn is_damaged(error: &StoreError) -> bool {
    match error {
        StoreError::Card { error, .. } => is_damaged(error),
        StoreError::Sqlite(error) => damaged_database::is_damage(error),
        _ => false,
    }
}

impl StateStore {
    /// Has the next start of this window [look for damage](damaged_database::noted). One
    /// that reads only sound pages would find none itself, and a save would
    /// then fail as this one did.
    pub(crate) fn note_damage(&self) {
        damaged_database::note(&self.path);
    }
}

/// Replaces the damaged database at `path`, which nothing has open for
/// writing, by one with what can still be read of it. Starts an empty one if
/// that isn't `usable`. Returns where the damaged file is kept.
///
/// Fails, and leaves `path` as it is, over anything that may pass, such as a
/// full disk. Stopped at any point, it has either not begun to replace the
/// file or is [finished](damaged_database::finish) by the next start.
pub(crate) fn replace_damaged(
    path: &Path,
    boot_id: &BootId,
    usable: impl Fn(&StateStore) -> Result<()>,
) -> Result<PathBuf> {
    let replacement = damaged_database::replacement(path);
    damaged_database::remove(&replacement)?;
    let rows = salvage(path, &replacement)?;
    let is_usable = || match StateStore::open(&replacement, boot_id.clone())
        .and_then(|store| usable(&store))
    {
        Ok(()) => Ok(true),
        Err(error) if is_about_content(&error) => {
            tracing::warn!(%error, "what was read of a damaged database can't be used as it is");
            Ok(false)
        }
        Err(error) => Err(error),
    };
    let mut used = is_usable()?;
    if !used {
        // The arrangement of the panes, one bad value of which hides them all.
        open_replacement(&replacement)?.execute("DELETE FROM metadata", [])?;
        used = is_usable()?;
    }
    if !used {
        damaged_database::remove(&replacement)?;
        drop(StateStore::open(&replacement, boot_id.clone())?);
    }
    let kept = damaged_database::replace(path, None)?;
    tracing::warn!(
        kept = %kept.display(),
        rows,
        used,
        "replaced a window's damaged database by what could still be read of it"
    );
    Ok(kept)
}

/// Whether `error` is about what a database holds, and so comes back however
/// often it is read.
fn is_about_content(error: &StoreError) -> bool {
    match error {
        StoreError::Card { error, .. } => is_about_content(error),
        StoreError::Sqlite(rusqlite::Error::SqliteFailure(error, _)) => matches!(
            error.code,
            rusqlite::ErrorCode::ConstraintViolation | rusqlite::ErrorCode::TypeMismatch
        ),
        StoreError::Sqlite(_)
        | StoreError::Serialization(_)
        | StoreError::InvalidUuid { .. }
        | StoreError::StaleGeneration { .. }
        | StoreError::InvalidState(_)
        | StoreError::CorruptRow { .. } => true,
        StoreError::Io(_)
        | StoreError::UnsupportedSchema { .. }
        | StoreError::InvalidBusyTimeout { .. }
        | StoreError::MutexPoisoned
        | StoreError::Closed => false,
    }
}

fn open_replacement(path: &Path) -> Result<Connection> {
    let connection = Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    configure_connection(&connection, DEFAULT_BUSY_TIMEOUT)?;
    Ok(connection)
}

/// Makes a database at `into` with every row of the one at `from` that can be
/// read and stands on its own. Returns how many there are.
fn salvage(from: &Path, into: &Path) -> Result<usize> {
    let from = damaged_database::open_read_only(from)?;
    // Unreadable where nothing of the database is.
    if let Ok(found) = from.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
        && found > CURRENT_SCHEMA_VERSION
    {
        return Err(StoreError::UnsupportedSchema {
            found,
            supported: CURRENT_SCHEMA_VERSION,
        });
    }

    prepare_private_database(into)?;
    let mut into = open_replacement(into)?;
    migrate(&mut into)?;
    // Rows come without those they refer to until all are here.
    into.pragma_update(None, "foreign_keys", false)?;
    let transaction = into.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let tables = transaction
        .prepare(
            "SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        )?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut rows = 0;
    for table in &tables {
        rows += salvage_table(&from, &transaction, table)?;
    }
    // The panes of a workspace are worth more than the row that names it.
    transaction.execute(
        "INSERT INTO workspaces
             (workspace_id, generation, schema_version, existence_json, updated_at_unix_ms)
         SELECT DISTINCT workspace_id, 0, 1, ?1, 0 FROM cards
         WHERE workspace_id != ?2
           AND workspace_id NOT IN (SELECT workspace_id FROM workspaces)",
        params![to_json(&Existence::Open)?, TRANSCRIPT_ARCHIVE_WORKSPACE],
    )?;
    rows -= remove_orphans(&transaction)?;
    transaction.commit()?;
    Ok(rows)
}

/// Copies the rows of `table` before the first damage in it, then those after
/// the last.
fn salvage_table(from: &Connection, into: &Transaction<'_>, table: &str) -> Result<usize> {
    let columns = |connection: &Connection| {
        connection
            .prepare(&format!("SELECT * FROM {table} LIMIT 0"))
            .map(|statement| {
                statement
                    .column_names()
                    .into_iter()
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
    };
    // An earlier version's table can lack some, which then have no value.
    let Ok(stored) = columns(from) else {
        return Ok(0);
    };
    let shared = columns(into)?
        .into_iter()
        .filter(|column| stored.contains(column))
        .collect::<Vec<_>>();
    let names = shared.join(", ");
    let marks = vec!["?"; shared.len()].join(", ");
    let mut insert = into.prepare(&format!("INSERT INTO {table} ({names}) VALUES ({marks})"))?;

    let mut copied = 0;
    let mut last = i64::MIN;
    for order in ["ASC", "DESC"] {
        let Ok(mut select) = from.prepare(&format!(
            "SELECT rowid, {names} FROM {table} NOT INDEXED WHERE rowid > ?1 ORDER BY rowid {order}"
        )) else {
            break;
        };
        let Ok(mut rows) = select.query([last]) else {
            break;
        };
        let whole = loop {
            let row = match rows.next() {
                Ok(Some(row)) => row,
                Ok(None) => break true,
                Err(error) => {
                    tracing::warn!(table, %error, "part of a damaged table could not be read");
                    break false;
                }
            };
            let Ok(id) = row.get::<_, i64>(0) else {
                continue;
            };
            if order == "ASC" {
                last = id;
            }
            let Some(values) = (1..=shared.len())
                .map(|column| row.get_ref(column).ok().and_then(readable))
                .collect::<Option<Vec<_>>>()
            else {
                continue;
            };
            match insert.execute(rusqlite::params_from_iter(values)) {
                Ok(_) => copied += 1,
                // Damage SQLite didn't notice as it read the row.
                Err(rusqlite::Error::SqliteFailure(error, _))
                    if error.code == rusqlite::ErrorCode::ConstraintViolation => {}
                Err(error) => return Err(error.into()),
            }
        };
        if whole {
            break;
        }
    }
    Ok(copied)
}

/// A stored value, unless damage SQLite can't notice left text that is none.
fn readable(value: ValueRef<'_>) -> Option<Value> {
    Some(match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(value) => Value::Integer(value),
        ValueRef::Real(value) => Value::Real(value),
        ValueRef::Text(text) => Value::Text(std::str::from_utf8(text).ok()?.to_owned()),
        ValueRef::Blob(bytes) => Value::Blob(bytes.to_vec()),
    })
}

/// Removes the rows whose parent couldn't be read. Returns how many.
fn remove_orphans(transaction: &Transaction<'_>) -> Result<usize> {
    let mut removed = 0;
    loop {
        // A row is listed once for each parent it lacks.
        let orphans = transaction
            .prepare("PRAGMA foreign_key_check")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<BTreeSet<(String, i64)>>>()?;
        if orphans.is_empty() {
            return Ok(removed);
        }
        for (table, row) in orphans {
            removed +=
                transaction.execute(&format!("DELETE FROM {table} WHERE rowid = ?1"), [row])?;
        }
    }
}
