//! Durable recognition evidence for courier prompts. This store is independent
//! of the workspace schema so installation rollback leaves its evidence intact.

use crate::{
    agent_execution::mailbox::{FrameEvidence, Recognizer, Seal},
    model::TerminalId,
};
use rusqlite::{Connection, Error, OpenFlags, OptionalExtension, Statement, ffi, params};
use std::{
    collections::HashMap,
    ffi::OsString,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

// A DELETE-mode writer can hold the exclusive lock through a synchronous
// commit. Let SQLite retry the lock while bounding the wait on the helper's
// actor thread. A history page acquires a single read transaction.
const READER_BUSY_TIMEOUT: Duration = Duration::from_millis(250);
const WARNING_INTERVAL: Duration = Duration::from_secs(60);
const LOOKUP_LENGTHS: &str =
    "SELECT lengths FROM delivered_frames WHERE recipient = ?1 AND digest = ?2";

pub struct DeliveredFrames {
    path: PathBuf,
    db: Mutex<Connection>,
}

impl DeliveredFrames {
    pub fn open(path: &Path, busy_timeout: Duration) -> rusqlite::Result<Self> {
        let db = Self::connect(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        db.busy_timeout(busy_timeout)?;
        db.execute_batch(
            "PRAGMA synchronous=FULL;
             CREATE TABLE IF NOT EXISTS delivered_frames(
                 recipient BLOB NOT NULL CHECK(length(recipient) = 16),
                 digest BLOB NOT NULL CHECK(length(digest) = 32),
                 lengths BLOB NOT NULL CHECK(length(lengths) BETWEEN 4 AND 256
                                            AND length(lengths) % 4 = 0),
                 PRIMARY KEY (recipient, digest)
             ) STRICT, WITHOUT ROWID;",
        )?;
        Ok(Self {
            path: path.to_owned(),
            db: Mutex::new(db),
        })
    }

    fn connect(path: &Path, flags: OpenFlags) -> rusqlite::Result<Connection> {
        Connection::open_with_flags(
            crate::secure_file::sqlite_path(path),
            flags | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
    }

    /// Persist before offering the prompt to the provider, so a live echo or
    /// a crash before acknowledgment cannot outrun its evidence.
    pub fn record(&self, recipient: TerminalId, evidence: &FrameEvidence) -> Result<bool, String> {
        let lengths: Vec<u8> = evidence
            .lengths
            .iter()
            .flat_map(|len| len.to_le_bytes())
            .collect();
        self.db
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .execute(
                "INSERT INTO delivered_frames(recipient, digest, lengths) VALUES (?1, ?2, ?3)
                 ON CONFLICT(recipient, digest) DO NOTHING",
                params![recipient.as_uuid().as_bytes(), evidence.digest, lengths],
            )
            .map(|inserted| inserted == 1)
            .map_err(|e| e.to_string())
    }

    /// Whether delivery evidence for `digest` of `recipient` is recorded.
    pub fn contains(&self, recipient: TerminalId, digest: [u8; 32]) -> Result<bool, String> {
        self.db
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM delivered_frames WHERE recipient = ?1 AND digest = ?2
                 )",
                params![recipient.as_uuid().as_bytes(), digest],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())
    }

    /// Delete only a record added by this offer, which was proved unsent.
    pub fn forget(&self, recipient: TerminalId, digest: [u8; 32]) -> Result<(), String> {
        self.db
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .execute(
                "DELETE FROM delivered_frames WHERE recipient = ?1 AND digest = ?2",
                params![recipient.as_uuid().as_bytes(), digest],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub fn recognizer(&self, seal: &Seal, recipients: Vec<TerminalId>) -> Recognizer {
        let scope = DeliveryScope {
            database: self.path.clone().into_os_string(),
            recipients,
        };
        Recognizer {
            key: seal.0,
            deliveries: Some(scope.into_reader()),
        }
    }
}

/// Only a helper receives this scope on its private startup channel.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct DeliveryScope {
    database: OsString,
    recipients: Vec<TerminalId>,
}

impl DeliveryScope {
    pub(super) fn into_reader(self) -> RecipientFrames {
        RecipientFrames {
            reader: ReceiptReader {
                path: self.database.into(),
                db: Mutex::new(None),
            },
            recipients: self.recipients,
            warnings: Mutex::default(),
        }
    }
}

struct ReceiptReader {
    path: PathBuf,
    db: Mutex<Option<Connection>>,
}

impl ReceiptReader {
    fn connect(&self, flags: OpenFlags) -> rusqlite::Result<Connection> {
        let db = DeliveredFrames::connect(&self.path, flags)?;
        db.busy_timeout(READER_BUSY_TIMEOUT)?;
        if flags == OpenFlags::SQLITE_OPEN_READ_WRITE {
            // SQLite's pager may recover a hot journal. SQL on this
            // temporary connection is still limited to reads.
            db.pragma_update(None, "query_only", true)?;
        }
        db.pragma_update(None, "cache_size", -64)?;
        Ok(db)
    }

    fn read<T>(&self, query: impl Fn(&Connection) -> rusqlite::Result<T>) -> rusqlite::Result<T> {
        // Reuse an idle connection. A reader already waiting on SQLite
        // must not add its busy timeout to another reader's request.
        let mut db = self.db.lock().unwrap_or_else(|p| p.into_inner()).take();
        let result = (|| {
            if let Some(open) = db.as_ref()
                && database_moved(open)?
            {
                drop(db.take());
            }
            if db.is_none() {
                db = Some(self.connect(OpenFlags::SQLITE_OPEN_READ_ONLY)?);
            }
            query(db.as_ref().expect("receipt reader is open"))
        })();

        match result.as_ref().err().and_then(|error| error.sqlite_error()) {
            Some(error) if error.extended_code == ffi::SQLITE_READONLY_ROLLBACK => {
                drop(db.take());
                return query(&self.connect(OpenFlags::SQLITE_OPEN_READ_WRITE)?);
            }
            Some(error) if error.code == ffi::ErrorCode::CannotOpen => return result,
            _ => {}
        }
        if let Some(db) = db {
            let previous = self
                .db
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .replace(db);
            drop(previous);
        }
        result
    }
}

fn database_moved(db: &Connection) -> rusqlite::Result<bool> {
    let mut moved: std::ffi::c_int = 0;
    // SAFETY: the connection is locked by its owner, and HAS_MOVED writes
    // one C int for the file backing the main database on the Unix VFS.
    let code = unsafe {
        ffi::sqlite3_file_control(
            db.handle(),
            c"main".as_ptr(),
            ffi::SQLITE_FCNTL_HAS_MOVED,
            (&mut moved as *mut std::ffi::c_int).cast(),
        )
    };
    match code {
        ffi::SQLITE_OK => Ok(moved != 0),
        code => Err(Error::SqliteFailure(ffi::Error::new(code), None)),
    }
}

type ErrorKind = (std::mem::Discriminant<Error>, Option<i32>);

struct Warning {
    last: Instant,
    suppressed: u64,
}

pub(super) fn is_contention(error: &Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(ffi::ErrorCode::DatabaseBusy | ffi::ErrorCode::DatabaseLocked)
    )
}

pub(super) struct RecipientFrames {
    reader: ReceiptReader,
    recipients: Vec<TerminalId>,
    warnings: Mutex<HashMap<ErrorKind, Warning>>,
}

impl RecipientFrames {
    pub(super) fn scope(&self) -> DeliveryScope {
        DeliveryScope {
            database: self.reader.path.clone().into_os_string(),
            recipients: self.recipients.clone(),
        }
    }

    fn lookup(
        &self,
        query: &mut Statement<'_>,
        seal: &Seal,
        digest: &[u8; 32],
    ) -> rusqlite::Result<Option<Vec<u32>>> {
        for &recipient in &self.recipients {
            let key = seal.delivery_key(recipient, digest);
            let lengths = query
                .query_row(params![recipient.as_uuid().as_bytes(), key], lengths)
                .optional()?;
            if lengths.is_some() {
                return Ok(lengths);
            }
        }
        Ok(None)
    }

    pub(super) fn lengths(&self, seal: &Seal, digest: &[u8; 32]) -> Option<Vec<u32>> {
        self.read(|db| {
            let mut query = db.prepare_cached(LOOKUP_LENGTHS)?;
            self.lookup(&mut query, seal, digest)
        })
        .ok()
        .flatten()
    }

    pub(super) fn batch_lengths<'a>(
        &self,
        seal: &Seal,
        digests: impl Iterator<Item = &'a [u8; 32]> + Clone,
    ) -> rusqlite::Result<Vec<Option<Vec<u32>>>> {
        self.read(|db| {
            let transaction = db.unchecked_transaction()?;
            let results = {
                let mut query = transaction.prepare_cached(LOOKUP_LENGTHS)?;
                digests
                    .clone()
                    .map(|digest| self.lookup(&mut query, seal, digest))
                    .collect::<rusqlite::Result<_>>()?
            };
            transaction.commit()?;
            Ok(results)
        })
    }

    fn read<T>(&self, lookup: impl Fn(&Connection) -> rusqlite::Result<T>) -> rusqlite::Result<T> {
        self.reader.read(lookup).inspect_err(|error| {
            if let Some(suppressed) = self.warning(error, Instant::now()) {
                tracing::warn!(%error, suppressed, "cannot verify a delivered mailbox prompt");
            }
        })
    }

    fn warning(&self, error: &Error, now: Instant) -> Option<u64> {
        use std::collections::hash_map::Entry;
        let kind = (
            std::mem::discriminant(error),
            error.sqlite_error().map(|error| error.extended_code),
        );
        let mut warnings = self.warnings.lock().unwrap_or_else(|p| p.into_inner());
        match warnings.entry(kind) {
            Entry::Vacant(entry) => {
                entry.insert(Warning {
                    last: now,
                    suppressed: 0,
                });
                Some(0)
            }
            Entry::Occupied(mut entry) => {
                let warning = entry.get_mut();
                if now.saturating_duration_since(warning.last) < WARNING_INTERVAL {
                    warning.suppressed = warning.suppressed.saturating_add(1);
                    None
                } else {
                    warning.last = now;
                    Some(std::mem::take(&mut warning.suppressed))
                }
            }
        }
    }
}

fn lengths(row: &rusqlite::Row<'_>) -> rusqlite::Result<Vec<u32>> {
    let encoded: Vec<u8> = row.get(0)?;
    Ok(encoded
        .as_chunks::<4>()
        .0
        .iter()
        .copied()
        .map(u32::from_le_bytes)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process::Command, sync::Arc};

    fn writer(path: &Path) -> Arc<DeliveredFrames> {
        fs::File::create(path).unwrap();
        Arc::new(DeliveredFrames::open(path, Duration::from_secs(1)).unwrap())
    }

    fn reader(path: &Path, recipient: TerminalId) -> RecipientFrames {
        DeliveryScope {
            database: path.as_os_str().to_owned(),
            recipients: vec![recipient],
        }
        .into_reader()
    }

    #[test]
    fn readers_do_not_wait_for_another_readers_connection() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("frames.sqlite");
        let _writer = writer(&path);
        let recipient = reader(&path, TerminalId::new());
        let reader = &recipient.reader;
        let (entered, first) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let (finished, second) = std::sync::mpsc::channel();

        std::thread::scope(|scope| {
            scope.spawn(move || {
                reader
                    .read(|_| {
                        entered.send(()).unwrap();
                        released.recv_timeout(Duration::from_secs(5)).unwrap();
                        Ok(())
                    })
                    .unwrap();
            });
            first.recv_timeout(Duration::from_secs(5)).unwrap();
            scope.spawn(move || finished.send(reader.read(|_| Ok(()))).unwrap());
            let result = second.recv_timeout(Duration::from_secs(5));
            release.send(()).unwrap();
            assert!(result.unwrap().is_ok());
        });
    }

    #[test]
    fn reader_reconnects_when_the_receipt_file_is_recreated() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("frames.sqlite3");
        let recipient = TerminalId::new();
        let seal = Seal::new([23; 32]);
        let digest = [31; 32];
        let mut evidence = FrameEvidence {
            digest: seal.delivery_key(recipient, &digest),
            lengths: vec![11],
        };
        let reader = reader(&path, recipient);
        assert_eq!(reader.lengths(&seal, &digest), None);
        let original = writer(&path);
        original.record(recipient, &evidence).unwrap();
        assert_eq!(reader.lengths(&seal, &digest), Some(vec![11]));

        fs::rename(&path, root.path().join("retired.sqlite3")).unwrap();
        assert_eq!(reader.lengths(&seal, &digest), None);
        let replacement = writer(&path);
        evidence.lengths = vec![22];
        replacement.record(recipient, &evidence).unwrap();
        assert_eq!(reader.lengths(&seal, &digest), Some(vec![22]));

        fs::rename(&path, root.path().join("also-retired.sqlite3")).unwrap();
        let empty = writer(&path);
        assert_eq!(reader.lengths(&seal, &digest), None);
        empty.record(recipient, &evidence).unwrap();
        assert_eq!(reader.lengths(&seal, &digest), Some(vec![22]));
    }

    #[test]
    fn reader_waits_out_an_exclusive_receipt_write() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("frames.sqlite3");
        let recipient = TerminalId::new();
        let seal = Seal::new([23; 32]);
        let digest = [31; 32];
        let frames = writer(&path);
        let reader = reader(&path, recipient);
        assert_eq!(reader.lengths(&seal, &digest), None);

        let db = frames.db.lock().unwrap();
        db.execute_batch("BEGIN EXCLUSIVE").unwrap();
        db.execute(
            "INSERT INTO delivered_frames VALUES (?1, ?2, ?3)",
            params![
                recipient.as_uuid().as_bytes(),
                seal.delivery_key(recipient, &digest),
                11u32.to_le_bytes()
            ],
        )
        .unwrap();

        type BusyHandshake = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);
        thread_local! {
            static BUSY: std::cell::RefCell<Option<BusyHandshake>> = const { std::cell::RefCell::new(None) };
        }
        let (blocked, busy) = std::sync::mpsc::channel();
        let (committed, released) = std::sync::mpsc::channel();
        reader
            .reader
            .db
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .busy_handler(Some(|attempt| {
                assert_eq!(attempt, 0);
                BUSY.with_borrow_mut(|handshake| {
                    let (blocked, released) = handshake.take().unwrap();
                    blocked.send(()).unwrap();
                    released.recv().is_ok()
                })
            }))
            .unwrap();

        std::thread::scope(|scope| {
            let read = scope.spawn(move || {
                BUSY.set(Some((blocked, released)));
                reader.lengths(&seal, &digest)
            });
            let observed_busy = busy.recv_timeout(Duration::from_secs(5));
            let commit = db.execute_batch("COMMIT");
            let _ = committed.send(());
            observed_busy.unwrap();
            commit.unwrap();
            assert_eq!(read.join().unwrap(), Some(vec![11]));
        });
    }

    #[test]
    fn read_failures_are_rate_limited_by_error_and_scope_and_report_suppression() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("missing.sqlite3");
        let recipient = TerminalId::new();
        let first = reader(&path, recipient);
        let second = reader(&path, recipient);
        let missing = Error::SqliteFailure(ffi::Error::new(ffi::SQLITE_CANTOPEN), None);
        let busy = Error::SqliteFailure(ffi::Error::new(ffi::SQLITE_BUSY), None);
        let now = Instant::now();
        assert_eq!(first.warning(&busy, now), Some(0));
        assert_eq!(first.warning(&busy, now), None);
        assert_eq!(first.warning(&missing, now), Some(0));
        assert_eq!(first.warning(&busy, now), None);
        assert_eq!(second.warning(&busy, now), Some(0));
        assert_eq!(first.warning(&busy, now + WARNING_INTERVAL), Some(2));
        assert_eq!(first.warning(&busy, now + 2 * WARNING_INTERVAL), Some(0));
        assert_eq!(first.warning(&missing, now + WARNING_INTERVAL), Some(0));
    }

    #[test]
    fn reader_recovers_a_hot_journal_then_returns_to_read_only() {
        const DATABASE: &str = "CAGENTS_TEST_HOT_RECEIPT_JOURNAL";
        if let Some(path) = std::env::var_os(DATABASE) {
            let db = DeliveredFrames::connect(Path::new(&path), OpenFlags::SQLITE_OPEN_READ_WRITE)
                .unwrap();
            db.execute_batch("BEGIN IMMEDIATE; DELETE FROM delivered_frames;")
                .unwrap();
            db.cache_flush().unwrap();
            // The kernel releases the locks, leaving the flushed transaction
            // and its journal as they were at the point of interruption.
            std::process::exit(0);
        }

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("frames.sqlite3");
        let recipient = TerminalId::new();
        let seal = Seal::new([23; 32]);
        let digest = [31; 32];
        let evidence = FrameEvidence {
            digest: seal.delivery_key(recipient, &digest),
            lengths: vec![11],
        };
        writer(&path).record(recipient, &evidence).unwrap();
        let reader = reader(&path, recipient);
        assert_eq!(reader.lengths(&seal, &digest), Some(vec![11]));

        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env(DATABASE, &path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let raw_reader = DeliveredFrames::connect(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let error = raw_reader
            .query_row("SELECT count(*) FROM delivered_frames", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap_err();
        assert_eq!(
            error.sqlite_error().unwrap().extended_code,
            ffi::SQLITE_READONLY_ROLLBACK
        );
        drop(raw_reader);

        assert_eq!(reader.lengths(&seal, &digest), Some(vec![11]));
        assert_eq!(reader.lengths(&seal, &digest), Some(vec![11]));
        let db = reader.reader.db.into_inner().unwrap().unwrap();
        assert!(db.is_readonly("main").unwrap());
    }

    #[test]
    fn contains_reports_recorded_and_forgotten_digests() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("frames.sqlite3");
        let frames = writer(&path);
        let recipient = TerminalId::new();
        let other = TerminalId::new();
        let seal = Seal::new([23; 32]);
        let digest = seal.delivery_key(recipient, &[31; 32]);
        let evidence = FrameEvidence {
            digest,
            lengths: vec![11],
        };

        assert!(!frames.contains(recipient, digest).unwrap());
        assert!(frames.record(recipient, &evidence).unwrap());
        assert!(frames.contains(recipient, digest).unwrap());
        assert!(!frames.contains(other, digest).unwrap());
        assert!(!frames.contains(recipient, [99; 32]).unwrap());

        frames.forget(recipient, digest).unwrap();
        assert!(!frames.contains(recipient, digest).unwrap());
    }
}
