//! Admission for the published registry format. This module owns no runtime
//! authority. Each published format is admitted before its migrations run, and
//! what a later release keeps beside it is [left alone](additions).
//!
//! Admission serializes cooperating SQLite connections to the existing file.
//! The read transaction is not a physical identity proof for a separately
//! opened connection if an external actor replaces the database pathname.

mod additions;
mod static_layout;

use super::{ADDITIONS_SCHEMA, BUSY_TIMEOUT, FILE_MODE, SCHEMA_VERSION};
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior, config::DbConfig};
use std::{
    borrow::Cow,
    collections::BTreeSet,
    fs::OpenOptions,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
    sync::{Mutex, OnceLock},
};

// Schema 73 has 154 named objects, and later releases keep theirs beside them.
// Read one extra row to detect oversized input.
const MAX_SCHEMA_OBJECTS: usize = 1024;

/// The oldest schema whose layout is held to its published one before a writer
/// opens the store.
const OLDEST_PUBLISHED: u32 = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AdmittedLayout {
    Complete,
    Legacy,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Inspection {
    version: u32,
    cookie: i64,
    objects: Layout,
}

/// A schema object's type, name, table and definition.
type Object = (Cow<'static, str>, Cow<'static, str>, Cow<'static, str>, Sql);
type Layout = Vec<Object>;

/// A definition, equal to another with the same [`tokens`]. Identical text has
/// identical tokens, so only text that differs is tokenized. One that has no
/// tokens equals only itself; [`require_tokens`] says why it is refused.
#[derive(Clone, Debug)]
struct Sql(Cow<'static, str>);

impl PartialEq for Sql {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
            || matches!((tokens(&self.0), tokens(&other.0)), (Ok(ours), Ok(theirs)) if ours == theirs)
    }
}

impl Eq for Sql {}

pub(super) fn connect(path: &Path, readonly: bool) -> Result<Connection, String> {
    let access = if readonly {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    };
    let db = Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        access | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|e| e.to_string())?;
    // Set before the first SQL, including refusals. A retained handle can later
    // become stale, so do not re-enable checkpoint-on-close after admission.
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .map_err(|e| e.to_string())?;
    db.busy_timeout(BUSY_TIMEOUT).map_err(|e| e.to_string())?;
    Ok(db)
}

pub(super) fn open(path: &Path) -> Result<(Connection, i64), String> {
    prepare_file(path)?;
    open_existing(path)
}

/// Inspection while a previous daemon is still the writer must neither
/// migrate its published layout nor recover an unconfirmed rollback journal.
pub(super) fn open_readonly(path: &Path) -> Result<Connection, String> {
    reject_unjournaled_layout(path)?;
    connect(path, true)
}

/// The caller pins this check and its reads in the same SQLite transaction.
pub(super) fn require_published_snapshot(db: &Connection) -> Result<(), String> {
    require_open_layout(&inspect(db)?).map(drop)
}

pub(super) fn prepare_file(path: &Path) -> Result<(), String> {
    // POSIX close(any descriptor for an inode) releases the process's fcntl
    // locks, even if another SQLite connection owns them. Never open/close an
    // existing database outside SQLite. Serialize only the creation prelude so
    // a new private file descriptor closes before another Registry constructor
    // in this process can open that newly created inode through SQLite.
    static CREATION: Mutex<()> = Mutex::new(());
    let _creation = CREATION
        .lock()
        .map_err(|_| "registry file creation lock was poisoned")?;
    if let Some(parent) = path.parent() {
        super::create_private_directory(parent).map_err(|e| e.to_string())?;
    }
    loop {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) => {
                return if metadata.is_file() {
                    Ok(())
                } else {
                    Err("workspace registry is not a regular file".into())
                };
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string()),
        }
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(FILE_MODE)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
        {
            Ok(created) => {
                drop(created);
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
}

fn has_metadata(db: &Connection) -> Result<bool, String> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM metadata WHERE key = 0)",
        [],
        |row| row.get(0),
    )
    .map_err(|e| e.to_string())
}

fn in_wal_mode(db: &Connection) -> Result<bool, String> {
    let mode: String = db
        .pragma_query_value(None, "journal_mode", |r| r.get(0))
        .map_err(|e| e.to_string())?;
    Ok(mode.eq_ignore_ascii_case("wal"))
}

/// Whether opening the store needs nothing in it changed or added.
fn is_current(db: &Connection, version: u32, layout: AdmittedLayout) -> Result<bool, String> {
    Ok(version == SCHEMA_VERSION
        && layout == AdmittedLayout::Complete
        && in_wal_mode(db)?
        && has_metadata(db)?
        && super::command_rollback::has_no_custody(db)?)
}

fn open_existing(path: &Path) -> Result<(Connection, i64), String> {
    reject_unjournaled_layout(path)?;
    // A read transaction pins rollback-journal inspection until writer
    // admission. A hot journal must fail here, before a RW connection can
    // recover it. WAL writers may still advance; the writer reread detects it.
    let mut reader = connect(path, true)?;
    let pin = reader.transaction().map_err(|e| e.to_string())?;
    let inspected = inspect(&pin)?;
    // Every admitted published layout remains exact after later migrations.
    // Refuse damage before opening a writer can recreate missing objects.
    let admitted_layout = require_openable(&inspected)?;
    let current = is_current(&pin, inspected.version, admitted_layout)?;
    checkpoint("inspected")?;
    let mut db = connect(path, false)?;
    // SQLite silently falls back to read-only when opening a 0o400 database
    // file with SQLITE_OPEN_READ_WRITE, and BEGIN IMMEDIATE downgrades to a
    // read transaction on read-only btrees. Reject before mutating permissions.
    if db
        .is_readonly(rusqlite::MAIN_DB)
        .map_err(|e| e.to_string())?
    {
        return Err("workspace registry is read-only".into());
    }
    db.execute_batch(
        "PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;
         PRAGMA temp_store=MEMORY; PRAGMA cache_size=-16000;",
    )
    .map_err(|e| e.to_string())?;
    if db
        .pragma_query_value(None, "foreign_keys", |r| r.get::<_, i64>(0))
        .map_err(|e| e.to_string())?
        != 1
    {
        return Err("SQLite foreign key enforcement could not be enabled".into());
    }
    if db
        .pragma_query_value(None, "synchronous", |r| r.get::<_, i64>(0))
        .map_err(|e| e.to_string())?
        != 2
    {
        return Err("SQLite synchronous mode could not be set to FULL".into());
    }
    if current {
        // All that is written then is which build opens the store, and what the
        // one before it left out of date, in one transaction. A power cut
        // may undo it: the next commit that waits for the disk takes it along,
        // so whatever this build wrote is there only with it. A start that
        // waited for a busy disk here would keep everyone waiting.
        db.pragma_update(None, "synchronous", "NORMAL")
            .map_err(|e| e.to_string())?;
    }
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    if inspect(&tx)? != inspected {
        return Err("workspace registry changed during admission".into());
    }
    if current && !is_current(&tx, inspected.version, admitted_layout)? {
        return Err("workspace registry changed during admission".into());
    }
    let convert = !in_wal_mode(&tx)?;
    if convert {
        // Reserved writer ownership precedes releasing the reader. Once a
        // write takes EXCLUSIVE, exclusive locking retains that database lock
        // across COMMIT and the persistent journal-mode conversion below.
        tx.pragma_update(None, "locking_mode", "EXCLUSIVE")
            .map_err(|e| e.to_string())?;
    }
    pin.commit().map_err(|e| e.to_string())?;
    drop(reader);
    checkpoint("admitted")?;
    let mut cookie = if current {
        inspected.cookie
    } else {
        if inspected.version == 0 && inspected.objects.is_empty() {
            super::create(&tx)?;
        } else {
            super::migrate_through(&tx, inspected.version, SCHEMA_VERSION)?;
        }
        additions::add(&tx)?;
        super::command_rollback::restore(&tx, path)?;
        let current = inspect(&tx)?;
        require_layout(&current.objects)?;
        // An already-current store takes the write only to force the rollback-mode
        // EXCLUSIVE lock before commit. No future writer can enter the conversion
        // gap.
        if convert || inspected.version != SCHEMA_VERSION {
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)
                .map_err(|e| e.to_string())?;
        }
        current.cookie
    };
    let other = additions::note_opening(&tx)?;
    if other.is_some() || !current {
        super::automations::resume(&tx)?;
        super::project_names::restore(&tx)?;
    }
    // Path-based chmod does not open/close an additional database descriptor.
    // External namespace replacement is outside this same-file admission scope.
    if std::fs::symlink_metadata(path)
        .map_err(|e| e.to_string())?
        .permissions()
        .mode()
        & 0o7777
        != FILE_MODE
    {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(FILE_MODE))
            .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    if current {
        db.pragma_update(None, "synchronous", "FULL")
            .map_err(|e| e.to_string())?;
    }
    if let Some(build) = other {
        tracing::info!(%build, "another build of cagents had the workspace registry last");
    }
    checkpoint("committed")?;
    if convert {
        // Keep the actual rollback-mode EXCLUSIVE lock acquired above, but
        // select NORMAL before the first WAL access. Entering WAL while the
        // policy is EXCLUSIVE creates a heap wal-index that cannot later be
        // changed to shared-memory NORMAL mode without leaving WAL again.
        db.pragma_update(None, "locking_mode", "NORMAL")
            .map_err(|e| e.to_string())?;
        let locking: String = db
            .pragma_query_value(Some("main"), "locking_mode", |r| r.get(0))
            .map_err(|e| e.to_string())?;
        if !locking.eq_ignore_ascii_case("normal") {
            return Err("SQLite could not select normal registry locking".into());
        }
        checkpoint("normal_before_wal")?;
        let mode: String = db
            .query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(format!(
                "SQLite journal mode is `{mode}`, but WAL is required"
            ));
        }
        // End the exclusive-lock lifetime only after persistent configuration.
        let release = db.transaction().map_err(|e| e.to_string())?;
        cookie = validate_current(&release)?;
        release.commit().map_err(|e| e.to_string())?;
    }
    if let Err(error) = super::command_rollback::clear_restored(&mut db, path) {
        tracing::warn!(%error, "could not remove restored command archive");
    }
    Ok((db, cookie))
}

/// The oldest schema this version can convert a store back to.
pub(super) const OLDEST_DOWNGRADE: u32 = 22;

/// The schema of the store at `path`, or `None` when there is no store, which
/// includes a file whose creation never reached schema 1. Reads only; a store
/// from a newer release is reported, not refused. The caller must hold the
/// daemon lease, so that no daemon converts it meanwhile.
pub(super) fn stored_version(path: &Path) -> Result<Option<u32>, String> {
    if !path.try_exists().map_err(|e| e.to_string())? {
        return Ok(None);
    }
    let db = connect(path, false)?;
    let version: u32 = db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|e| e.to_string())?;
    Ok((version != 0).then_some(version))
}

/// Converts the store at `path` back to schema `target`, for a daemon that
/// predates the current schema. One transaction: a failure leaves the store as
/// it was. Returns the schema it converted from, or `None` when the store is
/// absent or already at or below `target`. The caller must hold the daemon
/// lease, so that no daemon has the store open.
pub(super) fn downgrade(path: &Path, target: u32) -> Result<Option<u32>, String> {
    if !path.try_exists().map_err(|e| e.to_string())? {
        return Ok(None);
    }
    let mut db = connect(path, false)?;
    // SQLite silently falls back to read-only when opening a 0o400 database
    // file with SQLITE_OPEN_READ_WRITE, and BEGIN IMMEDIATE downgrades to a
    // read transaction on read-only btrees. Reject before mutating permissions.
    if db
        .is_readonly(rusqlite::MAIN_DB)
        .map_err(|e| e.to_string())?
    {
        return Err("workspace registry is read-only".into());
    }
    db.execute_batch(
        "PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;
         PRAGMA temp_store=MEMORY; PRAGMA cache_size=-16000;",
    )
    .map_err(|e| e.to_string())?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let version: u32 = tx
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|e| e.to_string())?;
    // Also one that only a newer release than this one can convert.
    if version <= target {
        return Ok(None);
    }
    let inspected = inspect(&tx)?;
    if target < OLDEST_DOWNGRADE {
        return Err(format!(
            "workspace registry schema {version} can be converted back only as far as schema \
             {OLDEST_DOWNGRADE}, not {target}"
        ));
    }
    require_open_layout(&inspected)?;
    super::command_rollback::preserve(&tx, path, version, target)?;
    checkpoint("commands_preserved")?;
    for step in (target + 1..=version).rev() {
        match step {
            // An older daemon opens a store only with exactly the tables it
            // knows, and would start what waits for a later version. A store
            // that no daemon of this schema opened yet lacks its tables. Nor
            // does it know bots that something other than a schedule starts.
            73 => {
                additions::add(&tx)?;
                super::execution::holds::downgrade(&tx)?;
                super::automations::settle_unsent(&tx, super::automations::TRIGGERED)?;
                super::automations::settle_unstarted(&tx, super::automations::TRIGGERED)?;
                super::automations::set_aside(&tx)?;
                additions::remove(&tx)?;
            }
            // An older daemon keeps no sandbox setting with an agent, nor what
            // started it.
            72 => super::execution::sandbox::downgrade(&tx)?,
            // An older daemon knows no steward queue, and never takes back that
            // a run's subagents are still at work.
            71 => {
                super::automations::settle_unsent(&tx, super::steward_queue::STEWARDS)?;
                super::automations::settle_subagents(&tx)?;
                super::steward_queue::downgrade(&tx)?;
            }
            // An older daemon lets no automation's run wait for a sign-in, or
            // unsent, and sends no notice of a session that can't be released.
            70 => {
                super::automations::settle_unsent(&tx, "1")?;
                super::automation_sign_ins::downgrade(&tx)?;
                super::automation_notifications::downgrade(&tx)?;
            }
            // An older daemon carries on no run that was cut off.
            69 => super::execution::limits::downgrade_cuts(&tx)?,
            // An older daemon carries on no conversation a limit stopped, and
            // may not know agents started on a saved conversation.
            68 => {
                super::limit_waits::downgrade(&tx)?;
                super::execution::saved_conversation::downgrade(&tx)?;
            }
            // An older daemon keeps receipts of stewarded candidates.
            67 => super::retired_automation_steward::migrate(&tx)?,
            // An older daemon would carry on a run a usage limit holds as
            // though an update had stopped it.
            66 => super::execution::limits::downgrade(&tx)?,
            // An older daemon knows no candidate-steward automations or receipts.
            65 => super::retired_automation_steward::remove(&tx)?,
            // An older daemon does not record which agent lineage created a
            // channel.
            64 => tx
                .execute_batch("ALTER TABLE channels DROP COLUMN creator_lineage;")
                .map_err(|error| error.to_string())?,
            // An older daemon knows no merges.
            63 => super::automation_merges::downgrade(&tx)?,
            62 => tx
                .execute_batch(super::device_relay::DROP_SEEN)
                .map_err(|error| error.to_string())?,
            // An older daemon reads an unnamed channel as it reads one New
            // channel made, so the names schema 61 took away stay away.
            61 => {}
            // An older daemon knows only scheduled automations, and keeps no
            // answers to permission prompts.
            60 => {
                super::automations::downgrade_when(&tx)?;
                tx.execute_batch(super::automation_prompts::DROP)
                    .map_err(|error| error.to_string())?;
            }
            // An older daemon knows only the person's names: it keeps the
            // names agents gave as theirs, where no person's name hid them.
            59 => tx
                .execute_batch(
                    "UPDATE panes SET user_title = agent_title
                         WHERE user_title IS NULL AND agent_title IS NOT NULL;
                     UPDATE channels SET title = agent_title, title_source = 2
                         WHERE agent_title IS NOT NULL AND NOT (title_source = 2 AND title <> '');
                     ALTER TABLE panes DROP COLUMN agent_title;
                     ALTER TABLE channels DROP COLUMN agent_title;",
                )
                .map_err(|error| error.to_string())?,
            58 => tx
                .execute_batch(super::device_relay::DROP)
                .map_err(|error| error.to_string())?,
            57 => {
                super::browser_owners::downgrade_live_agents(&tx)?;
                tx.execute_batch("DROP VIEW live_agents;")
                    .map_err(|error| error.to_string())?;
            }
            56 => {
                super::execution::downgrade_workspace_agent_visibility(&tx)?;
                tx.execute_batch(super::automations::DROP_DETACHMENT)
                    .map_err(|error| error.to_string())?;
            }
            55 => tx
                .execute_batch(
                    "DROP TABLE automation_auto_panes;
                     ALTER TABLE automation_firings DROP COLUMN auto_open;",
                )
                .map_err(|error| error.to_string())?,
            54 => super::views::store::downgrade_operation_tombstones(&tx)?,
            53 => super::views::store::downgrade_scope_retirements(&tx)?,
            52 => tx
                .execute_batch("DROP TABLE local_pane_chat_replacements;")
                .map_err(|error| error.to_string())?,
            51 => tx
                .execute_batch("ALTER TABLE channels DROP COLUMN internal;")
                .map_err(|error| error.to_string())?,
            50 => tx
                .execute_batch(&format!(
                    "DROP INDEX view_operations_by_scope; {}",
                    super::native_actor_retirement::DOWNGRADE_CENSUS_COLUMNS
                ))
                .map_err(|error| error.to_string())?,
            49 => tx
                .execute_batch("DROP TABLE project_close_sequences;")
                .map_err(|error| error.to_string())?,
            48 => tx
                .execute_batch("DROP INDEX pane_chat_allocations_by_pane;")
                .map_err(|error| error.to_string())?,
            // Schema 46 expects every pane binding to record a first send.
            // The saved views still describe legacy panes. Keep a nonempty
            // owner for typed panes: the receipt alone cannot prove it never ran.
            47 => tx
                .execute_batch(
                    "DELETE FROM pane_chat_starts WHERE candidate='null';
                     UPDATE pane_chat_starts SET current_allocation=json_extract(candidate,'$.id')
                     WHERE current_allocation='00000000-0000-0000-0000-000000000000';
                     DROP TABLE pane_chat_prepared_resumes;",
                )
                .map_err(|error| error.to_string())?,
            46 => {
                super::command_runs::downgrade(&tx)?;
                super::commands::downgrade(&tx)?;
            }
            // A carried daemon has no exact-session routing or user-text
            // delivery. The candidate timeline still has the feedback.
            45 => tx
                .execute_batch(
                    "DELETE FROM messages WHERE exact_recipient IS NOT NULL;
                     ALTER TABLE messages DROP COLUMN exact_recipient;",
                )
                .map_err(|error| error.to_string())?,
            44 => super::command_schema::downgrade(&tx)?,
            43 => tx
                .execute_batch("ALTER TABLE messages DROP COLUMN delivery_claim;")
                .map_err(|error| error.to_string())?,
            42 => tx
                .execute_batch("DROP TABLE local_pane_chat_drafts;")
                .map_err(|error| error.to_string())?,
            // An older daemon would send a run waiting to carry on an
            // update's stopped turn as its prompt again.
            41 => super::execution::downgrade_update_resumptions(&tx)?,
            // An older daemon reads an update's suspension of a run as the
            // run it left running, and recovery settles it as interrupted.
            40 => super::execution::downgrade_update_suspensions(&tx)?,
            // An older daemon has no agent browser panes; their panes stay,
            // the person's.
            39 => super::browser_owners::downgrade(&tx)?,
            38 => {
                tx.execute_batch("DROP INDEX agent_consoles_by_provider_id;")
                    .map_err(|error| error.to_string())?;
            }
            37 => super::execution::downgrade_agent_continuations(&tx)?,
            36 => {
                tx.execute_batch("DROP INDEX retired_panes_by_id;")
                    .map_err(|error| error.to_string())?;
            }
            35 => {
                tx.execute_batch("DROP TABLE chat_pane_successions;")
                    .map_err(|error| error.to_string())?;
            }
            // An older daemon lists projects in each window's own order.
            34 => {
                tx.execute_batch("DROP TABLE project_order;")
                    .map_err(|error| error.to_string())?;
            }
            33 => {
                tx.execute_batch("DROP TABLE session_lineage_predecessors;")
                    .map_err(|error| error.to_string())?;
            }
            32 => {
                tx.execute_batch("DROP TABLE automation_attention_resolution;")
                    .map_err(|error| error.to_string())?;
            }
            31 => {
                tx.execute_batch(
                    "DROP INDEX agent_runs_unfinished_by_agent; DROP INDEX agent_runs_by_message;",
                )
                .map_err(|error| error.to_string())?;
            }
            30 => {
                // An older daemon has no checkout to read; every channel it
                // shows works in its project's main checkout.
                tx.execute_batch("ALTER TABLE channels DROP COLUMN checkout;")
                    .map_err(|error| error.to_string())?;
            }
            29 => {
                // Older daemons deduplicate creates against live rows only.
                tx.execute_batch("DROP TABLE deleted_channels;")
                    .map_err(|error| error.to_string())?;
            }
            28 => {
                // Pane chat ownership only serializes first sends in a
                // running daemon; an older one admits them as it always did.
                tx.execute_batch("DROP TABLE pane_chat_allocations; DROP TABLE pane_chat_starts;")
                    .map_err(|error| error.to_string())?;
            }
            27 => super::retired_channel_work::restore(&tx)?,
            26 => {
                // Source stamps own no process or recovery custody. The
                // model watermark remains monotonic across cold conversion.
                tx.execute_batch("DROP TABLE terminal_pane_bindings;")
                    .map_err(|error| error.to_string())?;
            }
            25 => {
                tx.execute_batch("DROP TRIGGER session_channel_insert; DROP TRIGGER session_channel_move; DROP TABLE session_channels;")
                    .map_err(|error| error.to_string())?;
            }
            24 => {
                let retained: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM console_relaunches)",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(|error| error.to_string())?;
                if retained {
                    return Err(
                        "Console recovery records remain; keep the new installation until its consoles are resolved".into(),
                    );
                }
                tx.execute_batch("DROP TABLE console_relaunches;")
                    .map_err(|error| error.to_string())?;
            }
            23 => super::views::store::downgrade(&tx)?,
            _ => {
                return Err(format!(
                    "no conversion back from workspace registry schema {step}"
                ));
            }
        }
        tx.pragma_update(None, "user_version", step - 1)
            .map_err(|e| e.to_string())?;
    }
    require_open_layout(&inspect(&tx)?)?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(Some(version))
}

fn reject_unjournaled_layout(path: &Path) -> Result<(), String> {
    // Even a read-only WAL connection can create empty journal sidecars before
    // rejecting an unsupported layout. When no journal exists, inspect only
    // for an early refusal without creating one. Presence includes dangling
    // symlinks; an uncertain namespace never qualifies for this shortcut.
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        match std::fs::symlink_metadata(std::path::PathBuf::from(sidecar)) {
            Ok(_) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    // This is deliberately NOT admission: immutable disables locking and may
    // see stale/inconsistent data if a writer starts after the absence checks.
    // That can cause a harmless refusal, never authorization. Every successful
    // path still takes the normal pinned reader and authoritative writer above.
    // Use the default SQLite VFS so closing this connection still respects the
    // other connections' same-process POSIX lock ownership.
    let absolute = std::path::absolute(path).map_err(|error| error.to_string())?;
    let mut uri = url::Url::from_file_path(crate::secure_file::sqlite_path(&absolute))
        .map_err(|_| "workspace registry path cannot be represented as a file URL")?;
    uri.query_pairs_mut()
        .append_pair("mode", "ro")
        .append_pair("immutable", "1");
    let db = Connection::open_with_flags(
        uri.as_str(),
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| error.to_string())?;
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .map_err(|error| error.to_string())?;
    let inspected = inspect(&db)?;
    require_openable(&inspected)?;
    drop(db);
    checkpoint("prechecked")?;
    Ok(())
}

fn inspect(db: &Connection) -> Result<Inspection, String> {
    let version: u32 = db
        .pragma_query_value(Some("main"), "user_version", |r| r.get(0))
        .map_err(|e| e.to_string())?;
    if version > SCHEMA_VERSION {
        return Err(format!(
            "workspace registry schema {version} is newer than supported schema {SCHEMA_VERSION}"
        ));
    }
    let cookie = db
        .pragma_query_value(Some("main"), "schema_version", |r| r.get(0))
        .map_err(|e| e.to_string())?;
    let mut statement = db.prepare("SELECT type,name,tbl_name,CASE WHEN length(CAST(sql AS BLOB))<=65536 THEN sql END FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*' ORDER BY type,name LIMIT ?1").map_err(|e| e.to_string())?;
    let rows = statement
        .query_map([MAX_SCHEMA_OBJECTS + 1], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    let mut objects = Vec::new();
    for row in rows {
        let (kind, name, table, sql) = row.map_err(|e| e.to_string())?;
        let sql = sql.ok_or("workspace registry contains an unsupported schema object")?;
        objects.push((
            Cow::Owned(kind),
            Cow::Owned(name),
            Cow::Owned(table),
            Sql(Cow::Owned(sql)),
        ));
        if objects.len() > MAX_SCHEMA_OBJECTS {
            return Err("workspace registry schema exceeds its bound".into());
        }
    }
    Ok(Inspection {
        version,
        cookie,
        objects,
    })
}

struct PublishedVersion {
    complete: OnceLock<Result<Layout, String>>,
    legacy_kind: OnceLock<Result<Layout, String>>,
}

impl PublishedVersion {
    const fn new() -> Self {
        Self {
            complete: OnceLock::new(),
            legacy_kind: OnceLock::new(),
        }
    }
}

fn published_version(version: u32) -> Result<&'static PublishedVersion, String> {
    const COUNT: usize = (SCHEMA_VERSION - OLDEST_PUBLISHED + 1) as usize;
    static PUBLISHED: [PublishedVersion; COUNT] = [const { PublishedVersion::new() }; COUNT];
    version
        .checked_sub(OLDEST_PUBLISHED)
        .and_then(|index| PUBLISHED.get(index as usize))
        .ok_or_else(|| format!("unsupported published registry layout {version}"))
}

fn published_complete_layout(version: u32) -> Result<&'static [Object], String> {
    if version == SCHEMA_VERSION || version == ADDITIONS_SCHEMA - 1 {
        return Ok(static_layout::COMPLETE_72_73);
    }
    published_version(version)?
        .complete
        .get_or_init(|| {
            let mut reference = Connection::open_in_memory().map_err(|e| e.to_string())?;
            let tx = reference.transaction().map_err(|e| e.to_string())?;
            reference_migration(&tx, version)?;
            Ok(inspect(&tx)?.objects)
        })
        .as_deref()
        .map_err(Clone::clone)
}

fn published_legacy_kind_layout(version: u32) -> Result<&'static [Object], String> {
    published_version(version)?
        .legacy_kind
        .get_or_init(|| {
            let mut reference = Connection::open_in_memory().map_err(|e| e.to_string())?;
            let tx = reference.transaction().map_err(|e| e.to_string())?;
            // Derive the baseline from the same published bodies, without future
            // DDL. The unversioned project-kind upgrade predates header admission.
            reference_migration(&tx, version)?;
            tx.execute_batch("ALTER TABLE projects DROP COLUMN kind;")
                .map_err(|e| e.to_string())?;
            Ok(inspect(&tx)?.objects)
        })
        .as_deref()
        .map_err(Clone::clone)
}

fn require_layout(objects: &[Object]) -> Result<(), String> {
    let complete = published_complete_layout(SCHEMA_VERSION)?;
    if layout_matches(complete, objects, SCHEMA_VERSION, true)? {
        return Ok(());
    }
    require_tokens(objects)?;
    Err(format!(
        "workspace registry layout does not match published schema {SCHEMA_VERSION}"
    ))
}

fn require_open_layout(actual: &Inspection) -> Result<AdmittedLayout, String> {
    let complete = published_complete_layout(actual.version)?;
    if layout_matches(complete, &actual.objects, actual.version, true)? {
        return Ok(AdmittedLayout::Complete);
    }
    if actual.version >= ADDITIONS_SCHEMA
        && layout_matches(complete, &actual.objects, actual.version, false)?
    {
        return Ok(AdmittedLayout::Legacy);
    }
    let legacy_kind = published_legacy_kind_layout(actual.version)?;
    if layout_matches(legacy_kind, &actual.objects, actual.version, false)? {
        return Ok(AdmittedLayout::Legacy);
    }
    require_tokens(&actual.objects)?;
    Err(format!(
        "workspace registry layout does not match published schema {}",
        actual.version
    ))
}

/// Refuses a store that must not reach a writer. One older than the published
/// layouts has none to match; its migrations and the final layout decide.
fn require_openable(actual: &Inspection) -> Result<AdmittedLayout, String> {
    if actual.version < OLDEST_PUBLISHED {
        require_tokens(&actual.objects)?;
        return Ok(AdmittedLayout::Legacy);
    }
    require_open_layout(actual)
}

/// `added` is whether the store must have every one of this release's
/// [`additions`], as it does once this release has opened it.
fn layout_matches(
    published: &[Object],
    actual: &[Object],
    version: u32,
    added: bool,
) -> Result<bool, String> {
    if version < ADDITIONS_SCHEMA {
        Ok(published == actual)
    } else {
        let additions = additions::layout()?;
        Ok(has_layout(published, &additions, actual, added))
    }
}

/// Whether `actual` has all of `published`, and of `additions` all or, unless
/// they are `added`, those it has, and nothing else on the tables of either.
/// What it has on other tables is a later release's.
fn has_layout(published: &[Object], additions: &[Object], actual: &[Object], added: bool) -> bool {
    let mut expected = published
        .iter()
        .chain(additions.iter().filter(|addition| {
            added
                || actual
                    .iter()
                    .any(|object| object.0 == addition.0 && object.1 == addition.1)
        }))
        .collect::<Vec<_>>();
    expected.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    // SQLite keeps the name of a trigger's table as it was written.
    let table = |object: &Object| object.2.to_ascii_lowercase();
    let known = published
        .iter()
        .chain(additions)
        .map(table)
        .collect::<BTreeSet<_>>();
    actual
        .iter()
        .filter(|object| known.contains(&table(object)))
        .eq(expected)
}

/// SQLite keeps definitions that [`tokens`] cannot read, such as one whose
/// comment holds an apostrophe. Matching a published layout rules them out;
/// wherever a store isn't matched to one, this must.
fn require_tokens(objects: &[Object]) -> Result<(), String> {
    objects
        .iter()
        .try_for_each(|(_, _, _, sql)| tokens(&sql.0).map(drop))
}

/// The historical writer is unavailable in this tree. Admit the explicit
/// compatibility shape consumed by the existing conversion, rather than drop
/// unknown columns, indexes or triggers along with its three legacy tables.
pub(super) fn require_legacy_views(db: &Connection) -> Result<(), String> {
    // In the order `inspect` reads them.
    let definitions = [
        (
            "workspace_view_edits",
            "CREATE TABLE workspace_view_edits(operation TEXT PRIMARY KEY,channel TEXT NOT NULL REFERENCES workspace_views(channel)) STRICT",
        ),
        (
            "workspace_view_panes",
            "CREATE TABLE workspace_view_panes(id TEXT PRIMARY KEY,channel TEXT NOT NULL REFERENCES workspace_views(channel)) STRICT",
        ),
        (
            "workspace_views",
            "CREATE TABLE workspace_views(channel TEXT PRIMARY KEY REFERENCES channels(id),revision INTEGER NOT NULL,panes TEXT NOT NULL,retired TEXT NOT NULL) STRICT",
        ),
    ];
    let expected = definitions
        .iter()
        .map(|&(name, sql)| {
            (
                Cow::Borrowed("table"),
                Cow::Borrowed(name),
                Cow::Borrowed(name),
                Sql(Cow::Borrowed(sql)),
            )
        })
        .collect::<Layout>();
    let actual = inspect(db)?
        .objects
        .into_iter()
        .filter(|o| definitions.iter().any(|(name, _)| o.2 == *name))
        .collect::<Layout>();
    if actual != expected {
        return Err(
            "unsupported legacy workspace-view layout; the original store was not converted".into(),
        );
    }
    Ok(())
}

pub(super) type CookieCache = std::cell::Cell<Option<i64>>;

pub(super) fn validate_current(db: &Connection) -> Result<i64, String> {
    let actual = inspect(db)?;
    if actual.version != SCHEMA_VERSION {
        return Err(format!(
            "workspace registry schema {} requires reopening before edits",
            actual.version
        ));
    }
    require_layout(&actual.objects)?;
    Ok(actual.cookie)
}

#[cfg(test)]
pub(super) fn require_current(db: &Connection) -> Result<(), String> {
    validate_current(db).map(drop)
}

pub(super) fn require_current_with_cache(
    db: &Connection,
    cache: &CookieCache,
) -> Result<(), String> {
    if db.is_autocommit() {
        let snapshot = db.unchecked_transaction().map_err(|e| e.to_string())?;
        let result = require_current_in_snapshot(&snapshot, cache, true);
        if result.is_ok() {
            snapshot.commit().map_err(|e| e.to_string())?;
        }
        return result;
    }
    require_current_in_snapshot(db, cache, false)
}

fn require_current_in_snapshot(
    db: &Connection,
    cache: &CookieCache,
    seed_cache: bool,
) -> Result<(), String> {
    if let Some(cached) = cache.get() {
        let version: u32 = db
            .pragma_query_value(Some("main"), "user_version", |r| r.get(0))
            .map_err(|e| e.to_string())?;
        if version == SCHEMA_VERSION {
            let cookie: i64 = db
                .pragma_query_value(Some("main"), "schema_version", |r| r.get(0))
                .map_err(|e| e.to_string())?;
            if cookie == cached {
                return Ok(());
            }
        }
    }
    let cookie = validate_current(db)?;
    if seed_cache {
        cache.set(Some(cookie));
    }
    Ok(())
}

// Tokenize, rather than deleting substrings: a column named
// `instanceifnotexists` must never become an `instance` column in validation.
fn tokens(sql: &str) -> Result<Vec<String>, String> {
    let bytes = sql.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let start = i;
        if matches!(bytes[i], b'\'' | b'"' | b'`' | b'[') {
            let end = if bytes[i] == b'[' { b']' } else { bytes[i] };
            i += 1;
            loop {
                if i >= bytes.len() {
                    return Err("unterminated registry schema token".into());
                }
                if bytes[i] == end {
                    i += 1;
                    if end != b']' && i < bytes.len() && bytes[i] == end {
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            out.push(sql[start..i].to_owned());
        } else if bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'$') {
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'$'))
            {
                i += 1;
            }
            out.push(sql[start..i].to_ascii_lowercase());
        } else {
            i += sql[i..]
                .chars()
                .next()
                .ok_or("invalid registry schema token")?
                .len_utf8();
            out.push(sql[start..i].to_owned());
        }
    }
    let position = if out.first().is_some_and(|v| v == "create") {
        match out.get(1).map(String::as_str) {
            Some("table" | "index") => Some(2),
            Some("unique") if out.get(2).is_some_and(|v| v == "index") => Some(3),
            _ => None,
        }
    } else {
        None
    };
    if let Some(p) = position
        && out
            .get(p..p + 3)
            .is_some_and(|v| v == ["if", "not", "exists"])
    {
        out.drain(p..p + 3);
    }
    while out.last().is_some_and(|v| v == ";") {
        out.pop();
    }
    Ok(out)
}

/// Gives an empty store the published layout as it stands, without the steps
/// through every earlier one that [`static_layout`] is checked against.
pub(super) fn lay_out(tx: &Transaction<'_>) -> Result<(), String> {
    let layout = published_complete_layout(SCHEMA_VERSION)?;
    // An index or a trigger is on a table that has to be there.
    let (tables, others): (Vec<_>, Vec<_>) = layout.iter().partition(|object| object.0 == "table");
    tables
        .into_iter()
        .chain(others)
        .try_for_each(|(_, _, _, sql)| tx.execute_batch(&sql.0).map_err(|e| e.to_string()))
}

/// The store this release leaves, for a test that keeps it in memory.
#[cfg(test)]
pub(super) fn create(tx: &Transaction<'_>) -> Result<(), String> {
    super::create(tx)?;
    additions::add(tx)?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)
        .map_err(|error| error.to_string())
}

fn reference_migration(tx: &Transaction<'_>, target: u32) -> Result<(), String> {
    #[cfg(test)]
    let previous = FAIL_STEP.with(|s| s.replace(None));
    let result = super::migrate_through(tx, 0, target);
    #[cfg(test)]
    FAIL_STEP.with(|s| s.set(previous));
    result
}

pub(super) fn migration_checkpoint(_step: u32) -> Result<(), String> {
    #[cfg(test)]
    if FAIL_STEP.with(|s| s.get()) == Some(_step) {
        return Err(format!("injected migration failure at {_step}"));
    }
    Ok(())
}
fn checkpoint(_stage: &str) -> Result<(), String> {
    #[cfg(test)]
    HOOK.with(|h| {
        if let Some(h) = h.borrow_mut().as_mut() {
            h(_stage)?;
        }
        Ok::<_, String>(())
    })?;
    Ok(())
}
#[cfg(test)]
thread_local! {
    static FAIL_STEP: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
    static HOOK: std::cell::RefCell<Option<Box<dyn FnMut(&str)->Result<(),String>>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
mod tests;
