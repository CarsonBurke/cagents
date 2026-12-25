//! Command tables are absent from older registries. The writer transaction
//! publishes which archives the older registry needs and releases them only
//! after their records have been restored.

use crate::{fs_safety, secure_file};
use rusqlite::{Connection, Transaction, params};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    io::{BufReader, BufWriter, Write},
    path::{Path, PathBuf},
};

struct Table {
    name: &'static str,
    columns: &'static str,
}

struct Group {
    version: u32,
    flag: u32,
    suffix: &'static str,
    tables: &'static [Table],
}

const GROUPS: [Group; 2] = [
    Group {
        version: 44,
        flag: 1,
        suffix: ".command-definitions-rollback.json",
        tables: &[
            Table {
                name: "commands",
                columns: "id,name_key,current_revision,removed",
            },
            Table {
                name: "command_revisions",
                columns: "command,revision,record,summary",
            },
            Table {
                name: "command_proposals",
                columns: "id,owner,pending,record,summary",
            },
        ],
    },
    Group {
        version: 46,
        flag: 2,
        suffix: ".command-runs-rollback.json",
        tables: &[
            Table {
                name: "agent_runs",
                columns: "rowid,id,agent,origin,idempotency_key,request,state,revision,record",
            },
            Table {
                name: "command_runs",
                columns: "run,command,revision,origin,subject,accepted_ms,active,record",
            },
            Table {
                name: "command_run_receipts",
                columns: "origin,request,run,submitted",
            },
            Table {
                name: "command_edit_receipts",
                columns: "request,command,base_revision,result_revision,requested",
            },
        ],
    },
];

// The registry had no application ID before command rollback. These three
// IDs identify a registry that depends on one or both sidecars. Older daemons
// preserve this SQLite header field across ordinary writes and migrations.
const ROLLBACK_ID: u32 = 0x4341_4700;
const ARCHIVE_FLAGS: u32 = 3;

struct Custody(u32);

impl Custody {
    fn read(db: &Connection) -> Result<Self, String> {
        let id = db
            .pragma_query_value(None, "application_id", |row| row.get(0))
            .map_err(|error| error.to_string())?;
        Ok(Self(id))
    }

    fn contains(&self, group: &Group) -> bool {
        self.0 & !ARCHIVE_FLAGS == ROLLBACK_ID && self.0 & group.flag != 0
    }

    fn mark(&mut self, group: &Group) -> Result<(), String> {
        if self.0 != 0 && self.0 & !ARCHIVE_FLAGS != ROLLBACK_ID {
            return Err("Workspace registry uses an unrecognized SQLite application ID".into());
        }
        self.0 |= ROLLBACK_ID | group.flag;
        Ok(())
    }

    fn store(&self, tx: &Transaction<'_>) -> Result<(), String> {
        tx.pragma_update(None, "application_id", self.0)
            .map_err(|error| error.to_string())
    }
}

#[derive(Serialize, Deserialize)]
struct Archive {
    identity: String,
    tables: Vec<Vec<Vec<serde_json::Value>>>,
}

fn registry_identity(db: &Connection) -> Result<String, String> {
    db.query_row("SELECT identity FROM metadata WHERE key=0", [], |row| {
        row.get(0)
    })
    .map_err(|error| error.to_string())
}

impl Group {
    fn path(&self, database: &Path) -> PathBuf {
        let mut path = database.as_os_str().to_owned();
        path.push(self.suffix);
        path.into()
    }

    fn preserve(&self, tx: &Transaction<'_>, database: &Path) -> Result<bool, String> {
        let tables = self
            .tables
            .iter()
            .map(|table| table.snapshot(tx))
            .collect::<Result<Vec<_>, _>>()?;
        if tables.iter().all(Vec::is_empty) {
            return Ok(false);
        }

        let path = self.path(database);
        let (root, name) = archive_location(&path)?;
        let archive = Archive {
            identity: registry_identity(tx)?,
            tables,
        };
        let (mut file, temporary) =
            fs_safety::create_temporary_in(&root, 0o600).map_err(|error| error.to_string())?;
        let result = (|| {
            {
                let mut writer = BufWriter::new(&mut file);
                serde_json::to_writer(&mut writer, &archive).map_err(|error| error.to_string())?;
                writer.flush().map_err(|error| error.to_string())?;
            }
            file.sync_all().map_err(|error| error.to_string())?;
            fs_safety::rename_within(&root, &temporary, name).map_err(|error| error.to_string())?;
            fs_safety::sync_directory(&root).map_err(|error| error.to_string())
        })();
        let _ = fs_safety::unlink_within(&root, &temporary);
        result.map(|()| true)
    }

    fn restore(&self, tx: &Transaction<'_>, database: &Path) -> Result<(), String> {
        let path = self.path(database);
        let file = secure_file::open_existing_private_file_readonly(&path)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        let archive: Archive = serde_json::from_reader(BufReader::new(file))
            .map_err(|error| format!("{}: {error}", path.display()))?;
        if archive.identity != registry_identity(tx)? || archive.tables.len() != self.tables.len() {
            return Err("Saved command archive does not match this registry".into());
        }
        for (table, rows) in self.tables.iter().zip(archive.tables) {
            table.restore(tx, rows)?;
        }
        Ok(())
    }

    fn clear(&self, database: &Path) -> Result<(), String> {
        let path = self.path(database);
        let (root, name) = archive_location(&path)?;
        match fs_safety::unlink_within(&root, name) {
            Ok(()) => fs_safety::sync_directory(&root).map_err(|error| error.to_string()),
            Err(error) if error.is_not_found() => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }
}

fn archive_location(path: &Path) -> Result<(fs_safety::Root, &OsStr), String> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let root = fs_safety::Root::open(parent).map_err(|error| error.to_string())?;
    let name = path
        .file_name()
        .ok_or("Missing command archive file name")?;
    Ok((root, name))
}

impl Table {
    fn snapshot(&self, tx: &Transaction<'_>) -> Result<Vec<Vec<serde_json::Value>>, String> {
        let filter = if self.name == "agent_runs" {
            " WHERE id IN (SELECT run FROM command_runs)"
        } else {
            ""
        };
        let mut query = tx
            .prepare(&format!(
                "SELECT json_array({}) FROM {}{filter}",
                self.columns, self.name
            ))
            .map_err(|error| error.to_string())?;
        let rows = query
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| error.to_string())?;
        rows.map(|row| {
            let row = row.map_err(|error| error.to_string())?;
            serde_json::from_str(&row).map_err(|error| error.to_string())
        })
        .collect()
    }

    fn restore(
        &self,
        tx: &Transaction<'_>,
        rows: Vec<Vec<serde_json::Value>>,
    ) -> Result<(), String> {
        let count = self.columns.split(',').count();
        let values = (1..=count)
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(",");
        let mut statement = tx
            .prepare(&format!(
                "INSERT INTO {}({}) VALUES ({values})",
                self.name, self.columns
            ))
            .map_err(|error| error.to_string())?;
        let mut surviving_run = tx
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM agent_runs WHERE id=?1)")
            .map_err(|error| error.to_string())?;
        for row in rows {
            if row.len() != count {
                return Err(format!("Invalid saved row for {}", self.name));
            }
            // Preserve updates made by the older daemon. Restore a missing
            // run at its original position in the agent's history.
            if self.name == "agent_runs" {
                let id = row[1].as_str().ok_or("Invalid archived agent run ID")?;
                let exists = surviving_run
                    .query_row([id], |row| row.get(0))
                    .map_err(|error| error.to_string())?;
                if exists {
                    continue;
                }
            }
            let row = row
                .into_iter()
                .map(|value| match value {
                    serde_json::Value::String(value) => Ok(rusqlite::types::Value::Text(value)),
                    serde_json::Value::Number(value) => value
                        .as_i64()
                        .map(rusqlite::types::Value::Integer)
                        .ok_or("Invalid command archive integer"),
                    _ => Err("Invalid command archive value"),
                })
                .collect::<Result<Vec<_>, _>>()?;
            statement
                .execute(rusqlite::params_from_iter(row))
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }
}

/// End runs the older daemon could otherwise dispatch as ordinary agent work.
fn settle_runs(tx: &Transaction<'_>) -> Result<(), String> {
    let changed = tx
        .execute(
            "WITH stopped AS MATERIALIZED (
                 SELECT r.id, r.state = 'accepted'
                     AND json_extract(r.record, '$.provider_key') IS NULL
                     AND NOT EXISTS(SELECT 1 FROM agent_dispatches d WHERE d.run=r.id)
                     AND NOT EXISTS(SELECT 1 FROM agent_run_update_resumptions u WHERE u.run=r.id)
                     AS unsent
                 FROM command_runs c JOIN agent_runs r ON r.id=c.run
                 WHERE r.state IN ('accepted', 'running', 'waiting')
             )
             UPDATE agent_runs AS r
             SET state = CASE WHEN stopped.unsent THEN 'cancelled' ELSE 'interrupted' END,
                 revision = r.revision + 1,
                 record = json_set(r.record,
                     '$.state', CASE WHEN stopped.unsent THEN 'Cancelled' ELSE 'Interrupted' END,
                     '$.revision', r.revision + 1, '$.finished_ms', ?1,
                     '$.result.diagnostic', CASE WHEN stopped.unsent THEN ?2 ELSE ?3 END)
             FROM stopped WHERE stopped.id=r.id",
            params![
                crate::chat::now_ms().unwrap_or(0),
                "Command execution was cancelled before dispatch during a downgrade",
                "Command execution ended during a downgrade before its outcome was recorded",
            ],
        )
        .map_err(|error| error.to_string())?;
    if changed != 0 {
        tx.execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

pub(super) fn preserve(
    tx: &Transaction<'_>,
    database: &Path,
    version: u32,
    target: u32,
) -> Result<(), String> {
    let mut custody = Custody::read(tx)?;
    let original = custody.0;
    if target < 46 && version >= 46 {
        settle_runs(tx)?;
    }
    for group in GROUPS
        .iter()
        .filter(|group| target < group.version && version >= group.version)
    {
        if custody.contains(group) {
            return Err(
                "Restore the existing saved command archive before downgrading again".into(),
            );
        }
        if group
            .preserve(tx, database)
            .map_err(|error| format!("Cannot preserve saved commands for downgrade: {error}"))?
        {
            custody.mark(group)?;
        }
    }
    if custody.0 != original {
        custody.store(tx)?;
    }
    Ok(())
}

pub(super) fn restore(tx: &Transaction<'_>, database: &Path) -> Result<(), String> {
    let custody = Custody::read(tx)?;
    let mut restored = false;
    for group in GROUPS.iter().filter(|group| custody.contains(group)) {
        group
            .restore(tx, database)
            .map_err(|error| format!("Cannot restore saved commands after downgrade: {error}"))?;
        restored = true;
    }
    if restored {
        Custody(0).store(tx)?;
    }
    Ok(())
}

pub(super) fn has_no_custody(db: &Connection) -> Result<bool, String> {
    Ok(Custody::read(db)?.0 == 0)
}

/// Clear only after the restore commit, while holding writer admission again.
/// If a downgrade won admission first, its custody flags protect its files.
pub(super) fn clear_restored(db: &mut Connection, database: &Path) -> Result<(), String> {
    if !GROUPS.iter().any(|group| group.path(database).exists()) {
        return Ok(());
    }
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    let custody = Custody::read(&tx)?;
    if custody.0 != 0 && custody.0 & !ARCHIVE_FLAGS != ROLLBACK_ID {
        return Err("Workspace registry uses an unrecognized SQLite application ID".into());
    }
    for group in GROUPS.iter().filter(|group| !custody.contains(group)) {
        group.clear(database)?;
    }
    Ok(())
}
