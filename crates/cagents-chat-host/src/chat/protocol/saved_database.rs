//! A provider's SQLite database, read without its provider noticing.
//!
//! Its provider may have it open, or have been killed with its latest work
//! still in the write-ahead log. An ordinary read-only connection takes locks
//! in the shared-memory file beside it, and writes one where there is none.
//! Here nothing is locked or written: SQLite indexes the log in memory, and
//! [`Stamp`] says whether what was read meanwhile can be trusted.
use crate::fs_safety;
use rusqlite::{Connection, OpenFlags, config::DbConfig};
use std::{
    fs::{Metadata, OpenOptions},
    io::{self, Read as _},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
};

/// The header of a write-ahead log. Its salts are others whenever the log
/// starts over.
const LOG_HEADER: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    device: u64,
    inode: u64,
    length: u64,
    modified: (i64, i64),
}
impl FileStamp {
    fn of(metadata: &Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            length: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
        }
    }
}

/// What a database and its log were at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    database: FileStamp,
    log: Option<(FileStamp, [u8; LOG_HEADER])>,
}

/// What became of a saved conversation since it was opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    None,
    /// What was opened is still there, with more after it.
    Grown,
    Replaced,
}

/// `path` with `suffix` after its name, as SQLite names what goes with it.
fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

const IRREGULAR: &str = "The saved conversation must be a regular file";

/// What is at `path`, where that is a file. It isn't opened: closing it would
/// let go of the locks this process may have on it elsewhere.
fn regular(path: &Path) -> io::Result<Metadata> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_file() {
        return Err(io::Error::other(IRREGULAR));
    }
    Ok(metadata)
}

/// What is at `path`, where there is a file that holds anything.
fn filled(path: &Path) -> io::Result<Option<Metadata>> {
    match regular(path) {
        Ok(metadata) => Ok((metadata.len() > 0).then_some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// What the log at `path` was, with its header.
fn log(path: &Path) -> io::Result<Option<(FileStamp, [u8; LOG_HEADER])>> {
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path);
    let mut file = match opened {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        opened => opened?,
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other(IRREGULAR));
    }
    let mut header = [0; LOG_HEADER];
    match file.read_exact(&mut header) {
        // One that short holds nothing.
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        read => read?,
    }
    Ok(Some((FileStamp::of(&metadata), header)))
}

impl Stamp {
    pub fn of(path: &Path) -> io::Result<Self> {
        Ok(Self {
            database: FileStamp::of(&regular(path)?),
            log: log(&beside(path, "-wal"))?,
        })
    }

    /// What became of the database at `path` since. One that is gone is still
    /// read from where it was opened.
    pub fn change(&self, path: &Path) -> Change {
        let now = match Self::of(path) {
            Ok(now) => now,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Change::None,
            Err(_) => return Change::Replaced,
        };
        // The log was moved into the database, over pages that a reader takes
        // for those of before.
        if now.database != self.database {
            return Change::Replaced;
        }
        match (&self.log, &now.log) {
            (None, None) => Change::None,
            (None, Some(_)) => Change::Grown,
            (Some((before, header)), Some((after, now)))
                if header == now
                    && (before.device, before.inode) == (after.device, after.inode)
                    && before.length <= after.length =>
            {
                if before == after {
                    Change::None
                } else {
                    Change::Grown
                }
            }
            _ => Change::Replaced,
        }
    }
}

/// Opens the database at `path`, which `stamp` was taken of, as it was last
/// committed. Later commits don't show, and [`Stamp::change`] says whether
/// what is read still holds.
pub(super) fn open(path: &Path, stamp: &Stamp) -> Result<Connection, String> {
    // Its provider is in the middle of a change, or was killed there. Only
    // SQLite with its locks can undo that one.
    if filled(&beside(path, "-journal"))
        .map_err(|error| error.to_string())?
        .is_some()
    {
        return Err("The saved conversation is being changed".into());
    }
    let path = crate::secure_file::sqlite_path(path);
    let mut address = url::Url::from_file_path(&path)
        .map_err(|()| "The saved conversation has no absolute path".to_owned())?;
    address.set_query(Some(if stamp.log.is_some() {
        "mode=ro&vfs=unix-none"
    } else {
        // Else SQLite makes a log to read.
        "mode=ro&immutable=1"
    }));
    let open = || -> rusqlite::Result<Connection> {
        let connection = Connection::open_with_flags(
            address.as_str(),
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NOFOLLOW
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        connection.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
        connection.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
        connection.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_VIEW, false)?;
        // Has the log's index kept in memory rather than in a file that its
        // provider shares.
        connection.pragma_update_and_check(None, "locking_mode", "EXCLUSIVE", |_| Ok(()))?;
        Ok(connection)
    };
    open().map_err(|error| error.to_string())
}

/// The database `name` under `root`, where there is one. Nothing on the way
/// from `root` to it may be a link.
pub(super) fn beneath(root: &Path, name: &Path) -> io::Result<Option<PathBuf>> {
    let absent = |error: io::Error| match error.kind() {
        io::ErrorKind::NotFound => Ok(None),
        _ => Err(error),
    };
    let root = match root.canonicalize() {
        Ok(root) => root,
        Err(error) => return absent(error),
    };
    let opened = match fs_safety::Root::open(&root) {
        Ok(opened) => opened,
        Err(error) => return absent(error),
    };
    match fs_safety::metadata_beneath(&opened, name) {
        Ok(_) => Ok(Some(root.join(name))),
        Err(error) if error.is_not_found() => Ok(None),
        Err(error) => Err(io::Error::other(error.to_string())),
    }
}
