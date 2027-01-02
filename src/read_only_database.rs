//! Another program's SQLite database, read while that program may have it open.

use rusqlite::{Connection, OpenFlags};
use std::{path::Path, time::Duration};

/// How long to wait for the program that owns the database.
const BUSY_TIMEOUT: Duration = Duration::from_millis(500);

pub(crate) fn exists_side(path: &Path, suffix: &str) -> bool {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    Path::new(&name).exists()
}

/// Opens the database at `path` to read what was last committed to it. Nothing
/// is written there or beside it.
pub fn open(path: &Path) -> rusqlite::Result<Connection> {
    // A log without its index is one a crash or a hand left behind. Reading
    // through it would take an index a read-only connection may not create, so
    // the database is read as it stands, short of what only that log holds,
    // which the next read after its owner's own picks up.
    let live = exists_side(path, "-wal") && exists_side(path, "-shm");
    let mut uri = String::from("file:");
    uri.push_str(&encode(path));
    // Its index is only read, never made or marked: SQLite keeps what it needs
    // of it in memory, so a read that races the owner closing the database
    // leaves no index behind it.
    uri.push_str(if live {
        "?mode=ro&readonly_shm=1"
    } else {
        "?mode=ro&immutable=1"
    });
    let connection = Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    connection.pragma_update(None, "query_only", true)?;
    Ok(connection)
}

/// `path` as the path of a `file:` URI, which reserves `?`, `#` and `%`.
fn encode(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut encoded = String::new();
    for byte in path.as_os_str().as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(char::from(*byte))
            }
            other => encoded.push_str(&format!("%{other:02X}")),
        }
    }
    encoded
}
