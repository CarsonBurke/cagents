//! The built-in default automations. Each is added once, off, to the first
//! open project, as an ordinary automation the person turns on, edits or
//! removes like their own. One removed is never added back unasked; the
//! person adds it again from the list. One never edited follows the newer
//! defaults a later release brings; one edited keeps its edits.
//!
//! The Permission reviewer was its own feature before it was a built-in: what
//! it kept in its own file is carried over once, when its built-in is added,
//! so it stays on if it was on, and keeps its history and the sessions it
//! was turned off for. The file stays where it is, so a downgrade finds the
//! reviewer as it left it.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension};

use crate::{
    agent_execution::{Origin, Target},
    automations::{
        builtin::{self, PERMISSION_REVIEWER, PERMISSION_REVIEWER_ID},
        prompts::Decision,
    },
    chat,
    host::{
        agent_execution,
        model::automation_prompts::{Legacy, Settled},
        state::SharedHost,
    },
    model::{AgentId, TerminalId},
};

use super::{prompts::SETTLED_RETENTION_MS, service};

/// The Permission reviewer's own file, from before it was an automation.
const LEGACY_FILE: &str = "permission-review.sqlite3";

/// Adds each built-in not added before, once a project is open, and brings
/// unedited ones up to date. True once there is nothing left to add.
pub(super) fn seed(host: &SharedHost) -> bool {
    seed_from(host, legacy_path().as_deref())
}

/// [`seed`], carrying over the Permission reviewer's file at `legacy`.
fn seed_from(host: &SharedHost, legacy: Option<&Path>) -> bool {
    let mut done = true;
    for key in builtin::KEYS {
        match seed_one(host, key, legacy) {
            Ok(added) => done &= added,
            Err(error) => {
                done = false;
                tracing::warn!(%error, builtin = key, "a built-in automation could not be added");
            }
        }
    }
    done
}

/// True once the built-in `key` was added, now or before.
fn seed_one(host: &SharedHost, key: &str, legacy_file: Option<&Path>) -> Result<bool, String> {
    let registry = agent_execution::registry(host)?;
    let (added, existing, project, first_id_used) = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        (
            registry.builtin_added(key)?,
            registry.builtin_automation(key)?,
            registry.projects()?.into_iter().next(),
            registry.automation_id_used(PERMISSION_REVIEWER_ID)?,
        )
    };
    if added {
        if key == PERMISSION_REVIEWER
            && let Some(path) = legacy_file
        {
            // Those a crash right after the carry-over left open, or an
            // older release opened since.
            close_legacy_agents(host, &read_legacy(path).1);
        }
        if let Some(id) = existing {
            upgrade(host, &registry, id)?;
        }
        return Ok(true);
    }
    // It needs a project to belong to; it is added when the first opens.
    let Some(project) = project else {
        return Ok(false);
    };
    // It runs in the project's own checkout, not its Git directory, unless
    // that checkout is gone.
    let checkout = crate::workspace_model::primary_checkout(&project.repository);
    let target = Target {
        directory: if checkout.is_dir() {
            checkout.to_path_buf()
        } else {
            project.repository.clone()
        },
        repository: project.repository,
        placement: None,
    };
    let definition = builtin::default(key, target).ok_or("Unknown built-in automation")?;
    let (definition, identity) = service::prepare_builtin(host, definition)?;
    let (legacy, legacy_agents) = if key == PERMISSION_REVIEWER {
        legacy_file.map(read_legacy).unwrap_or_default()
    } else {
        Default::default()
    };
    // Its old ID, which its sessions and decisions from before carry, unless
    // a downgrade left a removed one with it.
    let id = if key == PERMISSION_REVIEWER && !first_id_used {
        PERMISSION_REVIEWER_ID
    } else {
        uuid::Uuid::new_v4()
    };
    registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .add_builtin(id, definition, identity, legacy, service::now()?)?;
    close_legacy_agents(host, &legacy_agents);
    Ok(true)
}

/// Brings an unedited built-in to its latest default.
fn upgrade(
    host: &SharedHost,
    registry: &agent_execution::SharedRegistry,
    id: uuid::Uuid,
) -> Result<(), String> {
    let automation = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .automation(id)?;
    let Some(definition) = builtin::upgraded(&automation.definition) else {
        return Ok(());
    };
    // One running now is brought up to date at the next start.
    if automation.active_firing.is_some() || automation.blocked.is_some() {
        return Ok(());
    }
    service::edit(host, id, automation.revision, definition).map(drop)
}

fn legacy_path() -> Option<PathBuf> {
    Some(
        crate::instance::project_dirs()?
            .data_dir()
            .join(LEGACY_FILE),
    )
}

/// What the Permission reviewer kept, and the agents it ran, or nothing if
/// it kept nothing or its file can't be read: then it starts off, as new.
fn read_legacy(path: &Path) -> (Legacy, Vec<AgentId>) {
    if !path.exists() {
        return Default::default();
    }
    match read_legacy_at(path, service::now().unwrap_or(0)) {
        Ok(legacy) => legacy,
        Err(error) => {
            tracing::warn!(%error, "the Permission reviewer's settings could not be carried over");
            Default::default()
        }
    }
}

fn read_legacy_at(path: &Path, now_ms: u64) -> Result<(Legacy, Vec<AgentId>), String> {
    let message = |error: std::io::Error| format!("{}: {error}", path.display());
    crate::secure_file::reject_symlink_components(path).map_err(message)?;
    crate::secure_file::validate_private_sqlite_file(path).map_err(message)?;
    let db = Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| error.to_string())?;
    read_legacy_from(&db, now_ms)
}

fn read_legacy_from(db: &Connection, now_ms: u64) -> Result<(Legacy, Vec<AgentId>), String> {
    let sql = |error: rusqlite::Error| error.to_string();
    let config: Option<serde_json::Value> = db
        .query_row("SELECT record FROM config WHERE key = 0", [], |row| {
            row.get::<_, String>(0)
        })
        .optional()
        .map_err(sql)?
        .and_then(|record| serde_json::from_str(&record).ok());
    let config = config.unwrap_or_default();
    let enabled = config["enabled"].as_bool().unwrap_or(false);
    let agents: Vec<AgentId> = config["reviewer"]["agent"]
        .as_str()
        .into_iter()
        .chain(
            config["retiring"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|agent| agent.as_str()),
        )
        .filter_map(|agent| agent.parse().ok())
        .collect();
    let column = |statement: &str| -> Result<Vec<String>, String> {
        db.prepare(statement)
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()
            })
            .map_err(sql)
    };
    let opt_outs = column("SELECT session FROM opt_outs")?
        .iter()
        .filter_map(|session| session.parse::<TerminalId>().ok())
        .collect();
    // Stored before decisions named their automation; the built-in they are
    // carried over to is named when it is added, whatever its ID.
    let decisions = column("SELECT record FROM decisions ORDER BY at_ms DESC")?
        .iter()
        .filter_map(|record| serde_json::from_str::<Decision>(record).ok())
        .collect();
    let oldest = now_ms.saturating_sub(SETTLED_RETENTION_MS);
    let settled = db
        .prepare("SELECT session, at_ms, record FROM settled")
        .and_then(|mut statement| {
            statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(sql)?
        .into_iter()
        .filter_map(|(session, at_ms, record)| {
            Some(Settled {
                session: session.parse().ok()?,
                request: serde_json::from_str::<chat::Request>(&record).ok()?,
                at_ms: u64::try_from(at_ms).ok().filter(|at| *at > oldest)?,
            })
        })
        .collect();
    Ok((
        Legacy {
            enabled,
            opt_outs,
            decisions,
            settled,
        },
        agents,
    ))
}

/// Closes the agents the Permission reviewer kept open, which no
/// automation reuses. Closing one already closed changes nothing.
fn close_legacy_agents(host: &SharedHost, agents: &[AgentId]) {
    let origin = Origin::Automation {
        id: PERMISSION_REVIEWER_ID,
    };
    for agent in agents {
        if let Err(error) = agent_execution::close_owned(host, &origin, *agent, None) {
            tracing::debug!(%error, %agent, "a Permission reviewer session from before stays open");
        }
    }
}

#[cfg(test)]
#[path = "builtins_tests.rs"]
mod tests;
