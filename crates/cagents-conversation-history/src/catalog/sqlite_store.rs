//! Incremental WAL-mode SQLite persistence for the conversation-history catalog.
//!
//! Replaces full-file postcard rewrites with row-level upserts and deletes so
//! updating one transcript touches only that row. Legacy postcard catalogs at
//! the same path are transparently read on restore and migrated into SQLite on
//! the next save.
use super::{CACHE_LIMIT, Entry, FileVersion, ReadOutcome, STORE_LIMIT, read_stored};
use crate::scan::Scan;
use rusqlite::{Connection, ErrorCode, OpenFlags, params};
use std::ffi::{OsStr, OsString};
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
/// The version of the tables and of what a saved scan means, stored in SQLite
/// `PRAGMA user_version`. A catalog of another version is read again.
pub(super) const SQLITE_FORMAT: i32 = 8;

/// How long a catalog connection waits for another's lock.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) enum LoadOutcome {
    /// Loaded from an up-to-date SQLite catalog.
    Sqlite(Vec<(PathBuf, Entry)>),
    /// Loaded from a legacy postcard catalog; migrate on next save.
    LegacyPostcard(Vec<(PathBuf, Entry)>),
    /// Oversized file; reset and replace on next save even if empty.
    Oversized,
    /// Missing, damaged, or unsupported format.
    MissingOrInvalid,
}

pub(super) enum FileKind {
    Missing,
    Sqlite,
    Oversized,
    Other,
    Unsafe,
}

pub(super) fn classify_file(path: &Path, limit: u64) -> FileKind {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return FileKind::Missing,
        Err(_) => return FileKind::Unsafe,
    };
    if !metadata.file_type().is_file() {
        return FileKind::Unsafe;
    }
    // Made by another connection that has yet to write its first page.
    if metadata.len() == 0 {
        return FileKind::Missing;
    }
    if metadata.len() > limit {
        return FileKind::Oversized;
    }
    let Ok(mut file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
    else {
        return FileKind::Unsafe;
    };
    let mut header = [0u8; 16];
    match file.read_exact(&mut header) {
        Ok(()) if &header == SQLITE_MAGIC => FileKind::Sqlite,
        _ => FileKind::Other,
    }
}

fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut os = OsString::from(path.as_os_str());
    os.push(suffix);
    PathBuf::from(os)
}

fn remove_sqlite_sidecars(path: &Path) {
    let _ = std::fs::remove_file(sidecar_path(path, "-wal"));
    let _ = std::fs::remove_file(sidecar_path(path, "-shm"));
}

fn ensure_private_file(path: &Path) -> io::Result<()> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Catalog path is not a regular file",
        ));
    }
    let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    Ok(())
}

fn restrict_sidecars(path: &Path) {
    for suffix in ["-wal", "-shm"] {
        let sidecar = sidecar_path(path, suffix);
        if let Ok(file) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&sidecar)
        {
            let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
    }
}

fn map_sql(error: rusqlite::Error) -> io::Error {
    io::Error::other(error)
}

/// Whether `error` says the file can only be made again: it is damaged, or in
/// a format this version doesn't know. Any other failure, such as another
/// connection's lock or a full disk, says nothing of what the file holds.
fn needs_replacing(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::InvalidData
        || error
            .get_ref()
            .and_then(|source| source.downcast_ref::<rusqlite::Error>())
            .and_then(rusqlite::Error::sqlite_error_code)
            .is_some_and(|code| {
                matches!(code, ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
            })
}

fn check_version(conn: &Connection) -> io::Result<()> {
    let version: i32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(map_sql)?;
    // One that was only just created has no version yet.
    if version != 0 && version != SQLITE_FORMAT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Unsupported catalog schema version {version}"),
        ));
    }
    Ok(())
}

fn open_read_only(path: &Path, busy_timeout: Duration) -> io::Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(map_sql)?;
    conn.busy_timeout(busy_timeout).map_err(map_sql)?;
    Ok(conn)
}

fn open_writable(path: &Path, busy_timeout: Duration) -> io::Result<Connection> {
    ensure_private_file(path)?;
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(map_sql)?;
    conn.busy_timeout(busy_timeout).map_err(map_sql)?;
    // Before anything is written, so a file of another version is left as it
    // was.
    check_version(&conn)?;
    let page_count: i64 = conn
        .pragma_query_value(None, "page_count", |row| row.get(0))
        .map_err(map_sql)?;
    // Must be set before journal_mode = WAL initializes page 1 on a brand-new
    // database, otherwise SQLite locks page 1 to auto_vacuum = NONE.
    if page_count == 0 {
        conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")
            .map_err(map_sql)?;
    }
    // What is deleted is wiped, since people delete conversations to be rid
    // of them.
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA secure_delete = ON;
         PRAGMA temp_store = MEMORY;",
    )
    .map_err(map_sql)?;
    restrict_sidecars(path);
    Ok(conn)
}

fn init_schema(conn: &Connection) -> io::Result<()> {
    check_version(conn)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS entries (
             path BLOB PRIMARY KEY,
             inode INTEGER NOT NULL,
             len INTEGER NOT NULL,
             mtime_sec INTEGER NOT NULL,
             mtime_nsec INTEGER NOT NULL,
             ctime_sec INTEGER NOT NULL,
             ctime_nsec INTEGER NOT NULL,
             scan BLOB NOT NULL
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS entries_mtime
             ON entries (mtime_sec DESC, mtime_nsec DESC, path ASC);",
    )
    .map_err(map_sql)?;
    conn.pragma_update(None, "user_version", SQLITE_FORMAT)
        .map_err(map_sql)?;
    Ok(())
}

fn read_sqlite(path: &Path) -> io::Result<Vec<(PathBuf, Entry)>> {
    let conn = open_read_only(path, BUSY_TIMEOUT)?;
    let version: i32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(map_sql)?;
    if version != SQLITE_FORMAT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Unexpected catalog schema version {version}"),
        ));
    }
    let mut statement = conn
        .prepare(
            "SELECT path, inode, len, mtime_sec, mtime_nsec, ctime_sec, ctime_nsec, scan
             FROM entries
             ORDER BY mtime_sec DESC, mtime_nsec DESC, path ASC
             LIMIT ?1",
        )
        .map_err(map_sql)?;
    let rows = statement
        .query_map(params![CACHE_LIMIT as i64], |row| {
            let path_bytes: Vec<u8> = row.get(0)?;
            let inode: i64 = row.get(1)?;
            let len: i64 = row.get(2)?;
            let mtime_sec: i64 = row.get(3)?;
            let mtime_nsec: i64 = row.get(4)?;
            let ctime_sec: i64 = row.get(5)?;
            let ctime_nsec: i64 = row.get(6)?;
            let scan_bytes: Vec<u8> = row.get(7)?;
            Ok((
                path_bytes, inode, len, mtime_sec, mtime_nsec, ctime_sec, ctime_nsec, scan_bytes,
            ))
        })
        .map_err(map_sql)?;
    let mut entries = Vec::new();
    for row in rows {
        let Ok((path_bytes, inode, len, mtime_sec, mtime_nsec, ctime_sec, ctime_nsec, scan_bytes)) =
            row
        else {
            continue;
        };
        let Ok(scan) = postcard::from_bytes::<Scan>(&scan_bytes) else {
            continue;
        };
        entries.push((
            PathBuf::from(OsString::from_vec(path_bytes)),
            Entry {
                version: FileVersion {
                    inode: inode as u64,
                    len: len.max(0) as u64,
                    modified: (mtime_sec, mtime_nsec),
                    changed: (ctime_sec, ctime_nsec),
                },
                scan: Arc::new(scan),
            },
        ));
    }
    Ok(entries)
}

pub(super) fn load(path: &Path) -> LoadOutcome {
    match classify_file(path, STORE_LIMIT) {
        FileKind::Missing | FileKind::Unsafe => LoadOutcome::MissingOrInvalid,
        FileKind::Oversized => LoadOutcome::Oversized,
        FileKind::Sqlite => match read_sqlite(path) {
            Ok(entries) => LoadOutcome::Sqlite(entries),
            Err(_) => LoadOutcome::MissingOrInvalid,
        },
        FileKind::Other => match read_stored(path) {
            ReadOutcome::Loaded(stored) => LoadOutcome::LegacyPostcard(stored.entries),
            ReadOutcome::Oversized => LoadOutcome::Oversized,
            ReadOutcome::MissingOrInvalid => LoadOutcome::MissingOrInvalid,
        },
    }
}

const UPSERT_SQL: &str = "INSERT INTO entries (
    path, inode, len, mtime_sec, mtime_nsec, ctime_sec, ctime_nsec, scan
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
ON CONFLICT(path) DO UPDATE SET
    inode = excluded.inode,
    len = excluded.len,
    mtime_sec = excluded.mtime_sec,
    mtime_nsec = excluded.mtime_nsec,
    ctime_sec = excluded.ctime_sec,
    ctime_nsec = excluded.ctime_nsec,
    scan = excluded.scan
WHERE
    excluded.mtime_sec > entries.mtime_sec
    OR (excluded.mtime_sec = entries.mtime_sec AND excluded.mtime_nsec > entries.mtime_nsec)
    OR (excluded.mtime_sec = entries.mtime_sec AND excluded.mtime_nsec = entries.mtime_nsec AND (
        excluded.ctime_sec > entries.ctime_sec
        OR (excluded.ctime_sec = entries.ctime_sec AND excluded.ctime_nsec > entries.ctime_nsec)
        OR (excluded.ctime_sec = entries.ctime_sec AND excluded.ctime_nsec = entries.ctime_nsec
            AND excluded.inode = entries.inode
            AND excluded.len > entries.len)
    ))";

fn upsert_entry(
    statement: &mut rusqlite::Statement<'_>,
    path: &Path,
    entry: &Entry,
) -> io::Result<()> {
    let scan_bytes = postcard::to_stdvec(&*entry.scan).map_err(io::Error::other)?;
    let path_bytes: &[u8] = OsStr::as_bytes(path.as_os_str());
    statement
        .execute(params![
            path_bytes,
            entry.version.inode as i64,
            entry.version.len.min(i64::MAX as u64) as i64,
            entry.version.modified.0,
            entry.version.modified.1,
            entry.version.changed.0,
            entry.version.changed.1,
            scan_bytes,
        ])
        .map_err(map_sql)?;
    Ok(())
}

fn trim_limits(
    tx: &rusqlite::Transaction<'_>,
    max_entries: usize,
    max_payload_bytes: u64,
) -> io::Result<()> {
    let count: i64 = tx
        .query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))
        .map_err(map_sql)?;
    if count as usize > max_entries {
        tx.execute(
            "DELETE FROM entries WHERE path NOT IN (
                 SELECT path FROM entries
                 ORDER BY mtime_sec DESC, mtime_nsec DESC, path ASC
                 LIMIT ?1
             )",
            params![max_entries as i64],
        )
        .map_err(map_sql)?;
    }
    // SQLite stores `path` and `scan` uncompressed inside database pages, so
    // `SUM(LENGTH(path) + LENGTH(scan)) <= page_count * page_size`. When the
    // whole database is already below `max_payload_bytes`, skip the full
    // B-tree payload scan in O(1).
    if db_logical_bytes(tx)? <= max_payload_bytes {
        return Ok(());
    }
    let total_payload: i64 = tx
        .query_row(
            "SELECT COALESCE(SUM(LENGTH(path) + LENGTH(scan)), 0) FROM entries",
            [],
            |row| row.get(0),
        )
        .map_err(map_sql)?;
    if total_payload as u64 > max_payload_bytes {
        let mut statement = tx
            .prepare(
                "SELECT path, LENGTH(path) + LENGTH(scan)
                 FROM entries
                 ORDER BY mtime_sec DESC, mtime_nsec DESC, path ASC",
            )
            .map_err(map_sql)?;
        let mut remaining = max_payload_bytes;
        let mut to_delete = Vec::new();
        let rows = statement
            .query_map([], |row| {
                let path: Vec<u8> = row.get(0)?;
                let size: i64 = row.get(1)?;
                Ok((path, size.max(0) as u64))
            })
            .map_err(map_sql)?;
        for row in rows {
            let (path_bytes, size) = row.map_err(map_sql)?;
            if let Some(after) = remaining.checked_sub(size) {
                remaining = after;
            } else {
                to_delete.push(path_bytes);
            }
        }
        drop(statement);
        if !to_delete.is_empty() {
            let mut delete = tx
                .prepare("DELETE FROM entries WHERE path = ?1")
                .map_err(map_sql)?;
            for path_bytes in to_delete {
                delete.execute(params![path_bytes]).map_err(map_sql)?;
            }
        }
    }
    Ok(())
}

fn db_logical_bytes(conn: &Connection) -> io::Result<u64> {
    let page_count: i64 = conn
        .pragma_query_value(None, "page_count", |row| row.get(0))
        .map_err(map_sql)?;
    let page_size: i64 = conn
        .pragma_query_value(None, "page_size", |row| row.get(0))
        .map_err(map_sql)?;
    Ok((page_count.max(0) as u64).saturating_mul(page_size.max(0) as u64))
}

fn disk_file_bytes(path: &Path) -> io::Result<u64> {
    Ok(std::fs::symlink_metadata(path)?.len())
}

/// Runs `PRAGMA wal_checkpoint(TRUNCATE)` and returns `true` if the checkpoint
/// completed without being blocked by an active reader (`busy == 0`).
fn wal_checkpoint_truncate(conn: &Connection) -> io::Result<bool> {
    let busy: i64 = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |row| row.get(0))
        .map_err(map_sql)?;
    Ok(busy == 0)
}

fn compact_sqlite(conn: &Connection, full_vacuum: bool) -> io::Result<bool> {
    if full_vacuum {
        // Ensure pre-existing auto_vacuum=NONE catalogs upgrade permanently on
        // their first full VACUUM so future deletes reclaim pages cheaply.
        conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL; VACUUM;")
            .map_err(map_sql)?;
    } else {
        conn.execute_batch("PRAGMA incremental_vacuum;")
            .map_err(map_sql)?;
    }
    wal_checkpoint_truncate(conn)
}

fn checkpoint_blocked_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "Catalog WAL checkpoint blocked by an active reader",
    )
}

/// Ensures the actual SQLite database file size (including B-tree, index, and
/// freelist pages) stays at or below `max_file_bytes` so a subsequent `load`
/// will never classify the catalog as `Oversized` and wipe it.
fn enforce_file_size_limit(
    conn: &mut Connection,
    path: &Path,
    max_file_bytes: u64,
) -> io::Result<()> {
    let mut logical = db_logical_bytes(conn)?;
    let mut disk = disk_file_bytes(path)?;
    if logical <= max_file_bytes && disk <= max_file_bytes {
        return Ok(());
    }
    // First reclaim free pages cheaply; if still over budget (for example on
    // a pre-existing DB with auto_vacuum=NONE or heavy fragmentation), fall
    // back to a full VACUUM before evicting live rows.
    let checkpointed = compact_sqlite(conn, false)?;
    logical = db_logical_bytes(conn)?;
    disk = disk_file_bytes(path)?;
    if logical <= max_file_bytes && disk <= max_file_bytes {
        return Ok(());
    }
    if logical <= max_file_bytes && !checkpointed {
        return Err(checkpoint_blocked_error());
    }
    let checkpointed = compact_sqlite(conn, true)?;
    logical = db_logical_bytes(conn)?;
    disk = disk_file_bytes(path)?;
    if logical <= max_file_bytes && disk <= max_file_bytes {
        return Ok(());
    }
    if logical <= max_file_bytes && !checkpointed {
        return Err(checkpoint_blocked_error());
    }
    // Drive eviction strictly from `logical` so a reader-blocked WAL truncation
    // never blames and wipes live rows.
    while logical > max_file_bytes {
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))
            .map_err(map_sql)?;
        if count <= 0 {
            break;
        }
        // Scale eviction proportionally to the overshoot (with a 10% floor) so
        // large index/B-tree overheads converge in 1-2 vacuums.
        let excess = logical.saturating_sub(max_file_bytes);
        let proportional = ((count as u128)
            .saturating_mul(excess as u128)
            .div_ceil(logical as u128))
        .min(count as u128) as i64;
        let evict = proportional.max(count / 10).max(1).min(count);
        let tx = conn.transaction().map_err(map_sql)?;
        tx.execute(
            "DELETE FROM entries WHERE path IN (
                 SELECT path FROM entries
                 ORDER BY mtime_sec ASC, mtime_nsec ASC, path DESC
                 LIMIT ?1
             )",
            params![evict],
        )
        .map_err(map_sql)?;
        tx.commit().map_err(map_sql)?;
        let checkpointed = compact_sqlite(conn, true)?;
        logical = db_logical_bytes(conn)?;
        disk = disk_file_bytes(path)?;
        if logical <= max_file_bytes && !checkpointed {
            return Err(checkpoint_blocked_error());
        }
    }
    if disk > max_file_bytes && logical <= max_file_bytes && !wal_checkpoint_truncate(conn)? {
        return Err(checkpoint_blocked_error());
    }
    Ok(())
}

/// Applies `upserts` and `deletes` incrementally to the SQLite catalog at
/// `path`. The caller holds `CatalogLock(LOCK_EX)`.
pub(super) fn save_incremental(
    path: &Path,
    upserts: &[(PathBuf, Entry)],
    deletes: &[PathBuf],
    max_entries: usize,
    max_payload_bytes: u64,
    max_file_bytes: u64,
) -> io::Result<()> {
    save_waiting(
        path,
        upserts,
        deletes,
        max_entries,
        max_payload_bytes,
        max_file_bytes,
        BUSY_TIMEOUT,
    )
}

/// [`save_incremental`], waiting up to `busy_timeout` for each lock another
/// connection holds.
pub(super) fn save_waiting(
    path: &Path,
    upserts: &[(PathBuf, Entry)],
    deletes: &[PathBuf],
    max_entries: usize,
    max_payload_bytes: u64,
    max_file_bytes: u64,
    busy_timeout: Duration,
) -> io::Result<()> {
    let mut legacy_entries = Vec::new();
    match classify_file(path, STORE_LIMIT) {
        FileKind::Missing | FileKind::Sqlite => {}
        FileKind::Unsafe => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Catalog path is not a regular file",
            ));
        }
        FileKind::Oversized => {
            let _ = std::fs::remove_file(path);
            remove_sqlite_sidecars(path);
        }
        FileKind::Other => {
            if let ReadOutcome::Loaded(stored) = read_stored(path) {
                legacy_entries = stored.entries;
            }
            let _ = std::fs::remove_file(path);
            remove_sqlite_sidecars(path);
        }
    }

    let open = || {
        let conn = open_writable(path, busy_timeout)?;
        init_schema(&conn)?;
        Ok(conn)
    };
    let mut conn = match open() {
        Err(error) if needs_replacing(&error) => {
            let _ = std::fs::remove_file(path);
            remove_sqlite_sidecars(path);
            open()?
        }
        opened => opened?,
    };

    let tx = conn.transaction().map_err(map_sql)?;
    {
        let mut upsert = tx.prepare_cached(UPSERT_SQL).map_err(map_sql)?;
        for (entry_path, entry) in &legacy_entries {
            upsert_entry(&mut upsert, entry_path, entry)?;
        }
        for (entry_path, entry) in upserts {
            upsert_entry(&mut upsert, entry_path, entry)?;
        }
        if !deletes.is_empty() {
            let mut delete = tx
                .prepare_cached("DELETE FROM entries WHERE path = ?1")
                .map_err(map_sql)?;
            for entry_path in deletes {
                let path_bytes: &[u8] = OsStr::as_bytes(entry_path.as_os_str());
                delete.execute(params![path_bytes]).map_err(map_sql)?;
            }
        }
    }
    trim_limits(&tx, max_entries, max_payload_bytes)?;
    tx.commit().map_err(map_sql)?;
    let enforce = enforce_file_size_limit(&mut conn, path, max_file_bytes);
    restrict_sidecars(path);
    // Keep the main database file private without following symlinks.
    if let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
    {
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    enforce
}

/// Looks up cached conversation titles for specific transcript `paths` from a
/// SQLite catalog store without loading the full catalog. Returns only paths
/// that have a non-empty cached title; any missing, busy, or foreign-version
/// catalog fails open with an empty map.
#[cfg(feature = "host")]
pub(super) fn lookup_titles(
    store_path: &Path,
    paths: &[&Path],
) -> std::collections::HashMap<PathBuf, String> {
    use rusqlite::OptionalExtension as _;
    let mut found = std::collections::HashMap::new();
    if paths.is_empty() || !matches!(classify_file(store_path, STORE_LIMIT), FileKind::Sqlite) {
        return found;
    }
    let Ok(conn) = open_read_only(store_path, Duration::from_millis(50)) else {
        return found;
    };
    let Ok(version) = conn.pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))
    else {
        return found;
    };
    if version != SQLITE_FORMAT {
        return found;
    }
    let Ok(mut statement) = conn.prepare("SELECT scan FROM entries WHERE path = ?1") else {
        return found;
    };
    for &transcript in paths {
        if found.contains_key(transcript) {
            continue;
        }
        let path_bytes = OsStr::as_bytes(transcript.as_os_str());
        let Ok(Some(scan_bytes)) = statement
            .query_row([path_bytes], |row| row.get::<_, Vec<u8>>(0))
            .optional()
        else {
            continue;
        };
        let Ok(scan) = postcard::from_bytes::<Scan>(&scan_bytes) else {
            continue;
        };
        if let Some(title) = scan
            .summary()
            .and_then(crate::scan::Summary::title)
            .filter(|title| !title.trim().is_empty())
        {
            found.insert(transcript.to_path_buf(), title);
        }
    }
    found
}
