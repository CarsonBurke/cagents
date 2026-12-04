//! Durable recognition evidence for courier prompts. This store is independent
//! of the workspace schema so installation rollback leaves its evidence intact.

use crate::{
    agent_execution::mailbox::{FrameEvidence, Recognizer, Seal},
    model::TerminalId,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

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

    fn open_reader(path: PathBuf) -> rusqlite::Result<Self> {
        let db = Self::connect(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        // One connection per helper. Keep its page cache small even when a
        // replay visits widely separated receipts.
        if let Err(error) = db.pragma_update(None, "cache_size", -64) {
            // SQLite can read the schema here. A busy store should still be
            // available to later lookups, with SQLite's default cache size.
            tracing::warn!(%error, "cannot size the delivered mailbox frames cache");
        }
        Ok(Self {
            path,
            db: Mutex::new(db),
        })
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
                frames: self.clone(),
                recipients,
            }),
        }
    }
}

/// Only the same-executable helper receives this scope on its startup channel.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct DeliveryScope {
    database: OsString,
    recipients: Vec<TerminalId>,
}

impl DeliveryScope {
    pub(super) fn open(self) -> rusqlite::Result<RecipientFrames> {
        Ok(RecipientFrames {
            frames: Arc::new(DeliveredFrames::open_reader(self.database.into())?),
            recipients: self.recipients,
        })
    }
}

pub(super) struct RecipientFrames {
    frames: Arc<DeliveredFrames>,
    recipients: Vec<TerminalId>,
}

impl RecipientFrames {
    pub(super) fn scope(&self) -> DeliveryScope {
        DeliveryScope {
            database: self.frames.path.clone().into_os_string(),
            recipients: self.recipients.clone(),
        }
    }

    fn lookup(&self, seal: &Seal, digest: &[u8; 32]) -> rusqlite::Result<Option<Vec<u32>>> {
        let db = self.frames.db.lock().unwrap_or_else(|p| p.into_inner());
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
        match self.lookup(seal, digest) {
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
