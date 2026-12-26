//! A boot-scoped ledger of ordinary releases. Payloads retain the original
//! owner and scope, and the source index survives disposal of lineage chunks.

use std::{
    collections::BTreeSet,
    io,
    path::Path,
    time::{Duration, Instant},
};

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use super::{Process, Receipt, ReceiptKind, Record, TerminalId};
use crate::model::{BootId, HostSessionProof};

pub(super) const FILE_NAME: &str = "close-receipts.sqlite";
const BUSY_TIMEOUT: Duration = Duration::from_secs(10);

const SCHEMA: &str = "
CREATE TABLE publication_format (flat INTEGER NOT NULL);
INSERT INTO publication_format VALUES (0);
CREATE TABLE receipts (
    id INTEGER PRIMARY KEY,
    boot TEXT NOT NULL,
    terminal TEXT NOT NULL,
    pid INTEGER NOT NULL,
    start BLOB NOT NULL,
    scope TEXT NOT NULL,
    payload BLOB NOT NULL,
    paired_closed INTEGER NOT NULL,
    unindexed INTEGER NOT NULL,
    UNIQUE (boot, terminal, pid, start, scope)
);
CREATE INDEX unindexed_receipts ON receipts (boot, terminal) WHERE unindexed = 1;
CREATE TABLE sources (
    digest BLOB NOT NULL,
    receipt INTEGER NOT NULL REFERENCES receipts(id) ON DELETE CASCADE,
    PRIMARY KEY (digest, receipt)
) WITHOUT ROWID;
CREATE INDEX sources_by_receipt ON sources (receipt);
PRAGMA user_version = 1;
";

// Use the digest index first even when one pane has many historical holders.
const SOURCE_QUERY: &str = "SELECT r.payload, r.paired_closed, r.scope, 1
             FROM sources s CROSS JOIN receipts r ON r.id = s.receipt
             WHERE s.digest = ?1 AND r.boot = ?2 AND r.terminal = ?3
             UNION ALL
             SELECT r.payload, r.paired_closed, r.scope, 0
             FROM receipts r WHERE r.unindexed = 1 AND r.boot = ?2 AND r.terminal = ?3
             AND NOT EXISTS (SELECT 1 FROM sources s WHERE s.digest = ?1 AND s.receipt = r.id)";

pub(super) struct Store(Connection);

impl Store {
    pub(super) fn open(directory: &Path, write: bool) -> Result<Option<Self>, String> {
        Self::open_with_busy_timeout(directory, write, BUSY_TIMEOUT)
    }

    fn open_with_busy_timeout(
        directory: &Path,
        write: bool,
        busy_timeout: Duration,
    ) -> Result<Option<Self>, String> {
        let path = directory.join(FILE_NAME);
        if write {
            crate::secure_file::prepare_private_sqlite_file(&path).map_err(message)?;
        }
        crate::secure_file::reject_symlink_components(&path).map_err(message)?;
        match crate::secure_file::validate_private_sqlite_file(&path) {
            Ok(()) => {}
            Err(error) if !write && error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(message(error)),
        }
        let access = if write {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        };
        let mut connection = Connection::open_with_flags(
            crate::secure_file::sqlite_path(&path),
            access | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(message)?;
        connection.busy_timeout(busy_timeout).map_err(message)?;
        if write {
            // In WAL mode, `synchronous=NORMAL` avoids fsync on ordinary
            // transaction commits (matching process-crash durability in the
            // kernel page cache) while still syncing before checkpointing into
            // the main DB file so OS power loss on persistent runtime dirs
            // (such as macOS APFS) cannot corrupt this singleton store.
            connection
                .execute_batch("PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;")
                .map_err(message)?;
        }
        let version =
            |db: &Connection| db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0));
        // Two writers racing on a brand-new rollback-journal file can both
        // upgrade SHARED -> RESERVED inside `PRAGMA journal_mode = WAL`, which
        // SQLite resolves immediately with SQLITE_BUSY without invoking
        // `busy_timeout`. Retry busy initialization up to `busy_timeout` and
        // skip setting WAL once another writer won.
        let initialized = retry_busy(busy_timeout, || -> Result<bool, InitError> {
            match version(&connection)? {
                1 => Ok(true),
                0 if !write => Ok(false),
                0 => {
                    let mode: String =
                        connection.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
                    if !mode.eq_ignore_ascii_case("wal") {
                        // A killed closer must not hide older committed proof from a
                        // read-only source inspection while its transaction recovers.
                        connection.pragma_update(None, "journal_mode", "WAL")?;
                    }
                    let transaction = connection
                        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                    match version(&transaction)? {
                        0 => transaction.execute_batch(SCHEMA)?,
                        1 => {}
                        _ => return Err(InitError::UnsupportedVersion),
                    }
                    transaction.commit()?;
                    Ok(true)
                }
                _ => Err(InitError::UnsupportedVersion),
            }
        })?;
        if !initialized {
            return Ok(None);
        }
        Ok(Some(Self(connection)))
    }

    pub(super) fn writer(directory: &Path) -> Result<Self, String> {
        Self::writer_with_busy_timeout(directory, BUSY_TIMEOUT)
    }

    pub(super) fn writer_with_busy_timeout(
        directory: &Path,
        busy_timeout: Duration,
    ) -> Result<Self, String> {
        Self::open_with_busy_timeout(directory, true, busy_timeout)?
            .ok_or("The native close receipt store is unavailable".into())
    }

    pub(super) fn owner(
        &self,
        boot: &BootId,
        terminal: TerminalId,
        process: &Process,
        kind: ReceiptKind,
    ) -> Result<Option<Receipt>, String> {
        self.0
            .query_row(
                "SELECT payload, paired_closed FROM receipts
             WHERE boot = ?1 AND terminal = ?2 AND pid = ?3 AND start = ?4 AND scope = ?5",
                params![
                    boot.as_str(),
                    terminal.to_string(),
                    process.pid,
                    process.start.to_be_bytes(),
                    kind.extension()
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(message)?
            .map(|(payload, paired)| decode(payload, paired))
            .transpose()
    }

    pub(super) fn source(
        &self,
        boot: &BootId,
        terminal: TerminalId,
        digest: [u8; 32],
    ) -> Result<Vec<(Receipt, ReceiptKind)>, String> {
        let mut query = self.0.prepare(SOURCE_QUERY).map_err(message)?;
        let mut rows = query
            .query(params![digest, boot.as_str(), terminal.to_string()])
            .map_err(message)?;
        let mut matches = Vec::new();
        while let Some(row) = rows.next().map_err(message)? {
            let receipt = decode(row.get(0).map_err(message)?, row.get(1).map_err(message)?)?;
            let scope: String = row.get(2).map_err(message)?;
            let kind = ReceiptKind::ordinary(&scope).ok_or("Invalid native close receipt scope")?;
            let indexed: bool = row.get(3).map_err(message)?;
            if indexed || receipt.recognizes(digest) {
                matches.push((receipt, kind));
            }
        }
        Ok(matches)
    }

    /// A stopped-store downgrade can change publication format while old
    /// holders still run. Decide under the same write lock as publication.
    pub(super) fn publish(&mut self, receipt: &Receipt, kind: ReceiptKind) -> Result<bool, String> {
        self.insert_inner([(receipt.clone(), kind)], true)
    }

    /// A retry or re-import cannot undo already confirmed paired cleanup.
    pub(super) fn insert(
        &mut self,
        receipts: impl IntoIterator<Item = (Receipt, ReceiptKind)>,
    ) -> Result<(), String> {
        self.insert_inner(receipts, false).map(|_| ())
    }

    fn insert_inner(
        &mut self,
        receipts: impl IntoIterator<Item = (Receipt, ReceiptKind)>,
        holder_publication: bool,
    ) -> Result<bool, String> {
        // Read lineage before taking the database's write lock.
        let receipts = receipts
            .into_iter()
            .map(|(mut receipt, kind)| {
                let mut digests: BTreeSet<_> = receipt.sources.iter().copied().collect();
                let indexed = receipt.archive_head.as_deref().is_none_or(|head| {
                    let mut complete = true;
                    let read =
                        crate::upgrade::handoff::Store::visit_native_sources(head, |source| {
                            if source.id == receipt.record.terminal {
                                match super::source_digest(&source) {
                                    Ok(digest) => {
                                        digests.insert(digest);
                                    }
                                    Err(_) => complete = false,
                                }
                            }
                            complete
                        });
                    read.is_ok() && complete
                });
                // Preserve the original publication for stopped-store
                // downgrade. Pair confirmation advances monotonically.
                let paired_closed = std::mem::take(&mut receipt.paired_closed);
                let payload = serde_json::to_vec(&receipt).map_err(message)?;
                if payload.len() > super::MAX_RECEIPT_BYTES {
                    return Err("Native cleanup receipt is oversized".into());
                }
                Ok((receipt, kind, digests, indexed, payload, paired_closed))
            })
            .collect::<Result<Vec<_>, String>>()?;
        let transaction = self
            .0
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(message)?;
        if holder_publication
            && transaction
                .query_row("SELECT flat FROM publication_format", [], |row| {
                    row.get::<_, bool>(0)
                })
                .map_err(message)?
        {
            return Ok(false);
        }
        for (receipt, kind, digests, indexed, payload, paired_closed) in receipts {
            let record = &receipt.record;
            let id = transaction.query_row(
                "INSERT INTO receipts (boot, terminal, pid, start, scope, payload, paired_closed, unindexed)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (boot, terminal, pid, start, scope) DO NOTHING RETURNING id",
                params![record.boot.as_str(), record.terminal.to_string(), record.holder.pid,
                        record.holder.start.to_be_bytes(), kind.extension(), payload,
                        paired_closed, !indexed],
                |row| row.get::<_, i64>(0),
            ).optional().map_err(message)?;
            let id = match id {
                Some(id) => id,
                None => {
                    let (id, prior, prior_paired): (i64, Vec<u8>, bool) = transaction.query_row(
                        "SELECT id, payload, paired_closed FROM receipts
                         WHERE boot = ?1 AND terminal = ?2 AND pid = ?3 AND start = ?4 AND scope = ?5",
                        key(record, kind),
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    ).map_err(message)?;
                    let prior_receipt = decode(prior, prior_paired)?;
                    let same_proof = prior_receipt.record == receipt.record
                        && prior_receipt.proof == receipt.proof
                        && prior_receipt.paired_holder == receipt.paired_holder;
                    if holder_publication {
                        // A helper can retry Release after it published but
                        // failed to retire discovery. It may have been adopted
                        // in between, with a different lease or paired owner.
                        if !same_proof {
                            transaction
                                .execute("DELETE FROM sources WHERE receipt = ?1", [id])
                                .map_err(message)?;
                        }
                        transaction.execute(
                            "UPDATE receipts SET payload = ?2, paired_closed = ?3, unindexed = ?4 WHERE id = ?1",
                            params![id, payload, paired_closed || (same_proof && prior_paired), !indexed],
                        ).map_err(message)?;
                    } else if same_proof && prior_receipt.archive_head == receipt.archive_head {
                        transaction.execute(
                            "UPDATE receipts SET paired_closed = ?2, unindexed = unindexed AND ?3 WHERE id = ?1",
                            params![id, paired_closed || prior_paired, !indexed],
                        ).map_err(message)?;
                    } else {
                        return Err(
                            "Legacy receipt conflicts with the indexed native close proof".into(),
                        );
                    }
                    id
                }
            };
            let mut insert = transaction
                .prepare_cached("INSERT OR IGNORE INTO sources (digest, receipt) VALUES (?1, ?2)")
                .map_err(message)?;
            for digest in digests {
                insert.execute(params![digest, id]).map_err(message)?;
            }
        }
        transaction.commit().map_err(message)?;
        Ok(true)
    }

    pub(super) fn confirm_pair(&self, record: &Record, kind: ReceiptKind) -> Result<(), String> {
        let changed = self
            .0
            .execute(
                "UPDATE receipts SET paired_closed = 1
             WHERE boot = ?1 AND terminal = ?2 AND pid = ?3 AND start = ?4 AND scope = ?5",
                key(record, kind),
            )
            .map_err(message)?;
        if changed == 0 {
            return Err("The native cleanup receipt is unavailable".into());
        }
        Ok(())
    }

    pub(super) fn clear_codex_park(
        &self,
        record: &Record,
        proof: &HostSessionProof,
        kind: ReceiptKind,
    ) -> Result<(), String> {
        self.0
            .execute(
                "UPDATE receipts
                 SET payload = CAST(json_remove(CAST(payload AS TEXT), '$.codex_parked') AS BLOB)
                 WHERE boot = ?1 AND terminal = ?2 AND pid = ?3 AND start = ?4 AND scope = ?5
                   AND json_extract(CAST(payload AS TEXT), '$.proof.host_session_id') = ?6
                   AND json_extract(CAST(payload AS TEXT), '$.proof.host_incarnation') = ?7
                   AND json_type(CAST(payload AS TEXT), '$.codex_parked') IS NOT NULL",
                params![
                    record.boot.as_str(),
                    record.terminal.to_string(),
                    record.holder.pid,
                    record.holder.start.to_be_bytes(),
                    kind.extension(),
                    proof.host_session_id.as_str(),
                    proof.host_incarnation.as_str(),
                ],
            )
            .map_err(message)?;
        Ok(())
    }

    pub(super) fn remove(&self, record: &Record, kind: ReceiptKind) -> Result<(), String> {
        self.0
            .execute(
                "DELETE FROM receipts
             WHERE boot = ?1 AND terminal = ?2 AND pid = ?3 AND start = ?4 AND scope = ?5",
                key(record, kind),
            )
            .map_err(message)?;
        Ok(())
    }

    pub(super) fn visit_boot(
        &self,
        boot: &BootId,
        mut visit: impl FnMut(Receipt, ReceiptKind) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut query = self
            .0
            .prepare("SELECT payload, paired_closed, scope, id FROM receipts WHERE boot = ?1")
            .map_err(message)?;
        let mut rows = query.query([boot.as_str()]).map_err(message)?;
        while let Some(row) = rows.next().map_err(message)? {
            let mut receipt = decode(row.get(0).map_err(message)?, row.get(1).map_err(message)?)?;
            let scope: String = row.get(2).map_err(message)?;
            let kind = ReceiptKind::ordinary(&scope).ok_or("Invalid native close receipt scope")?;
            if receipt.archive_head.as_deref().is_some_and(|head| {
                crate::upgrade::handoff::Store::visit_native_sources(head, |_| true).is_err()
            }) {
                // Retain indexed proof even if the old archive isn't present
                // anymore. The old decoder can use all of these inline.
                let id: i64 = row.get(3).map_err(message)?;
                let mut digests = self
                    .0
                    .prepare_cached("SELECT digest FROM sources WHERE receipt = ?1 ORDER BY digest")
                    .map_err(message)?;
                receipt.sources = digests
                    .query_map([id], |row| row.get(0))
                    .map_err(message)?
                    .collect::<Result<_, _>>()
                    .map_err(message)?;
            }
            visit(receipt, kind)?;
        }
        Ok(())
    }

    pub(super) fn use_flat_publication(&self, flat: bool) -> Result<(), String> {
        self.0
            .execute(
                "UPDATE publication_format SET flat = ?1 WHERE flat IS NOT ?1",
                [flat],
            )
            .map_err(message)?;
        Ok(())
    }

    pub(super) fn finish_export(&self, boot: &BootId) -> Result<(), String> {
        self.0
            .execute("DELETE FROM receipts WHERE boot = ?1", [boot.as_str()])
            .map_err(message)?;
        Ok(())
    }

    pub(super) fn forget_prior_boots(&self, boot: &BootId) -> Result<(), String> {
        self.0
            .execute("DELETE FROM receipts WHERE boot <> ?1", [boot.as_str()])
            .map_err(message)?;
        Ok(())
    }
}

fn key(record: &Record, kind: ReceiptKind) -> (&str, String, i32, [u8; 8], &str) {
    (
        record.boot.as_str(),
        record.terminal.to_string(),
        record.holder.pid,
        record.holder.start.to_be_bytes(),
        kind.extension(),
    )
}

fn decode(payload: Vec<u8>, paired_closed: bool) -> Result<Receipt, String> {
    if payload.len() > super::MAX_RECEIPT_BYTES {
        return Err("Native cleanup receipt is oversized".into());
    }
    let mut receipt: Receipt = serde_json::from_slice(&payload).map_err(message)?;
    receipt.paired_closed = paired_closed;
    Ok(receipt)
}

enum InitError {
    Sqlite(rusqlite::Error),
    UnsupportedVersion,
}

impl From<rusqlite::Error> for InitError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

fn is_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked,
                ..
            },
            _,
        )
    )
}

fn retry_busy<T>(
    busy_timeout: Duration,
    mut op: impl FnMut() -> Result<T, InitError>,
) -> Result<T, String> {
    let deadline = Instant::now() + busy_timeout;
    let mut delay = Duration::from_millis(5);
    loop {
        match op() {
            Ok(value) => return Ok(value),
            Err(InitError::UnsupportedVersion) => {
                return Err("Unsupported native close receipt store version".into());
            }
            Err(InitError::Sqlite(error)) if is_busy(&error) => {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(message(error));
                };
                if remaining.is_zero() {
                    return Err(message(error));
                }
                std::thread::sleep(delay.min(remaining));
                delay = (delay * 2).min(Duration::from_millis(50));
            }
            Err(InitError::Sqlite(error)) => return Err(message(error)),
        }
    }
}

fn message(error: impl std::fmt::Display) -> String {
    format!("Native close receipt store: {error}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_source_search_starts_at_the_digest_index() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let store = Store::writer(directory.path()).unwrap();
        let mut query = store
            .0
            .prepare(&format!("EXPLAIN QUERY PLAN {SOURCE_QUERY}"))
            .unwrap();
        let searches = query
            .query_map(params![[0_u8; 32], "boot", "pane"], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            searches
                .iter()
                .any(|search| search == "SEARCH s USING PRIMARY KEY (digest=?)"),
            "{searches:?}"
        );
        assert!(
            !searches
                .iter()
                .any(|search| search.contains("sqlite_autoindex_receipts")),
            "{searches:?}"
        );
    }

    #[test]
    fn boot_scoped_store_uses_wal_synchronous_normal_and_extended_busy_timeout() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let writer = Store::writer(directory.path()).unwrap();
        let synchronous: i64 = writer
            .0
            .query_row("PRAGMA synchronous", [], |row| row.get(0))
            .unwrap();
        let journal_mode: String = writer
            .0
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        let writer_busy: i64 = writer
            .0
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            synchronous, 1,
            "WAL close-receipts store must use synchronous=NORMAL"
        );
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        let min_busy = i64::try_from(BUSY_TIMEOUT.as_millis()).unwrap();
        assert!(
            writer_busy >= min_busy,
            "unexpected writer busy_timeout {writer_busy}"
        );

        let reader = Store::open(directory.path(), false)
            .unwrap()
            .expect("reader should open existing store");
        let reader_busy: i64 = reader
            .0
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        assert!(
            reader_busy >= min_busy,
            "unexpected reader busy_timeout {reader_busy}"
        );
    }

    #[test]
    fn concurrent_writers_and_readers_initialize_publish_and_query_without_busy_errors() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let path = directory.path().to_path_buf();
        let boot = BootId::from("test-boot".to_owned());
        let proof = HostSessionProof {
            boot_id: boot.clone(),
            host_session_id: crate::model::HostSessionId::new("test-session"),
            host_incarnation: crate::model::HostIncarnation::new("test"),
        };
        let make_receipt = |pid: i32| {
            let terminal = TerminalId::new();
            let holder = Process {
                pid,
                start: pid as u64,
            };
            let record = Record {
                version: 4,
                terminal,
                kind: crate::daemon::holder_registry::Kind::Native,
                application: crate::instance::APPLICATION_ID.into(),
                boot: boot.clone(),
                holder: holder.clone(),
                root: holder.clone(),
                build: None,
            };
            let receipt = Receipt {
                record,
                proof: proof.clone(),
                sources: vec![[pid as u8; 32]],
                archive_head: None,
                paired_closed: false,
                paired_holder: None,
                codex_parked: None,
            };
            (terminal, holder, receipt)
        };

        let items: Vec<_> = (1..=4).map(make_receipt).collect();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for (index, (terminal, holder, receipt)) in items.iter().cloned().enumerate() {
            let writer_path = path.clone();
            let writer_barrier = std::sync::Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                writer_barrier.wait();
                let mut writer = Store::writer(&writer_path)?;
                if index == 0 {
                    // Hold an immediate write transaction briefly to force real
                    // writer-vs-writer and reader contention through busy_timeout.
                    let tx = writer
                        .0
                        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                        .map_err(message)?;
                    std::thread::sleep(Duration::from_millis(40));
                    tx.commit().map_err(message)?;
                }
                assert!(writer.publish(&receipt, ReceiptKind::Exact)?);
                Ok::<(), String>(())
            }));

            let reader_path = path.clone();
            let reader_barrier = std::sync::Arc::clone(&barrier);
            let reader_boot = boot.clone();
            handles.push(std::thread::spawn(move || {
                reader_barrier.wait();
                if let Some(reader) = Store::open(&reader_path, false)? {
                    let _ = reader.owner(&reader_boot, terminal, &holder, ReceiptKind::Exact)?;
                }
                Ok::<(), String>(())
            }));
        }
        for handle in handles {
            handle.join().unwrap().unwrap();
        }
        let reader = Store::open(&path, false)
            .unwrap()
            .expect("store must exist after writes");
        for (terminal, holder, _) in items {
            assert!(
                reader
                    .owner(&boot, terminal, &holder, ReceiptKind::Exact)
                    .unwrap()
                    .is_some(),
                "published receipt for {terminal} must be readable"
            );
        }
    }

    #[test]
    fn writer_with_busy_timeout_bounds_sqlite_busy_wait() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let boot = BootId::from("test-boot".to_owned());
        let proof = HostSessionProof {
            boot_id: boot.clone(),
            host_session_id: crate::model::HostSessionId::new("test-session"),
            host_incarnation: crate::model::HostIncarnation::new("test"),
        };
        let terminal = TerminalId::new();
        let holder = Process { pid: 42, start: 42 };
        let receipt = Receipt {
            record: Record {
                version: 4,
                terminal,
                kind: crate::daemon::holder_registry::Kind::Native,
                application: crate::instance::APPLICATION_ID.into(),
                boot: boot.clone(),
                holder: holder.clone(),
                root: holder.clone(),
                build: None,
            },
            proof,
            sources: vec![[7_u8; 32]],
            archive_head: None,
            paired_closed: true,
            paired_holder: None,
            codex_parked: None,
        };

        let mut blocker = Store::writer(directory.path()).unwrap();
        let tx = blocker
            .0
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();

        let slice = Duration::from_millis(120);
        let mut writer = Store::writer_with_busy_timeout(directory.path(), slice).unwrap();
        let configured: i64 = writer
            .0
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        assert_eq!(configured, 120);

        let started = Instant::now();
        let busy = writer.publish(&receipt, ReceiptKind::Exact).unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "bounded busy timeout should fail promptly, got {busy}"
        );

        tx.commit().unwrap();
        assert!(writer.publish(&receipt, ReceiptKind::Exact).unwrap());
        assert!(
            blocker
                .owner(&boot, terminal, &holder, ReceiptKind::Exact)
                .unwrap()
                .is_some()
        );
    }
}
