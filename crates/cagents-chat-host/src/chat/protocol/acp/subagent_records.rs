//! The links Antigravity records between an invocation and its child session.
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use rusqlite::{Connection, OpenFlags, config::DbConfig, params};
use serde::Deserialize;

use super::super::protobuf::{field, fields};
use crate::{agent::Provider, chat::ToolStatus, fs_safety, model::LaunchRecipe};

const MAX_RECORD_BYTES: u64 = 16 * 1024;
const MAX_STEP_BYTES: usize = 1024 * 1024;
/// The spawns read in one look, so a long conversation is read in parts.
pub(super) const MAX_SPAWNS: usize = 256;
/// `CORTEX_STEP_TYPE_PLANNER_RESPONSE`, the model's reply.
const PLANNER_RESPONSE: i64 = 15;
// `CortexStepStatus` values that end a step.
const DONE: i64 = 3;
const CANCELED: i64 = 6;
const ERROR: i64 = 7;
const INTERRUPTED: i64 = 12;
const KILLED: &str = "SUBAGENT_STATE_KILLED";

pub(super) struct Records(PathBuf);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Spawn {
    conversation_id: String,
    spawn_step_index: i64,
    #[serde(default)]
    state: Option<String>,
}

impl Records {
    pub fn for_launch(recipe: &LaunchRecipe) -> Option<Self> {
        recipe
            .environment
            .get("HOME")
            .filter(|home| !home.is_empty())?;
        if recipe.unset_environment.contains("HOME") {
            return None;
        }
        Some(Self(Provider::Antigravity.session_root(recipe)?))
    }

    /// Antigravity 1.5.22 records a spawn step index on the child. That
    /// index can point to another step, so also require the invoked child's
    /// ID in the step's structured result. Its tool call ID is the ACP ID.
    pub fn invocation(&self, parent: &str, child: &str) -> Option<String> {
        uuid::Uuid::try_parse(parent).ok()?;
        let spawn = self.record(parent, child)?;
        if spawn.spawn_step_index < 0 {
            return None;
        }
        // agy's steps.idx is an INTEGER PRIMARY KEY and aliases rowid.
        // Require the rowid lookup to keep incompatible schemas from
        // scanning the conversation.
        self.conversation(parent)?
            .query_row(
                "SELECT step_payload FROM steps NOT INDEXED
                 WHERE rowid = ?1 AND idx = ?1 AND step_type = 132 AND step_format = 0
                 AND typeof(step_payload) = 'blob' AND length(step_payload) <= ?2",
                params![spawn.spawn_step_index, MAX_STEP_BYTES],
                |row| {
                    let payload = row.get_ref(0)?.as_blob()?;
                    Ok(spawned(payload)
                        .filter(|(_, started)| *started == Some(child.as_bytes()))
                        .map(|(call, _)| call.to_owned()))
                },
            )
            .ok()?
    }

    /// The latest step of the conversation `id`, or 0 before it has one.
    pub fn latest_step(&self, id: &str) -> Option<i64> {
        let Some(connection) = self.conversation(id) else {
            // A new conversation has no database until its first step.
            return self.missing(id).then_some(0);
        };
        connection
            .query_row("SELECT ifnull(max(rowid), 0) FROM steps", [], |row| {
                row.get(0)
            })
            .ok()
    }

    /// The `invoke_subagent` steps after `after` in the conversation `parent`,
    /// in order: each step's index, its call ID and, once it has started
    /// one, its child's conversation ID.
    pub fn spawns(&self, parent: &str, after: i64) -> Option<Vec<Spawned>> {
        let connection = self.conversation(parent)?;
        let mut statement = connection
            .prepare(
                "SELECT idx, step_payload FROM steps
                 WHERE rowid > ?1 AND step_type = 132 AND idx = rowid AND step_format = 0
                 AND typeof(step_payload) = 'blob' AND length(step_payload) <= ?2
                 ORDER BY rowid LIMIT ?3",
            )
            .ok()?;
        let rows = statement
            .query_map(params![after, MAX_STEP_BYTES, MAX_SPAWNS as i64], |row| {
                let step: i64 = row.get(0)?;
                let payload = row.get_ref(1)?.as_blob()?;
                Ok(spawned(payload).map(|(call, child)| Spawned {
                    step,
                    call: call.to_owned(),
                    child: child
                        .and_then(|child| std::str::from_utf8(child).ok())
                        .filter(|child| uuid::Uuid::try_parse(child).is_ok())
                        .map(str::to_owned),
                }))
            })
            .ok()?;
        let mut spawns = Vec::new();
        for row in rows {
            spawns.extend(row.ok()?);
        }
        Some(spawns)
    }

    /// What the child conversation `child` is doing, by its latest step and
    /// whether any step is still live.
    pub fn child(&self, child: &str) -> Option<ChildState> {
        let connection = self.conversation(child)?;
        let live = connection
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM steps WHERE status IN (1, 2, 8, 9, 11))",
                [],
                |row| row.get::<_, bool>(0),
            )
            .ok()?;
        let (step, kind, status) = connection
            .query_row(
                "SELECT idx, step_type, status FROM steps
                 WHERE rowid = (SELECT max(rowid) FROM steps) AND idx = rowid
                 AND typeof(step_type) = 'integer' AND typeof(status) = 'integer'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .ok()?;
        let status = if live {
            None
        } else {
            match (kind, status) {
                // The model's own reply, with nothing left to run.
                (PLANNER_RESPONSE, DONE) => Some(ToolStatus::Succeeded),
                (_, ERROR) => Some(ToolStatus::Failed),
                (_, CANCELED | INTERRUPTED) => Some(ToolStatus::Stopped),
                _ => None,
            }
        };
        Some(ChildState { step, status })
    }

    /// Whether the parent has stopped its child for good. A child stopped
    /// mid-step may leave that step live.
    pub fn killed(&self, parent: &str, child: &str) -> bool {
        self.record(parent, child)
            .is_some_and(|record| record.state.as_deref() == Some(KILLED))
    }

    /// When the conversation `id` last changed, as its files show.
    pub fn stamp(&self, id: &str) -> Option<Stamp> {
        uuid::Uuid::try_parse(id).ok()?;
        let directory = self.0.join("conversations");
        let mut stamp = Stamp::default();
        for (slot, suffix) in stamp.0.iter_mut().zip(["", "-wal"]) {
            match fs::symlink_metadata(directory.join(format!("{id}.db{suffix}"))) {
                Ok(metadata) => *slot = Some((metadata.len(), metadata.modified().ok())),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return None,
            }
        }
        Some(stamp)
    }

    fn missing(&self, id: &str) -> bool {
        uuid::Uuid::try_parse(id).is_ok()
            && fs::symlink_metadata(self.0.join("conversations").join(format!("{id}.db")))
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
    }

    /// The child's own record of its spawn.
    fn record(&self, parent: &str, child: &str) -> Option<Spawn> {
        uuid::Uuid::try_parse(parent).ok()?;
        uuid::Uuid::try_parse(child).ok()?;
        let root = fs_safety::Root::open(&self.0.canonicalize().ok()?).ok()?;
        let record = Path::new("brain")
            .join(parent)
            .join(".system_generated/subagents")
            .join(format!("{child}.json"));
        let mut file = fs_safety::open_beneath(&root, &record).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let bytes = fs_safety::read_bounded(&mut file, MAX_RECORD_BYTES).ok()?;
        if bytes.len() as u64 > MAX_RECORD_BYTES {
            return None;
        }
        let spawn: Spawn = serde_json::from_slice(&bytes).ok()?;
        (spawn.conversation_id == child).then_some(spawn)
    }

    /// A read-only connection to the conversation `id` that never waits.
    fn conversation(&self, id: &str) -> Option<Connection> {
        uuid::Uuid::try_parse(id).ok()?;
        let directory = self.0.canonicalize().ok()?.join("conversations");
        let database = directory.join(format!("{id}.db"));
        if !fs::symlink_metadata(&database).ok()?.is_file() {
            return None;
        }
        // SQLite can open these even on a read-only connection. A FIFO in
        // one of these slots would block outside SQLite's busy handler.
        for suffix in ["-journal", "-wal", "-shm"] {
            match fs::symlink_metadata(directory.join(format!("{id}.db{suffix}"))) {
                Ok(metadata) if metadata.is_file() => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                _ => return None,
            }
        }
        let connection = Connection::open_with_flags(
            crate::secure_file::sqlite_path(&database),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .ok()?;
        connection
            .set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)
            .ok()?;
        connection
            .set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_VIEW, false)
            .ok()?;
        // A concurrent provider write may still be publishing the record.
        // Prefer looking again later to blocking the conversation actor.
        connection.busy_timeout(Duration::ZERO).ok()?;
        Some(connection)
    }
}

/// An `invoke_subagent` step in the parent's conversation.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Spawned {
    pub step: i64,
    pub call: String,
    /// The child's conversation, once the step has started it.
    pub child: Option<String>,
}

/// A child conversation's latest step and, when it is at rest, how it ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ChildState {
    pub step: i64,
    /// `None` while any of its steps is live, or its latest step does not
    /// end its work.
    pub status: Option<ToolStatus>,
}

/// A conversation database's and its log's sizes and modification times.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Stamp([Option<(u64, Option<SystemTime>)>; 2]);

/// The step that started a child, as an `invoke_subagent` call ID and the
/// child's conversation ID once its result names one.
fn spawned(step: &[u8]) -> Option<(&str, Option<&[u8]>)> {
    // CortexStep.metadata (5) → CortexStepMetadata.tool_call (4).
    let call = field(field(step, 5)?, 4)?;
    if field(call, 2)? != b"invoke_subagent" {
        return None;
    }
    let id = std::str::from_utf8(field(call, 1)?).ok()?;
    if id.is_empty() {
        return None;
    }
    Some((id, started(step)))
}

/// The child the step's result names: only a single child can be
/// associated with one invocation.
fn started(step: &[u8]) -> Option<&[u8]> {
    // CortexStep.generic (140) → result (2) → step_render_info (3).
    let render = field(field(field(step, 140)?, 2)?, 3)?;
    let mut agent = None;
    fields(render, 9, |part| {
        // StepRenderInfo.title_parts (9) → TitlePart.agent (5) →
        // AgentRef.conversation_id (1).
        fields(part, 5, |reference| {
            agent.replace(field(reference, 1)?).is_none().then_some(())
        })
    })?;
    agent
}
