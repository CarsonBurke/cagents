//! The links Antigravity records between an invocation and its child session.
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use rusqlite::{Connection, OpenFlags, config::DbConfig, params};
use serde::Deserialize;

use super::super::protobuf::{field, fields, number};
use crate::{agent::Provider, chat::ToolStatus, fs_safety, model::LaunchRecipe};

const MAX_RECORD_BYTES: u64 = 16 * 1024;
const MAX_STEP_BYTES: usize = 1024 * 1024;
/// The parent's steps read for spawns at once, so that a long
/// conversation is read in parts.
pub(super) const SCAN_STEPS: i64 = 2048;
/// `CORTEX_STEP_TYPE_PLANNER_RESPONSE`, the model's reply.
const PLANNER_RESPONSE: i64 = 15;
/// `CORTEX_STEP_TYPE_ERROR_MESSAGE`, the step a run that failed ends on,
/// such as one the model's provider had no capacity for.
const ERROR_MESSAGE: i64 = 17;
/// `CORTEX_STEP_TYPE_GENERIC`, a tool step such as `invoke_subagent`.
const GENERIC: i64 = 132;
// `CortexStepStatus` values that end a step.
const DONE: i64 = 3;
const CANCELED: i64 = 6;
const ERROR: i64 = 7;
const INTERRUPTED: i64 = 12;
const KILLED: &str = "SUBAGENT_STATE_KILLED";

/// The `CortexStepStatus` values of a step that is waiting or under way.
pub(super) const LIVE: [i64; 5] = [1, 2, 8, 9, 11];

pub(super) struct Records {
    home: PathBuf,
    /// Where the conversations work.
    pub folder: PathBuf,
}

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
        Some(Self {
            home: Provider::Antigravity.session_root(recipe)?,
            folder: recipe.working_directory.clone(),
        })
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

    /// When the latest step of the conversation `id` ended, or began where
    /// its end isn't recorded, in Unix milliseconds.
    pub fn last_active(&self, id: &str) -> Option<u64> {
        self.conversation(id)?
            .query_row(
                "SELECT metadata FROM steps
                 WHERE rowid = (SELECT max(rowid) FROM steps) AND idx = rowid
                 AND typeof(metadata) = 'blob' AND length(metadata) <= ?1",
                params![MAX_STEP_BYTES],
                |row| Ok(step_time(row.get_ref(0)?.as_blob()?)),
            )
            .ok()?
    }

    /// The `invoke_subagent` steps among the parent's next [`SCAN_STEPS`]
    /// steps after `after`, in order: each step's index, its call ID and,
    /// once it has started one, its child's conversation ID. The scan says
    /// how far it read, whatever it found, so that a long stretch of other
    /// tools is read past rather than again.
    pub fn spawns(&self, parent: &str, after: i64) -> Option<Scan> {
        let connection = self.conversation(parent)?;
        let latest: i64 = connection
            .query_row("SELECT ifnull(max(rowid), 0) FROM steps", [], |row| {
                row.get(0)
            })
            .ok()?;
        let through = latest.min(after.saturating_add(SCAN_STEPS));
        let mut statement = connection
            .prepare(
                "SELECT idx, step_payload FROM steps
                 WHERE rowid > ?1 AND rowid <= ?2 AND step_type = ?3 AND idx = rowid
                 AND step_format = 0 AND typeof(step_payload) = 'blob'
                 AND length(step_payload) <= ?4 AND instr(step_payload, ?5) > 0
                 ORDER BY rowid",
            )
            .ok()?;
        let rows = statement
            .query_map(
                params![after, through, GENERIC, MAX_STEP_BYTES, INVOKE_SUBAGENT],
                |row| Ok(spawn_row(row.get(0)?, row.get_ref(1)?.as_blob()?)),
            )
            .ok()?;
        let mut spawns = Vec::new();
        for row in rows {
            spawns.extend(row.ok()?);
        }
        Some(Scan {
            spawns,
            through,
            complete: through == latest,
        })
    }

    /// The `invoke_subagent` step `step` of the parent, read again for the
    /// child it had not yet named.
    pub fn spawn_at(&self, parent: &str, step: i64) -> Option<Spawned> {
        self.conversation(parent)?
            .query_row(
                "SELECT idx, step_payload FROM steps NOT INDEXED
                 WHERE rowid = ?1 AND idx = ?1 AND step_type = ?2 AND step_format = 0
                 AND typeof(step_payload) = 'blob' AND length(step_payload) <= ?3",
                params![step, GENERIC, MAX_STEP_BYTES],
                |row| Ok(spawn_row(row.get(0)?, row.get_ref(1)?.as_blob()?)),
            )
            .ok()
            .flatten()
    }

    /// What the child conversation `child` is doing, by its latest step and
    /// whether any step is still live.
    pub fn child(&self, child: &str) -> Option<ChildState> {
        let mut connection = self.conversation(child)?;
        // One read, so that both answers are of the same moment.
        let connection = connection.transaction().ok()?;
        let live = connection
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM steps WHERE status IN (?1, ?2, ?3, ?4, ?5))",
                LIVE,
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
                // How agy ends a run that failed, such as one its model's
                // provider refused.
                (ERROR_MESSAGE, DONE) | (_, ERROR) => Some(ToolStatus::Failed),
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

    /// When the conversation `id` last changed, as its files show. `None`
    /// while it has no database, or its files cannot be read.
    pub fn stamp(&self, id: &str) -> Option<Stamp> {
        uuid::Uuid::try_parse(id).ok()?;
        let directory = self.home.join("conversations");
        let mut stamp = Stamp::default();
        for (slot, suffix) in stamp.0.iter_mut().zip(["", "-wal"]) {
            match fs::symlink_metadata(directory.join(format!("{id}.db{suffix}"))) {
                Ok(metadata) => *slot = Some((metadata.len(), metadata.modified().ok())),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return None,
            }
        }
        stamp.0[0].is_some().then_some(stamp)
    }

    fn missing(&self, id: &str) -> bool {
        uuid::Uuid::try_parse(id).is_ok()
            && fs::symlink_metadata(self.home.join("conversations").join(format!("{id}.db")))
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
    }

    /// The child's own record of its spawn.
    fn record(&self, parent: &str, child: &str) -> Option<Spawn> {
        uuid::Uuid::try_parse(parent).ok()?;
        uuid::Uuid::try_parse(child).ok()?;
        let root = fs_safety::Root::open(&self.home.canonicalize().ok()?).ok()?;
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
    pub fn conversation(&self, id: &str) -> Option<Connection> {
        uuid::Uuid::try_parse(id).ok()?;
        let directory = self.home.canonicalize().ok()?.join("conversations");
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

/// When a step ended by its CortexStepMetadata, or was created: its fields 8
/// and 1, each a google.protobuf.Timestamp.
pub(super) fn step_time(metadata: &[u8]) -> Option<u64> {
    let time = field(metadata, 8).or_else(|| field(metadata, 1))?;
    let seconds = number(time, 1)?;
    // A whole second leaves its nanoseconds out.
    let nanoseconds = number(time, 2).unwrap_or(0);
    seconds
        .checked_mul(1000)?
        .checked_add(nanoseconds / 1_000_000)
}

/// The name an `invoke_subagent` step's payload carries.
const INVOKE_SUBAGENT: &[u8] = b"invoke_subagent";

fn spawn_row(step: i64, payload: &[u8]) -> Option<Spawned> {
    spawned(payload).map(|(call, child)| Spawned {
        step,
        call: call.to_owned(),
        child: child
            .and_then(|child| std::str::from_utf8(child).ok())
            .filter(|child| uuid::Uuid::try_parse(child).is_ok())
            .map(str::to_owned),
    })
}

/// What one read of the parent's steps found.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Scan {
    pub spawns: Vec<Spawned>,
    /// The last of the parent's steps read.
    pub through: i64,
    /// Whether it read to the parent's latest step.
    pub complete: bool,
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
