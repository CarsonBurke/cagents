//! Durable recognition evidence for courier prompts. This store is independent
//! of the workspace schema so installation rollback leaves its evidence intact.

use crate::{
    agent_execution::mailbox::{FrameEvidence, Recognizer, Seal},
    model::TerminalId,
};
use rusqlite::{Connection, Error, OpenFlags, OptionalExtension, ffi, params};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

// Replay probes run synchronously per courier prompt. Tolerate a brief
// commit without letting each contended probe stall history for seconds.
const READER_BUSY_TIMEOUT: Duration = Duration::from_millis(25);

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

    pub fn recognizer(self: &Arc<Self>, seal: &Seal, recipients: Vec<TerminalId>) -> Recognizer {
        Recognizer {
            key: seal.0,
            deliveries: Some(RecipientFrames {
                frames: FrameStore::Writer(self.clone()),
                recipients,
            }),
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
            frames: FrameStore::Reader(ReceiptReader {
                path: self.database.into(),
                db: Mutex::new(None),
            }),
            recipients: self.recipients,
        }
    }
}

enum FrameStore {
    Writer(Arc<DeliveredFrames>),
    Reader(ReceiptReader),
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
        let mut db = self.db.lock().unwrap_or_else(|p| p.into_inner());
        let result = (|| {
            if let Some(open) = db.as_ref()
                && database_moved(open)?
            {
                drop(db.take());
            }
            if db.is_none() {
                *db = Some(self.connect(OpenFlags::SQLITE_OPEN_READ_ONLY)?);
            }
            query(db.as_ref().expect("receipt reader is open"))
        })();

        match result.as_ref().err().and_then(|error| error.sqlite_error()) {
            Some(error)
                if matches!(
                    error.extended_code,
                    ffi::SQLITE_READONLY_ROLLBACK | ffi::SQLITE_READONLY_RECOVERY
                ) =>
            {
                drop(db.take());
                query(&self.connect(OpenFlags::SQLITE_OPEN_READ_WRITE)?)
            }
            Some(error)
                if error.code == ffi::ErrorCode::CannotOpen
                    || error.extended_code == ffi::SQLITE_BUSY_RECOVERY =>
            {
                drop(db.take());
                let reopened = self.connect(OpenFlags::SQLITE_OPEN_READ_ONLY)?;
                let result = query(&reopened);
                if result.is_ok() {
                    *db = Some(reopened);
                }
                result
            }
            _ => result,
        }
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

pub(super) struct RecipientFrames {
    frames: FrameStore,
    recipients: Vec<TerminalId>,
}

impl RecipientFrames {
    pub(super) fn scope(&self) -> DeliveryScope {
        let path = match &self.frames {
            FrameStore::Writer(frames) => &frames.path,
            FrameStore::Reader(reader) => &reader.path,
        };
        DeliveryScope {
            database: path.clone().into_os_string(),
            recipients: self.recipients.clone(),
        }
    }

    fn lookup(
        &self,
        db: &Connection,
        seal: &Seal,
        digest: &[u8; 32],
    ) -> rusqlite::Result<Option<Vec<u32>>> {
        let mut query = db.prepare_cached(
            "SELECT lengths FROM delivered_frames WHERE recipient = ?1 AND digest = ?2",
        )?;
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
        let lookup = |db: &Connection| self.lookup(db, seal, digest);
        let result = match &self.frames {
            FrameStore::Writer(frames) => {
                lookup(&frames.db.lock().unwrap_or_else(|p| p.into_inner()))
            }
            FrameStore::Reader(reader) => reader.read(lookup),
        };
        match result {
            Ok(lengths) => lengths,
            Err(error) => {
                tracing::warn!(%error, "cannot verify a delivered mailbox prompt");
                None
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
    use std::{fs, process::Command};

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
        let error = reader.lookup(&raw_reader, &seal, &digest).unwrap_err();
        assert_eq!(
            error.sqlite_error().unwrap().extended_code,
            ffi::SQLITE_READONLY_ROLLBACK
        );
        drop(raw_reader);

        assert_eq!(reader.lengths(&seal, &digest), Some(vec![11]));
        assert_eq!(reader.lengths(&seal, &digest), Some(vec![11]));
        let FrameStore::Reader(reader) = reader.frames else {
            unreachable!()
        };
        let db = reader.db.into_inner().unwrap().unwrap();
        assert!(db.is_readonly("main").unwrap());
        let timeout: u64 = db
            .pragma_query_value(None, "busy_timeout", |row| row.get(0))
            .unwrap();
        assert_eq!(u128::from(timeout), READER_BUSY_TIMEOUT.as_millis());
    }
}
