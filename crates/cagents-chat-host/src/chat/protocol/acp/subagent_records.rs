//! The links Antigravity records between an invocation and its child session.
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::{Connection, OpenFlags, config::DbConfig, params};
use serde::Deserialize;

use super::super::protobuf::{field, fields};
use crate::{agent::Provider, fs_safety, model::LaunchRecipe};

const MAX_RECORD_BYTES: u64 = 16 * 1024;
const MAX_STEP_BYTES: usize = 1024 * 1024;

pub(super) struct Records(PathBuf);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Spawn {
    conversation_id: String,
    spawn_step_index: i64,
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
        uuid::Uuid::try_parse(child).ok()?;
        let path = self.0.canonicalize().ok()?;
        let root = fs_safety::Root::open(&path).ok()?;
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
        if spawn.conversation_id != child || spawn.spawn_step_index < 0 {
            return None;
        }

        let directory = path.join("conversations");
        let database = directory.join(format!("{parent}.db"));
        if !fs::symlink_metadata(&database).ok()?.is_file() {
            return None;
        }
        // SQLite can open these even on a read-only connection. A FIFO in
        // one of these slots would block outside SQLite's busy handler.
        for suffix in ["-journal", "-wal", "-shm"] {
            match fs::symlink_metadata(directory.join(format!("{parent}.db{suffix}"))) {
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
        // Prefer the provisional row to blocking the conversation actor.
        connection.busy_timeout(Duration::ZERO).ok()?;
        // agy's steps.idx is an INTEGER PRIMARY KEY and aliases rowid.
        // Require the rowid lookup to keep incompatible schemas from
        // scanning the conversation.
        connection
            .query_row(
                "SELECT step_payload FROM steps NOT INDEXED
                 WHERE rowid = ?1 AND idx = ?1 AND step_type = 132 AND step_format = 0
                 AND typeof(step_payload) = 'blob' AND length(step_payload) <= ?2",
                params![spawn.spawn_step_index, MAX_STEP_BYTES],
                |row| {
                    let payload = row.get_ref(0)?.as_blob()?;
                    Ok(invocation_id(payload, child).map(str::to_owned))
                },
            )
            .ok()?
    }
}

fn invocation_id<'a>(step: &'a [u8], child: &str) -> Option<&'a str> {
    // CortexStep.metadata (5) → CortexStepMetadata.tool_call (4).
    let call = field(field(step, 5)?, 4)?;
    if field(call, 2)? != b"invoke_subagent" {
        return None;
    }
    let id = std::str::from_utf8(field(call, 1)?).ok()?;
    if id.is_empty() {
        return None;
    }

    // CortexStep.generic (140) → result (2) → step_render_info (3).
    let render = field(field(field(step, 140)?, 2)?, 3)?;
    let mut agent = None;
    fields(render, 9, |part| {
        // StepRenderInfo.title_parts (9) → TitlePart.agent (5) →
        // AgentRef.conversation_id (1). Only a single child can be
        // associated with one invocation row.
        fields(part, 5, |reference| {
            agent.replace(field(reference, 1)?).is_none().then_some(())
        })
    })?;
    (agent? == child.as_bytes()).then_some(id)
}
