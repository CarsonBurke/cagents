//! Durable records and transitions for hosted agent execution.

mod admission;
pub(super) mod holds;
pub(super) mod limits;
pub(super) mod sandbox;
pub(super) mod saved_conversation;
pub(super) mod widening;

pub(in crate::host) use admission::Selection;
pub(crate) use admission::{EARLIER_MESSAGES, QUEUE_FULL};
pub(super) use admission::{
    attach_to_run, awaits_slot, limit_reached, rehome_automation_agent, slot_occupancy_in,
};
pub(super) use limits::choose_mode;
pub(in crate::host) use limits::{Cause, CutRun, HeldRun, PromptAtRisk};

use super::super::{
    chat::{CodexListenerRoots, replays},
    steps,
};
use super::{
    Registry,
    native_actor_retirement::names_unknown_provider,
    records::{agent_over_stored, read_list, readable, run_over_stored},
    repository_key,
};
use crate::{
    account::{AccountId, routing::Hold},
    agent::Provider,
    agent_execution::{
        Accepted, Agent, Authority, Destination, HostedSession, Lineage, Origin, Placement,
        ProviderExit, ResultSummary, Run, STARTED_ON, State, Submit, Update, WAITS_FOR_SLOT,
    },
    model::{
        AgentId, BootId, CardKind, ChannelId, HostIncarnation, HostSessionId, HostSessionProof,
        RunId, TerminalId,
    },
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Daemon-private record of the provider turn that ended a run, stored under
/// `agent_runs.request -> '$.ended_turn'` and inside `agent_run_limits.result`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::host) struct EndedTurn {
    pub(in crate::host) instance: Uuid,
    pub(in crate::host) turn: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::host) finished_at: Option<u64>,
}

/// What an open agent goes on with, as far as it was chosen or is kept.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(in crate::host) struct AgentSettings {
    pub(in crate::host) mode: Option<String>,
    pub(in crate::host) model: Option<String>,
    pub(in crate::host) effort: Option<String>,
}

/// What is saved of a conversation that no process has.
#[derive(Default)]
pub(in crate::host) struct ConversationTraces {
    /// The chats it is shown in, and the one that had it last.
    pub(in crate::host) chats: Vec<TerminalId>,
    /// How many chats it is shown in.
    pub(in crate::host) panes: usize,
    /// What is saved of each open agent that has it.
    pub(in crate::host) agents: Vec<AgentSettings>,
    /// The helper that had it last since the computer started.
    pub(in crate::host) last: Option<crate::daemon::holder_registry::Record>,
}

/// Prefixes the key of the run that sends an agent's first prompt again after
/// its provider asked it to sign in; the first run's ID follows.
pub(in crate::host) const RESUMED_SIGN_IN_KEY: &str = "resume-sign-in:";
/// What the key of a run begins with whose Codex turn has no name. When it was
/// asked for follows, a colon, and when the service that asked for it ended,
/// both in Unix milliseconds.
pub(in crate::host) const UNNAMED_CODEX_TURN: &str = "codex-asked:";
/// What the key begins with of a run whose Codex turn its conversation can't be
/// asked for by.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const EARLIER_CODEX_KEY: &str = "codex-request:";

/// How the diagnostic begins of a run that another agent than its owner
/// stopped; that agent's session follows.
const STOPPED_BY_ANOTHER: &str = "Another agent stopped this run, from session ";

// Archived automation agents keep their records and session IDs for Run
// history. The view excludes them before any live inventory or limit is read.
const LIVE_AGENT_ROWS: &str = "SELECT rowid, id, origin, record, session_id FROM agents WHERE closed=0 AND workspace_visible=1";

pub(super) fn migrate_live_agents(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(&format!("CREATE VIEW live_agents AS {LIVE_AGENT_ROWS};"))
        .map_err(|error| error.to_string())
}

/// The exact same selection for read-only inspection of predecessor stores,
/// which cannot create the view or use a column they predate.
pub(in crate::host) fn live_agent_source(version: u32) -> std::borrow::Cow<'static, str> {
    use std::borrow::Cow;

    if version >= super::LIVE_AGENTS_SCHEMA {
        Cow::Borrowed("live_agents")
    } else if version >= super::WORKSPACE_AGENT_VISIBILITY_SCHEMA {
        Cow::Owned(format!("({LIVE_AGENT_ROWS})"))
    } else {
        Cow::Borrowed("(SELECT rowid, * FROM agents WHERE closed=0)")
    }
}

// Older daemons only recognize closed rows as history. Keep the reason for
// this close in the saved record so a new daemon can offer the Run history
// action again without admitting a live session.
pub(super) fn downgrade_workspace_agent_visibility(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "UPDATE agents SET closed=1,
             record=json_set(record,'$.closed',json('true'),'$.archived_on_downgrade',json('true'))
         WHERE closed=0 AND workspace_visible=0;
         DROP INDEX agents_in_workspace;
         ALTER TABLE agents DROP COLUMN workspace_visible;",
    )
    .map_err(|error| error.to_string())
}

pub(super) fn migrate_workspace_agent_visibility(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "ALTER TABLE agents ADD COLUMN workspace_visible INTEGER NOT NULL DEFAULT 1
             CHECK(workspace_visible IN (0,1));
         UPDATE agents SET closed=0, workspace_visible=0,
             record=json_remove(json_set(record,'$.closed',json('false')),'$.archived_on_downgrade')
         WHERE closed=1 AND CASE WHEN json_valid(record) AND json_valid(origin) THEN
             json_type(record,'$.archived_on_downgrade')='true'
             AND json_extract(record,'$.process_end')=session_id
             AND json_type(origin,'$.Automation')='object'
         END;
         UPDATE agents AS a SET workspace_visible=0
         WHERE a.id IN (SELECT agent FROM automation_auto_panes WHERE hidden=1)
           AND json_extract(a.record,'$.process_end')=a.session_id
           AND NOT EXISTS (
               SELECT 1 FROM automations d
               WHERE d.id=json_extract(a.origin,'$.Automation.id')
                 AND json_extract(d.record,'$.reuse_agent')=a.id
           );
         CREATE INDEX agents_in_workspace ON agents(workspace_visible)
         WHERE closed=0 AND workspace_visible=1;",
    )
    .map_err(|error| error.to_string())
}

pub(super) fn set_workspace_agent_visible(
    db: &Connection,
    agent: AgentId,
    visible: bool,
) -> Result<(), String> {
    db.execute(
        "UPDATE agents SET workspace_visible=?2 WHERE id=?1 AND workspace_visible<>?2",
        params![agent.to_string(), visible],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

pub(super) fn is_live_agent(db: &Connection, id: AgentId) -> Result<bool, String> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM live_agents WHERE id=?1)",
        [id.to_string()],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

pub(super) fn read_workspace_agent(db: &Connection, id: AgentId) -> Result<Option<Agent>, String> {
    let record: Option<String> = db
        .prepare_cached("SELECT record FROM live_agents WHERE id=?1")
        .and_then(|mut query| {
            query
                .query_row([id.to_string()], |row| row.get(0))
                .optional()
        })
        .map_err(|error| error.to_string())?;
    record
        .map(|record| decode_workspace_agent(db, &record))
        .transpose()
}

fn decode_workspace_agent(db: &Connection, record: &str) -> Result<Agent, String> {
    let mut agent = decode(record)?;
    super::automations::project_agent_in_workspace(db, &mut agent)?;
    Ok(agent)
}

/// The most agents an update names as holding it; it counts the rest.
const MAX_UPDATE_HOLDS: usize = 32;

pub(in crate::host) struct AgentRunUpdateRisk {
    pub session: crate::chat::Session,
    pub queued_prompts: bool,
    /// Whether a turn the update stops carries on after it, as the same run
    /// ([`continues_after_update`]), rather than ending as stopped.
    pub continues: bool,
    pub runs: Vec<RunId>,
}

/// Authorization refusals remain distinct from registry/record failures until
/// the request dispatcher assigns a protocol error code.
#[derive(Debug, thiserror::Error)]
pub(in crate::host) enum AuthorityError {
    #[error("{0}")]
    Denied(String),
    #[error("{0}")]
    Failed(String),
}

impl From<String> for AuthorityError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}
impl From<&str> for AuthorityError {
    fn from(message: &str) -> Self {
        Self::Failed(message.into())
    }
}

/// Keep SQLite availability errors distinct from errors specific to one
/// observation. Losing a valid result during a storage outage would leave
/// its run in front of the queue after the registry recovers.
#[derive(Debug, thiserror::Error)]
pub(in crate::host) enum ExecutionError {
    #[error("{0}")]
    Storage(String),
    #[error("{0}")]
    Retry(String),
    #[error("{0}")]
    Reject(String),
}

impl From<String> for ExecutionError {
    fn from(message: String) -> Self {
        Self::Retry(message)
    }
}

impl From<&str> for ExecutionError {
    fn from(message: &str) -> Self {
        Self::Retry(message.into())
    }
}

impl From<ExecutionError> for String {
    fn from(error: ExecutionError) -> Self {
        match error {
            ExecutionError::Storage(message)
            | ExecutionError::Retry(message)
            | ExecutionError::Reject(message) => message,
        }
    }
}

impl From<rusqlite::Error> for ExecutionError {
    fn from(error: rusqlite::Error) -> Self {
        use rusqlite::ErrorCode;

        let message = error.to_string();
        match error {
            rusqlite::Error::QueryReturnedNoRows
            | rusqlite::Error::InvalidColumnType(..)
            | rusqlite::Error::FromSqlConversionFailure(..) => Self::Reject(message),
            _ if matches!(
                error.sqlite_error_code(),
                Some(
                    ErrorCode::DatabaseBusy
                        | ErrorCode::DatabaseLocked
                        | ErrorCode::PermissionDenied
                        | ErrorCode::ReadOnly
                        | ErrorCode::OutOfMemory
                        | ErrorCode::SystemIoFailure
                        | ErrorCode::DiskFull
                        | ErrorCode::CannotOpen
                        | ErrorCode::DatabaseCorrupt
                        | ErrorCode::NotADatabase
                        | ErrorCode::FileLockingProtocolFailed
                        | ErrorCode::OperationInterrupted
                        | ErrorCode::SchemaChanged
                )
            ) =>
            {
                Self::Storage(message)
            }
            _ => Self::Retry(message),
        }
    }
}

/// What [`Registry::save_checkpoint_identities`] did with an abandoned
/// checkpoint's conversation IDs. Chats already holding theirs, or no longer
/// shown anywhere, are in neither list.
#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::host) struct IdentityWriteback {
    /// Chats whose agent or pane now holds the provider's ID.
    pub written: Vec<crate::model::TerminalId>,
    /// Chats an open agent or pane shows as another process without an ID,
    /// so the checkpoint's ID could not be attributed to it.
    pub unrecoverable: Vec<crate::model::TerminalId>,
    /// Chats whose agent or pane could not be read or written; the next
    /// start tries them again.
    pub failed: Vec<(crate::model::TerminalId, String)>,
}

/// What [`Registry::save_agent_pane_identities`] did with the panes that lack
/// their open agent's conversation ID.
#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::host) struct PaneIdentityWriteback {
    /// Chats whose pane now holds its agent's ID.
    pub written: Vec<crate::model::TerminalId>,
    /// Chats whose pane could not be read or written; the next start tries
    /// them again.
    pub failed: Vec<(crate::model::TerminalId, String)>,
    /// Why no candidate could be listed, when none could.
    pub unread: Option<String>,
}

/// See [`crate::chat::is_confirmed_identity_update`]; the daemon names it by
/// what it authorizes here.
pub(in crate::host) use crate::chat::is_confirmed_identity_update as confirmed_identity_update;

/// [`confirmed_identity_update`], also for a Codex chat from before a listener
/// was recorded beside the recipe naming it. The directory in that recipe is
/// this chat's alone, so the thread served there is its own. The caller has
/// matched `source` to an update's checkpoint.
pub(super) fn checkpoint_identity_update(
    source: &crate::chat::Session,
    replacement: &crate::chat::Session,
) -> bool {
    let with_listener = |session: &crate::chat::Session| {
        let mut session = session.clone();
        if let Some(socket) = session.recorded_codex_socket()
            && let Some(root) = socket.ancestors().nth(2)
            && let Some(allocator) = session.proof.clone()
        {
            session.claim_owned_codex_listener(root, &allocator);
        }
        session
    };
    confirmed_identity_update(&with_listener(source), &with_listener(replacement))
}

/// The host proves this actor state before inspecting or retiring authority.
#[derive(Clone, Copy)]
pub(in crate::host) enum ResidentRelease {
    ReadOnlyHistory,
    CompletedWriter,
}

/// A self capability is not a managed agent binding. A history reader cannot
/// prove teardown of a former writer, so only a completed writer may retire it.
fn resident_release_authority(
    db: &Connection,
    source: &HostedSession,
    kind: ResidentRelease,
) -> Result<Option<(String, String)>, String> {
    if !source.has_complete_proof() {
        return Err("Resident release requires a complete process identity".into());
    }
    let managed: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM live_agents WHERE session_id=?1)
             OR EXISTS(SELECT 1 FROM agent_launches WHERE session_id=?1)",
            [source.id().to_string()],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if managed {
        return Err(
            "The actor belongs to a managed agent; use its supported owned-agent close operation"
                .into(),
        );
    }
    let lineage: String = db
        .query_row(
            "SELECT coalesce((SELECT lineage FROM session_lineages WHERE session_id=?1), ?1)",
            [source.id().to_string()],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    let parent = Lineage(
        lineage
            .parse()
            .map_err(|_| "Stored session lineage is invalid")?,
    );
    let origin = encode(&Origin::Child { parent })?;
    let delegated: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM live_agents WHERE origin=?1)
             OR EXISTS(SELECT 1 FROM agent_runs WHERE origin=?1 AND state IN ('accepted','running','waiting'))
             OR EXISTS(SELECT 1 FROM agent_launches p JOIN live_agents a ON p.agent=a.id WHERE a.origin=?1)",
        [&origin], |row| row.get(0),
    ).map_err(|error| error.to_string())?;
    if delegated {
        return Err("The session lineage retains delegated agents or unconfirmed work; close its owned agents first".into());
    }
    let authority: Option<(String, String)> = db
        .query_row(
            "SELECT token,source FROM agent_authorities WHERE session_id=?1",
            [source.id().to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    if let Some((_, stored)) = &authority {
        if matches!(kind, ResidentRelease::ReadOnlyHistory) {
            return Err("A retained provider or managed agent authority remains; a history reader cannot prove its teardown".into());
        }
        // Provider-confirmed thread metadata can advance after startup; the
        // immutable process recipe and daemon proof still must match exactly.
        if !source.same_process(&decode::<HostedSession>(stored)?) {
            return Err("The registered provider authority belongs to a different process; its successor was preserved".into());
        }
    }
    Ok(authority)
}

pub(super) fn migrate(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    // Version zero is the existing unversioned project/channel registry.
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS agents (
             id TEXT PRIMARY KEY,
             origin TEXT NOT NULL,
             record TEXT NOT NULL,
             session_id TEXT UNIQUE,
             closed INTEGER NOT NULL CHECK(closed IN (0, 1))
         ) STRICT;
         CREATE INDEX IF NOT EXISTS agents_by_origin ON agents(origin, closed);
         CREATE TABLE IF NOT EXISTS agent_runs (
             id TEXT PRIMARY KEY,
             agent TEXT NOT NULL REFERENCES agents(id),
             origin TEXT NOT NULL,
             idempotency_key TEXT NOT NULL,
             request TEXT NOT NULL,
             state TEXT NOT NULL,
             revision INTEGER NOT NULL,
             record TEXT NOT NULL,
             UNIQUE(origin, idempotency_key)
         ) STRICT;
         CREATE INDEX IF NOT EXISTS agent_runs_by_agent ON agent_runs(agent);
         CREATE INDEX IF NOT EXISTS agent_runs_by_state ON agent_runs(state, origin);
         CREATE TABLE IF NOT EXISTS agent_dispatches (
             run TEXT PRIMARY KEY REFERENCES agent_runs(id),
             claimed_at INTEGER NOT NULL
         ) STRICT;
         CREATE TABLE IF NOT EXISTS agent_launches (
             agent TEXT PRIMARY KEY REFERENCES agents(id),
             session_id TEXT NOT NULL UNIQUE,
             source TEXT NOT NULL
         ) STRICT;
         CREATE TABLE IF NOT EXISTS agent_authorities (
             token TEXT PRIMARY KEY,
             session_id TEXT NOT NULL UNIQUE,
             source TEXT NOT NULL
         ) STRICT;
         CREATE TABLE IF NOT EXISTS agent_policies (
             agent TEXT PRIMARY KEY REFERENCES agents(id),
             directory TEXT,
             interactive INTEGER NOT NULL DEFAULT 0 CHECK(interactive IN (0, 1)),
             interactive_run TEXT
         ) STRICT;",
    )
    .map_err(|error| error.to_string())
}

// The JSON projection follows each exact agent binding, including bindings
// written before the index existed. The blob range accepts opaque ACP IDs as
// well as UUIDs, and SQLite's lower() uses the same ASCII fold as the resolver.
const CONSOLE_PROVIDER_ID: &str = "CAST(lower(json_extract(
    CASE WHEN json_valid(record) THEN record END, '$.session.Chat.launch.session_id')) AS BLOB)";
const OPEN_BOUND_CONSOLE: &str = "agents.closed = 0 AND agents.session_id IS NOT NULL AND
    json_type(CASE WHEN json_valid(record) THEN record END, '$.console') = 'object'";

pub(super) fn migrate_console_provider_aliases(
    tx: &rusqlite::Transaction<'_>,
) -> Result<(), String> {
    tx.execute_batch(&format!(
        "CREATE INDEX agent_consoles_by_provider_id ON agents({CONSOLE_PROVIDER_ID}, session_id)
         WHERE {OPEN_BOUND_CONSOLE};"
    ))
    .map_err(|error| error.to_string())
}

/// Legacy records omit the name, so SQLite's NULL uniqueness semantics allow
/// them all. The index also fences writes outside the acceptance helper.
pub(super) fn migrate_names(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS agents_by_name
        ON agents(origin, json_extract(record, '$.name')) WHERE closed = 0;",
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

pub(super) fn migrate_courier_runs(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    // Returned receipts belong to the message even if the agent's origin
    // changed. The general run idempotency index begins with origin.
    let message_run_key = crate::agent_execution::MESSAGE_RUN_KEY;
    tx.execute_batch(&format!(
        "CREATE INDEX agent_runs_by_message ON agent_runs(idempotency_key)
         WHERE idempotency_key GLOB '{message_run_key}*';
         CREATE INDEX agent_runs_unfinished_by_agent ON agent_runs(agent)
         WHERE state IN ('accepted', 'running', 'waiting');"
    ))
    .map_err(|error| error.to_string())
}

pub(super) fn migrate_agent_continuations(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "CREATE TABLE agent_run_continuations (
             interrupted TEXT PRIMARY KEY REFERENCES agent_runs(id),
             continuation TEXT NOT NULL UNIQUE REFERENCES agent_runs(id)
         ) STRICT;
         INSERT INTO agent_run_continuations(interrupted, continuation)
         SELECT json_extract(request, '$.acknowledged_interruption'), id FROM agent_runs
         WHERE json_type(request, '$.acknowledged_interruption') = 'text';",
    )
    .map_err(|error| error.to_string())
}

/// Older daemons ignore unknown request fields. Keep the relationship
/// there until an upgraded daemon can read the continuation table again.
pub(super) fn downgrade_agent_continuations(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "UPDATE agent_runs
         SET request = json_set(request, '$.acknowledged_interruption', c.interrupted)
         FROM agent_run_continuations c WHERE agent_runs.id = c.continuation;
         DROP TABLE agent_run_continuations;",
    )
    .map_err(|error| error.to_string())
}

/// Runs whose outcome a confirmed update knowingly gives up, each recorded
/// before the update acts: one it stops (`stopped`), recorded before it asks
/// the provider to stop the turn, or one whose turn it carries to the next
/// daemon without a way to record how it ends, recorded before the source
/// prepares. An unfinished run with a mark ended because of the update, not
/// for a reason nobody can explain, so whichever daemon serves next settles
/// it without anyone having to acknowledge it, and the prompts queued behind
/// it go on in order. The mark ends with its run.
pub(super) fn migrate_update_suspensions(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "CREATE TABLE agent_run_update_suspensions (
             run TEXT PRIMARY KEY REFERENCES agent_runs(id),
             marked_ms INTEGER NOT NULL,
             stopped INTEGER NOT NULL CHECK(stopped IN (0, 1))
         ) STRICT;
         CREATE TRIGGER agent_run_update_suspension_ends AFTER UPDATE OF state ON agent_runs
         WHEN NEW.state NOT IN ('accepted', 'running', 'waiting')
         BEGIN DELETE FROM agent_run_update_suspensions WHERE run = NEW.id; END;",
    )
    .map_err(|error| error.to_string())
}

/// An older daemon has no marks: it settles a run an update stopped as one
/// interrupted without proof of its outcome, which asks for acknowledgment.
pub(super) fn downgrade_update_suspensions(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "DROP TRIGGER agent_run_update_suspension_ends;
         DROP TABLE agent_run_update_suspensions;",
    )
    .map_err(|error| error.to_string())
}

/// What a run an update stopped says once it has ended.
pub(crate) const STOPPED_FOR_UPDATE: &str =
    "Stopped by a cagents update. Prompts queued behind it are sent after the update, in order";
/// The same, when nothing that follows is the update's to promise: its owner
/// interrupted it too, or the agent closed.
pub(crate) const STOPPED_FOR_UPDATE_BRIEF: &str = "Stopped by a cagents update";
/// The same, when the daemon stopped before the provider reported the end of
/// the turn, so nothing confirms how far it got.
pub(crate) const STOPPED_FOR_UPDATE_UNCONFIRMED: &str = "Stopped by a cagents update before its provider confirmed the end of the turn, so its effects may be incomplete. Prompts queued behind it are sent after the update, in order";
/// What a run whose turn went on through an update says: the turn may have
/// finished, but nothing recorded how.
pub(crate) const CARRIED_THROUGH_UPDATE: &str = "Its turn went on through a cagents update, which could not record how it ended; the conversation shows its result. Prompts queued behind it are sent after the update, in order";
/// What a run an update stopped says when its conversation could not take
/// it up again, followed by why.
pub(crate) const NOT_CONTINUED_AFTER_UPDATE: &str =
    "Stopped by a cagents update, which could not continue it";
/// What a run says that was cut off because the daemon stopped.
const STOPPED_WITH_DAEMON: &str = "The background service was stopped before this finished";
/// The rest of [`NOT_CONTINUED_AFTER_UPDATE`], after the reason.
const QUEUE_GOES_ON: &str = "Prompts queued behind it are sent after the update, in order";

/// Runs that go on with the turn a confirmed update stopped: each was taken
/// back into its agent's queue, at its head, so whichever daemon serves next
/// asks its conversation to carry on rather than sending its prompt again.
/// Beside them, the runs whose owner interrupted them as the update stopped
/// them, or as they waited to carry on, so they stay stopped (`forgone`).
/// Each row ends with its run.
pub(super) fn migrate_update_resumptions(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "CREATE TABLE agent_run_update_resumptions (
             run TEXT PRIMARY KEY REFERENCES agent_runs(id)
         ) STRICT;
         CREATE TRIGGER agent_run_update_resumption_ends AFTER UPDATE OF state ON agent_runs
         WHEN NEW.state NOT IN ('accepted', 'running', 'waiting')
         BEGIN DELETE FROM agent_run_update_resumptions WHERE run = NEW.id; END;
         CREATE TABLE agent_run_update_forgone (
             run TEXT PRIMARY KEY REFERENCES agent_runs(id)
         ) STRICT;
         CREATE TRIGGER agent_run_update_forgone_ends AFTER UPDATE OF state ON agent_runs
         WHEN NEW.state NOT IN ('accepted', 'running', 'waiting')
         BEGIN DELETE FROM agent_run_update_forgone WHERE run = NEW.id; END;",
    )
    .map_err(|error| error.to_string())
}

/// An older daemon would send a run waiting to carry on its prompt again, so
/// each still waiting ends as the update stopped it. One already carrying on
/// is an ordinary run under way there.
pub(super) fn downgrade_update_resumptions(tx: &Transaction<'_>) -> Result<(), String> {
    let now_ms = crate::chat::now_ms().unwrap_or(0);
    let ended = tx
        .execute(
            "UPDATE agent_runs SET state = 'cancelled', revision = revision + 1,
                 record = json_set(record,
                     '$.state', 'Cancelled',
                     '$.revision', revision + 1,
                     '$.finished_ms', ?1,
                     '$.result.text', '',
                     '$.result.truncated', json('false'),
                     '$.result.diagnostic', ?2)
             WHERE state = 'accepted'
               AND id IN (SELECT run FROM agent_run_update_resumptions)",
            params![now_ms, STOPPED_FOR_UPDATE],
        )
        .map_err(|error| error.to_string())?;
    if ended > 0 {
        tx.execute(
            "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
            [],
        )
        .map_err(|error| error.to_string())?;
    }
    tx.execute_batch(
        "DROP TRIGGER agent_run_update_forgone_ends;
         DROP TABLE agent_run_update_forgone;
         DROP TRIGGER agent_run_update_resumption_ends;
         DROP TABLE agent_run_update_resumptions;",
    )
    .map_err(|error| error.to_string())
}

/// An accepted run `r` waiting, unsent, to carry on the turn an update
/// stopped. It is queued, but its provider already had its prompt: it is
/// neither a prompt nor a message waiting to be sent.
const AWAITS_CONTINUATION: &str = "r.state = 'accepted'
    AND EXISTS(SELECT 1 FROM agent_run_update_resumptions u WHERE u.run = r.id)
    AND NOT EXISTS(SELECT 1 FROM agent_dispatches d WHERE d.run = r.id)";

/// Whether `run` waits, unsent, to carry on the turn an update stopped.
fn awaits_continuation(db: &Connection, run: RunId) -> Result<bool, ExecutionError> {
    Ok(db.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM agent_runs r WHERE r.id = ?1 AND {AWAITS_CONTINUATION})"
        ),
        [run.to_string()],
        |row| row.get(0),
    )?)
}

/// Whether `run` waits to go on in another turn than the one an update or a
/// usage limit stopped, or in its first where that one was refused. What its
/// provider still says is about the turn before.
pub(super) fn waits_to_go_on(db: &Connection, run: RunId) -> Result<bool, ExecutionError> {
    Ok(awaits_continuation(db, run)? || limits::is_held(db, run)?)
}

/// Whether someone stopped `run` before an update stopped its turn too, as the
/// update did, or as it waited to carry that turn on, so that turn stays
/// stopped.
fn continuation_forgone(db: &Connection, run: RunId) -> Result<bool, ExecutionError> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_run_update_forgone WHERE run = ?1)",
        [run.to_string()],
        |row| row.get(0),
    )?)
}

/// Keeps a stop someone asked of `run` as an update is about to mark it as
/// stopped by the update, so that the run doesn't go on after it.
///
/// One that already has the mark is left alone: a daemon before this one
/// recorded the update's own stop as though someone had asked for it.
fn keep_stop_over_update(db: &Connection, run: RunId) -> rusqlite::Result<()> {
    db.execute(
        "INSERT OR IGNORE INTO agent_run_update_forgone(run)
         SELECT id FROM agent_runs r
         WHERE id = ?1
           AND (r.state IN ('running', 'waiting')
                OR (r.state = 'accepted'
                    AND EXISTS(SELECT 1 FROM agent_dispatches d
                               WHERE d.run = r.id)))
           AND stop_asked = 1
           AND NOT EXISTS(SELECT 1 FROM agent_run_update_suspensions s
                          WHERE s.run = r.id AND s.stopped = 1)",
        [run.to_string()],
    )
    .map(drop)
}

/// Whether `run` waits to carry on the turn an update stopped, or is doing so.
fn resumes_after_update(db: &Connection, run: RunId) -> Result<bool, ExecutionError> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_run_update_resumptions WHERE run = ?1)",
        [run.to_string()],
        |row| row.get(0),
    )?)
}

/// Whether `run`, whose turn a confirmed update stopped, goes on with it once
/// the update ends, rather than ending as stopped. Its provider must have
/// taken its prompt, so the conversation holds the work to carry on, and its
/// agent must be an open one the daemon starts work for: an automation's
/// runs are its scheduler's, and a person who took an agent over decides
/// for themselves what it does next. Whether its conversation can be
/// reopened is for the daemon that starts it to find out; if it cannot, the
/// run ends as stopped then.
fn continues_after_update(db: &Connection, run: &Run) -> Result<bool, ExecutionError> {
    if run.provider_key.is_none()
        || update_suspension(db, run.id)? != Some(UpdateSuspension::Stopped)
        || continuation_forgone(db, run.id)?
    {
        return Ok(false);
    }
    let agent = read_agent(db, run.agent)?;
    if agent.closed
        || matches!(agent.origin, Origin::Automation { .. })
        || !matches!(agent.session, Some(HostedSession::Chat(_)))
    {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM agent_policies WHERE agent = ?1 AND interactive = 1)",
        [agent.id.to_string()],
        |row| row.get(0),
    )?)
}

/// How `run` ends whose provider's process failed under it: as whatever had
/// set out to stop it, where something had. The turn an update stopped goes on
/// after the update however its process ended.
fn state_after_exit(db: &Connection, run: RunId) -> Result<State, ExecutionError> {
    Ok(
        if update_suspension(db, run)? == Some(UpdateSuspension::Stopped) {
            State::Interrupted
        } else if limits::stop_asked(db, run)? {
            State::Cancelled
        } else {
            State::Failed
        },
    )
}

/// Takes `run`, whose turn a confirmed update stopped, back into its agent's
/// queue under the same ID, ahead of everything queued behind it, to carry
/// on with that turn once the update ends. It keeps its start and provider
/// key, as the provider had its prompt. What it reported of the stopped turn,
/// `result`, joins what carrying on produces once the run ends. The update's
/// mark ends here, so a daemon lost while the run carries on leaves it as any
/// run under way.
fn take_back_for_continuation_in(
    tx: &Transaction<'_>,
    run: Run,
    result: ResultSummary,
) -> Result<Run, ExecutionError> {
    limits::keep_over_update(tx, &run, result)?;
    take_back_in(tx, run, true)
}

/// Whether `run`, which an update stopped after a dispatcher claimed it but
/// before its provider started it, goes back to its agent's queue unsent
/// once its daemon was lost. Its agent's queue must still be the courier's
/// to start: not a closed agent's, nor an automation's, whose scheduler
/// recovers its own runs.
fn requeues_unstarted(tx: &Transaction<'_>, run: &Run) -> Result<bool, ExecutionError> {
    let agent = read_agent(tx, run.agent)?;
    Ok(!agent.closed && !matches!(agent.origin, Origin::Automation { .. }))
}

/// Host-private claim sidecar stored under `agent_runs.request -> '$.pre_launch_claim'`.
/// Tracks whether a claimed dispatch has crossed the irreversible provider spawn
/// or prompt-send boundaries so a restarted daemon can recover provably unsent
/// work without ever double-starting or double-sending.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::host) struct PreLaunchClaim {
    pub(in crate::host) claim_id: Uuid,
    pub(in crate::host) host_session_id: HostSessionId,
    pub(in crate::host) host_incarnation: HostIncarnation,
    pub(in crate::host) boot_id: BootId,
    pub(in crate::host) revision: u64,
    pub(in crate::host) stage: ClaimStage,
    #[serde(default)]
    pub(in crate::host) session_id: Option<TerminalId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::host) actor_instance: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::host) once_name: Option<String>,
}

/// Host-private sidecar stored under `agent_runs.request -> '$.retained_send_attempt'`
/// when a prior daemon's [`ClaimStage::SendingRetained`] claim is retracted to
/// `UNSENT`. Re-dispatch reuses the exact same `once_name` only on that exact
/// surviving `takes_once` helper `actor_instance`; if that helper died or
/// changed, re-dispatch fails closed to `State::Interrupted`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::host) struct RetainedSendAttempt {
    pub(in crate::host) actor_instance: Uuid,
    pub(in crate::host) once_name: String,
}

impl PreLaunchClaim {
    pub(in crate::host) fn has_valid_proof(&self) -> bool {
        !self.host_session_id.as_str().is_empty()
            && !self.host_incarnation.as_str().is_empty()
            && !self.boot_id.as_str().is_empty()
    }

    pub(in crate::host) fn matches_proof(&self, proof: &HostSessionProof) -> bool {
        self.host_session_id == proof.host_session_id
            && self.host_incarnation == proof.host_incarnation
            && self.boot_id == proof.boot_id
    }

    pub(in crate::host) fn proof(&self) -> HostSessionProof {
        HostSessionProof {
            host_session_id: self.host_session_id.clone(),
            boot_id: self.boot_id.clone(),
            host_incarnation: self.host_incarnation.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::host) enum ClaimStage {
    PreLaunch,
    Spawning,
    PreSend,
    SendingRetained,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::host) enum ClaimCas {
    Applied,
    Superseded,
}

/// What a surviving `takes_once` retained helper reported for a prior daemon's
/// [`ClaimStage::SendingRetained`] claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::host) enum RetainedSendVerdict {
    Untaken,
    Taken,
    Pending,
}

/// A prior-incarnation, same-boot [`ClaimStage::SendingRetained`] run whose
/// surviving helper must be queried before deciding whether to keep, defer, or
/// retract the dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host) struct PendingRetainedSend {
    pub(in crate::host) run: RunId,
    pub(in crate::host) claim: PreLaunchClaim,
    pub(in crate::host) session: TerminalId,
    pub(in crate::host) actor_instance: Uuid,
    pub(in crate::host) once_name: String,
}

/// Removes the launch that `claim` reserved for `agent` in an earlier daemon,
/// given as its row's ID and source, where nothing of it still lives: no live
/// or unproved helper on disk or on its way back, and no ownership of one
/// except pending rows whose uninstalled helpers were proved gone. Returns
/// whether it did; otherwise nothing has changed.
fn forget_unstarted_launch(
    tx: &Transaction<'_>,
    agent: AgentId,
    (launch_sid_raw, launch_source_raw): (&str, &str),
    claim: &PreLaunchClaim,
    retained: &Retained,
) -> Result<bool, String> {
    let launch_sid: TerminalId = launch_sid_raw
        .parse()
        .map_err(|_| "Invalid stored launch session ID".to_string())?;
    if !retained.holder_scan_ok
        || claim.session_id != Some(launch_sid)
        || retained.occupied_sessions.contains(&launch_sid)
        || retained.returning.contains(&launch_sid)
    {
        return Ok(false);
    }
    let launch_source: HostedSession = decode(launch_source_raw)?;
    if launch_source.id() != launch_sid || launch_source.proof().as_ref() != Some(&claim.proof()) {
        return Ok(false);
    }
    let ownership_rows: Vec<(String, Option<String>, String, bool)> = tx
        .prepare(
            "SELECT o.actor, o.allocation, o.ownership,
                    EXISTS(SELECT 1 FROM native_actor_cursors c WHERE c.actor = o.actor)
                    OR EXISTS(SELECT 1 FROM native_actor_retirements r WHERE r.actor = o.actor)
                    OR EXISTS(SELECT 1 FROM console_relaunches l WHERE l.actor = o.actor)
             FROM native_actor_ownerships o
             WHERE o.allocation = ?1 OR o.allocation IS NULL",
        )
        .map_err(|error| error.to_string())?
        .query_map([launch_sid.to_string()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, bool>(3)?,
            ))
        })
        .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
        .map_err(|error| error.to_string())?;
    let mut forgotten_actors = Vec::with_capacity(ownership_rows.len());
    for (actor_raw, allocation, ownership_raw, has_durable_history) in ownership_rows {
        if allocation.is_none() || has_durable_history {
            return Ok(false);
        }
        let Ok(owned) = decode::<super::NativeActorOwnership>(&ownership_raw) else {
            return Ok(false);
        };
        if !owned.is_pending()
            || owned.actor().to_string() != actor_raw
            || owned.source().id != launch_sid
            || owned.source().proof.as_ref() != Some(&claim.proof())
            || !retained.abandoned_pending_actors.contains(&owned.actor())
        {
            return Ok(false);
        }
        forgotten_actors.push(actor_raw);
    }
    // Check authority BEFORE mutating: retire only an authority row carrying
    // the dead daemon's exact prior proof (preserving `session_lineages`), and
    // fail closed if a foreign authority occupies this ID.
    let authority: Option<String> = tx
        .query_row(
            "SELECT source FROM agent_authorities WHERE session_id = ?1",
            [launch_sid.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    if let Some(authority_raw) = &authority {
        let authority_source: HostedSession = decode(authority_raw)?;
        if authority_source.proof().as_ref() != Some(&claim.proof()) {
            return Ok(false);
        }
    }
    for actor_raw in &forgotten_actors {
        let removed = tx
            .execute(
                "DELETE FROM native_actor_ownerships WHERE actor = ?1
                 AND NOT EXISTS(SELECT 1 FROM native_actor_cursors WHERE actor = ?1)
                 AND NOT EXISTS(SELECT 1 FROM native_actor_retirements WHERE actor = ?1)
                 AND NOT EXISTS(SELECT 1 FROM console_relaunches WHERE actor = ?1)",
                [actor_raw],
            )
            .map_err(|error| error.to_string())?;
        if removed != 1 {
            return Err("A durable outcome still needs its exact actor census entry".into());
        }
    }
    tx.execute(
        "DELETE FROM agent_launches WHERE agent = ?1 AND session_id = ?2",
        params![agent.to_string(), launch_sid.to_string()],
    )
    .map_err(|error| error.to_string())?;
    if let Some(authority_raw) = authority {
        tx.execute(
            "DELETE FROM agent_authorities WHERE session_id = ?1 AND source = ?2",
            params![launch_sid.to_string(), authority_raw],
        )
        .map_err(|error| error.to_string())?;
    }
    Ok(true)
}

/// Takes `run` back into its agent's queue under the same ID, in its place,
/// either to carry on the turn an update stopped or, as an ordinary unsent
/// run, to be sent as though no dispatcher had claimed it.
fn take_back_in(tx: &Transaction<'_>, mut run: Run, carry_on: bool) -> Result<Run, ExecutionError> {
    run.state = State::Accepted;
    run.finished_ms = None;
    run.result = ResultSummary {
        // Which account it starts on was settled for good.
        diagnostic: started_on(&mut run),
        ..Default::default()
    };
    run.revision = run
        .revision
        .checked_add(1)
        .ok_or("Agent run revision exhausted")?;
    let id = run.id.to_string();
    tx.execute(
        "UPDATE agent_runs SET state = 'accepted', revision = ?2, record = ?3, stop_asked = 0,
             request = CASE WHEN json_valid(request)
                       THEN json_remove(request, '$.pre_launch_claim', '$.retained_send_attempt')
                       ELSE request END
         WHERE id = ?1",
        params![id, run.revision, run_over_stored(tx, &run)?],
    )?;
    let resumption =
        carry_on.then_some("INSERT OR IGNORE INTO agent_run_update_resumptions(run) VALUES (?1)");
    for statement in [
        "DELETE FROM agent_dispatches WHERE run = ?1",
        "DELETE FROM agent_run_update_suspensions WHERE run = ?1",
    ]
    .into_iter()
    .chain(resumption)
    {
        tx.execute(statement, [&id])?;
    }
    tx.execute(
        "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
        [],
    )?;
    Ok(run)
}

/// Takes from `run` what says which account its agent started on.
fn started_on(run: &mut Run) -> Option<String> {
    run.result
        .diagnostic
        .take_if(|said| said.starts_with(STARTED_ON))
}

/// Retracts a provably untaken [`ClaimStage::SendingRetained`] run back to
/// `UNSENT` while recording `attempt` under `$.retained_send_attempt` so the
/// next dispatch reuses the exact same `Once` name only on that exact
/// surviving helper instance.
fn take_back_for_retained_retry_in(
    tx: &Transaction<'_>,
    run: Run,
    attempt: &RetainedSendAttempt,
) -> Result<Run, ExecutionError> {
    let run = take_back_in(tx, run, false)?;
    tx.execute(
        "UPDATE agent_runs
         SET request = CASE WHEN json_valid(request)
                       THEN json_set(request, '$.retained_send_attempt', json(?2))
                       ELSE request END
         WHERE id = ?1",
        params![run.id.to_string(), encode(attempt)?],
    )?;
    Ok(run)
}

/// How a confirmed update gave up `run`'s outcome, if it did.
fn update_suspension(
    db: &Connection,
    run: RunId,
) -> Result<Option<UpdateSuspension>, ExecutionError> {
    db.query_row(
        "SELECT stopped FROM agent_run_update_suspensions WHERE run = ?1",
        [run.to_string()],
        |row| row.get::<_, bool>(0),
    )
    .optional()
    .map(|stopped| {
        stopped.map(|stopped| {
            if stopped {
                UpdateSuspension::Stopped
            } else {
                UpdateSuspension::Carried
            }
        })
    })
    .map_err(Into::into)
}

/// What giving up an update's carrying on of an agent's stopped turn did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::host) struct Forgone {
    /// A run waiting to carry on such a turn ended.
    pub ended: bool,
    /// A run of the agent stays stopped as the update stops its turn, or a
    /// dispatcher that claimed one to carry on sends nothing: either way an
    /// interrupt has nothing more to stop of it.
    pub stopping: bool,
}

impl Forgone {
    /// Whether there was a turn of the update's to give up.
    pub(in crate::host) fn any(self) -> bool {
        self.ended || self.stopping
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::host) enum UpdateSuspension {
    /// The update stopped the run's turn, or its process.
    Stopped,
    /// The turn went on through the update with no way to record its end.
    Carried,
}

impl UpdateSuspension {
    /// Why the run ended, once a daemon settles it without its outcome.
    fn unconfirmed(self) -> &'static str {
        match self {
            Self::Stopped => STOPPED_FOR_UPDATE_UNCONFIRMED,
            Self::Carried => CARRIED_THROUGH_UPDATE,
        }
    }
}

impl Registry {
    /// Records, before a confirmed update stops it, that the update stops
    /// the run `agent` has under way, and returns that run. `None` when the
    /// agent has no run under way: its earliest unfinished run, if any, is
    /// still queued unsent and waits for the update like the rest.
    pub(in crate::host) fn mark_update_suspension(
        &mut self,
        agent: AgentId,
        now_ms: u64,
    ) -> Result<Option<RunId>, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let Some(run) = active_run(&tx, agent)? else {
            return Ok(None);
        };
        if run_is_unsent(&tx, run)? {
            return Ok(None);
        }
        keep_stop_over_update(&tx, run).map_err(|error| error.to_string())?;
        tx.execute(
            "INSERT INTO agent_run_update_suspensions(run, marked_ms, stopped) VALUES (?1, ?2, 1)
             ON CONFLICT(run) DO UPDATE SET stopped = 1",
            params![run.to_string(), now_ms],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(Some(run))
    }

    /// Has the run under way in `chat` go on, although an update killed the
    /// service its provider ended with, and its agent keep the permission
    /// `mode` it had there.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(in crate::host) fn continue_ended_agent(
        &mut self,
        chat: crate::model::TerminalId,
        mode: Option<&str>,
        now_ms: u64,
    ) -> Result<(), String> {
        let Some(agent) = self.agent_for_session(chat)? else {
            return Ok(());
        };
        let Some(run) = self.mark_update_suspension(agent.id, now_ms)? else {
            return Ok(());
        };
        let Some(mode) = mode else {
            return Ok(());
        };
        self.choose_agent_mode(agent.id, Some(mode))
            .or_else(|error| {
                self.clear_update_suspension(run)?;
                Err(error)
            })
    }

    /// Has the run under way in `chat` go on, although an update killed the
    /// service that asked for it: its Codex process outlived that, and nobody
    /// was seen asking it to stop. That service kept neither this nor a name for
    /// the turn that Codex saves too, so the turn is known by when it was asked
    /// for and when that service ended. Its agent keeps the permission `mode` it
    /// had.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(in crate::host) fn follow_codex_that_stayed(
        &mut self,
        chat: crate::model::TerminalId,
        mode: Option<&str>,
        service_ended_ms: u64,
    ) -> Result<(), String> {
        let Some(agent) = self.agent_for_session(chat)? else {
            return Ok(());
        };
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let Some(run) = active_run(&tx, agent.id)? else {
            return Ok(());
        };
        let mut run = read_agent_run(&tx, run)?;
        if !matches!(run.state, State::Running | State::Waiting)
            || !run
                .provider_key
                .as_ref()
                .is_some_and(|key| key.starts_with(EARLIER_CODEX_KEY))
        {
            return Ok(());
        }
        let Some(asked_ms) = run.started_ms else {
            return Ok(());
        };
        run.provider_key = Some(format!("{UNNAMED_CODEX_TURN}{asked_ms}:{service_ended_ms}"));
        run.revision = run
            .revision
            .checked_add(1)
            .ok_or("Agent run revision exhausted")?;
        tx.execute(
            "UPDATE agent_runs SET revision = ?2, record = ?3 WHERE id = ?1",
            params![
                run.id.to_string(),
                run.revision,
                run_over_stored(&tx, &run)?
            ],
        )
        .map_err(|error| error.to_string())?;
        limits::nobody_asked_to_stop(&tx, run.id)?;
        if mode.is_some() {
            limits::choose_mode(&tx, agent.id, mode)?;
        }
        tx.commit().map_err(|error| error.to_string())
    }

    /// Saves what a provider called the conversation that `ended` with a service
    /// which may have kept the name to itself. Neither its agent nor its pane
    /// can be opened again without it. False where the agent has one, or a
    /// helper that saves it.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(in crate::host) fn name_ended_conversation(
        &mut self,
        ended: &crate::update::EndedName,
    ) -> Result<bool, String> {
        let Some(agent) = self.agent_for_session(ended.chat)? else {
            return Ok(false);
        };
        let Some(HostedSession::Chat(unnamed)) = agent.session.filter(|_| !agent.closed) else {
            return Ok(false);
        };
        if unnamed.launch.provider != ended.provider
            || unnamed.launch.session_id.is_some()
            || unnamed.native_continuity.retains_provider()
        {
            return Ok(false);
        }
        let mut named = unnamed.clone();
        named.launch.session_id = Some(ended.conversation.clone());
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let is_named = Self::adopt_authenticated_agent_session_in(
            &tx,
            &[HostedSession::Chat(unnamed.clone())],
            &HostedSession::Chat(named.clone()),
            None,
        )?;
        super::views::switch_agent_pane(
            &tx,
            agent.id,
            |shown| {
                matches!(shown, CardKind::Chat(shown)
                    if shown.launch.session_id != named.launch.session_id
                        && crate::agent_execution::same_chat_process(shown, &unnamed))
            },
            CardKind::Chat(named.clone()),
        )?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(is_named)
    }

    /// Withdraws [`Self::mark_update_suspension`]'s mark when the provider
    /// refused to stop the run's turn, which goes on as before. A stop someone
    /// asked of the run stays on record with the run itself.
    pub(in crate::host) fn clear_update_suspension(&mut self, run: RunId) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        for statement in [
            "DELETE FROM agent_run_update_suspensions WHERE run = ?1",
            "DELETE FROM agent_run_update_forgone
             WHERE run = ?1 AND run IN (SELECT id FROM agent_runs WHERE stop_asked = 1)",
        ] {
            tx.execute(statement, [run.to_string()])
                .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(|error| error.to_string())
    }

    /// Gives up, as `agent`'s owner interrupts it, the update's carrying on
    /// of a turn it stopped: a turn the update is stopping stays stopped,
    /// still settled as the update's, and a run waiting to carry on one ends
    /// as the update stopped it. One a dispatcher already claimed stops that
    /// dispatcher before it sends anything. A turn the update carries goes
    /// on regardless.
    pub(in crate::host) fn forgo_update_continuations(
        &mut self,
        agent: AgentId,
        now_ms: u64,
    ) -> Result<Forgone, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        tx.execute(
            "INSERT OR IGNORE INTO agent_run_update_forgone(run)
             SELECT id FROM agent_runs r
             WHERE agent = ?1 AND state IN ('accepted', 'running', 'waiting')
               AND (EXISTS(SELECT 1 FROM agent_run_update_suspensions s
                           WHERE s.run = r.id AND s.stopped = 1)
                    OR (state = 'accepted' AND EXISTS(
                           SELECT 1 FROM agent_run_update_resumptions u WHERE u.run = r.id)))",
            [agent.to_string()],
        )
        .map_err(|error| error.to_string())?;
        let waiting = tx
            .prepare(&format!(
                "SELECT r.record FROM agent_runs r WHERE r.agent = ?1 AND {AWAITS_CONTINUATION}"
            ))
            .map_err(|error| error.to_string())?
            .query_map([agent.to_string()], |row| row.get::<_, String>(0))
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|error| error.to_string())?;
        let ended = !waiting.is_empty();
        for record in waiting {
            let run: Run = decode(&record)?;
            advance_agent_run_in(
                &tx,
                run.id,
                run.revision,
                Update::Finished {
                    state: State::Cancelled,
                    result: ResultSummary::default(),
                },
                now_ms,
                Settler::Daemon,
                None,
            )?;
        }
        let stopping = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_run_update_forgone f
                     JOIN agent_runs r ON r.id = f.run WHERE r.agent = ?1)",
                [agent.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(Forgone { ended, stopping })
    }

    /// Whether `run`'s owner gave up carrying on the turn an update stopped,
    /// so a dispatcher that claimed it to carry on sends nothing.
    pub(in crate::host) fn agent_run_continuation_forgone(
        &self,
        run: RunId,
    ) -> Result<bool, String> {
        continuation_forgone(&self.db, run).map_err(Into::into)
    }

    /// Whether `run` carries on the turn a confirmed update stopped, so its
    /// dispatch asks the conversation to go on rather than sending its
    /// prompt again.
    pub(in crate::host) fn agent_run_resumes_after_update(
        &self,
        run: RunId,
    ) -> Result<bool, String> {
        resumes_after_update(&self.db, run).map_err(Into::into)
    }

    /// Records, before the source prepares, how a confirmed update gives up
    /// each of these runs' outcomes: it carries the turn to the next daemon
    /// with no way to record how it ends, or stops the turn's process.
    /// Runs that already ended, or that the update already stopped, are left
    /// as they are. Returns the runs it marked.
    pub(in crate::host) fn mark_update_carried_runs(
        &mut self,
        runs: &[(RunId, UpdateSuspension)],
        now_ms: u64,
    ) -> Result<Vec<RunId>, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut marked = Vec::new();
        for (run, suspension) in runs {
            if *suspension == UpdateSuspension::Stopped {
                keep_stop_over_update(&tx, *run).map_err(|error| error.to_string())?;
            }
            let inserted = tx
                .execute(
                    "INSERT OR IGNORE INTO agent_run_update_suspensions(run, marked_ms, stopped)
                     SELECT id, ?2, ?3 FROM agent_runs WHERE id = ?1 AND state IN ('running', 'waiting')",
                    params![
                        run.to_string(),
                        now_ms,
                        *suspension == UpdateSuspension::Stopped
                    ],
                )
                .map_err(|error| error.to_string())?;
            if inserted == 1 {
                marked.push(*run);
            }
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(marked)
    }

    /// Withdraws the marks [`Self::mark_update_carried_runs`] made, when the
    /// source refused to prepare and goes on serving them.
    pub(in crate::host) fn clear_update_carried_runs(
        &mut self,
        marked: &[RunId],
    ) -> Result<(), String> {
        for run in marked {
            self.clear_update_suspension(*run)?;
        }
        Ok(())
    }

    pub(in crate::host) fn inspect_resident_release(
        &mut self,
        source: &HostedSession,
        kind: ResidentRelease,
    ) -> Result<(), String> {
        let tx = self.db.transaction().map_err(|error| error.to_string())?;
        resident_release_authority(&tx, source, kind)?;
        tx.commit().map_err(|error| error.to_string())
    }

    /// The caller holds the exclusive daemon control gate through removal of
    /// the exact resident. This drains submissions that authenticated before
    /// retirement and excludes new acceptance until the capability is revoked.
    /// Do not hold HostState while acquiring this transaction.
    pub(in crate::host) fn retire_resident_release(
        &mut self,
        source: &HostedSession,
        kind: ResidentRelease,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if let Some((token, stored)) = resident_release_authority(&tx, source, kind)? {
            tx.execute(
                "DELETE FROM agent_authorities WHERE session_id=?1 AND token=?2 AND source=?3",
                params![source.id().to_string(), token, stored],
            )
            .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(|error| error.to_string())
    }

    /// Automatic removal must also wait for durable work not yet represented
    /// by an actor, including unconfirmed launch ownership after a restart.
    pub(crate) fn cleanup_execution_is_quiescent(&self) -> Result<bool, String> {
        self.db.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM agent_launches)
                AND NOT EXISTS(SELECT 1 FROM agent_runs WHERE state IN ('accepted', 'running', 'waiting'))
                AND NOT EXISTS(SELECT 1 FROM live_agents a WHERE session_id IS NOT NULL
                    AND json_extract(a.record, '$.process_end') IS NOT a.session_id)",
            [], |row| row.get(0),
        ).map_err(|error| error.to_string())
    }
    /// Target directories of durable agent work that is running, or accepted
    /// and yet to launch. Removing one would pull it out from under that work.
    #[cfg(test)]
    pub(crate) fn active_agent_directories(&self) -> Result<Vec<std::path::PathBuf>, String> {
        Ok(self
            .active_agents()?
            .into_iter()
            .map(|agent| agent.spec.target.directory)
            .collect())
    }
    /// Durable agent work that is running, or accepted and yet to launch,
    /// among them the ones a daemon stop ended, whose conversations can still
    /// resume.
    pub(crate) fn active_agents(&self) -> Result<Vec<Agent>, String> {
        let mut query = self
            .db
            .prepare(
                "SELECT a.record FROM live_agents a WHERE (
                 a.session_id IS NOT NULL
                 OR EXISTS(SELECT 1 FROM agent_launches p WHERE p.agent = a.id)
                 OR EXISTS(SELECT 1 FROM agent_runs r WHERE r.agent = a.id
                     AND r.state IN ('accepted', 'running', 'waiting')))",
            )
            .map_err(|error| error.to_string())?;
        let records = query
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| error.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| error.to_string())?;
        records.iter().map(|record| decode(record)).collect()
    }
    /// Accepted work can be queued behind the daemon's update write gate before
    /// it owns a hosted actor. Do not lose it from impact merely because there
    /// is no terminal/chat to project yet. Call outside HostState; final update
    /// admission also holds the control write gate to exclude new acceptance.
    ///
    /// A claimed run is never redispatched after a restart, so each hold
    /// fences the update until its work is delivered. A hold whose agent is
    /// bound to a session and owes nothing but a delivery in flight names
    /// that session: the update waits for that conversation rather than for
    /// an anonymous agent, and the hold's identity does not depend on how
    /// many messages are in flight.
    ///
    /// A run still queued unsent for a bound agent holds nothing. It is
    /// durable, belongs to the agent rather than to its process, and the
    /// successor daemon's courier delivers it once the resumed conversation
    /// is idle, as after any restart. Holding the update for it would wait on
    /// a busy conversation under either policy, and a lead whose team keeps
    /// messaging it might never let the update start. Nor does an automation's
    /// run that is tried again, which its scheduler does after the update, or
    /// a new agent's that waits for an agent slot, which the update defers, or
    /// for the later version an update brings. Nor does an agent this version
    /// can't read: nothing here runs its work, and an update may bring back the
    /// version that does.
    pub(crate) fn agent_update_holds(
        &self,
        session: Option<TerminalId>,
    ) -> Result<Vec<AgentUpdateHold>, String> {
        let target = if session.is_some() {
            "AND a.session_id = ?2"
        } else {
            "AND ?2 IS NULL"
        };
        let mut query = self
            .db
            .prepare(&format!(
                "SELECT a.record, a.session_id,
                 EXISTS(SELECT 1 FROM agent_launches p WHERE p.agent = a.id), a.id
             FROM live_agents a WHERE (
                 EXISTS(SELECT 1 FROM agent_launches p WHERE p.agent = a.id)
                 OR EXISTS(SELECT 1 FROM agent_runs r WHERE r.agent = a.id AND
                     ((r.state = 'accepted' AND (NOT ({UNSENT})
                         OR (a.session_id IS NULL AND NOT ({SCHEDULED})
                             AND NOT ({awaits_slot}) AND NOT {newer})))
                      OR (a.session_id IS NULL AND r.state IN ('running', 'waiting'))))
             ) {target} ORDER BY a.id LIMIT ?1",
                awaits_slot = admission::awaits_slot(),
                newer = holds::WAITS_FOR_NEWER,
            ))
            .map_err(|error| error.to_string())?;
        let records = query
            .query_map(
                rusqlite::params![
                    MAX_UPDATE_HOLDS as u64 + 1,
                    session.map(|id| id.to_string())
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, bool>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .map_err(|error| error.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| error.to_string())?;
        let mut holds: Vec<_> = records
            .iter()
            .take(MAX_UPDATE_HOLDS)
            .filter_map(|(record, session, launching, id)| {
                let agent: Agent = readable("agents", id, decode(record))?;
                Some(AgentUpdateHold {
                    session: session
                        .as_deref()
                        .filter(|_| !launching)
                        .and_then(|session| session.parse().ok()),
                    blocker: format!(
                        "{} agent {} has accepted work or launch ownership awaiting confirmation",
                        agent.spec.provider.label(),
                        agent.id
                    ),
                })
            })
            .collect();
        if records.len() > MAX_UPDATE_HOLDS {
            holds.push(AgentUpdateHold {
                session: None,
                blocker: "Additional agent launches must settle before updating".into(),
            });
        }
        Ok(holds)
    }

    /// Sessions whose accepted prompts can wait for the successor. A matching
    /// older run with an unproved outcome that nobody acknowledged disables
    /// automatic dispatch even when its accepted successor is now the latest
    /// directory row.
    pub(in crate::host) fn agent_queues_ready_for_update(
        &self,
    ) -> Result<BTreeSet<TerminalId>, String> {
        let mut query = self
            .db
            .prepare(&format!(
                "SELECT a.session_id FROM live_agents a
                 WHERE a.session_id IS NOT NULL
                   AND EXISTS(SELECT 1 FROM agent_runs r WHERE r.agent = a.id AND {UNSENT})
                   AND NOT EXISTS(SELECT 1 FROM agent_runs r WHERE r.agent = a.id AND
                       (r.state IN ('running', 'waiting') OR ({UNACKNOWLEDGED_INTERRUPTION})
                        OR (r.state = 'accepted' AND NOT ({UNSENT}))))"
            ))
            .map_err(|error| error.to_string())?;
        query
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| error.to_string())?
            .map(|id| {
                id.map_err(|error| error.to_string())?
                    .parse()
                    .map_err(|_| "Invalid stored agent session ID".to_owned())
            })
            .collect()
    }

    /// Managed runs with a provider turn under way. An interruption may leave
    /// these without a confirmed outcome. Unsent mailbox runs go back to the
    /// conversation as messages, so only direct prompts count toward the queue.
    pub(in crate::host) fn agent_runs_at_risk_on_restart(
        &self,
        session: Option<TerminalId>,
    ) -> Result<BTreeMap<TerminalId, AgentRunUpdateRisk>, String> {
        let target = if session.is_some() {
            "AND a.session_id = ?2"
        } else {
            "AND ?2 IS NULL"
        };
        let mut query = self
            .db
            .prepare(&format!(
                "SELECT a.record, active.id, EXISTS(SELECT 1 FROM agent_runs r
                   WHERE r.agent = a.id AND {UNSENT}
                   AND substr(r.idempotency_key, 1, length(?1)) <> ?1),
                   EXISTS(SELECT 1 FROM agent_policies p WHERE p.agent = a.id AND p.interactive = 1),
                   a.id
                 FROM agent_runs active JOIN live_agents a ON a.id = active.agent
                 WHERE active.state IN ('running', 'waiting')
                   AND a.session_id IS NOT NULL {target}"
            ))
            .map_err(|error| error.to_string())?;
        let records = query
            .query_map(
                rusqlite::params![
                    crate::agent_execution::MESSAGE_RUN_KEY,
                    session.map(|id| id.to_string())
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, bool>(2)?,
                        row.get::<_, bool>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                },
            )
            .map_err(|error| error.to_string())?;
        let mut risks = BTreeMap::new();
        for record in records {
            let (record, run, queued_prompts, interactive, id) =
                record.map_err(|error| error.to_string())?;
            let Some(agent) = readable("agents", &id, decode::<Agent>(&record)) else {
                continue;
            };
            // As [`continues_after_update`] decides once the turn stops.
            let continues = !interactive && !matches!(agent.origin, Origin::Automation { .. });
            if let Some(HostedSession::Chat(chat)) = agent.session {
                risks
                    .entry(chat.id)
                    .or_insert_with(|| AgentRunUpdateRisk {
                        session: chat,
                        queued_prompts,
                        continues,
                        runs: Vec::new(),
                    })
                    .runs
                    .push(run.parse().map_err(|_| "Invalid stored run ID")?);
            }
        }
        Ok(risks)
    }

    /// Caller has authenticated every retained descriptor with the actual
    /// holder. A same-ID recipe is not sufficient evidence for this operation.
    /// Authority and public/private ownership advance in one transaction; a
    /// pending launch stays private and no accepted prompt is reauthorized.
    pub(crate) fn adopt_authenticated_agent_session(
        &mut self,
        retained: &[HostedSession],
        successor: &HostedSession,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let changed = Self::adopt_authenticated_agent_session_in(&tx, retained, successor, None)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(changed)
    }

    /// [`Self::adopt_authenticated_agent_session`] for a terminal that went on
    /// under this daemon. A power cut that undoes it ends the terminal too, so
    /// a start, which does this for one after another, doesn't wait for the
    /// disk here.
    pub(in crate::host) fn adopt_carried_terminal(
        &mut self,
        retained: &[HostedSession],
        successor: crate::model::TerminalSession,
    ) -> Result<bool, String> {
        let successor = HostedSession::Terminal(successor);
        self.commit_without_sync(|tx| {
            Self::adopt_authenticated_agent_session_in(tx, retained, &successor, None)
        })
    }

    /// Read-only preflight matching [`Self::adopt_and_register_native_actor`]
    /// so lineage, retired-agent, and console refusals fail before a new
    /// helper commits installation and becomes detached from startup rollback.
    pub(in crate::host) fn preflight_adopt_native_actor(
        &self,
        retained: &[HostedSession],
        release_console: bool,
        replacement: Option<&super::console_relaunch::ConsoleRelaunch>,
        source: &crate::chat::Session,
    ) -> Result<(), String> {
        use crate::agent_execution::{same_chat_process, same_terminal_process};
        let successor = HostedSession::Chat(source.clone());
        if retained.is_empty() || retained.iter().any(|entry| entry.id() != successor.id()) {
            return Err("Agent adoption requires exact same-session holder lineage".into());
        }
        if let Some(intent) = replacement {
            super::console_relaunch::require_current(&self.db, intent)?;
            if source.id != intent.source.id
                || !source
                    .terminal
                    .as_ref()
                    .is_some_and(|terminal| intent.recognizes_target(terminal))
                || intent.replacement_holder.is_none()
            {
                return Err(
                    "The acknowledged console does not match its replacement intent".into(),
                );
            }
        }
        let authority: Option<String> = self
            .db
            .query_row(
                "SELECT source FROM agent_authorities WHERE session_id = ?1",
                [source.id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let recognizes = |stored: &HostedSession| {
            same_authenticated_session(&successor, stored)
                || retained
                    .iter()
                    .any(|expected| same_authenticated_session(expected, stored))
        };
        if let Some(authority) = &authority
            && !recognizes(&decode::<HostedSession>(authority)?)
        {
            return Err("The issuing capability belongs to another session lineage".into());
        }
        let row: Option<String> = self
            .db
            .query_row(
                "SELECT record FROM agents WHERE session_id = ?1 OR id = (SELECT agent FROM agent_launches WHERE session_id = ?1)",
                [source.id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        if replacement.is_some() && row.is_none() {
            return Err("The console replacement's agent binding disappeared".into());
        }
        if let Some(row) = row {
            let agent: Agent = decode(&row)?;
            if !is_live_agent(&self.db, agent.id)? {
                return Err("A retired agent cannot regain process authority".into());
            }
            if replacement.is_some_and(|intent| {
                agent.id != intent.agent || agent.console.as_ref() != Some(&intent.console)
            }) {
                return Err("The agent's console changed during its replacement".into());
            }
            if let Some(bound) = &agent.session {
                let mut console_released = false;
                if release_console
                    && replacement.is_none()
                    && let (Some(console), HostedSession::Chat(bound_chat)) =
                        (&agent.console, bound)
                {
                    let issued = || {
                        retained.iter().filter_map(|entry| match entry {
                            HostedSession::Chat(chat) => Some(chat),
                            HostedSession::Terminal(_) => None,
                        })
                    };
                    let gave_up = source.terminal.is_none()
                        && crate::agent_execution::console_agent(&console.launch) == Some(agent.id)
                        && issued().any(|entry| same_chat_process(entry, bound_chat))
                        && issued()
                            .filter_map(|entry| entry.terminal.as_deref())
                            .any(|had| same_terminal_process(had, console));
                    if gave_up
                        && super::console_relaunch::agent_console_relaunch_in(&self.db, agent.id)?
                            .is_none()
                    {
                        console_released = true;
                    }
                }
                if !console_released {
                    if !recognizes(bound) {
                        return Err("The durable agent belongs to another session lineage".into());
                    }
                    if let Some(console) = &agent.console {
                        source
                            .terminal
                            .as_deref()
                            .filter(|terminal| {
                                terminal.id == console.id
                                    && (terminal.launch == console.launch || replacement.is_some())
                            })
                            .ok_or(
                                "The retained console does not match the durable provider pair",
                            )?;
                    }
                }
            } else {
                let pending: String = self
                    .db
                    .query_row(
                        "SELECT source FROM agent_launches WHERE agent = ?1",
                        [agent.id.to_string()],
                        |row| row.get(0),
                    )
                    .map_err(|error| error.to_string())?;
                if !recognizes(&decode::<HostedSession>(&pending)?) {
                    return Err("The private launch belongs to another session lineage".into());
                }
            }
        }
        Ok(())
    }

    /// Adopt an authenticated retained native actor's durable agent/authority
    /// binding (and any released or replaced console) together with its
    /// `Installed` census ownership in one `BEGIN IMMEDIATE` transaction.
    /// Callers prepare `prepared` before locking the registry so account-home
    /// revalidation never holds the registry mutex or SQLite write lock.
    pub(in crate::host) fn adopt_and_register_native_actor(
        &mut self,
        retained: &[HostedSession],
        release_console: bool,
        replacement: Option<&super::console_relaunch::ConsoleRelaunch>,
        prepared: &super::native_actor_retirement::PreparedNativeActorOwnership,
    ) -> Result<bool, String> {
        let source = prepared.source();
        let successor = HostedSession::Chat(source.clone());
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let released = release_console
            && replacement.is_none()
            && Self::drop_released_console_in(&tx, retained, source)?;
        let adopted =
            Self::adopt_authenticated_agent_session_in(&tx, retained, &successor, replacement)?
                || released;
        super::native_actor_retirement::register_native_actor_phase_in(&tx, prepared)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(adopted)
    }

    /// Commit the learned ACP identity and its previously unsent first
    /// prompt together, before the daemon publishes the replacement actor.
    pub(in crate::host) fn adopt_acp_login_with_prompt(
        &mut self,
        stopped: &crate::chat::Session,
        started: &crate::chat::Session,
        origin: &Origin,
        request: &Submit,
        now: u64,
    ) -> Result<Accepted, crate::agent_execution::AcceptanceError> {
        if !stopped.launch.provider.speaks_acp()
            || !crate::chat::is_first_stable_identity_update(stopped, started)
        {
            return Err("The reopened ACP conversation does not match the stopped agent".into());
        }
        let slots = self.concurrency();
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if !Self::adopt_authenticated_agent_session_in(
            &tx,
            &[HostedSession::Chat(stopped.clone())],
            &HostedSession::Chat(started.clone()),
            None,
        )? {
            return Err(
                "The stopped agent's durable binding changed before its prompt was accepted".into(),
            );
        }
        let accepted = Self::submit_agent_in(&tx, origin, request, false, now, slots)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(accepted)
    }

    fn adopt_authenticated_agent_session_in(
        tx: &Transaction<'_>,
        retained: &[HostedSession],
        successor: &HostedSession,
        replacement: Option<&super::console_relaunch::ConsoleRelaunch>,
    ) -> Result<bool, String> {
        if retained.is_empty() || retained.iter().any(|source| source.id() != successor.id()) {
            return Err("Agent adoption requires exact same-session holder lineage".into());
        }
        if matches!(successor, HostedSession::Terminal(next) if !next
            .continuity
            .live_proof()
            .is_some_and(|proof| proof.is_complete()))
        {
            return Err("Only proved live terminal lineage can adopt agent authority".into());
        }
        if let Some(intent) = replacement {
            super::console_relaunch::require_current(tx, intent)?;
            if !matches!(successor, HostedSession::Chat(next) if
                next.id == intent.source.id
                && next.terminal.as_ref().is_some_and(|terminal| intent.recognizes_target(terminal)))
                || intent.replacement_holder.is_none()
            {
                return Err(
                    "The acknowledged console does not match its replacement intent".into(),
                );
            }
        }
        let authority: Option<String> = tx
            .query_row(
                "SELECT source FROM agent_authorities WHERE session_id = ?1",
                [successor.id().to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let recognizes = |stored: &HostedSession| {
            same_authenticated_session(successor, stored)
                || retained
                    .iter()
                    .any(|expected| same_authenticated_session(expected, stored))
        };
        if let Some(authority) = &authority
            && !recognizes(&decode::<HostedSession>(authority)?)
        {
            return Err("The issuing capability belongs to another session lineage".into());
        }
        let row: Option<String> = tx.query_row("SELECT record FROM agents WHERE session_id = ?1 OR id = (SELECT agent FROM agent_launches WHERE session_id = ?1)", [successor.id().to_string()], |row| row.get(0)).optional().map_err(|error| error.to_string())?;
        if replacement.is_some() && row.is_none() {
            return Err("The console replacement's agent binding disappeared".into());
        }
        let mut changed = false;
        if let Some(row) = row {
            let mut agent: Agent = decode(&row)?;
            if !is_live_agent(tx, agent.id)? {
                return Err("A retired agent cannot regain process authority".into());
            }
            if replacement.is_some_and(|intent| {
                agent.id != intent.agent || agent.console.as_ref() != Some(&intent.console)
            }) {
                return Err("The agent's console changed during its replacement".into());
            }
            if let Some(source) = &agent.session {
                if !recognizes(source) {
                    return Err("The durable agent belongs to another session lineage".into());
                }
                if let Some(console) = &agent.console {
                    let HostedSession::Chat(next) = successor else {
                        return Err("A provider console needs its retained native actor".into());
                    };
                    let terminal = next
                        .terminal
                        .as_deref()
                        .filter(|terminal| {
                            terminal.id == console.id
                                && (terminal.launch == console.launch || replacement.is_some())
                        })
                        .ok_or("The retained console does not match the durable provider pair")?;
                    agent.console = Some(terminal.clone());
                }
                let adopted = match (source, successor) {
                    (HostedSession::Terminal(existing), HostedSession::Terminal(next)) => {
                        HostedSession::Terminal(adopt_terminal_observations(existing, next))
                    }
                    _ => successor.clone(),
                };
                changed = agent.session.as_ref() != Some(&adopted);
                agent.session = Some(adopted.clone());
                changed |= if let Some(intent) = replacement {
                    super::views::adopt_authenticated_agent_pane_with_console(
                        tx,
                        agent.id,
                        retained,
                        &adopted,
                        Some(&intent.console),
                    )?
                } else {
                    super::views::adopt_authenticated_agent_pane(tx, agent.id, retained, &adopted)?
                };
                // Rewriting the record drops that the process before ended.
                if process_ended(tx, agent.id)? {
                    note_interrupted_process_gone_in(tx, agent.id)?;
                }
                tx.execute(
                    "UPDATE agents SET record = ?2 WHERE id = ?1",
                    params![agent.id.to_string(), agent_over_stored(tx, &agent)?],
                )
                .map_err(|error| error.to_string())?;
            } else {
                let pending: String = tx
                    .query_row(
                        "SELECT source FROM agent_launches WHERE agent = ?1",
                        [agent.id.to_string()],
                        |row| row.get(0),
                    )
                    .map_err(|error| error.to_string())?;
                if !recognizes(&decode::<HostedSession>(&pending)?) {
                    return Err("The private launch belongs to another session lineage".into());
                }
                tx.execute(
                    "UPDATE agent_launches SET source = ?2 WHERE agent = ?1",
                    params![agent.id.to_string(), encode(successor)?],
                )
                .map_err(|error| error.to_string())?;
            }
        }
        if authority.is_some() {
            tx.execute(
                "UPDATE agent_authorities SET source = ?2 WHERE session_id = ?1",
                params![successor.id().to_string(), encode(successor)?],
            )
            .map_err(|error| error.to_string())?;
        }
        if let Some(intent) = replacement {
            tx.execute(
                "DELETE FROM console_relaunches WHERE actor=?1",
                [intent.actor.to_string()],
            )
            .map_err(|error| error.to_string())?;
        }
        if changed {
            tx.execute(
                "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
                [],
            )
            .map_err(|error| error.to_string())?;
        }
        Ok(changed)
    }

    pub(crate) fn retained_agent_directory(
        &self,
        retained: &[HostedSession],
    ) -> Result<Option<crate::agent_execution::DirectoryIdentity>, String> {
        let Some(first) = retained.first() else {
            return Ok(None);
        };
        let row: Option<String> = self.db.query_row("SELECT record FROM agents WHERE session_id = ?1 OR id = (SELECT agent FROM agent_launches WHERE session_id = ?1)", [first.id().to_string()], |row| row.get(0)).optional().map_err(|error| error.to_string())?;
        let Some(row) = row else { return Ok(None) };
        let agent: Agent = decode(&row)?;
        let source = agent
            .session
            .or(self.pending_agent_launch(agent.id)?)
            .ok_or("Retained agent has no source evidence")?;
        if !is_live_agent(&self.db, agent.id)? || !retained.contains(&source) {
            return Err("Retained execution policy does not match the authenticated source".into());
        }
        self.agent_directory(agent.id)
    }

    pub(crate) fn pin_agent_directory(
        &mut self,
        id: AgentId,
        identity: crate::agent_execution::DirectoryIdentity,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        pin_agent_directory_in(&tx, id, identity)?;
        tx.commit().map_err(|error| error.to_string())
    }

    pub(crate) fn pin_automation_agent_directory(
        &mut self,
        id: AgentId,
        identity: &crate::host::automations::target::Identity,
    ) -> Result<(), String> {
        use crate::host::automations::target::Identity;

        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if agent_directory_record(&tx, id)?
            .as_deref()
            .map(decode::<Identity>)
            .transpose()?
            .is_some_and(|previous| !previous.matches(identity))
        {
            return Err("The agent's approved directory identity cannot change".into());
        }
        write_agent_directory(&tx, id, identity)?;
        tx.commit().map_err(|error| error.to_string())
    }

    /// Records the directory `id`'s project admitted for its next provider,
    /// in place of one that no longer sits at the agent's path.
    pub(crate) fn record_agent_directory(
        &mut self,
        id: AgentId,
        identity: crate::agent_execution::DirectoryIdentity,
    ) -> Result<(), String> {
        write_agent_directory(&self.db, id, &identity)
    }

    pub(crate) fn agent_directory(
        &self,
        id: AgentId,
    ) -> Result<Option<crate::agent_execution::DirectoryIdentity>, String> {
        agent_directory_record(&self.db, id)?
            .as_deref()
            .map(decode)
            .transpose()
    }

    pub(crate) fn automation_agent_directory(
        &self,
        id: AgentId,
    ) -> Result<Option<crate::host::automations::target::Identity>, String> {
        agent_directory_record(&self.db, id)?
            .as_deref()
            .map(decode)
            .transpose()
    }

    pub(crate) fn record_automation_agent_directory(
        &mut self,
        id: AgentId,
        identity: &crate::host::automations::target::Identity,
    ) -> Result<(), String> {
        write_agent_directory(&self.db, id, identity)
    }

    pub(crate) fn agent_for_session(
        &self,
        id: crate::model::TerminalId,
    ) -> Result<Option<Agent>, String> {
        agent_for_session_in(&self.db, id)
    }

    /// What is saved here of the conversation that `provider` calls `id`, found
    /// by that name alone: what only reads it has a session of its own. `boot`
    /// is this one, whose processes left proof of how they ended.
    pub(in crate::host) fn traces_of_conversation(
        &self,
        provider: crate::agent::Provider,
        id: &str,
        boot: &BootId,
    ) -> Result<ConversationTraces, String> {
        let sql = |error: rusqlite::Error| error.to_string();
        let provider = serde_json::to_string(&provider).map_err(|error| error.to_string())?;
        let mut chats: Vec<String> = self
            .db
            .prepare_cached(
                "SELECT resource FROM panes WHERE kind = 'chat' AND provider_session = ?1",
            )
            .and_then(|mut query| query.query_map([id], |row| row.get(0))?.collect())
            .map_err(sql)?;
        let panes = chats.len();
        // A helper is registered before its provider names the conversation, and
        // its retirement says which that was.
        let last: Option<(String, String)> = self
            .db
            .prepare_cached(
                "SELECT allocation, ownership FROM (
                     SELECT o.rowid AS began, o.allocation, o.ownership,
                         ifnull(o.ownership -> '$.pending.source.launch',
                             o.ownership -> '$.source.launch') AS launch,
                         ifnull(r.receipt ->> '$.pending.confirmed_session',
                             r.receipt ->> '$.confirmed_session') AS confirmed
                     FROM native_actor_ownerships o
                     LEFT JOIN native_actor_retirements r ON r.actor = o.actor
                     WHERE o.boot = ?1
                 )
                 WHERE ifnull(confirmed, launch ->> '$.session_id') = ?2
                     AND launch -> '$.provider' = ?3
                 ORDER BY began DESC LIMIT 1",
            )
            .and_then(|mut query| {
                query
                    .query_row([boot.as_str(), id, &provider], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })
                    .optional()
            })
            .map_err(sql)?;
        let last = last
            .map(|(chat, ownership)| {
                chats.push(chat);
                let ownership: super::NativeActorOwnership = decode(&ownership)?;
                Ok::<_, String>(ownership.owner().clone())
            })
            .transpose()?;
        let named = serde_json::to_string(&chats).map_err(|error| error.to_string())?;
        // An agent's record can lack the name, which its pane has then.
        let agents = self
            .db
            .prepare_cached(
                "SELECT p.permission_mode, a.record ->> '$.spec.model',
                     a.record ->> '$.spec.reasoning_effort'
                 FROM live_agents a LEFT JOIN agent_policies p ON p.agent = a.id
                 WHERE a.record -> '$.spec.provider' = ?2
                     AND (a.record ->> '$.session.Chat.launch.session_id' = ?1
                         OR a.session_id IN (SELECT value FROM json_each(?3)))",
            )
            .and_then(|mut query| {
                query
                    .query_map([id, &provider, &named], |row| {
                        Ok(AgentSettings {
                            mode: row.get(0)?,
                            model: row.get(1)?,
                            effort: row.get(2)?,
                        })
                    })?
                    .collect()
            })
            .map_err(sql)?;
        let chats = chats
            .iter()
            .map(|chat| {
                chat.parse()
                    .map_err(|_| "Stored chat ID is invalid".to_owned())
            })
            .collect::<Result<_, _>>()?;
        Ok(ConversationTraces {
            chats,
            panes,
            agents,
            last,
        })
    }

    /// The chat saved of an automation's agent, live or ended, by its
    /// session. A run's chat leaves the daemon when the run ends; what it did
    /// stays readable from where its provider keeps it.
    pub(in crate::host) fn automation_chat(
        &self,
        id: TerminalId,
    ) -> Result<Option<crate::chat::Session>, String> {
        let agent: Option<Agent> = self
            .db
            .prepare_cached("SELECT record FROM agents WHERE session_id=?1")
            .and_then(|mut query| {
                query
                    .query_row([id.to_string()], |row| row.get::<_, String>(0))
                    .optional()
            })
            .map_err(|error| error.to_string())?
            .map(|record| decode(&record))
            .transpose()?;
        Ok(agent
            .filter(|agent| matches!(agent.origin, Origin::Automation { .. }))
            .and_then(|agent| match agent.session {
                Some(HostedSession::Chat(session)) if session.id == id => Some(session),
                _ => None,
            }))
    }

    /// An ended automation can leave an in-memory reader briefly after its
    /// pane is withdrawn. It is still history even without a live binding.
    pub(in crate::host) fn archived_automation_session(
        &self,
        id: TerminalId,
    ) -> Result<bool, String> {
        self.db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM agents WHERE session_id=?1 AND workspace_visible=0)",
                [id.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
    }

    /// Saves the conversation ID `saved`, an open agent's session, holds to
    /// the pane presenting its chat, when the pane shows the same process
    /// without it. Returns whether the pane changed.
    pub(in crate::host) fn learn_saved_pane_identity(
        &mut self,
        saved: &crate::chat::Session,
    ) -> Result<bool, String> {
        if saved.launch.session_id.is_none()
            || !super::views::store::chat_pane_lacks_identity(&self.db, saved.id)?
        {
            return Ok(false);
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let changed = learn_saved_pane_identity_in(&tx, saved)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(changed)
    }

    /// Saves each open agent's conversation ID to its pane where the pane
    /// shows the same process without one. A window wrote such panes from an
    /// agent it read before the provider named the thread, and nothing
    /// corrected them until a window showed the chat again; once the process
    /// is gone, recovery reads the pane. Repeating this changes nothing.
    pub(in crate::host) fn save_agent_pane_identities(&mut self) -> PaneIdentityWriteback {
        let mut outcome = PaneIdentityWriteback::default();
        let candidates = (|| -> Result<Vec<Agent>, String> {
            let mut query = self
                .db
                .prepare(
                    "SELECT a.id, a.record FROM live_agents a JOIN panes p
                     ON p.kind = 'chat' AND p.resource = a.session_id
                     WHERE p.provider_session IS NULL",
                )
                .map_err(|error| error.to_string())?;
            read_list("agents", &mut query, [])?.collect()
        })();
        let candidates = match candidates {
            Ok(candidates) => candidates,
            Err(error) => {
                outcome.unread = Some(error);
                return outcome;
            }
        };
        for agent in candidates {
            let Some(HostedSession::Chat(saved)) = agent.session else {
                continue;
            };
            // One chat's failure leaves the others to be saved.
            match self.learn_saved_pane_identity(&saved) {
                Ok(true) => outcome.written.push(saved.id),
                Ok(false) => {}
                Err(error) => outcome.failed.push((saved.id, error)),
            }
        }
        outcome
    }

    /// Saves conversation IDs that exist only in an abandoned update's
    /// checkpoint to the agents and panes still showing the exact process the
    /// checkpoint issued them for. Without it, a restored chat whose provider
    /// named its thread after the descriptor was saved finds no ID and starts
    /// a new conversation. Repeating this changes nothing.
    pub(in crate::host) fn save_checkpoint_identities(
        &mut self,
        chats: &[crate::upgrade::handoff::Chat],
        listeners: &CodexListenerRoots,
    ) -> IdentityWriteback {
        let mut outcome = IdentityWriteback::default();
        for chat in chats {
            let Some(confirmed) = chat.launch.session_id.as_deref() else {
                continue;
            };
            // The descriptors the previous daemons issued before the provider
            // named the thread; one that already had an ID carries it.
            let issued: Vec<_> = chat
                .previous_sources
                .iter()
                .map(|previous| &previous.source)
                .chain([&chat.source])
                .filter(|source| source.id == chat.source.id && source.launch.session_id.is_none())
                .cloned()
                .collect();
            if issued.is_empty() {
                continue;
            }
            // One chat's failure leaves the others to be saved.
            match self.save_checkpoint_identity(&chat.source, &issued, confirmed, listeners) {
                Ok(Some(true)) => outcome.written.push(chat.source.id),
                Ok(Some(false)) => {}
                Ok(None) => outcome.unrecoverable.push(chat.source.id),
                Err(error) => outcome.failed.push((chat.source.id, error)),
            }
        }
        outcome
    }

    /// `Some(changed)` once every open agent and pane naming the chat holds an
    /// ID, `None` when one shows a different process with none.
    fn save_checkpoint_identity(
        &mut self,
        source: &crate::chat::Session,
        issued: &[crate::chat::Session],
        confirmed: &str,
        listeners: &CodexListenerRoots,
    ) -> Result<Option<bool>, String> {
        let id = source.id;
        let named = |current: &crate::chat::Session| {
            let mut named = current.clone();
            named.launch.session_id = Some(confirmed.to_owned());
            named
        };
        let learn = |current: &crate::chat::Session| {
            let learned = named(current);
            // Another server's socket says nothing about whose thread it is.
            let ours = current.owned_codex_listener.is_some()
                || current
                    .recorded_codex_socket()
                    .is_none_or(|socket| listeners.allocates(id, &socket));
            (ours && issued.contains(current) && checkpoint_identity_update(current, &learned))
                .then_some(learned)
        };
        // A pane showing another process leaves the agent unnamed too, rather
        // than saving an ID the chat is then reported unable to use.
        let pane = super::views::chat_pane_session(&self.db, id)?;
        let unnamed = pane
            .as_ref()
            .is_none_or(|current| current.launch.session_id.is_none());
        if unnamed && pane.is_some_and(|current| learn(&current).is_none()) {
            return Ok(None);
        }
        let mut changed = false;
        if let Some(agent) = self.agent_for_session(id)?
            && !agent.closed
            && let Some(HostedSession::Chat(bound)) = agent.session
            && bound.launch.session_id.is_none()
        {
            let Some(learned) = learn(&bound) else {
                return Ok(None);
            };
            // The agent may still show what an earlier daemon issued.
            let replayed = |issued: &HostedSession| {
                matches!(issued, HostedSession::Chat(started)
                    if [&learned, &named(source)]
                        .into_iter()
                        .any(|saved| replays(started, saved, listeners)))
            };
            let mut retained = vec![HostedSession::Chat(bound)];
            // Replaying the update issues its chats a new capability before
            // anything else, so a start that then failed left only that
            // changed. Any other capability was issued to a conversation
            // started since, or to one nothing here can identify.
            if let Some(issued) = self.retained_agent_authority_source(id)?
                && !retained.contains(&issued)
                && !matches!(&issued, HostedSession::Chat(issued) if *issued == learned)
            {
                if !unnamed || !replayed(&issued) {
                    return Ok(None);
                }
                retained.push(issued);
            }
            changed |=
                self.adopt_authenticated_agent_session(&retained, &HostedSession::Chat(learned))?;
        }
        // A pane no agent owns, or an agent's pane that did not rotate with it.
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let pane = match super::views::chat_pane_session(&tx, id)? {
            Some(current) if current.launch.session_id.is_none() => {
                let Some(learned) = learn(&current) else {
                    return Ok(None);
                };
                if !super::views::learn_chat_pane_identity(&tx, &current, &learned)? {
                    return Ok(None);
                }
                tx.execute(
                    "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
                    [],
                )
                .map_err(|error| error.to_string())?;
                true
            }
            _ => false,
        };
        tx.commit().map_err(|error| error.to_string())?;
        Ok(Some(changed || pane))
    }

    /// Saves a terminal's resume hint that exists only in an abandoned
    /// update's checkpoint to the pane still showing the exact process the
    /// checkpoint issued it for. A pane that holds a hint keeps it unless the
    /// process has just `ended` with that update, whose hint, read as the
    /// daemon stopped, is then the later one. Returns whether the pane
    /// changed; repeating this changes nothing.
    pub(in crate::host) fn save_checkpoint_hint(
        &mut self,
        source: &crate::model::TerminalSession,
        previous: &[crate::model::TerminalSession],
        ended: bool,
    ) -> Result<bool, String> {
        use crate::{
            model::agent_recovery::observed_hint_from_launch,
            workspace_model::{ModelEdit, views::Change},
        };
        // Recovery derives a launch's own hint from the pane's command.
        let launched = observed_hint_from_launch(&source.launch);
        if source.resume_hint.is_none() || source.resume_hint == launched {
            return Ok(false);
        }
        let Some(id) = super::views::store::terminal_pane(&self.db, source.id)? else {
            return Ok(false);
        };
        let Some(scope) = super::views::owner(&self.db, id)? else {
            return Ok(false);
        };
        let view = super::views::read(&self.db, &scope)?;
        if view.retired.contains(&id) {
            return Ok(false);
        }
        let Some(before) = view.panes.into_iter().find(|pane| pane.id == id) else {
            return Ok(false);
        };
        let CardKind::Terminal(saved) = &before.kind else {
            return Ok(false);
        };
        let issued = previous
            .iter()
            .chain([source])
            .any(|issued| same_authenticated_terminal(saved, issued));
        let keeps = !ended && saved.resume_hint.is_some() && saved.resume_hint != launched;
        if !issued || keeps || saved.resume_hint == source.resume_hint {
            return Ok(false);
        }
        let mut session = saved.clone();
        session.resume_hint = source.resume_hint.clone();
        let mut pane = before.clone();
        pane.kind = CardKind::Terminal(session);
        self.apply_delta(&ModelEdit::ChangeView {
            scope,
            expected_revision: view.revision,
            operation: uuid::Uuid::new_v4(),
            change: Change::Update { before, pane },
        })?;
        Ok(true)
    }

    /// Archive a completed execution reference from a kernel boot that cannot
    /// still own a process. The caller separately authenticates the current
    /// cleanup actor; this never binds the historical source to that actor.
    /// Keep visible conversations and every original session/run field intact.
    pub(in crate::host) fn has_previous_boot_execution(
        &self,
        id: crate::model::TerminalId,
        boot: &crate::model::BootId,
    ) -> Result<bool, String> {
        Ok(self.agent_for_session(id)?.is_some_and(|agent| {
            agent.console.is_none() && matches!(agent.session, Some(HostedSession::Chat(source))
                if source.proof.as_ref().is_some_and(|proof| proof.is_complete() && &proof.boot_id != boot))
        }))
    }

    /// The caller has authenticated the helper's actual closed publication;
    /// repeat all historical metadata predicates under the write transaction.
    pub(in crate::host) fn archive_previous_boot_execution(
        &mut self,
        ownership: &super::NativeActorOwnership,
        boot: &crate::model::BootId,
        issued: &[crate::chat::Session],
        retirement_source: &crate::chat::Session,
    ) -> Result<bool, String> {
        if !ownership.is_pending()
            || &ownership.owner().boot != boot
            || !ownership
                .source()
                .proof
                .as_ref()
                .is_some_and(|proof| proof.is_complete() && &proof.boot_id == boot)
        {
            return Ok(false);
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let encoded: Option<String> = tx
            .query_row(
                "SELECT ownership FROM native_actor_ownerships WHERE actor=?1",
                [ownership.actor().to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        if encoded
            .as_deref()
            .map(decode::<super::NativeActorOwnership>)
            .transpose()?
            .as_ref()
            != Some(ownership)
        {
            return Err("Historical execution cleanup changed its exact actor registration".into());
        }
        // A reused allocation cannot let one helper retire a neighboring owner.
        // Only this boot's owners count, so earlier boots' rows are not read
        // and cannot exhaust the bound.
        let mut owners = 0;
        {
            let mut statement = tx
                .prepare(
                    "SELECT actor,ownership FROM native_actor_ownerships
                     WHERE boot=?1 OR boot IS NULL LIMIT 4097",
                )
                .map_err(|error| error.to_string())?;
            let mut rows = statement
                .query([boot.as_str()])
                .map_err(|error| error.to_string())?;
            let (mut count, mut bytes) = (0, 0usize);
            while let Some(row) = rows.next().map_err(|error| error.to_string())? {
                count += 1;
                let actor: String = row.get(0).map_err(|error| error.to_string())?;
                let encoded: String = row.get(1).map_err(|error| error.to_string())?;
                bytes = bytes.saturating_add(encoded.len());
                if count > 4096 || encoded.len() > 256 * 1024 || bytes > 64 * 1024 * 1024 {
                    return Err(
                        "Historical cleanup ownership census exceeds its metadata bound".into(),
                    );
                }
                let entry: super::NativeActorOwnership = match decode(&encoded) {
                    Ok(entry) => entry,
                    Err(_) if names_unknown_provider(&encoded) => continue,
                    Err(error) => return Err(error),
                };
                if entry.actor().is_nil() || entry.actor().to_string() != actor {
                    return Err("Historical cleanup census key changed its actor identity".into());
                }
                if entry.source().id == ownership.source().id && &entry.owner().boot == boot {
                    owners += 1;
                }
            }
        }
        if owners != 1 {
            return Ok(false);
        }
        let record: Option<String> = tx
            .query_row(
                "SELECT record FROM live_agents WHERE session_id=?1",
                [ownership.source().id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some(record) = record else {
            return Ok(false);
        };
        let mut agent: Agent = decode(&record)?;
        if agent.console.is_some() {
            return Ok(false);
        }
        let Some(HostedSession::Chat(source)) = &agent.session else {
            return Ok(false);
        };
        let current = ownership.source();
        // An installation can ACK before canonical publication fails. Its
        // immutable Pending intent then still carries ReconnectOnly, while
        // the authenticated helper has actually issued retained continuity.
        // That alias is cleanup evidence, never a new execution grant.
        if !source
            .proof
            .as_ref()
            .is_some_and(|proof| proof.is_complete() && &proof.boot_id != boot)
            || source.id != current.id
            || !crate::chat::runtime::supports_retained_json_lines(source.launch.provider)
            || source.launch.provider != current.launch.provider
            || source.launch.recipe != current.launch.recipe
            || source.launch.session_id.is_some()
            || current.launch.session_id.is_none()
            || !issued.contains(current)
            || !issued.contains(retirement_source)
            || retirement_source.id != current.id
            || retirement_source.launch != current.launch
            || !retirement_source
                .proof
                .as_ref()
                .is_some_and(|proof| proof.is_complete() && &proof.boot_id == boot)
            || retirement_source.terminal != current.terminal
            || retirement_source.owned_codex_listener != current.owned_codex_listener
            || source.native_continuity != retirement_source.native_continuity
            || !(current.native_continuity == crate::chat::NativeContinuity::ReconnectOnly
                || current.native_continuity.is_supported_retained_actor())
            || !retirement_source
                .native_continuity
                .is_supported_retained_actor()
            || !retirement_source.has_valid_native_continuity()
            || !current.has_valid_native_continuity()
            || current.terminal.is_some()
            || current.owned_codex_listener.is_some()
            || source.terminal != current.terminal
            || source.owned_codex_listener != current.owned_codex_listener
        {
            return Ok(false);
        }
        let blocked: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_runs WHERE agent=?1 AND state IN ('accepted','running','waiting'))
             OR EXISTS(SELECT 1 FROM agent_launches WHERE agent=?1 OR session_id=?2)
             OR EXISTS(SELECT 1 FROM panes WHERE id=?1)",
            params![agent.id.to_string(), source.id.to_string()], |row| row.get(0),
        ).map_err(|error| error.to_string())?;
        if blocked {
            return Ok(false);
        }
        if super::views::occupied(&tx)?.iter().any(|view| {
            view.panes.iter().any(|pane| {
            matches!(&pane.kind, crate::model::CardKind::Chat(chat) if chat.id == source.id)
        })
        }) {
            return Ok(false);
        }
        // Revoke only the exact historical capability. A newer authority is
        // still independently authenticated by ordinary retained cleanup.
        let authority: Option<String> = tx
            .query_row(
                "SELECT source FROM agent_authorities WHERE session_id=?1",
                [source.id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        if let Some(authority) = authority {
            let retained: HostedSession = decode(&authority)?;
            if retained == HostedSession::Chat(source.clone()) {
                tx.execute(
                    "DELETE FROM agent_authorities WHERE session_id=?1 AND source=?2",
                    params![source.id.to_string(), authority],
                )
                .map_err(|error| error.to_string())?;
            } else if !matches!(&retained, HostedSession::Chat(chat) if issued.contains(chat)
                && issued.contains(retirement_source)
                && crate::agent_execution::same_chat_process(chat, retirement_source))
            {
                return Ok(false);
            }
        }
        agent.closed = true;
        tx.execute(
            "UPDATE agents SET closed=1,record=?2 WHERE id=?1 AND record=?3 AND closed=0",
            params![
                agent.id.to_string(),
                agent_over_stored(&tx, &agent)?,
                record
            ],
        )
        .map_err(|error| error.to_string())?;
        tx.execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
            .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// Durable descriptors that require exact holder-receipt validation before
    /// teardown can retire them, including a launch not yet publicly bound.
    pub(crate) fn retained_agent_sources(
        &self,
        id: crate::model::TerminalId,
    ) -> Result<Vec<HostedSession>, String> {
        let mut sources = Vec::new();
        if let Some(source) = self.retained_agent_authority_source(id)? {
            sources.push(source);
        }
        if let Some(agent) = self.agent_for_session(id)?
            && let Some(source) = agent.session
        {
            sources.push(source);
        }
        let pending: Option<String> = self
            .db
            .query_row(
                "SELECT source FROM agent_launches WHERE session_id = ?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        if let Some(pending) = pending {
            sources.push(decode(&pending)?);
        }
        Ok(sources)
    }

    pub(crate) fn claim_agent_interaction(
        &mut self,
        id: AgentId,
        run: Option<RunId>,
    ) -> Result<(), String> {
        claim_agent_interaction_in(&self.db, id, run)
    }

    /// Lets a person who `did` this direct `agent`, whose process ran with
    /// `before`. Whether that changed what the workspace or its automation has
    /// of its chat.
    pub(in crate::host) fn claim_chat_interaction(
        &mut self,
        agent: &Agent,
        did: super::Did,
        before: &super::RanWith,
        now_ms: u64,
    ) -> Result<bool, String> {
        if !matches!(agent.origin, Origin::Automation { .. }) {
            self.claim_agent_interaction(agent.id, None)?;
            return Ok(false);
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let current = read_agent(&tx, agent.id).map_err(|error| error.to_string())?;
        if current.closed
            || !matches!((&current.session, &agent.session),
                (Some(current), Some(expected)) if current.same_process(expected))
        {
            return Err("The conversation changed before taking interactive control".into());
        }
        let detached =
            super::automations::person_directs_automation_chat(&tx, &current, did, before, now_ms)?;
        claim_agent_interaction_in(&tx, agent.id, None)?;
        if detached {
            tx.execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
                .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(detached)
    }

    pub(crate) fn agent_is_interactive(&self, id: AgentId) -> Result<bool, String> {
        agent_is_interactive_in(&self.db, id)
    }

    /// Whether `run` may be sent to `id`: nobody took the agent over, or the
    /// run is the one its chat was opened for. A run of an automation whose
    /// chat a person used, if only to answer it, isn't until then.
    pub(crate) fn agent_dispatch_is_authorized(
        &self,
        id: AgentId,
        run: RunId,
    ) -> Result<bool, String> {
        let policy: Option<(bool, Option<String>)> = self
            .db
            .query_row(
                "SELECT interactive, interactive_run
                 FROM agent_policies WHERE agent = ?1",
                [id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        if let Some((interactive, opened_for)) = policy {
            if opened_for == Some(run.to_string()) {
                return Ok(true);
            }
            if interactive {
                return Ok(false);
            }
        }
        let agent = self.agent(id)?;
        Ok(self.run_puts_chat_back(&agent, run)?.is_none())
    }

    /// Whether `turn` of provider `instance` already belongs to a non-interactive
    /// run of `agent` that ended (`Failed`, `Cancelled`, or `Interrupted`).
    ///
    /// Decides by `(instance, turn)`. Uses `finished_at` only when `refused` is
    /// true (a prompt refused before its provider bumped `turn_generation`,
    /// leaving no newer turn number to compare), since the wall clock can step.
    pub(in crate::host) fn agent_turn_ended(
        &self,
        agent: AgentId,
        instance: Uuid,
        turn: u64,
        at: u64,
        refused: bool,
    ) -> Result<bool, String> {
        let mut stmt = self
            .db
            .prepare_cached(
                "SELECT json_extract(request, '$.ended_turn')
                 FROM agent_runs
                 WHERE agent = ?1
                   AND state IN ('failed', 'cancelled', 'interrupted')
                   AND json_valid(request)
                   AND json_type(request, '$.ended_turn') = 'object'
                   AND json_extract(request, '$.ended_turn.instance') = ?2",
            )
            .map_err(|error| error.to_string())?;
        let rows = stmt
            .query_map(params![agent.to_string(), instance.to_string()], |row| {
                row.get::<_, Option<String>>(0)
            })
            .map_err(|error| error.to_string())?;
        for row in rows {
            let Some(raw) = row.map_err(|error| error.to_string())? else {
                continue;
            };
            let Ok(ended) = serde_json::from_str::<EndedTurn>(&raw) else {
                continue;
            };
            if ended.instance != instance {
                continue;
            }
            if ended.turn > turn
                || (ended.turn == turn
                    && (!refused || ended.finished_at.is_none_or(|finished| finished >= at)))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Records `finished_at` on any ended run of `agent` whose `$.ended_turn`
    /// matches `(instance, turn)` and does not yet carry `finished_at`.
    pub(in crate::host) fn note_ended_turn_finished_at(
        &mut self,
        agent: AgentId,
        instance: Uuid,
        turn: u64,
        finished_at: u64,
    ) -> Result<(), String> {
        let Ok(turn) = i64::try_from(turn) else {
            return Ok(());
        };
        let Ok(finished_at) = i64::try_from(finished_at) else {
            return Ok(());
        };
        self.db
            .execute(
                "UPDATE agent_runs
                 SET request = json_set(request, '$.ended_turn.finished_at', ?4)
                 WHERE agent = ?1
                   AND state IN ('failed', 'cancelled', 'interrupted')
                   AND json_valid(request)
                   AND json_type(request, '$.ended_turn') = 'object'
                   AND json_extract(request, '$.ended_turn.instance') = ?2
                   AND json_extract(request, '$.ended_turn.turn') = ?3
                   AND json_extract(request, '$.ended_turn.finished_at') IS NULL",
                params![agent.to_string(), instance.to_string(), turn, finished_at],
            )
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// The conversation in its provider's history that `agent` was started to
    /// go on with, if it was.
    pub(crate) fn agent_saved_conversation(
        &self,
        agent: AgentId,
    ) -> Result<Option<crate::agent_execution::Saved>, String> {
        saved_conversation::of(&self.db, agent)
    }

    /// Private launch intent commits before creating a provider. It is never
    /// part of WorkspaceModel or an adoptable UI descriptor.
    pub(crate) fn reserve_agent_launch(
        &mut self,
        id: AgentId,
        source: &HostedSession,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let agent = read_agent(&tx, id)?;
        if !is_live_agent(&tx, id)? || agent.session.is_some() {
            return Err("Agent already has a hosted session".into());
        }
        require_agent_placement(&tx, &agent)?;
        if let Some(saved) = saved_conversation::of(&tx, id)? {
            saved_conversation::require_unopened(
                &tx,
                agent.spec.provider,
                &saved.conversation,
                Some(id),
            )?;
        }
        tx.execute(
            "INSERT INTO agent_launches(agent, session_id, source) VALUES (?1, ?2, ?3)",
            params![id.to_string(), source.id().to_string(), encode(source)?],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())
    }

    /// Atomically reserves a pre-launch session for a staged claim while
    /// keeping `stage = ClaimStage::PreLaunch`. Returns `ClaimCas::Superseded`
    /// without mutating SQLite if another daemon has already reclaimed the run.
    pub(in crate::host) fn reserve_agent_launch_for_claim(
        &mut self,
        agent: AgentId,
        run: RunId,
        claim: &mut PreLaunchClaim,
        source: &HostedSession,
    ) -> Result<ClaimCas, String> {
        if claim.stage != ClaimStage::PreLaunch || claim.session_id.is_some() {
            return Ok(ClaimCas::Superseded);
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if !claim_matches_in(&tx, run, claim, ClaimStage::PreLaunch)?
            || read_agent_run(&tx, run)?.agent != agent
        {
            return Ok(ClaimCas::Superseded);
        }
        let current = read_agent(&tx, agent)?;
        if !is_live_agent(&tx, agent)? || current.session.is_some() {
            return Err("Agent already has a hosted session".into());
        }
        require_agent_placement(&tx, &current)?;
        if let Some(saved) = saved_conversation::of(&tx, agent)? {
            saved_conversation::require_unopened(
                &tx,
                current.spec.provider,
                &saved.conversation,
                Some(agent),
            )?;
        }
        tx.execute(
            "INSERT INTO agent_launches(agent, session_id, source) VALUES (?1, ?2, ?3)",
            params![agent.to_string(), source.id().to_string(), encode(source)?],
        )
        .map_err(|error| error.to_string())?;
        let mut next = claim.clone();
        next.session_id = Some(source.id());
        tx.execute(
            "UPDATE agent_runs SET request = json_set(request, '$.pre_launch_claim', json(?2)) WHERE id = ?1",
            params![run.to_string(), encode(&next)?],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        *claim = next;
        Ok(ClaimCas::Applied)
    }

    /// Durable pre-spawn fence committed immediately before creating the
    /// provider process. Once this commits, a restart takes the run back only
    /// with an adopted helper that proves the launch took no input, or where
    /// neither the disk nor the registry knows of a helper.
    pub(in crate::host) fn mark_agent_launch_spawning(
        &mut self,
        agent: AgentId,
        run: RunId,
        claim: &mut PreLaunchClaim,
    ) -> Result<ClaimCas, String> {
        let Some(sid) = claim.session_id else {
            return Ok(ClaimCas::Superseded);
        };
        if claim.stage != ClaimStage::PreLaunch {
            return Ok(ClaimCas::Superseded);
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if !claim_matches_in(&tx, run, claim, ClaimStage::PreLaunch)?
            || read_agent_run(&tx, run)?.agent != agent
        {
            return Ok(ClaimCas::Superseded);
        }
        let has_launch: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_launches WHERE agent = ?1 AND session_id = ?2)",
                params![agent.to_string(), sid.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if !has_launch {
            return Ok(ClaimCas::Superseded);
        }
        let mut next = claim.clone();
        next.stage = ClaimStage::Spawning;
        tx.execute(
            "UPDATE agent_runs SET request = json_set(request, '$.pre_launch_claim', json(?2)) WHERE id = ?1",
            params![run.to_string(), encode(&next)?],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        *claim = next;
        Ok(ClaimCas::Applied)
    }

    /// Whether the pane `card` is a managed agent's, whose pane shares its
    /// agent's ID and is titled after the agent rather than its conversation.
    pub(crate) fn is_agent_card(&self, card: crate::model::CardId) -> Result<bool, String> {
        self.db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM agents WHERE id = ?1)",
                [card.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
    }

    pub(crate) fn has_agent_launch_for_session(
        &self,
        id: crate::model::TerminalId,
    ) -> Result<bool, String> {
        self.db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_launches WHERE session_id = ?1)",
                [id.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
    }

    /// The agent whose conversation is, or is starting as, the session `id`,
    /// closed or not. A resumed conversation has a session of its own before
    /// its agent moves there, so its lineage counts too.
    pub(in crate::host) fn agent_of_session(
        &self,
        id: TerminalId,
    ) -> Result<Option<Agent>, String> {
        if let Some(agent) = agent_for_session_in(&self.db, id)? {
            return Ok(Some(agent));
        }
        let starting = self
            .db
            .query_row(
                "SELECT agents.record FROM agents JOIN agent_launches ON agent_launches.agent = agents.id
                 WHERE agent_launches.session_id = ?1",
                [id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        match starting {
            Some(record) => decode(&record).map(Some),
            None => self.agent_of_lineage(self.session_lineage(id)?.unwrap_or(Lineage(id))),
        }
    }

    /// The permission mode `agent` was asked to start with. `None` where the
    /// request named none, so that it got the mode of whoever started it, and
    /// for a saved command's agent: a command is saved with the mode it got
    /// that way. The agent's own record has the mode it got in either case.
    pub(in crate::host) fn agent_asked_mode(
        &self,
        agent: AgentId,
    ) -> Result<Option<String>, String> {
        self.db
            .query_row(
                "SELECT coalesce(json_extract(r.request, '$.destination.New.permission_mode'),
                                 json_extract(r.request, '$.destination.Saved[0].permission_mode'))
                 FROM agent_runs r WHERE r.agent = ?1
                   AND r.rowid = (SELECT min(rowid) FROM agent_runs WHERE agent = ?1)
                   AND NOT EXISTS(SELECT 1 FROM command_runs c WHERE c.run = r.id)",
                [agent.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map(Option::flatten)
            .map_err(|error| error.to_string())
    }

    /// An open agent that another agent started in the provider's
    /// `conversation`. Reopened from the provider's history, a conversation has
    /// a session no agent is in. A chat's record names its conversation. A
    /// terminal's names one it was started to resume; one seen in it later is
    /// known to its pane alone.
    pub(in crate::host) fn open_agent_started_with(
        &self,
        conversation: &str,
    ) -> Result<Option<Agent>, String> {
        self.agent_started_in(conversation, false)
    }

    /// [`Self::open_agent_started_with`], or else the closed agent that had
    /// the conversation last. Closing an agent ends what it may do but not the
    /// sandbox its conversation runs in.
    pub(in crate::host) fn open_or_closed_agent_started_with(
        &self,
        conversation: &str,
    ) -> Result<Option<Agent>, String> {
        self.agent_started_in(conversation, true)
    }

    fn agent_started_in(
        &self,
        conversation: &str,
        or_closed: bool,
    ) -> Result<Option<Agent>, String> {
        let among = if or_closed { "1" } else { "closed = 0" };
        self.agent_in(conversation, among, |agent| {
            matches!(agent.origin, Origin::Child { .. })
        })
    }

    /// The first `wanted` agent in the provider's `conversation`, open ones
    /// first, `among` those whose rows meet that condition.
    fn agent_in(
        &self,
        conversation: &str,
        among: &str,
        wanted: impl Fn(&Agent) -> bool,
    ) -> Result<Option<Agent>, String> {
        let conversation = conversation.to_lowercase();
        if conversation.is_empty() {
            return Ok(None);
        }
        let candidates = self
            .db
            .prepare_cached(&format!(
                "WITH seen(session) AS MATERIALIZED (
                     SELECT resource FROM panes
                     WHERE kind = 'terminal' AND instr(lower(descriptor), ?1) > 0
                 )
                 SELECT record, session_id IS NOT NULL AND session_id IN seen AS shown
                 FROM agents
                 WHERE {among} AND (shown OR instr(lower(record), ?1) > 0)
                 ORDER BY closed, closed * rowid DESC"
            ))
            .and_then(|mut query| {
                query
                    .query_map([&conversation], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()
            })
            .map_err(|error| error.to_string())?;
        for (record, shown) in candidates {
            let agent: Agent = decode(&record)?;
            // A prompt may name a conversation too, so only the session counts.
            if wanted(&agent)
                && (shown
                    || encode(&agent.session)?
                        .to_lowercase()
                        .contains(&conversation))
            {
                return Ok(Some(agent));
            }
        }
        Ok(None)
    }

    pub(crate) fn pending_agent_launch(
        &self,
        id: AgentId,
    ) -> Result<Option<HostedSession>, String> {
        self.db
            .query_row(
                "SELECT source FROM agent_launches WHERE agent = ?1",
                [id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .map(|record| decode(&record))
            .transpose()
    }

    /// Only a launch owner may clear this after proving no provider was
    /// created or acknowledging full teardown. A restart is never such proof.
    pub(crate) fn clear_quiescent_agent_launch(
        &mut self,
        id: AgentId,
        source: &HostedSession,
    ) -> Result<(), String> {
        self.remove_of_source(
            "SELECT source FROM agent_launches WHERE agent = ?1",
            "DELETE FROM agent_launches WHERE agent = ?1 AND source = ?2",
            &id.to_string(),
            source,
        )
    }

    /// Runs `remove` for `key` and what `select` finds saved under it, if that
    /// is exactly `source` as this version reads it. A later release may have
    /// saved more of it.
    fn remove_of_source(
        &self,
        select: &str,
        remove: &str,
        key: &str,
        source: &HostedSession,
    ) -> Result<(), String> {
        let stored: Option<String> = self
            .db
            .query_row(select, [key], |row| row.get(0))
            .optional()
            .map_err(|error| error.to_string())?;
        if let Some(stored) = stored
            && decode::<HostedSession>(&stored).is_ok_and(|kept| kept == *source)
        {
            self.db
                .execute(remove, [key, &stored])
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    /// A post-commit once-only fence, shared by interactive and scheduled
    /// dispatch. The caller performs no launch/send until this commit returns.
    /// An accepted-but-unproved run is never redispatched after a restart.
    #[cfg(test)]
    pub(crate) fn claim_agent_dispatch(
        &mut self,
        accepted: &Accepted,
        now_ms: u64,
    ) -> Result<bool, String> {
        if !accepted.created || accepted.run.state != State::Accepted {
            return Ok(false);
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let stored: String = tx
            .query_row(
                "SELECT record FROM agent_runs WHERE id = ?1",
                [accepted.run.id.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        let agent = read_agent(&tx, accepted.agent.id)?;
        if decode::<Run>(&stored)? != accepted.run
            || !same_dispatch_agent(&agent, &accepted.agent)
            || !is_live_agent(&tx, agent.id)?
        {
            return Err(
                "The accepted agent run changed before dispatch; nothing was submitted".into(),
            );
        }
        let already_claimed: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_dispatches WHERE run=?1)",
                [accepted.run.id.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        // One that waits for an agent slot is the courier's to start, once it
        // has taken one, whoever accepted it.
        if already_claimed
            || limits::is_held(&tx, accepted.run.id)?
            || holds::waits_for_newer(&tx, accepted.run.id)?
            || admission::run_waits_for_slot(&tx, accepted.run.id)?
        {
            return Ok(false);
        }
        if !Self::automation_dispatch_allowed_in(
            &tx,
            &self.validated_schema_cookie,
            accepted,
            &agent,
            now_ms,
        )? {
            tx.commit().map_err(|error| error.to_string())?;
            return Ok(false);
        }
        require_agent_placement(&tx, &agent)?;
        let claimed = tx
            .execute(
                "INSERT OR IGNORE INTO agent_dispatches(run, claimed_at) VALUES (?1, ?2)",
                params![accepted.run.id.to_string(), now_ms],
            )
            .map_err(|error| error.to_string())?
            == 1;
        if claimed {
            tx.execute(
                "UPDATE agent_runs
                 SET request = CASE WHEN json_valid(request) THEN json_remove(request, '$.pre_launch_claim') ELSE request END
                 WHERE id = ?1",
                [accepted.run.id.to_string()],
            )
            .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(claimed)
    }

    /// Staged variant of [`Self::claim_agent_dispatch`] that records a
    /// host-private [`PreLaunchClaim`] sidecar in the same transaction so a
    /// restarted daemon can safely retract provably pre-launch or pre-send runs.
    pub(in crate::host) fn claim_agent_dispatch_staged(
        &mut self,
        accepted: &Accepted,
        proof: &HostSessionProof,
        now_ms: u64,
    ) -> Result<Option<PreLaunchClaim>, String> {
        if !accepted.created || accepted.run.state != State::Accepted {
            return Ok(None);
        }
        if !proof.is_complete() {
            return Err("Staged dispatch claim requires a complete host proof".into());
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let stored: String = tx
            .query_row(
                "SELECT record FROM agent_runs WHERE id = ?1",
                [accepted.run.id.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        let run: Run = decode(&stored)?;
        let agent = read_agent(&tx, accepted.agent.id)?;
        let run_changed = run != accepted.run || run.revision != accepted.run.revision;
        let agent_changed = !same_dispatch_agent(&agent, &accepted.agent);
        let live = if run_changed || agent_changed {
            None
        } else {
            Some(is_live_agent(&tx, agent.id)?)
        };
        if run_changed || agent_changed || live == Some(false) {
            let agent_diffs = if agent_changed {
                dispatch_agent_differences(&agent, &accepted.agent)
            } else {
                Vec::new()
            };
            tracing::warn!(
                agent = %accepted.agent.id,
                run = %accepted.run.id,
                ?live,
                run_changed,
                run_state = ?run.state,
                accepted_run_state = ?accepted.run.state,
                run_revision = run.revision,
                accepted_run_revision = accepted.run.revision,
                agent_diffs = ?agent_diffs,
                "accepted agent run changed before staged dispatch claim"
            );
            return Err(
                "The accepted agent run changed before dispatch; nothing was submitted".into(),
            );
        }
        let already_claimed: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_dispatches WHERE run=?1)",
                [accepted.run.id.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if already_claimed
            || limits::is_held(&tx, accepted.run.id)?
            || holds::waits_for_newer(&tx, accepted.run.id)?
            || admission::run_waits_for_slot(&tx, accepted.run.id)?
        {
            return Ok(None);
        }
        if !Self::automation_dispatch_allowed_in(
            &tx,
            &self.validated_schema_cookie,
            accepted,
            &agent,
            now_ms,
        )? {
            tx.commit().map_err(|error| error.to_string())?;
            return Ok(None);
        }
        require_agent_placement(&tx, &agent)?;
        let claimed = tx
            .execute(
                "INSERT OR IGNORE INTO agent_dispatches(run, claimed_at) VALUES (?1, ?2)",
                params![accepted.run.id.to_string(), now_ms],
            )
            .map_err(|error| error.to_string())?
            == 1;
        if !claimed {
            tx.commit().map_err(|error| error.to_string())?;
            return Ok(None);
        }
        let claim = PreLaunchClaim {
            claim_id: Uuid::new_v4(),
            host_session_id: proof.host_session_id.clone(),
            host_incarnation: proof.host_incarnation.clone(),
            boot_id: proof.boot_id.clone(),
            revision: run.revision,
            stage: if agent.session.is_none() {
                ClaimStage::PreLaunch
            } else {
                ClaimStage::PreSend
            },
            session_id: agent.session.as_ref().map(HostedSession::id),
            actor_instance: None,
            once_name: None,
        };
        tx.execute(
            "UPDATE agent_runs SET request = json_set(request, '$.pre_launch_claim', json(?2)) WHERE id = ?1",
            params![accepted.run.id.to_string(), encode(&claim)?],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(Some(claim))
    }

    /// Prior surviving-helper send attempt preserved when a crashed
    /// [`ClaimStage::SendingRetained`] claim was retracted to `UNSENT`.
    pub(in crate::host) fn retained_send_attempt(
        &self,
        run: RunId,
    ) -> Result<Option<RetainedSendAttempt>, String> {
        retained_send_attempt_in(&self.db, run)
    }

    /// Read check verifying `claim` still owns `run` at [`ClaimStage::PreSend`]
    /// before performing side effects such as spawning a console.
    pub(in crate::host) fn validate_pre_send_claim(
        &self,
        run: RunId,
        claim: &PreLaunchClaim,
    ) -> Result<ClaimCas, String> {
        if claim_matches_in(&self.db, run, claim, ClaimStage::PreSend)? {
            Ok(ClaimCas::Applied)
        } else {
            Ok(ClaimCas::Superseded)
        }
    }

    /// Durable fence committed immediately before submitting a named (`Once`)
    /// prompt to a surviving `takes_once` retained helper. Advances the claim
    /// sidecar from [`ClaimStage::PreSend`] to [`ClaimStage::SendingRetained`]
    /// with `actor_instance` and `once_name` so a restarted daemon can verify
    /// delivery with that exact helper and reuse the exact `once_name` on
    /// crash-recovery retry.
    pub(in crate::host) fn arm_retained_send(
        &mut self,
        run: RunId,
        claim: &mut PreLaunchClaim,
        actor_instance: Uuid,
        once_name: String,
    ) -> Result<ClaimCas, String> {
        if claim.stage != ClaimStage::PreSend
            || claim.session_id.is_none()
            || claim.actor_instance.is_some()
            || claim.once_name.is_some()
            || once_name.is_empty()
        {
            return Ok(ClaimCas::Superseded);
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if !claim_matches_in(&tx, run, claim, ClaimStage::PreSend)? {
            return Ok(ClaimCas::Superseded);
        }
        let mut next = claim.clone();
        next.stage = ClaimStage::SendingRetained;
        next.actor_instance = Some(actor_instance);
        next.once_name = Some(once_name);
        tx.execute(
            "UPDATE agent_runs SET request = json_set(request, '$.pre_launch_claim', json(?2)) WHERE id = ?1",
            params![run.to_string(), encode(&next)?],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        *claim = next;
        Ok(ClaimCas::Applied)
    }

    /// Prior-incarnation, same-boot [`ClaimStage::SendingRetained`] runs whose
    /// surviving retained helper should be queried via `taken_and_pending`
    /// before deciding whether to strip the claim, defer, or retract.
    pub(in crate::host) fn pending_retained_sends(
        &self,
        current_proof: &HostSessionProof,
    ) -> Result<Vec<PendingRetainedSend>, String> {
        if !current_proof.is_complete() {
            return Ok(Vec::new());
        }
        let rows: Vec<(String, String, String, String, String)> = self
            .db
            .prepare(
                "SELECT r.id, r.record, json_extract(r.request, '$.pre_launch_claim'), a.id, a.record
                 FROM agent_runs r
                 JOIN live_agents a ON a.id = r.agent
                 WHERE r.state = 'accepted'
                   AND EXISTS(SELECT 1 FROM agent_dispatches d WHERE d.run = r.id)
                   AND CASE WHEN json_valid(r.request)
                            THEN json_type(r.request, '$.pre_launch_claim') = 'object'
                                 AND json_extract(r.request, '$.pre_launch_claim.stage') = 'sending_retained'
                            ELSE 0 END
                 ORDER BY r.rowid",
            )
            .map_err(|error| error.to_string())?
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|error| error.to_string())?;
        let mut pending = Vec::new();
        for (id_raw, run_record, claim_json, agent_id_raw, agent_record) in rows {
            let Some(run) = readable("agent_runs", &id_raw, decode::<Run>(&run_record)) else {
                continue;
            };
            if run.state != State::Accepted
                || run.started_ms.is_some()
                || run.provider_key.is_some()
            {
                continue;
            }
            let Some(agent) = readable("agents", &agent_id_raw, decode::<Agent>(&agent_record))
            else {
                continue;
            };
            if agent.closed {
                continue;
            }
            let Ok(claim) = decode::<PreLaunchClaim>(&claim_json) else {
                continue;
            };
            if claim.stage != ClaimStage::SendingRetained
                || !claim.has_valid_proof()
                || claim.matches_proof(current_proof)
                || claim.boot_id != current_proof.boot_id
                || claim.revision != run.revision
            {
                continue;
            }
            let Some(actor_instance) = claim.actor_instance else {
                continue;
            };
            let Some(once_name) = claim.once_name.clone().filter(|name| !name.is_empty()) else {
                continue;
            };
            let Some(HostedSession::Chat(bound)) = &agent.session else {
                continue;
            };
            if claim.session_id != Some(bound.id) {
                continue;
            }
            pending.push(PendingRetainedSend {
                run: run.id,
                claim,
                session: bound.id,
                actor_instance,
                once_name,
            });
        }
        Ok(pending)
    }

    /// Durable pre-send (or post-send for [`ClaimStage::SendingRetained`])
    /// fence. Removes `$.pre_launch_claim` and `$.retained_send_attempt` while
    /// keeping the `agent_dispatches` row so any crash afterward fails closed.
    pub(in crate::host) fn commit_agent_send(
        &mut self,
        run: RunId,
        claim: &PreLaunchClaim,
    ) -> Result<ClaimCas, String> {
        if !matches!(
            claim.stage,
            ClaimStage::PreSend | ClaimStage::SendingRetained
        ) {
            return Ok(ClaimCas::Superseded);
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if !claim_matches_in(&tx, run, claim, claim.stage)? {
            return Ok(ClaimCas::Superseded);
        }
        tx.execute(
            "UPDATE agent_runs
             SET request = CASE WHEN json_valid(request)
                           THEN json_remove(request, '$.pre_launch_claim', '$.retained_send_attempt')
                           ELSE request END
             WHERE id = ?1",
            [run.to_string()],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(ClaimCas::Applied)
    }

    /// Settles a deferred prior-incarnation [`ClaimStage::SendingRetained`]
    /// run once its surviving helper leaves `Pending`. Returns `Ok(true)` when
    /// the run was retracted to `UNSENT` (preserving `$.retained_send_attempt`).
    pub(in crate::host) fn settle_sending_retained(
        &mut self,
        run: RunId,
        claim: &PreLaunchClaim,
        verdict: RetainedSendVerdict,
        current_proof: &HostSessionProof,
        still_retained: bool,
    ) -> Result<bool, String> {
        if !current_proof.is_complete()
            || !claim.has_valid_proof()
            || claim.matches_proof(current_proof)
        {
            return Ok(false);
        }
        let Some(expected_actor) = claim.actor_instance else {
            return Ok(false);
        };
        let Some(once_name) = claim.once_name.as_deref().filter(|name| !name.is_empty()) else {
            return Ok(false);
        };
        match verdict {
            RetainedSendVerdict::Pending => Ok(false),
            RetainedSendVerdict::Taken => {
                let tx = self
                    .db
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|error| error.to_string())?;
                if !claim_matches_in(&tx, run, claim, ClaimStage::SendingRetained)? {
                    return Ok(false);
                }
                tx.execute(
                    "UPDATE agent_runs
                     SET request = CASE WHEN json_valid(request)
                                   THEN json_remove(request, '$.pre_launch_claim', '$.retained_send_attempt')
                                   ELSE request END
                     WHERE id = ?1",
                    [run.to_string()],
                )
                .map_err(|error| error.to_string())?;
                tx.commit().map_err(|error| error.to_string())?;
                Ok(false)
            }
            RetainedSendVerdict::Untaken => {
                if still_retained || claim.boot_id != current_proof.boot_id {
                    return Ok(false);
                }
                let tx = self
                    .db
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|error| error.to_string())?;
                let current_run = read_agent_run(&tx, run)?;
                let current_agent = read_agent(&tx, current_run.agent)?;
                if current_run.state != State::Accepted
                    || current_run.revision != claim.revision
                    || current_run.started_ms.is_some()
                    || current_run.provider_key.is_some()
                    || current_agent.closed
                    || !is_live_agent(&tx, current_agent.id)?
                    || continuation_forgone(&tx, current_run.id)?
                    || holds::waits_for_newer(&tx, current_run.id)?
                    || !claim_matches_in(&tx, current_run.id, claim, ClaimStage::SendingRetained)?
                {
                    return Ok(false);
                }
                let Some(bound) = current_agent.session.as_ref() else {
                    return Ok(false);
                };
                if claim.session_id != Some(bound.id()) {
                    return Ok(false);
                }
                let has_launch: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM agent_launches WHERE agent = ?1)",
                        [current_agent.id.to_string()],
                        |row| row.get(0),
                    )
                    .map_err(|error| error.to_string())?;
                if has_launch {
                    return Ok(false);
                }
                let attempt = RetainedSendAttempt {
                    actor_instance: expected_actor,
                    once_name: once_name.to_owned(),
                };
                take_back_for_retained_retry_in(&tx, current_run, &attempt)?;
                tx.commit().map_err(|error| error.to_string())?;
                Ok(true)
            }
        }
    }

    /// Fails closed a deferred [`ClaimStage::SendingRetained`] run whose
    /// surviving helper was lost or replaced before it could settle.
    pub(in crate::host) fn interrupt_lost_sending_retained(
        &mut self,
        run: RunId,
        claim: &PreLaunchClaim,
        now_ms: u64,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if !claim_matches_in(&tx, run, claim, ClaimStage::SendingRetained)? {
            return Ok(false);
        }
        let current = read_agent_run(&tx, run)?;
        if current.state != State::Accepted
            || current.revision != claim.revision
            || current.started_ms.is_some()
            || current.provider_key.is_some()
        {
            return Ok(false);
        }
        advance_agent_run_in(
            &tx,
            current.id,
            current.revision,
            Update::Finished {
                state: State::Interrupted,
                result: ResultSummary {
                    diagnostic: Some(
                        "The retained helper was lost before confirming whether this prompt arrived. Its effects may have occurred; inspect the conversation before sending more work."
                            .into(),
                    ),
                    ..Default::default()
                },
            },
            now_ms,
            Settler::Daemon,
            None,
        )?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// Whether `run`'s stored revision and optional host-private claim ID still
    /// match a dispatcher's expectation.
    pub(in crate::host) fn run_matches_expected(
        &self,
        run: RunId,
        expected_revision: u64,
        expected_claim: Option<Uuid>,
    ) -> Result<bool, String> {
        run_matches_expected_in(&self.db, run, expected_revision, expected_claim)
    }

    /// Whether `run` ended `Interrupted` before its prompt was ever handed to a
    /// provider.
    pub(in crate::host) fn run_interrupted_before_send(&self, run: RunId) -> Result<bool, String> {
        interrupted_before_send(&self.db, run)
    }

    pub(in crate::host) fn execution_origin(
        &self,
        authority: &Authority,
    ) -> Result<Origin, AuthorityError> {
        let Some(token) = authority.token() else {
            return Ok(Origin::User);
        };
        if token.len() != 36 || uuid::Uuid::parse_str(token).is_err() {
            return Err(AuthorityError::Denied(
                "Invalid agent session authority".into(),
            ));
        }
        // A session owns what its whole lineage started.
        let lineage: String = self
            .db
            .query_row(
                "SELECT coalesce(l.lineage, a.session_id) FROM agent_authorities a
                 LEFT JOIN session_lineages l ON l.session_id = a.session_id
                 WHERE a.token = ?1",
                [token],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| AuthorityError::Failed(error.to_string()))?
            .ok_or_else(|| {
                AuthorityError::Denied(
                    "This agent session authority is no longer registered".into(),
                )
            })?;
        Ok(Origin::Child {
            parent: Lineage(
                lineage
                    .parse()
                    .map_err(|_| "Stored agent session identity is invalid")?,
            ),
        })
    }

    /// The service also verifies this source against its live/adopted actor.
    /// A retained token alone does not prove that its issuing process survived.
    pub(in crate::host) fn checked_agent_authority_source(
        &self,
        authority: &Authority,
    ) -> Result<Option<HostedSession>, AuthorityError> {
        self.execution_origin(authority)?;
        authority
            .token()
            .map(|token| {
                let source: String = self
                    .db
                    .query_row(
                        "SELECT source FROM agent_authorities WHERE token = ?1",
                        [token],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|error| AuthorityError::Failed(error.to_string()))?
                    .ok_or_else(|| {
                        AuthorityError::Denied(
                            "This agent session authority is no longer registered".into(),
                        )
                    })?;
                decode(&source).map_err(AuthorityError::Failed)
            })
            .transpose()
    }

    /// What the process that runs or last ran `session` was given to act for
    /// it, and no other process was.
    pub(in crate::host) fn authority_given_to(
        &self,
        session: &crate::chat::Session,
    ) -> Result<Option<Authority>, String> {
        let Some((authority, stored)) = self.authority_entry_for_session(session.id)? else {
            return Ok(None);
        };
        let same = HostedSession::Chat(session.clone()).same_process(&stored);
        Ok(same.then_some(authority))
    }

    /// The authority token and recorded session currently stored for
    /// `session_id`, if any.
    pub(in crate::host) fn authority_entry_for_session(
        &self,
        session_id: TerminalId,
    ) -> Result<Option<(Authority, HostedSession)>, String> {
        let given: Option<(String, String)> = self
            .db
            .query_row(
                "SELECT token, source FROM agent_authorities WHERE session_id = ?1",
                [session_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        given
            .map(|(token, source)| Ok((Authority::session(token), decode(&source)?)))
            .transpose()
    }

    /// The session that each authority still registered was given to.
    pub(in crate::host) fn authorities_given(
        &self,
    ) -> Result<std::collections::HashMap<String, TerminalId>, String> {
        let mut statement = self
            .db
            .prepare_cached("SELECT token, session_id FROM agent_authorities")
            .map_err(|error| error.to_string())?;
        let given = statement
            .query_map([], |row| Ok((row.get(0)?, row.get::<_, String>(1)?)))
            .map_err(|error| error.to_string())?;
        given
            .map(|row| {
                let (token, session) = row.map_err(|error| error.to_string())?;
                let session = session
                    .parse()
                    .map_err(|_| "Stored agent session identity is invalid".to_owned())?;
                Ok((token, session))
            })
            .collect()
    }

    /// The provider that an earlier daemon ran `session` in has ended. It is
    /// kept here because the next start replaces what told, even one that
    /// fails, and the session then still names that daemon.
    pub(in crate::host) fn provider_ended(&mut self, session: &crate::chat::Session) {
        if let Some(proof) = &session.proof {
            self.ended_providers.insert(session.id, proof.clone());
        }
    }

    /// Whether [`Self::provider_ended`] was told of `session`'s provider.
    pub(in crate::host) fn has_provider_ended(&self, session: &crate::chat::Session) -> bool {
        session.proof.is_some() && self.ended_providers.get(&session.id) == session.proof.as_ref()
    }

    /// Retirement is exact-source fenced: a late close from the old daemon
    /// incarnation cannot revoke the authority of its authenticated successor.
    pub(crate) fn retire_agent_authority(&mut self, source: &HostedSession) -> Result<(), String> {
        self.remove_of_source(
            "SELECT source FROM agent_authorities WHERE session_id = ?1",
            "DELETE FROM agent_authorities WHERE session_id = ?1 AND source = ?2",
            &source.id().to_string(),
            source,
        )
    }

    /// [`Self::retire_agent_authority`] after confirmed teardown. `by_process`
    /// also retires a capability recorded for the same process under older
    /// conversation metadata, as [`Self::retire_agent_process`] does; a close
    /// that proves its process gone without a receipt has no fresher record.
    pub(crate) fn retire_agent_process_authority(
        &mut self,
        source: &HostedSession,
        by_process: bool,
    ) -> Result<(), String> {
        if !by_process {
            return self.retire_agent_authority(source);
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let stored: Option<String> = tx
            .query_row(
                "SELECT source FROM agent_authorities WHERE session_id = ?1",
                [source.id().to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        if let Some(stored) = stored
            && source.same_process(&decode::<HostedSession>(&stored)?)
        {
            tx.execute(
                "DELETE FROM agent_authorities WHERE session_id = ?1 AND source = ?2",
                params![source.id().to_string(), stored],
            )
            .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(|error| error.to_string())
    }

    /// Invoked only after holder authentication and a successful adoption of
    /// this exact retained source. This CAS rotates only host proof, retaining
    /// the capability already inherited by the surviving process and tools.
    #[cfg(test)]
    pub(crate) fn adopt_agent_authority(
        &mut self,
        source: &HostedSession,
        successor: &HostedSession,
    ) -> Result<bool, String> {
        let mut normalized = successor.clone();
        match (&mut normalized, source) {
            (HostedSession::Terminal(next), HostedSession::Terminal(old)) => {
                if next.continuity.live_proof().is_none() || old.continuity.live_proof().is_none() {
                    return Err(
                        "Only proved live terminal lineage can preserve agent authority".into(),
                    );
                }
                next.continuity = old.continuity.clone();
            }
            (HostedSession::Chat(next), HostedSession::Chat(old)) => {
                if next.proof.as_ref().is_none_or(|proof| !proof.is_complete())
                    || old.proof.as_ref().is_none_or(|proof| !proof.is_complete())
                {
                    return Err(
                        "Only proved native chat lineage can preserve agent authority".into(),
                    );
                }
                next.proof = old.proof.clone();
            }
            _ => {
                return Err("Agent authority cannot change session surface during adoption".into());
            }
        }
        if normalized != *source {
            return Err("Agent authority adoption changed the retained session identity".into());
        }
        self.db
            .execute(
                "UPDATE agent_authorities SET source = ?3 WHERE session_id = ?1 AND source = ?2",
                params![source.id().to_string(), encode(source)?, encode(successor)?],
            )
            .map(|changed| changed == 1)
            .map_err(|error| error.to_string())
    }

    /// Only an actual newly spawned session or a proved exact reattachment can
    /// call this. The token never appears in `Agent` or its public descriptor.
    #[cfg(test)]
    pub(crate) fn register_agent_authority(
        &mut self,
        session: &HostedSession,
    ) -> Result<Authority, String> {
        self.register_authority(session, false)
    }

    /// A fresh process cannot reuse the capability of an exited same-ID
    /// process. Authenticated holder adoption uses the proof-fenced CAS.
    pub(crate) fn fresh_agent_authority(
        &mut self,
        session: &HostedSession,
    ) -> Result<Authority, String> {
        self.register_authority(session, true)
    }

    /// Record the used-ID fence before any window can save a proofless
    /// recipe. Only this connection remembers which IDs have yet to start.
    pub(crate) fn reserve_terminal_ids(&mut self) -> Result<Vec<TerminalId>, String> {
        use crate::terminal_ipc::TERMINAL_ID_BATCH_SIZE;
        // Closed windows and lost replies can leave unused reservations.
        // Eviction only drops the optimization. The fence is permanent.
        const MAX_OUTSTANDING: usize = 32 * TERMINAL_ID_BATCH_SIZE;
        let started = std::time::Instant::now();
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        super::schema::require_current_with_cache(&tx, &self.validated_schema_cookie)?;
        let mut ids = Vec::with_capacity(TERMINAL_ID_BATCH_SIZE);
        {
            let mut insert = tx
                .prepare(
                    "INSERT INTO session_lineages(session_id, lineage)
                     SELECT ?1, ?1
                     WHERE NOT EXISTS(SELECT 1 FROM session_lineages WHERE session_id = ?1 OR lineage = ?1)
                       AND NOT EXISTS(SELECT 1 FROM terminal_owners WHERE lineage = ?1)",
                )
                .map_err(|error| error.to_string())?;
            for _ in 0..TERMINAL_ID_BATCH_SIZE {
                let id = TerminalId::new();
                if insert
                    .execute([id.to_string()])
                    .map_err(|error| error.to_string())?
                    != 1
                {
                    return Err("Generated terminal ID was already used".into());
                }
                ids.push(id);
            }
        }
        tx.commit().map_err(|error| error.to_string())?;
        self.reserved_terminal_ids.extend(&ids);
        let excess = self
            .reserved_terminal_ids
            .len()
            .saturating_sub(MAX_OUTSTANDING);
        self.reserved_terminal_ids.drain(..excess);
        tracing::debug!(target: "cagents::pane_open", stage = "id_batch_saved", elapsed_us = started.elapsed().as_micros());
        Ok(ids)
    }

    pub(crate) fn fresh_terminal_authority(
        &mut self,
        session: crate::model::TerminalSession,
        reservation_eligible: bool,
    ) -> Result<Authority, String> {
        let reserved = self
            .reserved_terminal_ids
            .iter()
            .position(|id| *id == session.id)
            .and_then(|index| self.reserved_terminal_ids.remove(index))
            .is_some()
            && reservation_eligible;
        let id = session.id;
        let started = std::time::Instant::now();
        let session = HostedSession::Terminal(session);
        let authority = if reserved {
            // A daemon crash leaves this WAL commit available to same-boot
            // holder adoption. Power loss can discard it, but the preissued
            // self-lineage still bars scoped starts from reusing the ID.
            self.commit_without_sync(|tx| {
                let fenced: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM session_lineages WHERE session_id = ?1 AND lineage = ?1)",
                        [id.to_string()],
                        |row| row.get(0),
                    )
                    .map_err(|error| error.to_string())?;
                if !fenced {
                    return Err("Terminal ID reservation lost its durable fence".into());
                }
                Self::insert_authority(tx, &session, &id.to_string())
            })
        } else {
            self.fresh_agent_authority(&session)
        };
        tracing::debug!(target: "cagents::pane_open", stage = "authority_written", terminal = %id, reserved, elapsed_us = started.elapsed().as_micros());
        authority
    }

    /// Whether this daemon reserved `id` and nothing has started under it.
    pub(crate) fn terminal_id_unused(&self, id: TerminalId) -> bool {
        self.reserved_terminal_ids.contains(&id)
    }

    /// The authority for the only start `session` may ever have, or None if
    /// its reservation is spent or another daemon's. It is spent before the
    /// process starts, so a start that fails halfway isn't tried again.
    pub(crate) fn only_start_authority(
        &mut self,
        session: crate::model::TerminalSession,
    ) -> Result<Option<Authority>, String> {
        let Some(index) = self
            .reserved_terminal_ids
            .iter()
            .position(|id| *id == session.id)
        else {
            return Ok(None);
        };
        let authority = self.fresh_agent_authority(&HostedSession::Terminal(session))?;
        self.reserved_terminal_ids.remove(index);
        Ok(Some(authority))
    }

    /// An agent may claim only an unused ID. Recheck inside the writer
    /// transaction because another connection may have reserved it since
    /// admission. Record the capability, ID fence and owner together.
    pub(crate) fn fresh_scoped_terminal_authority(
        &mut self,
        session: crate::model::TerminalSession,
        owner: Lineage,
    ) -> Result<Option<Authority>, String> {
        let id = session.id;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if super::lineage::lineage_recorded_in(&tx, id)? {
            return Ok(None);
        }
        let authority = Self::register_authority_in(&tx, &HostedSession::Terminal(session), true)?;
        super::terminal_owners::own_terminal_in(&tx, Lineage(id), owner)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(Some(authority))
    }

    fn register_authority(
        &mut self,
        session: &HostedSession,
        fresh: bool,
    ) -> Result<Authority, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let authority = Self::register_authority_in(&tx, session, fresh)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(authority)
    }

    fn register_authority_in(
        tx: &Transaction<'_>,
        session: &HostedSession,
        fresh: bool,
    ) -> Result<Authority, String> {
        let id = session.id().to_string();
        if fresh {
            tx.execute("DELETE FROM agent_authorities WHERE session_id = ?1", [&id])
                .map_err(|error| error.to_string())?;
        }
        let existing: Option<(String, String)> = tx
            .query_row(
                "SELECT token, source FROM agent_authorities WHERE session_id = ?1",
                [&id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        if let Some((token, source)) = existing {
            if decode::<HostedSession>(&source)? != *session {
                return Err("Agent session authority does not match the live descriptor".into());
            }
            return Ok(Authority::session(token));
        }
        let authority = Self::insert_authority(tx, session, &id)?;
        // A session not recorded as a successor starts its own lineage; one
        // that was keeps it, through every later process under its ID.
        tx.execute(
            "INSERT OR IGNORE INTO session_lineages(session_id, lineage) VALUES (?1, ?1)",
            [&id],
        )
        .map_err(|error| error.to_string())?;
        Ok(authority)
    }

    fn insert_authority(
        tx: &Transaction<'_>,
        session: &HostedSession,
        id: &str,
    ) -> Result<Authority, String> {
        let token = uuid::Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO agent_authorities(token, session_id, source) VALUES (?1, ?2, ?3)",
            params![token, id, encode(session)?],
        )
        .map_err(|error| error.to_string())?;
        Ok(Authority::session(token))
    }

    /// The earliest unfinished run of the agent ahead of `run`, which `run`
    /// waits behind: one accepted before it, unless `run` interrupted the
    /// agent's work and so went ahead of what still waited unsent
    /// ([`Self::submit_agent_next`]).
    pub(crate) fn run_ahead_of(&self, run: RunId) -> Result<Option<RunId>, String> {
        self.db
            .query_row(
                &format!(
                    "SELECT e.id FROM agent_runs r JOIN agent_runs e ON e.agent = r.agent
                     WHERE r.id = ?1 AND e.rowid < r.rowid AND {NOT_FINISHED}
                     ORDER BY e.rowid LIMIT 1"
                ),
                [run.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .map(|id| id.parse().map_err(|_| "Invalid stored run ID".to_string()))
            .transpose()
    }

    /// Each open agent's next queued prompt that nothing waits ahead of: an
    /// unsent accepted run, the agent's earliest unfinished one, unless it
    /// is held at a usage limit, needs a later version of cagents, or its
    /// automation's scheduler starts it. What the person started comes first,
    /// then the caller with the least unfinished work, so that one that starts
    /// agents without end can't keep a free slot from the others, and then the
    /// oldest. A run that can't be read, or whose agent can't, stays queued,
    /// and what the agent has behind it does too.
    pub(crate) fn queued_agent_runs(&self) -> Result<Vec<Accepted>, String> {
        let mut query = self
            .db
            .prepare(&format!(
                "SELECT r.record, a.record, r.id, a.id
                 FROM agent_runs r JOIN live_agents a ON a.id = r.agent
                 WHERE {UNSENT} AND NOT ({SCHEDULED}) AND NOT ({held}) AND NOT {newer}
                   AND NOT EXISTS(SELECT 1 FROM agent_runs e WHERE e.agent = r.agent
                       AND e.rowid < r.rowid AND {NOT_FINISHED})
                 ORDER BY r.origin <> ?1, (SELECT count(*) FROM agent_runs o WHERE o.origin = r.origin
                       AND o.state IN ('accepted', 'running', 'waiting')), r.rowid",
                held = limits::HELD,
                newer = holds::WAITS_FOR_NEWER,
            ))
            .map_err(|e| e.to_string())?;
        let rows = query
            .query_map([encode(&Origin::User)?], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|e| e.to_string())?;
        Ok(rows
            .iter()
            .filter_map(|(run, agent, run_id, agent_id)| {
                Some(Accepted {
                    agent: readable("agents", agent_id, decode(agent))?,
                    run: readable("agent_runs", run_id, decode(run))?,
                    created: true,
                })
            })
            .collect())
    }

    /// Refuses a new agent whose place was closed while it waited to start.
    pub(crate) fn require_agent_place(&self, agent: &Agent) -> Result<(), String> {
        require_agent_placement(&self.db, agent)
    }

    /// Returns a claimed run to its agent's queue: its dispatcher found the
    /// provider busy before it sent anything. Only an accepted run qualifies.
    #[cfg(test)]
    pub(crate) fn release_agent_dispatch(&mut self, run: RunId) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let id = run.to_string();
        let deleted = tx
            .execute(
                "DELETE FROM agent_dispatches WHERE run = ?1
                 AND EXISTS(SELECT 1 FROM agent_runs WHERE id = ?1 AND state = 'accepted')",
                [&id],
            )
            .map_err(|error| error.to_string())?
            == 1;
        if deleted {
            tx.execute(
                "UPDATE agent_runs
                 SET stop_asked = 0,
                     request = CASE WHEN json_valid(request) THEN json_remove(request, '$.pre_launch_claim') ELSE request END
                 WHERE id = ?1",
                [&id],
            )
            .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(deleted)
    }

    /// Claim-fenced variant of [`Self::release_agent_dispatch`]: a superseded
    /// dispatcher cannot release a newer daemon's claim.
    pub(in crate::host) fn release_agent_dispatch_for_claim(
        &mut self,
        run: RunId,
        expected_claim: Option<&PreLaunchClaim>,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let id = run.to_string();
        if let Some(claim) = expected_claim {
            if !claim_matches_in(&tx, run, claim, claim.stage)? {
                return Ok(false);
            }
        } else {
            let unstaged_accepted: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM agent_runs WHERE id = ?1 AND state = 'accepted'
                     AND (NOT json_valid(request)
                          OR CASE WHEN json_valid(request)
                                  THEN json_type(request, '$.pre_launch_claim') IS NULL
                                  ELSE 0 END))",
                    [&id],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            if !unstaged_accepted {
                return Ok(false);
            }
        }
        let deleted = tx
            .execute(
                "DELETE FROM agent_dispatches WHERE run = ?1
                 AND EXISTS(SELECT 1 FROM agent_runs WHERE id = ?1 AND state = 'accepted')",
                [&id],
            )
            .map_err(|error| error.to_string())?
            == 1;
        if deleted {
            tx.execute(
                "UPDATE agent_runs
                 SET stop_asked = 0,
                     request = CASE WHEN json_valid(request) THEN json_remove(request, '$.pre_launch_claim') ELSE request END
                 WHERE id = ?1",
                [&id],
            )
            .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(deleted)
    }

    /// Whether `run` waits in its agent's queue, proved unsent.
    pub(crate) fn agent_run_is_queued(&self, run: RunId) -> Result<bool, String> {
        run_is_unsent(&self.db, run).map_err(Into::into)
    }

    /// Whether `run` is a message its agent takes as a run, rather than a
    /// prompt its owner gave.
    pub(crate) fn run_is_message(&self, run: RunId) -> Result<bool, String> {
        self.db
            .query_row(
                "SELECT substr(idempotency_key, 1, length(?2)) = ?2 FROM agent_runs WHERE id = ?1",
                params![run.to_string(), crate::agent_execution::MESSAGE_RUN_KEY],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
    }

    /// The agent's unfinished runs, earliest first.
    pub(crate) fn unfinished_agent_runs(&self, agent: AgentId) -> Result<Vec<Run>, String> {
        let mut query = self
            .db
            .prepare(
                "SELECT record FROM agent_runs WHERE agent = ?1
                 AND state IN ('accepted', 'running', 'waiting') ORDER BY rowid",
            )
            .map_err(|e| e.to_string())?;
        let records = query
            .query_map([agent.to_string()], |row| row.get::<_, String>(0))
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|e| e.to_string())?;
        records.iter().map(|record| decode(record)).collect()
    }

    pub(crate) fn agent_run(&self, id: RunId) -> Result<Run, String> {
        Ok(read_agent_run(&self.db, id)?)
    }

    pub(crate) fn agent(&self, id: AgentId) -> Result<Agent, String> {
        Ok(read_agent(&self.db, id)?)
    }

    /// Match durable agent, session and lineage IDs without loading records.
    pub(in crate::host) fn open_agent_bindings_with_id_prefix(
        &self,
        prefix: &str,
    ) -> Result<Vec<(TerminalId, Lineage)>, String> {
        // Canonical UUIDs contain only ASCII digits, hyphens and a-f.
        let upper = format!("{prefix}g");
        self.agent_bindings_for_alias(
            "WITH matched(session_id) AS (
                    SELECT session_id FROM live_agents WHERE id >= ?1 AND id < ?2
                    UNION
                    SELECT session_id FROM live_agents
                        WHERE session_id >= ?1 AND session_id < ?2
                    UNION
                    SELECT a.session_id FROM session_lineages l JOIN live_agents a USING (session_id)
                        WHERE l.lineage >= ?1 AND l.lineage < ?2
                 )
                 SELECT matched.session_id, coalesce(l.lineage, matched.session_id)
                 FROM matched LEFT JOIN session_lineages l USING (session_id)
                 WHERE matched.session_id IS NOT NULL",
            params![prefix, upper],
        )
    }

    pub(in crate::host) fn open_agent_console_bindings_with_provider_prefix(
        &self,
        prefix: &str,
    ) -> Result<Vec<(TerminalId, Lineage)>, String> {
        let mut upper = prefix.as_bytes().to_vec();
        let Some(last) = upper.last_mut() else {
            return Ok(Vec::new());
        };
        // A UTF-8 byte is always below 255. Incrementing the last byte gives
        // an exclusive bound even if it would not be valid UTF-8 text.
        *last += 1;
        self.agent_bindings_for_alias(
            &format!(
                "SELECT agents.session_id, coalesce(l.lineage, agents.session_id)
                 FROM agents LEFT JOIN session_lineages l USING (session_id)
                 WHERE {OPEN_BOUND_CONSOLE} AND EXISTS(SELECT 1 FROM live_agents WHERE id=agents.id)
                   AND {CONSOLE_PROVIDER_ID} >= ?1
                   AND {CONSOLE_PROVIDER_ID} < ?2"
            ),
            params![prefix.as_bytes(), upper],
        )
    }

    fn agent_bindings_for_alias(
        &self,
        sql: &str,
        parameters: impl rusqlite::Params,
    ) -> Result<Vec<(TerminalId, Lineage)>, String> {
        let mut statement = self
            .db
            .prepare_cached(sql)
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map(parameters, |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| error.to_string())?;
        rows.map(|row| {
            let (session, lineage) = row.map_err(|error| error.to_string())?;
            let session = session
                .parse()
                .map_err(|_| "Stored agent session ID is invalid".to_owned())?;
            let lineage = lineage
                .parse()
                .map(Lineage)
                .map_err(|_| "Stored session lineage is invalid".to_owned())?;
            Ok((session, lineage))
        })
        .collect()
    }

    #[cfg(test)]
    pub(crate) fn execution_sequence(&self) -> Result<u64, String> {
        self.db
            .query_row("SELECT sequence FROM metadata WHERE key = 0", [], |row| {
                row.get(0)
            })
            .map_err(|error| error.to_string())
    }

    pub(crate) fn validate_agent_dispatch(&self, accepted: &Accepted) -> Result<Agent, String> {
        let agent = self.agent(accepted.agent.id)?;
        let run = self.agent_run(accepted.run.id)?;
        let run_changed = run != accepted.run;
        let agent_changed = !same_dispatch_agent(&agent, &accepted.agent);
        if agent.closed || run_changed || agent_changed {
            let agent_diffs = if agent_changed {
                dispatch_agent_differences(&agent, &accepted.agent)
            } else {
                Vec::new()
            };
            tracing::warn!(
                agent = %accepted.agent.id,
                run = %accepted.run.id,
                closed = agent.closed,
                run_changed,
                run_state = ?run.state,
                accepted_run_state = ?accepted.run.state,
                run_revision = run.revision,
                accepted_run_revision = accepted.run.revision,
                agent_diffs = ?agent_diffs,
                "accepted execution changed before provider dispatch"
            );
            return Err("The accepted execution changed before provider dispatch".into());
        }
        require_agent_placement(&self.db, &agent)?;
        Ok(agent)
    }

    pub(crate) fn agent_request(&self, run: RunId) -> Result<Submit, String> {
        let request: String = self
            .db
            .query_row(
                "SELECT request FROM agent_runs WHERE id = ?1",
                [run.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        decode(&request)
    }

    /// The images and files `run`'s prompt carries. They are kept beside the
    /// request rather than in it: a repeat, whose files are kept at other
    /// paths, is the same request. A daemon from before them ignores them.
    pub(crate) fn agent_request_attachments(
        &self,
        run: RunId,
    ) -> Result<Vec<crate::chat::Attachment>, String> {
        let attachments: Option<String> = self
            .db
            .query_row(
                "SELECT json_extract(request, '$.attachments') FROM agent_runs WHERE id = ?1",
                [run.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        attachments.map_or_else(|| Ok(Vec::new()), |attachments| decode(&attachments))
    }

    /// How firmly `agent` holds to its account, by whether the request that
    /// created it, or its automation, named one. `None` where neither says.
    pub(crate) fn agent_hold(&self, agent: &Agent) -> Result<Option<Hold>, String> {
        agent_hold(&self.db, agent)
    }

    /// Whether nothing of `agent` was ever handed to its provider. A launch
    /// that is under way, or that failed, counts as a start.
    pub(crate) fn agent_never_started(&self, agent: &Agent) -> Result<bool, String> {
        if agent.session.is_some() || agent.console.is_some() {
            return Ok(false);
        }
        self.db
            .query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM agent_runs r
                     JOIN agent_dispatches d ON d.run = r.id WHERE r.agent = ?1)",
                [agent.id.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
    }

    pub(crate) fn latest_agent_run(&self, agent: AgentId) -> Result<Run, String> {
        let record: String = self
            .db
            .query_row(
                "SELECT record FROM agent_runs WHERE agent = ?1 ORDER BY rowid DESC LIMIT 1",
                [agent.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        decode(&record)
    }

    /// Whether the provider also exited in the middle of the run its agent was
    /// sent before `run`.
    pub(crate) fn provider_exited_before(&self, run: &Run) -> Result<bool, String> {
        let before: Option<String> = self
            .db
            .query_row(
                "SELECT record FROM agent_runs
                 WHERE agent = ?1 AND rowid < (SELECT rowid FROM agent_runs WHERE id = ?2)
                   AND json_extract(record, '$.started_ms') IS NOT NULL
                 ORDER BY rowid DESC LIMIT 1",
                [run.agent.to_string(), run.id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let before = before.map(|record| decode::<Run>(&record)).transpose()?;
        Ok(before.is_some_and(|run| run.provider_exit().is_some()))
    }

    /// The ID and state of the agent's latest run, without its record, or
    /// `None` for an agent that has no run. One that is over in a state this
    /// version has no word for is none either, since a listing asks for that of
    /// each agent.
    pub(crate) fn latest_agent_run_state(
        &self,
        agent: AgentId,
    ) -> Result<Option<(RunId, State)>, String> {
        let Some((run, state)) = self
            .db
            .prepare_cached(
                "SELECT id, state FROM agent_runs WHERE agent = ?1 ORDER BY rowid DESC LIMIT 1",
            )
            .and_then(|mut query| {
                query
                    .query_row([agent.to_string()], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .optional()
            })
            .map_err(|error| error.to_string())?
        else {
            return Ok(None);
        };
        self.known_run_state(&run, &state)
    }

    /// The run `id` and the state `saved` of it. In one that only a later
    /// version has a word for it counts as under way until it is over, so that
    /// nobody ends it without being told of it.
    fn known_run_state(&self, id: &str, saved: &str) -> Result<Option<(RunId, State)>, String> {
        let state = State::from_key(saved).ok_or("Stored agent run state is invalid");
        let state = match readable("agent_runs", id, state) {
            Some(state) => state,
            None if self.run_is_over(id)? => return Ok(None),
            None => State::Running,
        };
        let id = id.parse().map_err(|_| "Stored agent run ID is invalid")?;
        Ok(Some((id, state)))
    }

    fn run_is_over(&self, id: &str) -> Result<bool, String> {
        self.db
            .query_row(
                "SELECT CASE WHEN json_valid(record)
                             THEN json_extract(record, '$.finished_ms') IS NOT NULL
                             ELSE 0 END
                 FROM agent_runs WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
    }

    /// The first failed run can still supply its original prompt when every
    /// later run ended before even being admitted to a provider dispatcher.
    pub(in crate::host) fn initial_run_before_dispatch_of_later_work(
        &self,
        agent: AgentId,
        origin: &Origin,
    ) -> Result<Option<(Run, Submit)>, String> {
        self.db
            .query_row(
                "SELECT first.record, first.request FROM agent_runs first
                 WHERE first.agent = ?1 AND first.origin = ?2 AND first.state = 'failed'
                   AND first.rowid = (SELECT MIN(rowid) FROM agent_runs WHERE agent = ?1)
                   AND NOT EXISTS (
                       SELECT 1 FROM agent_runs later WHERE later.agent = ?1 AND later.rowid > first.rowid
                         AND (later.state NOT IN ('failed', 'cancelled')
                              OR json_extract(later.record, '$.started_ms') IS NOT NULL
                              OR json_extract(later.record, '$.provider_key') IS NOT NULL
                              OR EXISTS (SELECT 1 FROM agent_dispatches d WHERE d.run = later.id))
                   )",
                params![agent.to_string(), encode(origin)?],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?
            .map(|(run, request)| Ok((decode(&run)?, decode(&request)?)))
            .transpose()
    }

    /// The unacknowledged interruption, if it is blocking work, or the
    /// latest run.
    pub(crate) fn standing_agent_run(&self, agent: AgentId) -> Result<Run, String> {
        let record: String = self.standing_agent_run_value(agent, "r.record", |row| row.get(0))?;
        decode(&record)
    }

    /// The ID and state of [`Self::standing_agent_run`], without its record.
    /// `None` where it is over in a state this version has no word for, as for
    /// [`Self::latest_agent_run_state`].
    pub(crate) fn standing_agent_run_state(
        &self,
        agent: AgentId,
    ) -> Result<Option<(RunId, State)>, String> {
        let (run, state): (String, String) =
            self.standing_agent_run_value(agent, "r.id, r.state", |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        self.known_run_state(&run, &state)
    }

    fn standing_agent_run_value<T>(
        &self,
        agent: AgentId,
        columns: &str,
        read: impl FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<T, String> {
        self.db
            .prepare_cached(&format!(
                "SELECT {columns} FROM agent_runs r WHERE r.agent = ?1
                 ORDER BY ({UNACKNOWLEDGED_INTERRUPTION}) DESC, r.rowid DESC LIMIT 1"
            ))
            .and_then(|mut query| query.query_row([agent.to_string()], read))
            .map_err(|error| error.to_string())
    }

    pub(crate) fn agents(&self, origin: Option<&Origin>) -> Result<Vec<Agent>, String> {
        self.agents_from("live_agents", origin)
    }

    fn agents_from(&self, source: &str, origin: Option<&Origin>) -> Result<Vec<Agent>, String> {
        let origin = origin.map(encode).transpose()?;
        let mut statement = self
            .db
            .prepare_cached(&format!(
                "SELECT id, record FROM {source} WHERE (?1 IS NULL OR origin=?1)
                 ORDER BY rowid DESC LIMIT 1024"
            ))
            .map_err(|error| error.to_string())?;
        read_list("agents", &mut statement, [origin])?.collect()
    }

    /// The open agents hosting any of `sessions`, each read by its session.
    pub(crate) fn agents_hosting(
        &self,
        sessions: impl IntoIterator<Item = TerminalId>,
    ) -> Result<Vec<Agent>, String> {
        let mut statement = self
            .db
            .prepare_cached("SELECT id, record FROM live_agents WHERE session_id = ?1")
            .map_err(|error| error.to_string())?;
        let mut agents = Vec::new();
        for session in sessions.into_iter().collect::<BTreeSet<_>>() {
            for agent in read_list("agents", &mut statement, [session.to_string()])? {
                agents.push(agent?);
            }
        }
        Ok(agents)
    }

    #[cfg(test)]
    pub(super) fn workspace_agents(&self) -> Result<Vec<Agent>, String> {
        self.workspace_agents_for_schema(super::SCHEMA_VERSION)
    }

    pub(super) fn workspace_agents_for_schema(&self, version: u32) -> Result<Vec<Agent>, String> {
        let mut agents = self.agents_from(&live_agent_source(version), None)?;
        if version >= super::WORKSPACE_AGENT_VISIBILITY_SCHEMA {
            for agent in &mut agents {
                super::automations::project_agent_in_workspace(&self.db, agent)?;
            }
        }
        Ok(agents)
    }

    /// Mailbox name resolution needs every open match, including agents
    /// outside the bounded workspace model.
    pub(in crate::host) fn agents_named(&self, name: &str) -> Result<Vec<Agent>, String> {
        let mut statement = self
            .db
            .prepare_cached(
                "SELECT record FROM live_agents WHERE json_extract(record, '$.name') = ?1
                 ORDER BY id",
            )
            .map_err(|error| error.to_string())?;
        let records = statement
            .query_map([name], |row| row.get::<_, String>(0))
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|error| error.to_string())?;
        records.iter().map(|record| decode(record)).collect()
    }

    /// Presentation identities come from each agent's first accepted task,
    /// even when its provider has never been attached by a window, or from the
    /// saved conversation it went on with or the saved command that started it.
    /// A bot's agent whose task names nothing goes by its bot.
    /// Later runs and provider titles do not rename the original delegated
    /// task.
    #[cfg(test)]
    pub(crate) fn agent_labels(&self) -> Result<Vec<(AgentId, String)>, String> {
        self.agent_labels_for_schema(super::SCHEMA_VERSION)
    }

    pub(super) fn agent_labels_for_schema(
        &self,
        version: u32,
    ) -> Result<Vec<(AgentId, String)>, String> {
        let source = live_agent_source(version);
        let mut query = self
            .db
            .prepare_cached(&format!(
                "SELECT a.id, a.record, r.id, r.request, {title} FROM {source} a LEFT JOIN agent_runs r
                 ON r.rowid=(SELECT min(first.rowid) FROM agent_runs first WHERE first.agent=a.id)
             ORDER BY a.rowid DESC LIMIT 1024",
                title = super::command_runs::run_title_column(version),
            ))
            .map_err(|error| error.to_string())?;
        let rows = query
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            })
            .map_err(|error| error.to_string())?;
        let mut labels = Vec::new();
        for row in rows {
            let (id, agent, run, request, command) = row.map_err(|error| error.to_string())?;
            let Some(agent) = readable("agents", &id, decode::<Agent>(&agent)) else {
                continue;
            };
            if let Some(title) = command.as_deref().and_then(super::command_runs::run_title) {
                labels.push((agent.id, title));
                continue;
            }
            let request = run.zip(request).and_then(|(run, request)| {
                readable("agent_runs", &run, decode::<Submit>(&request))
            });
            let name = agent.name.as_deref().unwrap_or_default();
            let task = request.as_ref().map(Submit::subject);
            let bot = match agent.origin {
                Origin::Automation { id } => super::chat_names::bot_named(&self.db, id, name, task)
                    .map_err(|error| error.to_string())?,
                _ => None,
            };
            labels.push((
                agent.id,
                bot.unwrap_or_else(|| crate::agent_execution::agent_label(name, task)),
            ));
        }
        Ok(labels)
    }

    /// Bind the daemon-issued descriptor once. Adoption may later replace it
    /// only after independently validating the exact prior descriptor lineage.
    pub(crate) fn bind_agent(
        &mut self,
        id: AgentId,
        expected: Option<&HostedSession>,
        mut session: HostedSession,
    ) -> Result<Agent, String> {
        let mut tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut agent = read_agent(&tx, id)?;
        if !is_live_agent(&tx, id)? || agent.session.as_ref() != expected {
            return Err("The agent session changed before attachment was saved".into());
        }
        let pending: Option<String> = tx
            .query_row(
                "SELECT source FROM agent_launches WHERE agent = ?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if let Some(pending) = pending {
            let pending = decode::<HostedSession>(&pending)?;
            if !pending.same_process(&session) {
                return Err("The provider does not match the committed launch intent".into());
            }
            // Confirmation can commit after startup captured its reply but
            // before this binding. Keep the authenticated pending identity;
            // an older reply must not erase it from the agent and its pane.
            if let (HostedSession::Chat(current), HostedSession::Chat(learned)) =
                (&mut session, &pending)
                && current.launch.session_id.is_none()
                && confirmed_identity_update(current, learned)
            {
                current.launch.session_id = learned.launch.session_id.clone();
                current.native_continuity = learned.native_continuity.clone();
            }
        }
        require_agent_placement(&tx, &agent)?;
        // A pane written from the launch before its provider named the thread
        // learns the ID with the agent, in this transaction.
        // It is a repair, so a pane that cannot be read or written leaves the
        // binding to stand without it; the sequence advances below.
        if let HostedSession::Chat(bound) = &session {
            save_pane_identity_aside(&mut tx, bound)?;
        }
        agent.session = Some(session);
        tx.execute(
            "DELETE FROM agent_launches WHERE agent = ?1",
            [id.to_string()],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
            [],
        )
        .map_err(|error| error.to_string())?;
        tx.execute(
            "UPDATE agents SET record = ?2, session_id = ?3 WHERE id = ?1",
            params![
                id.to_string(),
                agent_over_stored(&tx, &agent)?,
                agent
                    .session
                    .as_ref()
                    .map(|session| session.id().to_string())
            ],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(agent)
    }

    /// Claim-fenced variant of [`Self::bind_agent`] that atomically binds the
    /// newly spawned provider and advances `claim.stage` from `Spawning` to
    /// `PreSend` in a single transaction.
    pub(in crate::host) fn bind_agent_for_claim(
        &mut self,
        id: AgentId,
        run: RunId,
        claim: &mut PreLaunchClaim,
        mut session: HostedSession,
    ) -> Result<ClaimCas, String> {
        if claim.stage != ClaimStage::Spawning || claim.session_id != Some(session.id()) {
            return Ok(ClaimCas::Superseded);
        }
        let mut tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if !claim_matches_in(&tx, run, claim, ClaimStage::Spawning)?
            || read_agent_run(&tx, run)?.agent != id
        {
            return Ok(ClaimCas::Superseded);
        }
        let mut agent = read_agent(&tx, id)?;
        if !is_live_agent(&tx, id)? || agent.session.is_some() {
            return Err("The agent session changed before attachment was saved".into());
        }
        let pending: Option<String> = tx
            .query_row(
                "SELECT source FROM agent_launches WHERE agent = ?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some(pending) = pending else {
            return Ok(ClaimCas::Superseded);
        };
        let pending = decode::<HostedSession>(&pending)?;
        if pending.id() != session.id() || !pending.same_process(&session) {
            return Err("The provider does not match the committed launch intent".into());
        }
        if let (HostedSession::Chat(current), HostedSession::Chat(learned)) =
            (&mut session, &pending)
            && current.launch.session_id.is_none()
            && confirmed_identity_update(current, learned)
        {
            current.launch.session_id = learned.launch.session_id.clone();
            current.native_continuity = learned.native_continuity.clone();
        }
        require_agent_placement(&tx, &agent)?;
        if let HostedSession::Chat(bound) = &session {
            save_pane_identity_aside(&mut tx, bound)?;
        }
        agent.session = Some(session);
        tx.execute(
            "DELETE FROM agent_launches WHERE agent = ?1",
            [id.to_string()],
        )
        .map_err(|error| error.to_string())?;
        let mut next = claim.clone();
        next.stage = ClaimStage::PreSend;
        tx.execute(
            "UPDATE agent_runs SET request = json_set(request, '$.pre_launch_claim', json(?2)) WHERE id = ?1",
            params![run.to_string(), encode(&next)?],
        )
        .map_err(|error| error.to_string())?;
        tx.execute(
            "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
            [],
        )
        .map_err(|error| error.to_string())?;
        tx.execute(
            "UPDATE agents SET record = ?2, session_id = ?3 WHERE id = ?1",
            params![
                id.to_string(),
                agent_over_stored(&tx, &agent)?,
                agent
                    .session
                    .as_ref()
                    .map(|session| session.id().to_string())
            ],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        *claim = next;
        Ok(ClaimCas::Applied)
    }

    /// Records the console that was made for the agent `id`, whose provider is
    /// `expected`. Its pane shows the console where it shows that conversation,
    /// as [`Self::unbind_agent_console`] left it.
    pub(crate) fn bind_agent_console(
        &mut self,
        id: AgentId,
        expected: &HostedSession,
        console: crate::model::TerminalSession,
    ) -> Result<Agent, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let mut agent = read_agent(&tx, id)?;
        if !is_live_agent(&tx, id)?
            || agent.session.as_ref() != Some(expected)
            || agent.console.is_some()
            || expected.id() != console.id
        {
            return Err("The provider session changed before its console was attached".into());
        }
        require_agent_placement(&tx, &agent)?;
        super::views::switch_agent_pane(
            &tx,
            id,
            |shown| {
                matches!((shown, expected), (CardKind::Chat(shown), HostedSession::Chat(bound))
                    if crate::agent_execution::same_chat_process(shown, bound))
            },
            CardKind::Terminal(console.clone()),
        )?;
        agent.console = Some(console);
        Self::save_agent_console(&tx, &agent)?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(agent)
    }

    /// Drops `console`, which its caller has proved ended, from the agent `id`
    /// that runs in `session`. A pane that showed it shows that conversation,
    /// in the same transaction, so that it never names a console the agent
    /// hasn't. A replacement that was under way for that console ended with it,
    /// and would stand in the way of the next one's.
    pub(in crate::host) fn unbind_agent_console(
        &mut self,
        id: AgentId,
        session: &crate::chat::Session,
        console: &crate::model::TerminalSession,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        Self::unbind_agent_console_in(&tx, id, session, console)?;
        tx.commit().map_err(|error| error.to_string())
    }

    fn unbind_agent_console_in(
        tx: &Transaction<'_>,
        id: AgentId,
        session: &crate::chat::Session,
        console: &crate::model::TerminalSession,
    ) -> Result<(), String> {
        let mut agent = read_agent(tx, id)?;
        if !is_live_agent(tx, id)?
            || agent.console.as_ref() != Some(console)
            || crate::agent_execution::console_agent(&console.launch) != Some(id)
            || !matches!(&agent.session, Some(HostedSession::Chat(bound))
                if crate::agent_execution::same_chat_process(bound, session))
        {
            return Err("The agent changed before its ended console was put away".into());
        }
        super::views::switch_agent_pane(
            tx,
            id,
            // A window may have saved how it ended, so not by its proof.
            |shown| {
                matches!(shown, CardKind::Terminal(shown) if shown.id == console.id
                    && crate::agent_execution::console_agent(&shown.launch) == Some(id))
            },
            CardKind::Chat(crate::chat::Session {
                terminal: None,
                ..session.clone()
            }),
        )?;
        tx.execute(
            "DELETE FROM console_relaunches WHERE agent = ?1",
            [id.to_string()],
        )
        .map_err(|error| error.to_string())?;
        agent.console = None;
        Self::save_agent_console(tx, &agent)
    }

    /// Drops the console an open agent still records although its helper, which
    /// the caller authenticated as `released` with the exact aliases it issued
    /// in `retained`, has none: a daemon ended that console and was gone before
    /// it could save so. Nothing changes unless the helper itself once had this
    /// very console, and none is about to replace it. Returns whether it did.
    #[cfg(test)]
    pub(in crate::host) fn drop_released_console(
        &mut self,
        retained: &[HostedSession],
        released: &crate::chat::Session,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let released = Self::drop_released_console_in(&tx, retained, released)?;
        if released {
            tx.commit().map_err(|error| error.to_string())?;
        }
        Ok(released)
    }

    fn drop_released_console_in(
        tx: &Transaction<'_>,
        retained: &[HostedSession],
        released: &crate::chat::Session,
    ) -> Result<bool, String> {
        use crate::agent_execution::{same_chat_process, same_terminal_process};
        let Some(agent) = agent_for_session_in(tx, released.id)? else {
            return Ok(false);
        };
        let (Some(console), Some(HostedSession::Chat(bound))) = (&agent.console, &agent.session)
        else {
            return Ok(false);
        };
        let issued = || {
            retained.iter().filter_map(|source| match source {
                HostedSession::Chat(source) => Some(source),
                HostedSession::Terminal(_) => None,
            })
        };
        let gave_up = released.terminal.is_none()
            && crate::agent_execution::console_agent(&console.launch) == Some(agent.id)
            && issued().any(|source| same_chat_process(source, bound))
            && issued()
                .filter_map(|source| source.terminal.as_deref())
                .any(|had| same_terminal_process(had, console));
        if !gave_up || super::console_relaunch::agent_console_relaunch_in(tx, agent.id)?.is_some() {
            return Ok(false);
        }
        // An alias the helper issued, so that the pane is adopted with it.
        let alone = issued()
            .filter(|source| source.terminal.is_none() && same_chat_process(source, bound))
            .max_by_key(|source| source.launch.session_id.is_some())
            .unwrap_or(bound);
        Self::unbind_agent_console_in(tx, agent.id, alone, console)?;
        Ok(true)
    }

    /// Publish the CLI view of a live managed chat. Both continue to address
    /// the same server thread and the chat remains the execution owner.
    pub(in crate::host) fn bind_handoff_console(
        &mut self,
        source: &crate::chat::Session,
        previous: Option<&crate::model::TerminalSession>,
        console: &crate::model::TerminalSession,
        switch_view: bool,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let expected = HostedSession::Chat(source.clone());
        let Some(mut agent) = process_agent(&tx, &expected)? else {
            return Ok(false);
        };
        if !agent
            .session
            .as_ref()
            .is_some_and(|current| current.same_process(&expected))
        {
            // A resume can open the console before it rebinds the stopped
            // agent. That path owns both changes and this does not precede it.
            return Ok(false);
        }
        let already_bound = agent
            .console
            .as_ref()
            .is_some_and(|current| crate::agent_execution::same_terminal_process(current, console));
        if !already_bound
            && agent.console.as_ref().is_some_and(|current| {
                previous
                    .is_none_or(|old| !crate::agent_execution::same_terminal_process(current, old))
            })
        {
            return Err("The managed chat already has another console".into());
        }
        if source.launch.provider != Provider::Codex
            || source.id != console.id
            || source.proof != console.continuity.live_proof()
            || !expected.has_complete_proof()
        {
            return Err("The console does not match the chat's exact server owner".into());
        }
        let switched = switch_view
            && super::views::rebind_agent_pane(
                &tx,
                agent.id,
                &expected,
                &HostedSession::Terminal(console.clone()),
                true,
            )?;
        if already_bound && !switched {
            return Ok(false);
        }
        agent.console = Some(console.clone());
        Self::save_agent_console(&tx, &agent)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// Saves `agent` with the stop recorded of it, which only the stored
    /// record holds: see [`process_ended`].
    pub(super) fn save_agent_console(tx: &Transaction<'_>, agent: &Agent) -> Result<(), String> {
        tx.execute(
            "UPDATE agents SET record = CASE
                 WHEN json_extract(record, '$.process_end') IS NULL THEN ?2
                 ELSE json_set(?2, '$.process_end', json_extract(record, '$.process_end')) END
             WHERE id = ?1",
            params![agent.id.to_string(), agent_over_stored(tx, agent)?],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
            [],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Updates an open agent's recorded `spec.model` and `spec.reasoning_effort`
    /// so `agent status`, `agent list`, parent child summaries, and spec-based
    /// relaunches stay in step with `agent set` and model-picker changes.
    /// Returns `Ok(true)` when the stored record changed.
    pub(crate) fn update_agent_settings(
        &mut self,
        id: AgentId,
        model: Option<String>,
        reasoning_effort: Option<String>,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let Some((raw, closed)): Option<(String, i64)> = tx
            .query_row(
                "SELECT record, closed FROM agents WHERE id = ?1",
                [id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?
        else {
            return Ok(false);
        };
        if closed != 0 {
            return Ok(false);
        }
        let mut agent: Agent = decode(&raw)?;
        if agent.closed
            || (agent.spec.model == model && agent.spec.reasoning_effort == reasoning_effort)
        {
            return Ok(false);
        }
        agent.spec.model = model;
        agent.spec.reasoning_effort = reasoning_effort;
        Self::save_agent_console(&tx, &agent)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// Updates the open agent bound to `session_id` (if any), normalizing the
    /// recorded model with `normalize` using the agent's provider.
    pub(crate) fn update_agent_settings_for_session(
        &mut self,
        session_id: crate::model::TerminalId,
        model: Option<String>,
        reasoning_effort: Option<String>,
        normalize: impl FnOnce(Provider, Option<String>) -> Option<String>,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let Some(mut agent) = agent_for_session_in(&tx, session_id)? else {
            return Ok(false);
        };
        if agent.closed {
            return Ok(false);
        }
        let model = normalize(agent.spec.provider, model);
        if agent.spec.model == model && agent.spec.reasoning_effort == reasoning_effort {
            return Ok(false);
        }
        agent.spec.model = model;
        agent.spec.reasoning_effort = reasoning_effort;
        Self::save_agent_console(&tx, &agent)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(true)
    }

    pub(crate) fn retained_agent_authority_source(
        &self,
        id: crate::model::TerminalId,
    ) -> Result<Option<HostedSession>, String> {
        let source: Option<String> = self
            .db
            .query_row(
                "SELECT source FROM agent_authorities WHERE session_id = ?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        source.map(|source| decode(&source)).transpose()
    }

    pub(crate) fn retained_agent_authority(
        &self,
        id: crate::model::TerminalId,
    ) -> Result<Authority, String> {
        let token = self
            .db
            .query_row(
                "SELECT token FROM agent_authorities WHERE session_id = ?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .map_err(|_| "The paired provider has no retained execution authority".to_owned())?;
        Ok(Authority::session(token))
    }

    /// Retire an exact process after confirmed teardown, including closes from
    /// the UI. Run state, capacity, delegated authority and the exact retained
    /// presentation change in the same transaction.
    pub(crate) fn retire_agent_process(
        &mut self,
        source: &HostedSession,
        now_ms: u64,
    ) -> Result<bool, String> {
        self.end_agent_process(source, now_ms, ProcessEnd::Closed, None)
    }

    /// Recheck the exact historical run in the write transaction. A newer
    /// acceptance may have committed on the scheduler's own connection.
    pub(crate) fn settle_historical_automation(
        &mut self,
        agent: &Agent,
        run: &Run,
        now_ms: u64,
        keep_pane: bool,
    ) -> Result<bool, String> {
        if agent.closed
            || !matches!(agent.origin, Origin::Automation { .. })
            || run.agent != agent.id
            || !run.state.is_terminal()
            || run.state == State::Interrupted
        {
            return Err("Only an exact completed automation run can be retired".into());
        }
        let source = agent
            .session
            .as_ref()
            .ok_or("The saved provider is unavailable")?;
        let end = if keep_pane {
            ProcessEnd::Stopped
        } else {
            ProcessEnd::Closed
        };
        let changed = self.end_agent_process(source, now_ms, end, Some((agent, run)))?;
        // An earlier cleanup can commit the exact stop before the scheduler
        // releases the firing. Retrying with the same owner still settles it.
        Ok(changed || (keep_pane && self.agent_process_ended(agent.id)?))
    }

    /// Record that daemon shutdown stopped this exact process, after confirmed
    /// teardown. Its delegated authority is revoked and unfinished runs are
    /// cancelled with a stop diagnostic, never resent, so no later daemon can
    /// act through this descriptor. The agent stays open with its pane and
    /// placement, marked as ended ([`Self::agent_process_ended`]): the
    /// conversation resumes in place, and [`Self::adopt_successor`] binds the
    /// resumed process.
    pub(crate) fn stop_agent_process(
        &mut self,
        source: &HostedSession,
        now_ms: u64,
    ) -> Result<bool, String> {
        if !self.needs_stop_process(source.id(), |expected| expected.same_process(source))? {
            return Ok(false);
        }
        self.end_agent_process(source, now_ms, ProcessEnd::Stopped, None)
    }

    /// Read-only fast path for [`Self::stop_agent_process`]: returns `false`
    /// without opening a `BEGIN IMMEDIATE` write transaction when stopping
    /// `source` is already a no-op (closed/non-agent chat, superseded process,
    /// or already-stopped open agent with no unsettled runs or missing pane ID).
    pub(in crate::host) fn needs_stop_chat_process(
        &self,
        source: &crate::chat::Session,
    ) -> Result<bool, String> {
        self.needs_stop_process(source.id, |expected| {
            matches!(
                expected,
                HostedSession::Chat(chat)
                    if crate::agent_execution::same_chat_process(chat, source)
            )
        })
    }

    fn needs_stop_process(
        &self,
        id: TerminalId,
        same_process: impl FnOnce(&HostedSession) -> bool,
    ) -> Result<bool, String> {
        let session_id = id.to_string();
        let has_authority_or_launch: bool = self
            .db
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM agent_authorities WHERE session_id = ?1)
                 OR EXISTS(SELECT 1 FROM agent_launches WHERE session_id = ?1)",
            )
            .and_then(|mut statement| statement.query_row([&session_id], |row| row.get(0)))
            .map_err(|error| error.to_string())?;
        if has_authority_or_launch {
            return Ok(true);
        }
        let live: Option<(String, bool)> = self
            .db
            .prepare_cached(
                "SELECT record, json_extract(record, '$.process_end') IS ?1
                 FROM live_agents WHERE session_id = ?1",
            )
            .and_then(|mut statement| {
                statement
                    .query_row([&session_id], |row| Ok((row.get(0)?, row.get(1)?)))
                    .optional()
            })
            .map_err(|error| error.to_string())?;
        let Some((record, already_ended)) = live else {
            return Ok(false);
        };
        let agent: Agent = decode(&record)?;
        if !agent.session.as_ref().is_some_and(same_process) {
            return Ok(false);
        }
        if !already_ended {
            return Ok(true);
        }
        let has_pending_or_active: bool = self
            .db
            .prepare_cached(&format!(
                "SELECT EXISTS(SELECT 1 FROM agent_launches WHERE agent = ?1)
                 OR EXISTS(SELECT 1 FROM agent_runs r
                     WHERE r.agent = ?1
                       AND r.state IN ('accepted', 'running', 'waiting')
                       AND NOT ({UNSENT}))"
            ))
            .and_then(|mut statement| statement.query_row([agent.id.to_string()], |row| row.get(0)))
            .map_err(|error| error.to_string())?;
        if has_pending_or_active {
            return Ok(true);
        }
        if let Some(HostedSession::Chat(bound)) = &agent.session
            && bound.launch.session_id.is_some()
            && !matches!(
                super::views::store::chat_pane_lacks_identity(&self.db, bound.id),
                Ok(false)
            )
        {
            return Ok(true);
        }
        Ok(false)
    }

    pub(in crate::host) fn terminal_resumes_chat(
        terminal: &crate::model::TerminalSession,
        chat: &crate::chat::Session,
    ) -> bool {
        crate::model::agent_recovery::resume_recipe(&terminal.launch)
            .and_then(|recipe| crate::upgrade::exact_conversation(&recipe))
            .is_some_and(|(provider, id)| {
                provider == chat.launch.provider
                    && chat
                        .launch
                        .session_id
                        .as_deref()
                        .and_then(|id| uuid::Uuid::parse_str(id).ok())
                        == Some(id)
            })
    }

    /// Publish a replacement proved by a completed daemon view handoff.
    /// Keep the agent ID and run history while its canonical pane and process
    /// advance together. A pane differing from the authenticated source has
    /// its own custody and cannot be overwritten by this transition.
    pub(in crate::host) fn handoff_agent_session(
        &mut self,
        source: &HostedSession,
        successor: &HostedSession,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let Some(mut agent) = process_agent(&tx, source)? else {
            return Ok(false);
        };
        let exact = match (source, successor) {
            (HostedSession::Chat(chat), HostedSession::Terminal(terminal)) => {
                chat.id != terminal.id
                    && chat.proof == terminal.continuity.live_proof()
                    && chat.launch.resumes_in_terminal(&terminal.launch)
            }
            (HostedSession::Terminal(terminal), HostedSession::Chat(chat)) => {
                terminal.id == chat.id
                    && chat.proof == terminal.continuity.live_proof()
                    && Self::terminal_resumes_chat(terminal, chat)
            }
            _ => false,
        };
        if !exact || !source.has_complete_proof() || !successor.has_complete_proof() {
            return Err("The view handoff lacks an exact source and replacement".into());
        }
        if agent
            .session
            .as_ref()
            .is_some_and(|current| current.same_process(successor))
        {
            return Ok(false);
        }
        if !agent
            .session
            .as_ref()
            .is_some_and(|current| current.same_process(source))
            || !process_ended(&tx, agent.id)?
            || unsettled(&tx, agent.id)?
        {
            return Err("The agent's original process has not settled for the view switch".into());
        }
        let _ = note_interrupted_process_gone_in(&tx, agent.id)?;
        if source.id() != successor.id() && process_agent(&tx, successor)?.is_some() {
            return Err("The replacement already belongs to another agent".into());
        }
        if let Some(issued) = tx
            .query_row(
                "SELECT source FROM agent_authorities WHERE session_id = ?1",
                [successor.id().to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?
        {
            if !decode::<HostedSession>(&issued)?.same_process(successor) {
                return Err("The replacement capability belongs to another process".into());
            }
            tx.execute(
                "UPDATE agent_authorities SET source = ?2 WHERE session_id = ?1",
                params![successor.id().to_string(), encode(successor)?],
            )
            .map_err(|error| error.to_string())?;
        }
        super::views::rebind_agent_pane(&tx, agent.id, source, successor, true)?;
        agent.session = Some(successor.clone());
        agent.console = None;
        tx.execute(
            "UPDATE agents SET record = ?2, session_id = ?3 WHERE id = ?1",
            params![
                agent.id.to_string(),
                agent_over_stored(&tx, &agent)?,
                successor.id().to_string()
            ],
        )
        .map_err(|error| error.to_string())?;
        tx.execute(
            "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
            [],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(true)
    }

    fn end_agent_process(
        &mut self,
        source: &HostedSession,
        now_ms: u64,
        end: ProcessEnd,
        completed: Option<(&Agent, &Run)>,
    ) -> Result<bool, String> {
        let mut tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        if let Some((agent, run)) = completed {
            let current = read_agent(&tx, agent.id)?;
            let latest: Run = decode(
                &tx.query_row(
                    "SELECT record FROM agent_runs WHERE agent=?1 ORDER BY rowid DESC LIMIT 1",
                    [agent.id.to_string()],
                    |row| row.get::<_, String>(0),
                )
                .map_err(|error| error.to_string())?,
            )?;
            let occupied: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_launches WHERE agent=?1)
                 OR EXISTS(SELECT 1 FROM agent_policies WHERE agent=?1 AND interactive=1)
                 OR EXISTS(SELECT 1 FROM agent_runs WHERE agent=?1 AND state IN ('accepted','running','waiting'))",
                [agent.id.to_string()], |row| row.get(0),
            ).map_err(|error| error.to_string())?;
            if current != *agent || latest != *run || occupied {
                return Err("The automation agent changed before historical retirement; its work was preserved".into());
            }
        }
        let authority: Option<String> = tx
            .query_row(
                "SELECT source FROM agent_authorities WHERE session_id = ?1",
                [source.id().to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if let Some(authority) = authority
            && source.same_process(&decode::<HostedSession>(&authority)?)
        {
            tx.execute(
                "DELETE FROM agent_authorities WHERE session_id = ?1",
                [source.id().to_string()],
            )
            .map_err(|e| e.to_string())?;
        }
        let mut changed = false;
        if let Some(mut agent) = process_agent(&tx, source)? {
            let pending: Option<String> = tx
                .query_row(
                    "SELECT source FROM agent_launches WHERE agent = ?1",
                    [agent.id.to_string()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| e.to_string())?;
            let pending = pending
                .map(|record| decode::<HostedSession>(&record))
                .transpose()?;
            if agent
                .session
                .as_ref()
                .or(pending.as_ref())
                .is_some_and(|expected| expected.same_process(source))
            {
                // A launch that never bound has no conversation to resume, so
                // even a daemon stop retires it as before.
                let end = if pending.is_some() {
                    ProcessEnd::Closed
                } else {
                    end
                };
                let records = tx.prepare(&format!("SELECT r.record, ({UNSENT}), r.id FROM agent_runs r WHERE r.agent = ?1 AND r.state IN ('accepted', 'running', 'waiting')"))
                    .map_err(|e| e.to_string())?.query_map([agent.id.to_string()], |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?, row.get::<_, String>(2)?)))
                    .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>).map_err(|e| e.to_string())?;
                // A stop leaves unsent queued prompts for the resumed
                // successor, unless it cut short the work they wait on: what
                // that did is unknown, so nothing more goes until someone has
                // looked. Closing the agent withdraws them with everything else.
                // A run a confirmed update stopped ended because of the
                // update, so the prompts behind it still go after it.
                // One that can't be read stays as it is, for the release that
                // reads it, and what waits behind it goes on waiting.
                let records = records
                    .into_iter()
                    .filter_map(|(record, unsent, id)| {
                        let run: Run = readable("agent_runs", &id, decode(&record))?;
                        Some((run, unsent))
                    })
                    .map(|(run, unsent)| {
                        let suspended = if unsent {
                            None
                        } else {
                            update_suspension(&tx, run.id)?
                        };
                        Ok((run, unsent, suspended))
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                let cut_short = records
                    .iter()
                    .any(|(_, unsent, suspended)| !unsent && suspended.is_none());
                for (mut run, unsent, suspended) in records {
                    if unsent && end == ProcessEnd::Stopped && pending.is_none() && !cut_short {
                        continue;
                    }
                    // The turn a confirmed update stopped carries on with the
                    // resumed successor where it can.
                    if end == ProcessEnd::Stopped
                        && pending.is_none()
                        && suspended == Some(UpdateSuspension::Stopped)
                        && continues_after_update(&tx, &run)?
                    {
                        take_back_for_continuation_in(&tx, run, ResultSummary::default())?;
                        changed = true;
                        continue;
                    }
                    // A claimed prompt may be with the provider, awaiting its
                    // acknowledgement, so only a queued one is proved unsent;
                    // one carrying on an update's stopped turn had its
                    // message taken already, and one carrying an unconfirmed
                    // retained send may still arrive late on its helper.
                    let returned = unsent
                        && run.provider_key.is_none()
                        && !has_unconfirmed_retained_send_in(&tx, run.id)?
                        && super::mailbox::return_run_message_in(&tx, run.id)?;
                    // One waiting to go on past a usage limit was sent before,
                    // so it ends as that stopped it, not as unsent.
                    let limited =
                        if run.state == State::Accepted && (unsent || end == ProcessEnd::Closed) {
                            limits::stopped(&tx, run.id)?
                        } else {
                            None
                        };
                    // Teardown was confirmed, so this is a deliberate stop, not
                    // lost evidence (`Interrupted`). Cancelled leaves the agent
                    // free to take new work; nothing resends this prompt.
                    run.state = State::Cancelled;
                    // One that waited for an agent slot starts no more.
                    run.result.diagnostic.take_if(|said| said == WAITS_FOR_SLOT);
                    if pending.is_some() {
                        run.result.diagnostic = Some("The provider was retired before its launch could be bound; no prompt was submitted".into());
                    } else if let Some(limited) = limited {
                        changed = true;
                        (run.state, run.result) =
                            limited.end(State::Cancelled, ResultSummary::default());
                    } else if end == ProcessEnd::Stopped && unsent {
                        changed = true;
                        run.result.diagnostic = Some(
                            if returned {
                                STOPPED_BEHIND_MESSAGE
                            } else {
                                STOPPED_BEHIND
                            }
                            .into(),
                        );
                    } else if let Some(suspension) =
                        suspended.filter(|_| end == ProcessEnd::Stopped)
                    {
                        changed = true;
                        run.result.diagnostic = Some(suspension.unconfirmed().into());
                    } else if end == ProcessEnd::Stopped {
                        changed = true;
                        run.result.diagnostic = Some("The agent's process stopped before this prompt finished, so its effects may be incomplete. It was not resent; inspect the conversation before sending more work.".into());
                    }
                    run.finished_ms = Some(now_ms);
                    run.revision = run
                        .revision
                        .checked_add(1)
                        .ok_or("Agent run revision exhausted")?;
                    tx.execute(
                        "UPDATE agent_runs SET state = 'cancelled', revision = ?2, record = ?3,
                             request = CASE WHEN json_valid(request)
                                       THEN json_remove(request, '$.pre_launch_claim', '$.retained_send_attempt')
                                       ELSE request END
                         WHERE id = ?1",
                        params![run.id.to_string(), run.revision, run_over_stored(&tx, &run)?],
                    )
                    .map_err(|e| e.to_string())?;
                    super::automation_attention::stage(&tx, &run)?;
                }
                if end == ProcessEnd::Closed {
                    tx.execute(
                        "DELETE FROM agent_launches WHERE agent = ?1",
                        [agent.id.to_string()],
                    )
                    .map_err(|e| e.to_string())?;
                    // ChatClose retires through this path before the execution
                    // service can reach close_agent. Commit the pane tombstone
                    // here too, so a crash cannot publish a closed agent while
                    // leaving its exact retained presentation behind.
                    super::views::retire_agent(&tx, &agent)?;
                    agent.closed = true;
                    tx.execute(
                        "UPDATE agents SET closed = 1, record = ?2 WHERE id = ?1",
                        params![agent.id.to_string(), agent_over_stored(&tx, &agent)?],
                    )
                    .map_err(|e| e.to_string())?;
                    changed = true;
                }
                if end == ProcessEnd::Stopped {
                    // Durable proof that this exact process ended, so the next
                    // daemon can close the agent without it, or bind the
                    // resumed successor.
                    changed |= tx
                        .execute(
                            "UPDATE agents SET record = json_set(record, '$.process_end', ?2)
                             WHERE id = ?1 AND json_extract(record, '$.process_end') IS NOT ?2",
                            params![agent.id.to_string(), source.id().to_string()],
                        )
                        .map_err(|e| e.to_string())?
                        > 0;
                    // A finished run's pane that a window wrote without its
                    // conversation takes it now, or the next daemon would
                    // find no transcript to open there and resume the run.
                    if let Some(HostedSession::Chat(bound)) = &agent.session {
                        changed |= save_pane_identity_aside(&mut tx, bound)?;
                    }
                }
                // Repeating a stop (startup reconciles every same-boot receipt)
                // changes nothing public and announces nothing.
                if changed {
                    tx.execute(
                        "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
                        [],
                    )
                    .map_err(|e| e.to_string())?;
                }
            }
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(changed)
    }

    /// Bind an agent that daemon shutdown stopped to the process that resumed
    /// its conversation under a new chat ID, keeping its pane, placement and
    /// channel. The predecessor must be the agent's exact recorded process and
    /// be proven ended, by a recorded stop or an earlier boot, so the old and
    /// new processes can never both act for the agent. Unfinished runs or a
    /// pending launch refuse; runs that ended (including `Interrupted` ones a
    /// crash recovery recorded) do not. Returns whether anything changed; no
    /// authority is issued for the successor.
    ///
    /// A conversation can also reopen in place after an unclean restart,
    /// keeping its chat ID under a new process proof, as a Codex conversation
    /// does through its retained listener allocation. The same proof of an
    /// ended predecessor applies; authority issued to the successor's own
    /// process is kept, and any other under that ID is dropped. A reopen that
    /// is the very process the agent already holds proves nothing ended.
    ///
    /// `account` is the one the successor runs on, where that is known: a
    /// conversation can go on under another account.
    pub(crate) fn adopt_successor(
        &mut self,
        predecessor: &crate::chat::Session,
        successor: &crate::chat::Session,
        account: Option<AccountId>,
    ) -> Result<bool, String> {
        let in_place = successor.id == predecessor.id;
        if in_place
            && HostedSession::Chat(successor.clone())
                .same_process(&HostedSession::Chat(predecessor.clone()))
        {
            return Err("The successor is the process the agent already holds".into());
        }
        if successor.launch.provider != predecessor.launch.provider
            || successor.launch.recipe.working_directory
                != predecessor.launch.recipe.working_directory
        {
            return Err("The successor runs a different provider or directory".into());
        }
        let Some(boot) = successor
            .proof
            .as_ref()
            .filter(|proof| proof.is_complete())
            .map(|proof| proof.boot_id.clone())
        else {
            return Err("The successor has no complete process identity".into());
        };
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let previous = HostedSession::Chat(predecessor.clone());
        let Some(mut agent) = process_agent(&tx, &previous)? else {
            return Ok(false);
        };
        if !agent
            .session
            .as_ref()
            .is_some_and(|session| session.same_process(&previous))
        {
            return Ok(false);
        }
        let bound: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM agents WHERE session_id = ?1)",
                [successor.id.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if bound && !in_place {
            return Err("The successor already belongs to another agent".into());
        }
        // Only a recorded stop, or a boot the successor does not share, proves
        // the predecessor can no longer act; a missing authority row does not,
        // since some transports never hold one.
        let stopped = process_ended(&tx, agent.id)?;
        let earlier_boot = predecessor
            .proof
            .as_ref()
            .is_some_and(|proof| proof.boot_id != boot);
        if !earlier_boot && !stopped {
            return Err("The predecessor may still be running; stop it first".into());
        }
        let _ = note_interrupted_process_gone_in(&tx, agent.id)?;
        // Any authority left from an earlier boot is stale. Rewriting the
        // record below also drops the predecessor's stop marker.
        if in_place {
            // The reopened process shares the ID; keep only what was issued
            // to it.
            let stored: Option<String> = tx
                .query_row(
                    "SELECT source FROM agent_authorities WHERE session_id = ?1",
                    [predecessor.id.to_string()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| error.to_string())?;
            let next = HostedSession::Chat(successor.clone());
            if let Some(stored) = stored
                && !next.same_process(&decode::<HostedSession>(&stored)?)
            {
                tx.execute(
                    "DELETE FROM agent_authorities WHERE session_id = ?1 AND source = ?2",
                    params![predecessor.id.to_string(), stored],
                )
                .map_err(|error| error.to_string())?;
            }
        } else {
            tx.execute(
                "DELETE FROM agent_authorities WHERE session_id = ?1",
                [predecessor.id.to_string()],
            )
            .map_err(|error| error.to_string())?;
        }
        if unsettled(&tx, agent.id)? {
            return Err("The stopped agent still has unsettled work; it cannot be rebound".into());
        }
        let next = HostedSession::Chat(successor.clone());
        super::views::rebind_agent_pane(&tx, agent.id, &previous, &next, false)?;
        agent.session = Some(next);
        agent.console = successor.terminal.as_deref().cloned();
        if account.is_some() {
            agent.spec.account = account;
        }
        tx.execute(
            "UPDATE agents SET record = ?2, session_id = ?3 WHERE id = ?1",
            params![
                agent.id.to_string(),
                agent_over_stored(&tx, &agent)?,
                successor.id.to_string()
            ],
        )
        .map_err(|error| error.to_string())?;
        tx.execute(
            "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
            [],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// Rebind each open agent whose pane shows its chat reopened in place by
    /// a process the agent never adopted, as one reopened before in-place
    /// adoption existed. A pane that disagrees with its agent blocks its whole
    /// view from opening, and so the reopen that would adopt it never comes.
    /// Both processes must come from boots before `boot`, so neither can still
    /// act; the agent then follows the pane, which records the later reopen,
    /// and authority left to either is dropped. An agent with unsettled work
    /// is left for that work's own recovery, and so is a finished automation
    /// run whose pane a window will show as its saved transcript: following
    /// the pane would forget that the run ended. Returns how many were rebound.
    pub(in crate::host) fn adopt_reopened_panes(
        &mut self,
        boot: &crate::model::BootId,
    ) -> Result<usize, String> {
        let earlier = |session: &crate::chat::Session| {
            session
                .proof
                .as_ref()
                .is_some_and(|proof| proof.is_complete() && &proof.boot_id != boot)
        };
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let records = tx
            .prepare("SELECT record FROM live_agents")
            .map_err(|error| error.to_string())?
            .query_map([], |row| row.get::<_, String>(0))
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|error| error.to_string())?;
        let mut adopted = 0;
        for record in records {
            // One unreadable record must not hold back the others.
            let Ok(mut agent) = decode::<Agent>(&record) else {
                continue;
            };
            let Some(HostedSession::Chat(bound)) = &agent.session else {
                continue;
            };
            if !earlier(bound) {
                continue;
            }
            let Some(shown) = super::views::agent_pane_chat(&tx, agent.id)? else {
                continue;
            };
            let previous = HostedSession::Chat(bound.clone());
            let next = HostedSession::Chat(shown.clone());
            if shown.id != bound.id
                || next.same_process(&previous)
                || !earlier(&shown)
                || shown.launch.provider != bound.launch.provider
                || shown.launch.recipe.working_directory != bound.launch.recipe.working_directory
                || unsettled(&tx, agent.id)?
                || (matches!(agent.origin, Origin::Automation { .. })
                    && crate::workspace_model::views::reads_finished_run(&agent, &shown)
                    && process_ended(&tx, agent.id)?)
            {
                continue;
            }
            tx.execute(
                "DELETE FROM agent_authorities WHERE session_id = ?1",
                [bound.id.to_string()],
            )
            .map_err(|error| error.to_string())?;
            agent.console = shown.terminal.as_deref().cloned();
            agent.session = Some(next);
            tx.execute(
                "UPDATE agents SET record = ?2 WHERE id = ?1",
                params![agent.id.to_string(), agent_over_stored(&tx, &agent)?],
            )
            .map_err(|error| error.to_string())?;
            adopted += 1;
        }
        if adopted > 0 {
            tx.execute(
                "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
                [],
            )
            .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(adopted)
    }

    /// Whether this open agent's bound process was proven to have ended (a
    /// daemon stop) and nothing has resumed it yet. Closing such an agent
    /// needs no teardown; its saved conversation is all that remains.
    pub(crate) fn agent_process_ended(&self, id: AgentId) -> Result<bool, String> {
        process_ended(&self.db, id)
    }

    /// Forget the recorded stop of an open agent whose conversation runs in
    /// `session` again, under the ID and proof it had. The caller has proved
    /// that it does. False where no stop was recorded.
    pub(in crate::host) fn agent_process_runs_again(
        &mut self,
        id: AgentId,
        session: &crate::chat::Session,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let agent = read_agent(&tx, id)?;
        if !process_ended(&tx, id)?
            || !matches!(&agent.session, Some(HostedSession::Chat(bound))
                if crate::agent_execution::same_chat_process(bound, session))
        {
            return Ok(false);
        }
        let _ = note_interrupted_process_gone_in(&tx, id)?;
        tx.execute(
            "UPDATE agents SET record = json_remove(record, '$.process_end') WHERE id = ?1",
            [id.to_string()],
        )
        .map_err(|error| error.to_string())?;
        tx.execute(
            "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
            [],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// Whether the agent's process still has work to settle. See [`unsettled`].
    pub(crate) fn agent_has_unsettled_work(&self, id: AgentId) -> Result<bool, String> {
        unsettled(&self.db, id)
    }

    /// Called after confirmed runtime teardown, never before requesting it.
    pub(crate) fn close_agent(&mut self, origin: &Origin, id: AgentId) -> Result<Agent, String> {
        self.close_agent_checked(origin, id, None)
    }

    /// A dispatch failure may leave no reusable provider because startup never
    /// created one, or its launch owner conclusively retired it. Absence of a
    /// bound session alone is not that proof: require the exact failed,
    /// unstarted dispatch and no outstanding private launch in the same write
    /// transaction that retires the empty agent.
    pub(crate) fn close_unstarted_automation_agent(
        &mut self,
        expected_agent: &Agent,
        expected_run: &Run,
    ) -> Result<Agent, String> {
        self.close_agent_checked(
            &expected_agent.origin,
            expected_agent.id,
            Some((expected_agent, expected_run)),
        )
    }

    fn close_agent_checked(
        &mut self,
        origin: &Origin,
        id: AgentId,
        unstarted: Option<(&Agent, &Run)>,
    ) -> Result<Agent, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut agent = read_agent(&tx, id)?;
        if &agent.origin != origin {
            return Err("This caller does not own the agent".into());
        }
        let pending: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_launches WHERE agent=?1)",
                [id.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if pending {
            return Err("The pending provider launch has not been conclusively retired".into());
        }
        if let Some((expected_agent, expected_run)) = unstarted {
            let latest: String = tx
                .query_row(
                    "SELECT record FROM agent_runs WHERE agent=?1 ORDER BY rowid DESC LIMIT 1",
                    [id.to_string()],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            let claimed: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM agent_dispatches WHERE run=?1)",
                    [expected_run.id.to_string()],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            let interactive: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM agent_policies WHERE agent=?1 AND interactive=1)",
                    [id.to_string()],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            if agent != *expected_agent
                || agent.closed
                || !matches!(agent.origin, Origin::Automation { .. })
                || agent.session.is_some()
                || agent.console.is_some()
                || expected_run.agent != id
                || expected_run.state != State::Failed
                || expected_run.started_ms.is_some()
                || expected_run.provider_key.is_some()
                || expected_run.finished_ms.is_none()
                || decode::<Run>(&latest)? != *expected_run
                || !claimed
                || interactive
            {
                return Err(
                    "The exact failed dispatch no longer proves an unstarted automation agent"
                        .into(),
                );
            }
        }
        let active: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_runs WHERE agent = ?1
             AND state IN ('accepted', 'running', 'waiting'))",
                [id.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if active {
            return Err("The agent still has an unfinished run".into());
        }
        let pane_retired = super::views::retire_agent(&tx, &agent)?;
        if agent.closed && !pane_retired {
            tx.commit().map_err(|error| error.to_string())?;
            return Ok(agent);
        }
        agent.closed = true;
        tx.execute(
            "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
            [],
        )
        .map_err(|error| error.to_string())?;
        tx.execute(
            "UPDATE agents SET closed = 1, record = ?2 WHERE id = ?1",
            params![id.to_string(), agent_over_stored(&tx, &agent)?],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(agent)
    }

    /// Refuse known unavailable presentation authority before stopping a
    /// provider. The commit repeats the same predicate under its write TX.
    pub(crate) fn preflight_agent_close(
        &mut self,
        origin: &Origin,
        id: AgentId,
    ) -> Result<Agent, String> {
        let tx = self.db.transaction().map_err(|error| error.to_string())?;
        let agent = read_agent(&tx, id)?;
        if &agent.origin != origin {
            return Err("This caller does not own the agent".into());
        }
        super::views::preflight_retire_agent(&tx, &agent)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(agent)
    }

    pub(crate) fn preflight_agent_retirement(
        &mut self,
        source: &HostedSession,
    ) -> Result<(), String> {
        let tx = self.db.transaction().map_err(|error| error.to_string())?;
        let row: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT a.record,p.source FROM live_agents a LEFT JOIN agent_launches p ON p.agent=a.id
             WHERE a.session_id=?1 OR p.session_id=?1",
                [source.id().to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        if let Some((record, pending)) = row {
            let agent: Agent = decode(&record)?;
            let pending = pending
                .map(|record| decode::<HostedSession>(&record))
                .transpose()?;
            if agent
                .session
                .as_ref()
                .or(pending.as_ref())
                .is_some_and(|expected| expected.same_process(source))
            {
                super::views::preflight_retire_agent(&tx, &agent)?;
            }
        }
        tx.commit().map_err(|error| error.to_string())
    }

    /// Until exact live prompt evidence can be reconciled, restart records an
    /// uncertain outcome rather than authorizing another delivery of effects.
    #[cfg(test)]
    pub(crate) fn interrupt_unproven_agent_runs(&mut self, now_ms: u64) -> Result<(), String> {
        self.interrupt_unproven_agent_runs_except(now_ms, &Retained::default())
    }

    /// Only authenticated retained helpers supply these exact run/session pairs.
    /// A stale descriptor, a busy flag or an unrelated run ID is not ownership.
    pub(in crate::host) fn interrupt_unproven_agent_runs_except(
        &mut self,
        now_ms: u64,
        retained: &Retained,
    ) -> Result<(), String> {
        if retained.allow_claim_recovery
            && let Some(current_proof) = retained
                .current_proof
                .as_ref()
                .filter(|proof| proof.is_complete())
        {
            steps::saving(|| self.recover_staged_claims(None, current_proof, retained))?;
        }
        let runs: Vec<Run> = {
            let mut query = self
                .db
                .prepare(
                    &format!("SELECT r.id, r.record FROM agent_runs r WHERE r.state IN ('accepted', 'running', 'waiting')
                     AND NOT ({UNSENT})"),
                )
                .map_err(|error| error.to_string())?;
            read_list("agent_runs", &mut query, [])?.collect::<Result<_, _>>()?
        };
        self.interrupt_unproven(runs, now_ms, retained)
    }

    /// The same for what [`Self::sent_agent_runs`] read of a chat before its
    /// helper answered, which it does only after the start.
    pub(in crate::host) fn interrupt_unproven_agent_runs_among(
        &mut self,
        sent: &[Run],
        now_ms: u64,
        retained: &Retained,
    ) -> Result<(), String> {
        if retained.allow_claim_recovery
            && let Some(current_proof) = retained
                .current_proof
                .as_ref()
                .filter(|proof| proof.is_complete())
        {
            self.recover_staged_claims(Some(sent), current_proof, retained)?;
        }
        let mut runs = Vec::new();
        for run in sent {
            let run = self.agent_run(run.id)?;
            if !run.state.is_terminal() && !self.agent_run_is_queued(run.id)? {
                runs.push(run);
            }
        }
        self.interrupt_unproven(runs, now_ms, retained)
    }

    fn interrupt_unproven(
        &mut self,
        runs: Vec<Run>,
        now_ms: u64,
        retained: &Retained,
    ) -> Result<(), String> {
        for run in runs {
            // Like a run that can't be read, one whose agent, or automation or
            // its firings, can't be stays for the release that reads it.
            let Some(agent) = readable("agents", &run.agent.to_string(), self.agent(run.agent))
            else {
                continue;
            };
            if let Origin::Automation { id } = agent.origin {
                let firing = super::automations::firing_may_go_on(&self.db, id, agent.id);
                if readable("automations", &id.to_string(), firing).is_none() {
                    continue;
                }
            }
            let retained_actor = agent.session.as_ref().filter(|source| {
                matches!(source, HostedSession::Chat(chat) if
                    chat.native_continuity.is_supported_retained_actor()
                    && chat.has_valid_native_continuity())
            });
            if !agent.closed
                && retained_actor.is_some_and(|source| {
                    retained.returning.contains(&source.id())
                        || retained
                            .runs
                            .iter()
                            .any(|(id, held)| *id == run.id && held == source)
                })
            {
                continue;
            }
            steps::saving(|| {
                self.settle_lost_run(
                    &run,
                    retained_actor.is_none_or(|source| retained.actors.contains(source)),
                    "The daemon restarted without proof of this prompt's final outcome. Its effects may have occurred; inspect the conversation before sending more work.",
                    now_ms,
                )
            })?;
            steps::settled(|settling| settling.runs += 1);
        }
        Ok(())
    }

    /// Evaluates claimed accepted runs carrying a host-private
    /// [`PreLaunchClaim`] from an earlier daemon incarnation and retracts (or
    /// binds-and-requeues) only those provably before spawn or before prompt
    /// send. Any per-run invariant mismatch logs and falls through to normal
    /// lost-run settlement rather than aborting startup.
    fn recover_staged_claims(
        &mut self,
        only: Option<&[Run]>,
        current_proof: &HostSessionProof,
        retained: &Retained,
    ) -> Result<(), String> {
        let only_ids: Option<BTreeSet<RunId>> =
            only.map(|runs| runs.iter().map(|run| run.id).collect());
        let candidates: Vec<(String, String, String)> = self
            .db
            .prepare(
                "SELECT r.id, r.record,
                        CASE WHEN json_valid(r.request)
                             THEN json_extract(r.request, '$.pre_launch_claim') END
                 FROM agent_runs r
                 WHERE r.state = 'accepted'
                   AND EXISTS(SELECT 1 FROM agent_dispatches d WHERE d.run = r.id)
                   AND CASE WHEN json_valid(r.request)
                            THEN json_type(r.request, '$.pre_launch_claim') END = 'object'
                 ORDER BY r.rowid",
            )
            .map_err(|error| error.to_string())?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|error| error.to_string())?;
        for (id_raw, run_record, claim_json) in candidates {
            if let Some(only_ids) = &only_ids {
                let Ok(id) = id_raw.parse::<RunId>() else {
                    continue;
                };
                if !only_ids.contains(&id) {
                    continue;
                }
            }
            if let Err(error) = self.recover_staged_claim(
                &id_raw,
                &run_record,
                &claim_json,
                current_proof,
                retained,
            ) {
                tracing::warn!(
                    %error,
                    "pre-launch/pre-send claim recovery fell through to lost-run settlement"
                );
            }
        }
        Ok(())
    }

    fn recover_staged_claim(
        &mut self,
        id_raw: &str,
        run_record: &str,
        claim_json: &str,
        current_proof: &HostSessionProof,
        retained: &Retained,
    ) -> Result<(), String> {
        let Some(run) = readable("agent_runs", id_raw, decode::<Run>(run_record)) else {
            return Ok(());
        };
        if run.state != State::Accepted
            || run.started_ms.is_some()
            || run.provider_key.is_some()
            || continuation_forgone(&self.db, run.id)?
            || holds::waits_for_newer(&self.db, run.id)?
        {
            return Ok(());
        }
        let Some(agent) = readable("agents", &run.agent.to_string(), self.agent(run.agent)) else {
            return Ok(());
        };
        if agent.closed {
            return Ok(());
        }
        if let Origin::Automation { id } = agent.origin {
            let firing = super::automations::firing_may_go_on(&self.db, id, agent.id);
            if readable("automations", &id.to_string(), firing).is_none() {
                return Ok(());
            }
        }
        let claim: PreLaunchClaim = decode(claim_json)?;
        if !claim.has_valid_proof()
            || claim.matches_proof(current_proof)
            || claim.revision != run.revision
        {
            return Ok(());
        }
        let run_is_retained = retained.runs.iter().any(|(id, _)| *id == run.id);
        if run_is_retained && claim.stage != ClaimStage::SendingRetained {
            return Ok(());
        }
        match claim.stage {
            ClaimStage::PreLaunch => {
                let tx = self
                    .db
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|error| error.to_string())?;
                let current_run = read_agent_run(&tx, run.id)?;
                let current_agent = read_agent(&tx, run.agent)?;
                if current_run.state != State::Accepted
                    || current_run.revision != claim.revision
                    || current_run.started_ms.is_some()
                    || current_run.provider_key.is_some()
                    || current_agent.closed
                    || !is_live_agent(&tx, current_agent.id)?
                    || current_agent.session.is_some()
                    || continuation_forgone(&tx, current_run.id)?
                    || holds::waits_for_newer(&tx, current_run.id)?
                    || !claim_matches_in(&tx, current_run.id, &claim, ClaimStage::PreLaunch)?
                    || retained_send_attempt_in(&tx, current_run.id)?.is_some()
                {
                    return Ok(());
                }
                let launch: Option<(String, String)> = tx
                    .query_row(
                        "SELECT session_id, source FROM agent_launches WHERE agent = ?1",
                        [current_agent.id.to_string()],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .map_err(|error| error.to_string())?;
                match launch {
                    None => {
                        if claim.session_id.is_some() {
                            return Ok(());
                        }
                        take_back_in(&tx, current_run, false)?;
                        tx.commit().map_err(|error| error.to_string())?;
                    }
                    Some((launch_sid_raw, launch_source_raw)) => {
                        let launch = (launch_sid_raw.as_str(), launch_source_raw.as_str());
                        if !forget_unstarted_launch(
                            &tx,
                            current_agent.id,
                            launch,
                            &claim,
                            retained,
                        )? {
                            return Ok(());
                        }
                        take_back_in(&tx, current_run, false)?;
                        tx.commit().map_err(|error| error.to_string())?;
                    }
                }
            }
            ClaimStage::Spawning => {
                let mut tx = self
                    .db
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|error| error.to_string())?;
                let current_run = read_agent_run(&tx, run.id)?;
                let mut current_agent = read_agent(&tx, run.agent)?;
                if current_run.state != State::Accepted
                    || current_run.revision != claim.revision
                    || current_run.started_ms.is_some()
                    || current_run.provider_key.is_some()
                    || current_agent.closed
                    || !is_live_agent(&tx, current_agent.id)?
                    || current_agent.session.is_some()
                    || continuation_forgone(&tx, current_run.id)?
                    || holds::waits_for_newer(&tx, current_run.id)?
                    || !claim_matches_in(&tx, current_run.id, &claim, ClaimStage::Spawning)?
                    || retained_send_attempt_in(&tx, current_run.id)?.is_some()
                {
                    return Ok(());
                }
                let Some((launch_sid_raw, launch_source_raw)) = tx
                    .query_row(
                        "SELECT session_id, source FROM agent_launches WHERE agent = ?1",
                        [current_agent.id.to_string()],
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                    )
                    .optional()
                    .map_err(|error| error.to_string())?
                else {
                    return Ok(());
                };
                let launch_sid: TerminalId = launch_sid_raw
                    .parse()
                    .map_err(|_| "Invalid stored launch session ID".to_string())?;
                if claim.session_id != Some(launch_sid) || retained.returning.contains(&launch_sid)
                {
                    return Ok(());
                }
                let launch_source: HostedSession = decode(&launch_source_raw)?;
                if launch_source.id() != launch_sid {
                    return Ok(());
                }
                let Some(adopted) = retained.adopted_chats.iter().find(|adopted| {
                    adopted.session.id() == launch_sid
                        && launch_source.same_process(&adopted.session)
                }) else {
                    // The daemon ended while it started the chat. The prompt
                    // goes to a chat only once the agent is bound to it, so it
                    // hasn't been sent, and where no helper is known either the
                    // run starts anew. One that hadn't registered yet can still
                    // be there: it was never installed, takes no prompt, and
                    // ends as it finds its daemon gone. A Codex server records
                    // no ownership to tell that from.
                    let launch = (launch_sid_raw.as_str(), launch_source_raw.as_str());
                    if matches!(
                        &launch_source,
                        HostedSession::Chat(chat) if chat.launch.provider != Provider::Codex
                    ) && forget_unstarted_launch(
                        &tx,
                        current_agent.id,
                        launch,
                        &claim,
                        retained,
                    )? {
                        take_back_in(&tx, current_run, false)?;
                        tx.commit().map_err(|error| error.to_string())?;
                    }
                    return Ok(());
                };
                let mut bound_session = adopted.session.clone();
                if matches!(
                    &bound_session,
                    HostedSession::Chat(chat) if chat.native_continuity.is_retained_actor()
                ) {
                    if !matches!(
                        &bound_session,
                        HostedSession::Chat(chat)
                            if chat.native_continuity.is_supported_retained_actor()
                    ) {
                        return Ok(());
                    }
                    let Some(adopted_actor) = adopted.actor else {
                        return Ok(());
                    };
                    let ownerships: Vec<(String, bool)> = tx
                        .prepare(
                            "SELECT o.ownership,
                                    EXISTS(SELECT 1 FROM native_actor_retirements r WHERE r.actor = o.actor)
                             FROM native_actor_ownerships o
                             WHERE o.allocation = ?1 OR o.allocation IS NULL",
                        )
                        .map_err(|error| error.to_string())?
                        .query_map([launch_sid.to_string()], |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
                        })
                        .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
                        .map_err(|error| error.to_string())?;
                    let mut installed_unretired = false;
                    for (raw, retired) in ownerships {
                        let owned: super::NativeActorOwnership = decode(&raw)?;
                        if owned.source().id != launch_sid {
                            continue;
                        }
                        if retired || owned.is_pending() {
                            return Ok(());
                        }
                        if owned.actor() == adopted_actor
                            && owned.owner().boot == current_proof.boot_id
                            && matches!(
                                &bound_session,
                                HostedSession::Chat(chat)
                                    if crate::agent_execution::same_chat_process(
                                        owned.source(),
                                        chat,
                                    )
                            )
                        {
                            installed_unretired = true;
                        }
                    }
                    if !installed_unretired {
                        return Ok(());
                    }
                }
                if let (HostedSession::Chat(current), HostedSession::Chat(learned)) =
                    (&mut bound_session, &launch_source)
                    && current.launch.session_id.is_none()
                    && confirmed_identity_update(current, learned)
                {
                    current.launch.session_id = learned.launch.session_id.clone();
                    current.native_continuity = learned.native_continuity.clone();
                }
                require_agent_placement(&tx, &current_agent)?;
                if let HostedSession::Chat(bound) = &bound_session {
                    save_pane_identity_aside(&mut tx, bound)?;
                }
                current_agent.session = Some(bound_session);
                tx.execute(
                    "DELETE FROM agent_launches WHERE agent = ?1 AND session_id = ?2",
                    params![current_agent.id.to_string(), launch_sid.to_string()],
                )
                .map_err(|error| error.to_string())?;
                tx.execute(
                    "UPDATE agents SET record = ?2, session_id = ?3 WHERE id = ?1",
                    params![
                        current_agent.id.to_string(),
                        agent_over_stored(&tx, &current_agent)?,
                        current_agent
                            .session
                            .as_ref()
                            .map(|session| session.id().to_string())
                    ],
                )
                .map_err(|error| error.to_string())?;
                take_back_in(&tx, current_run, false)?;
                tx.commit().map_err(|error| error.to_string())?;
            }
            ClaimStage::PreSend => {
                let tx = self
                    .db
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|error| error.to_string())?;
                let current_run = read_agent_run(&tx, run.id)?;
                let current_agent = read_agent(&tx, run.agent)?;
                if current_run.state != State::Accepted
                    || current_run.revision != claim.revision
                    || current_run.started_ms.is_some()
                    || current_run.provider_key.is_some()
                    || current_agent.closed
                    || !is_live_agent(&tx, current_agent.id)?
                    || continuation_forgone(&tx, current_run.id)?
                    || holds::waits_for_newer(&tx, current_run.id)?
                    || !claim_matches_in(&tx, current_run.id, &claim, ClaimStage::PreSend)?
                {
                    return Ok(());
                }
                let Some(bound) = current_agent.session.as_ref() else {
                    return Ok(());
                };
                if claim.session_id != Some(bound.id()) || retained.returning.contains(&bound.id())
                {
                    return Ok(());
                }
                let has_launch: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM agent_launches WHERE agent = ?1)",
                        [current_agent.id.to_string()],
                        |row| row.get(0),
                    )
                    .map_err(|error| error.to_string())?;
                if has_launch {
                    return Ok(());
                }
                let prior_attempt = retained_send_attempt_in(&tx, current_run.id)?;
                if prior_attempt.is_some() && claim.boot_id != current_proof.boot_id {
                    return Ok(());
                }
                let prior_proof = claim.proof();
                let adopted_matches = retained.adopted_chats.iter().any(|adopted| {
                    prior_attempt
                        .as_ref()
                        .is_none_or(|attempt| adopted.actor == Some(attempt.actor_instance))
                        && (adopted.session.same_process(bound)
                            || (adopted.session.id() == bound.id()
                                && matches!(
                                    (&adopted.session, bound),
                                    (HostedSession::Chat(a), HostedSession::Chat(b))
                                        if a.proof.as_ref() == Some(current_proof)
                                            && b.proof.as_ref() == Some(&prior_proof)
                                            && a.launch.provider == b.launch.provider
                                            && a.launch.recipe.starts_the_same(&b.launch.recipe)
                                )))
                });
                let cross_boot_resumable = prior_attempt.is_none()
                    && claim.boot_id != current_proof.boot_id
                    && matches!(
                        bound,
                        HostedSession::Chat(chat)
                            if chat.launch.session_id.is_some()
                                && chat.terminal.is_none()
                                && chat.proof.as_ref().is_some_and(|proof| {
                                    proof.is_complete() && proof.boot_id != current_proof.boot_id
                                })
                    )
                    && current_agent.console.is_none()
                    && !limits::is_held(&tx, current_run.id)?
                    && limits::goes_on_in(&tx, current_run.id)?.is_none();
                if !adopted_matches && !cross_boot_resumable {
                    return Ok(());
                }
                if let Some(attempt) = prior_attempt.as_ref() {
                    take_back_for_retained_retry_in(&tx, current_run, attempt)?;
                } else {
                    take_back_in(&tx, current_run, false)?;
                }
                tx.commit().map_err(|error| error.to_string())?;
            }
            ClaimStage::SendingRetained => {
                let Some(expected_actor) = claim.actor_instance else {
                    return Ok(());
                };
                let Some(once_name) = claim.once_name.as_deref().filter(|name| !name.is_empty())
                else {
                    return Ok(());
                };
                match retained
                    .sending_verdicts
                    .get(&(run.id, claim.claim_id))
                    .copied()
                {
                    Some(RetainedSendVerdict::Taken) => {
                        let tx = self
                            .db
                            .transaction_with_behavior(TransactionBehavior::Immediate)
                            .map_err(|error| error.to_string())?;
                        if !claim_matches_in(&tx, run.id, &claim, ClaimStage::SendingRetained)? {
                            return Ok(());
                        }
                        tx.execute(
                            "UPDATE agent_runs
                             SET request = CASE WHEN json_valid(request)
                                           THEN json_remove(request, '$.pre_launch_claim', '$.retained_send_attempt')
                                           ELSE request END
                             WHERE id = ?1",
                            [run.id.to_string()],
                        )
                        .map_err(|error| error.to_string())?;
                        tx.commit().map_err(|error| error.to_string())?;
                    }
                    Some(RetainedSendVerdict::Pending) | None => {}
                    Some(RetainedSendVerdict::Untaken) => {
                        if run_is_retained || claim.boot_id != current_proof.boot_id {
                            return Ok(());
                        }
                        let tx = self
                            .db
                            .transaction_with_behavior(TransactionBehavior::Immediate)
                            .map_err(|error| error.to_string())?;
                        let current_run = read_agent_run(&tx, run.id)?;
                        let current_agent = read_agent(&tx, run.agent)?;
                        if current_run.state != State::Accepted
                            || current_run.revision != claim.revision
                            || current_run.started_ms.is_some()
                            || current_run.provider_key.is_some()
                            || current_agent.closed
                            || !is_live_agent(&tx, current_agent.id)?
                            || continuation_forgone(&tx, current_run.id)?
                            || holds::waits_for_newer(&tx, current_run.id)?
                            || !claim_matches_in(
                                &tx,
                                current_run.id,
                                &claim,
                                ClaimStage::SendingRetained,
                            )?
                        {
                            return Ok(());
                        }
                        let Some(bound) = current_agent.session.as_ref() else {
                            return Ok(());
                        };
                        if claim.session_id != Some(bound.id())
                            || retained.returning.contains(&bound.id())
                        {
                            return Ok(());
                        }
                        let has_launch: bool = tx
                            .query_row(
                                "SELECT EXISTS(SELECT 1 FROM agent_launches WHERE agent = ?1)",
                                [current_agent.id.to_string()],
                                |row| row.get(0),
                            )
                            .map_err(|error| error.to_string())?;
                        if has_launch {
                            return Ok(());
                        }
                        let prior_proof = claim.proof();
                        let adopted_matches = retained.adopted_chats.iter().any(|adopted| {
                            adopted.actor == Some(expected_actor)
                                && (adopted.session.same_process(bound)
                                    || (adopted.session.id() == bound.id()
                                        && matches!(
                                            (&adopted.session, bound),
                                            (HostedSession::Chat(a), HostedSession::Chat(b))
                                                if a.proof.as_ref() == Some(current_proof)
                                                    && b.proof.as_ref() == Some(&prior_proof)
                                                    && a.launch.provider == b.launch.provider
                                                    && a.launch.recipe.starts_the_same(&b.launch.recipe)
                                        )))
                        });
                        if !adopted_matches {
                            return Ok(());
                        }
                        let attempt = RetainedSendAttempt {
                            actor_instance: expected_actor,
                            once_name: once_name.to_owned(),
                        };
                        take_back_for_retained_retry_in(&tx, current_run, &attempt)?;
                        tx.commit().map_err(|error| error.to_string())?;
                    }
                }
            }
        }
        Ok(())
    }

    /// The unfinished runs of `agent` that its provider may have got.
    pub(in crate::host) fn sent_agent_runs(&self, agent: AgentId) -> Result<Vec<Run>, String> {
        let mut query = self
            .db
            .prepare(&format!(
                "SELECT r.id, r.record FROM agent_runs r WHERE r.agent = ?1
                 AND r.state IN ('accepted', 'running', 'waiting') AND NOT ({UNSENT})"
            ))
            .map_err(|error| error.to_string())?;
        read_list("agent_runs", &mut query, [agent.to_string()])?.collect()
    }

    /// Settles what the agent in `source` had been sent, whose process is gone
    /// with no word of how any of it ended. Its unsent prompts stay queued, and
    /// a run that can't be read stays as it is.
    pub(in crate::host) fn settle_lost_agent_runs(
        &mut self,
        source: &HostedSession,
        now_ms: u64,
    ) -> Result<(), String> {
        let Some(agent) = self.agent_for_session(source.id())?.filter(|agent| {
            agent
                .session
                .as_ref()
                .is_some_and(|bound| bound.same_process(source))
        }) else {
            return Ok(());
        };
        for run in self.sent_agent_runs(agent.id)? {
            self.settle_lost_run(
                &run,
                false,
                "The agent's process was lost without proof of this prompt's final outcome. Its effects may have occurred; inspect the conversation before sending more work.",
                now_ms,
            )?;
        }
        Ok(())
    }

    /// Settles `run`, which was sent to a process that is gone, as it goes on
    /// or, where it can't, as ended with `unproven` for its outcome.
    /// `requeue` as for [`Settler::Lost`].
    fn settle_lost_run(
        &mut self,
        run: &Run,
        requeue: bool,
        unproven: &str,
        now_ms: u64,
    ) -> Result<(), String> {
        // A run a confirmed update stopped ended because of the update,
        // even when the daemon went before the provider said so: it
        // carries on its turn where it can, or else ends as stopped, and
        // its agent goes on to its queued prompts either way.
        // So does one sent to carry on such a turn before it started:
        // it is sent again, unless its owner interrupted it meanwhile.
        // Any other that its provider had was cut off, and goes on once
        // its conversation is open again, where the daemon decides that.
        // One the update stopped before its provider started it goes
        // back to the queue, to be sent after the update, unless a
        // retained helper this daemon did not adopt may already have it.
        let suspension = update_suspension(&self.db, run.id)?;
        if suspension == Some(UpdateSuspension::Stopped)
            || run.state == State::Accepted
                && resumes_after_update(&self.db, run.id)?
                && limits::stopped(&self.db, run.id)?.is_none()
        {
            self.advance_agent_run(
                run.id,
                run.revision,
                Update::Finished {
                    state: State::Interrupted,
                    result: ResultSummary::default(),
                },
                now_ms,
                Settler::Lost { requeue },
            )?;
            return Ok(());
        }
        let lost = if limits::went_down(&self.db, run, now_ms)? {
            limits::Lost::WentDown
        } else {
            limits::Lost::Process
        };
        if suspension.is_none() && self.cut_off_agent_run(run, lost, now_ms)? {
            return Ok(());
        }
        let (state, diagnostic) = if let Some(suspension) = suspension {
            (State::Cancelled, suspension.unconfirmed().to_owned())
        } else {
            let over = limits::cut_and_over(&self.db, run, lost, now_ms)?;
            (
                State::Interrupted,
                over.unwrap_or_else(|| unproven.to_owned()),
            )
        };
        self.update_agent_run(
            run.id,
            run.revision,
            Update::Finished {
                state,
                result: ResultSummary {
                    diagnostic: Some(diagnostic),
                    ..Default::default()
                },
            },
            now_ms,
        )?;
        Ok(())
    }

    /// Has `run` go on from where it was cut off. False where it can't.
    fn cut_off_agent_run(
        &mut self,
        run: &Run,
        lost: limits::Lost,
        now_ms: u64,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let goes_on = limits::cut_off(&tx, run, lost, now_ms)?.is_some();
        tx.commit().map_err(|error| error.to_string())?;
        Ok(goes_on)
    }

    /// Advance only the exact observed revision. Duplicate provider outcomes
    /// and an older turn's delayed completion cannot overwrite a newer result.
    ///
    /// Every accepted update is a run-state transition (streamed output never
    /// reaches the registry), so each one advances the model sequence in the
    /// same transaction: the `AgentsChanged` edge announcing it is then a real
    /// edge that watchers order against, not a repeat of an older sequence.
    pub(crate) fn update_agent_run(
        &mut self,
        id: RunId,
        revision: u64,
        update: Update,
        now_ms: u64,
    ) -> Result<Run, String> {
        self.advance_agent_run(id, revision, update, now_ms, Settler::Daemon)
    }

    /// [`Self::update_agent_run`] with what the run's provider reported of
    /// its turn. A turn a confirmed update stopped, which the provider
    /// reports cancelled, or a lost retained provider reports interrupted,
    /// goes on after the update as the same run where it can
    /// ([`continues_after_update`]); the run is then back in its agent's
    /// queue rather than finished.
    #[cfg(test)]
    pub(crate) fn report_agent_run(
        &mut self,
        id: RunId,
        revision: u64,
        update: Update,
        now_ms: u64,
    ) -> Result<Run, String> {
        let settler = Settler::Provider {
            stopping: self.stopping,
        };
        self.advance_agent_run(id, revision, update, now_ms, settler)
    }

    /// The daemon closes its providers to exit from now on; see
    /// [`STOPPED_WITH_DAEMON`].
    pub(in crate::host) fn set_stopping(&mut self) {
        self.stopping = true;
    }

    /// Record a daemon-local observation under the same writer transaction
    /// that checks its binding. A retired or superseded observation is safe
    /// to acknowledge. A failed transaction is left with the caller to retry.
    #[cfg(test)]
    pub(in crate::host) fn record_native_agent_run(
        &mut self,
        source: &crate::chat::Session,
        id: RunId,
        update: &Update,
        now_ms: u64,
    ) -> Result<bool, ExecutionError> {
        self.record_native_agent_run_with_provider_end(source, id, update, now_ms, false, None)
            .map(|(recorded, _)| recorded)
    }

    /// Record a daemon-local observation under the same writer transaction
    /// that checks its binding, and when `provider_ended` is true also mark
    /// any unacknowledged interruption of the agent's exact bound process as
    /// having no remaining provider process in the same transaction. Returns
    /// `(run_recorded, interrupted_slot_freed)`.
    pub(in crate::host) fn record_native_agent_run_with_provider_end(
        &mut self,
        source: &crate::chat::Session,
        id: RunId,
        update: &Update,
        now_ms: u64,
        provider_ended: bool,
        ended_turn: Option<EndedTurn>,
    ) -> Result<(bool, bool), ExecutionError> {
        let stopping = self.stopping;
        // Toggling a live run between Running and Waiting while a provider
        // pauses for user input changes only same-boot status: on power loss
        // the provider process is dead regardless. Started, Finished, and
        // provider_ended transitions stay under WAL PRAGMA synchronous=FULL.
        let normal_sync = !provider_ended && matches!(update, Update::Waiting | Update::Resumed);
        let run_in_tx = |db: &mut Connection| -> Result<(bool, bool), ExecutionError> {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let run = read_agent_run(&tx, id)?;
            let agent = read_agent(&tx, run.agent)?;
            if run.id != id || agent.id != run.agent {
                return Err(ExecutionError::Reject(
                    "Stored agent execution IDs disagree".into(),
                ));
            }
            if agent.closed
                || !matches!(&agent.session, Some(HostedSession::Chat(bound))
                    if crate::agent_execution::same_chat_process(bound, source))
            {
                return Ok((false, false));
            }
            let mut recorded = false;
            if !run.state.is_terminal() && !waits_to_go_on(&tx, id)? {
                if let Err(reason) = validate_run_update(&run, update) {
                    tracing::warn!(%id, reason, "provider observation does not match the run");
                } else {
                    let settler = Settler::Provider { stopping };
                    apply_run_update(&tx, run, update.clone(), now_ms, settler, ended_turn)?;
                    recorded = true;
                }
            }
            let freed_slot = provider_ended && note_interrupted_process_gone_sql(&tx, agent.id)?;
            if recorded || freed_slot {
                tx.commit()?;
            }
            Ok((recorded, freed_slot))
        };
        if normal_sync {
            let mut db = super::PragmaOverride::set(&mut self.db, "synchronous", "NORMAL")?;
            let result = run_in_tx(&mut db);
            let restored = db.restore();
            match (result, restored) {
                (Ok(outcome), Ok(())) => Ok(outcome),
                (Err(error), _) => Err(error),
                (Ok(_), Err(error)) => Err(error.into()),
            }
        } else {
            run_in_tx(&mut self.db)
        }
    }

    /// Marks any unacknowledged interruption of the open agent bound to
    /// `source` as having no remaining provider process, freeing its
    /// concurrency slot without recording full attachment teardown
    /// (`process_end`). Returns whether a slot was newly marked free.
    pub(in crate::host) fn note_interrupted_process_gone(
        &mut self,
        source: &HostedSession,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let Some(agent) = process_agent(&tx, source)? else {
            return Ok(false);
        };
        if agent.closed
            || !agent
                .session
                .as_ref()
                .is_some_and(|bound| bound.same_process(source))
        {
            return Ok(false);
        }
        let freed = note_interrupted_process_gone_in(&tx, agent.id)?;
        if freed {
            tx.commit().map_err(|error| error.to_string())?;
        }
        Ok(freed)
    }

    /// Notes on the unfinished `run` that `by`, an agent that doesn't own it,
    /// is stopping it, for the run's owner to read once it ended so. `None`
    /// takes that back, where it couldn't be stopped. A run that says
    /// something already, as that it waits for a slot, never started.
    pub(in crate::host) fn note_run_stopped_by(
        &mut self,
        run: RunId,
        by: Option<Lineage>,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut run = read_agent_run(&tx, run)?;
        let said = run.result.diagnostic.as_deref();
        if run.state.is_terminal() || said.is_some_and(|said| !said.starts_with(STOPPED_BY_ANOTHER))
        {
            return Ok(());
        }
        run.result.diagnostic = by.map(|by| format!("{STOPPED_BY_ANOTHER}{by}"));
        tx.execute(
            "UPDATE agent_runs SET record = ?2 WHERE id = ?1",
            params![run.id.to_string(), run_over_stored(&tx, &run)?],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())
    }

    /// Cancels `run` as its agent closes. Unlike its dispatcher, the close
    /// cannot tell whether a claimed prompt reached the provider, so only a
    /// queued one gives its message back.
    pub(crate) fn cancel_agent_run_at_close(
        &mut self,
        run: &Run,
        now_ms: u64,
    ) -> Result<Run, String> {
        self.advance_agent_run(
            run.id,
            run.revision,
            Update::Finished {
                state: State::Cancelled,
                result: run.result.clone(),
            },
            now_ms,
            Settler::Close,
        )
    }

    fn advance_agent_run(
        &mut self,
        id: RunId,
        revision: u64,
        update: Update,
        now_ms: u64,
        settler: Settler,
    ) -> Result<Run, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let run = advance_agent_run_in(&tx, id, revision, update, now_ms, settler, None)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(run)
    }
}

/// Who settles a run. A run that fails or is cancelled before its provider
/// started the turn proves, by who settles it, whether its prompt reached
/// the provider and so whether its message comes back.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Settler {
    /// Its dispatcher or a withdrawal: the provider never had the prompt.
    Daemon,
    /// The turn's outcome as its provider reported it, which also says the
    /// provider never had a prompt it refused before starting, or as the
    /// daemon found it, lost with its provider. `stopping` is whether the
    /// daemon was closing its providers to exit.
    Provider { stopping: bool },
    /// Its agent's close. A claimed prompt may already be with the provider,
    /// awaiting its acknowledgement; only a queued one is proved unsent.
    Close,
    /// A daemon that serves after the last one was lost, settling a run it
    /// left that the update stopped or that was carrying on such a turn. It
    /// is no report of the provider's, so nothing reads it as a late one.
    /// `requeue` is false when the run's conversation is a retained helper
    /// that this daemon did not adopt: that helper may have taken a prompt
    /// its provider never reported starting, so the prompt is not sent
    /// again.
    Lost { requeue: bool },
    /// The run waited to go on and doesn't, as its diagnostic says: the person
    /// closed the agent or what it was in, paused its automation, archived its
    /// account or dropped the run from the agent's queue, or nothing could
    /// carry it on. That ended it, whatever it waited for.
    PutAway,
}

/// A healthy adopted chat owned by the starting daemon, paired with its
/// authenticated retained-actor instance UUID when backed by a retained helper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host) struct AdoptedChat {
    pub(in crate::host) session: HostedSession,
    pub(in crate::host) actor: Option<Uuid>,
}

/// What the retained helpers a starting daemon adopted hold, as their
/// journals and attachments say, along with startup evidence needed to decide
/// whether a prior daemon's staged pre-launch or pre-send claim may be
/// retracted. [`Default`] is strictly fail-closed.
#[derive(Debug, Default)]
pub(in crate::host) struct Retained {
    /// Each run a helper owns, once for each descriptor its conversation goes
    /// by.
    pub(in crate::host) runs: Vec<(RunId, HostedSession)>,
    /// Each descriptor an adopted helper's conversation goes by, whether or
    /// not it owns a run.
    pub(in crate::host) actors: Vec<HostedSession>,
    /// The chats whose helpers haven't said yet what they hold, but live.
    pub(in crate::host) returning: BTreeSet<TerminalId>,
    /// The starting daemon's complete host proof; absent fails closed.
    pub(in crate::host) current_proof: Option<HostSessionProof>,
    /// Whether startup is clear of pending updates and recovery holds so
    /// staged pre-launch/pre-send claims may be evaluated.
    pub(in crate::host) allow_claim_recovery: bool,
    /// Healthy adopted chats (retained actors and Codex) owned by this daemon.
    pub(in crate::host) adopted_chats: Vec<AdoptedChat>,
    /// Session IDs occupied in memory or in the holder directories on disk.
    pub(in crate::host) occupied_sessions: BTreeSet<TerminalId>,
    /// Whether the holder directories were scanned without I/O error.
    pub(in crate::host) holder_scan_ok: bool,
    /// Pending `native_actor_ownerships` actor UUIDs whose uninstalled helper
    /// and provider were proved gone, so an unstarted launch can clear them.
    pub(in crate::host) abandoned_pending_actors: BTreeSet<Uuid>,
    /// Verdicts from surviving `takes_once` helpers for prior-incarnation
    /// [`ClaimStage::SendingRetained`] claims, keyed by `(run, claim_id)`.
    pub(in crate::host) sending_verdicts: BTreeMap<(RunId, Uuid), RetainedSendVerdict>,
}

fn retained_send_attempt_in(
    db: &Connection,
    run: RunId,
) -> Result<Option<RetainedSendAttempt>, String> {
    let row: Option<(bool, Option<String>, Option<String>)> = db
        .query_row(
            "SELECT json_valid(request),
                    CASE WHEN json_valid(request) THEN json_type(request, '$.retained_send_attempt') END,
                    CASE WHEN json_valid(request) THEN json_extract(request, '$.retained_send_attempt') END
             FROM agent_runs WHERE id = ?1",
            [run.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let Some((valid, kind, raw)) = row else {
        return Ok(None);
    };
    if !valid {
        return Err("Stored agent request JSON is invalid".into());
    }
    match kind.as_deref() {
        None => Ok(None),
        Some("object") => {
            let raw = raw.ok_or_else(|| "Missing retained_send_attempt payload".to_string())?;
            let attempt: RetainedSendAttempt = decode(&raw)?;
            if attempt.once_name.is_empty() {
                return Err("Stored retained_send_attempt has empty once_name".into());
            }
            Ok(Some(attempt))
        }
        Some(other) => Err(format!("Invalid retained_send_attempt JSON type: {other}")),
    }
}

/// Whether `run` carries a `$.retained_send_attempt` sidecar, a
/// [`ClaimStage::SendingRetained`] claim, or unreadable request/claim JSON,
/// meaning a prior retained-helper send may still arrive late and its mailbox
/// message must not be returned to `pending`.
fn has_unconfirmed_retained_send_in(db: &Connection, run: RunId) -> Result<bool, ExecutionError> {
    let unconfirmed: Option<bool> = db
        .query_row(
            "SELECT CASE WHEN NOT json_valid(request) THEN 1
                         WHEN json_type(request, '$.retained_send_attempt') IS NOT NULL THEN 1
                         WHEN json_extract(request, '$.pre_launch_claim.stage') = 'sending_retained' THEN 1
                         WHEN json_type(request, '$.pre_launch_claim') IS NOT NULL
                              AND json_type(request, '$.pre_launch_claim') != 'object' THEN 1
                         ELSE 0 END
             FROM agent_runs WHERE id = ?1",
            [run.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(unconfirmed.unwrap_or(false))
}

/// Extracts the `(actor_instance, once_name)` guard from a run's
/// `$.pre_launch_claim` (when [`ClaimStage::SendingRetained`]) or
/// `$.retained_send_attempt` sidecar.
fn unconfirmed_retained_attempt_in(
    db: &Connection,
    run: RunId,
) -> Result<Option<RetainedSendAttempt>, String> {
    let raw_claim: Option<String> = db
        .query_row(
            "SELECT CASE WHEN json_valid(request)
                              AND json_type(request, '$.pre_launch_claim') = 'object'
                         THEN json_extract(request, '$.pre_launch_claim') END
             FROM agent_runs WHERE id = ?1",
            [run.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?
        .flatten();
    if let Some(raw_claim) = raw_claim {
        let claim: PreLaunchClaim = decode(&raw_claim)?;
        if claim.stage == ClaimStage::SendingRetained {
            let actor_instance = claim
                .actor_instance
                .ok_or_else(|| "SendingRetained claim missing actor_instance".to_string())?;
            let once_name = claim
                .once_name
                .filter(|name| !name.is_empty())
                .ok_or_else(|| "SendingRetained claim missing once_name".to_string())?;
            return Ok(Some(RetainedSendAttempt {
                actor_instance,
                once_name,
            }));
        }
    }
    retained_send_attempt_in(db, run)
}

fn claim_matches_in(
    db: &Connection,
    run_id: RunId,
    claim: &PreLaunchClaim,
    expected_stage: ClaimStage,
) -> Result<bool, String> {
    if !claim.has_valid_proof() || claim.stage != expected_stage {
        return Ok(false);
    }
    if expected_stage == ClaimStage::SendingRetained
        && (claim.actor_instance.is_none() || claim.once_name.as_deref().is_none_or(str::is_empty))
    {
        return Ok(false);
    }
    let row: Option<(String, u64, bool, Option<String>)> = db
        .query_row(
            "SELECT r.state, r.revision,
                    EXISTS(SELECT 1 FROM agent_dispatches d WHERE d.run = r.id),
                    CASE WHEN json_valid(r.request)
                         THEN CASE WHEN json_type(r.request, '$.pre_launch_claim') = 'object'
                                   THEN json_extract(r.request, '$.pre_launch_claim') END
                    END
             FROM agent_runs r WHERE r.id = ?1",
            [run_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let Some((state, revision, dispatched, stored_claim)) = row else {
        return Ok(false);
    };
    if state != "accepted" || revision != claim.revision || !dispatched {
        return Ok(false);
    }
    let Some(stored_claim) = stored_claim else {
        return Ok(false);
    };
    let Ok(stored) = decode::<PreLaunchClaim>(&stored_claim) else {
        return Ok(false);
    };
    Ok(stored.claim_id == claim.claim_id
        && stored.matches_proof(&claim.proof())
        && stored.revision == claim.revision
        && stored.stage == expected_stage
        && stored.session_id == claim.session_id
        && stored.actor_instance == claim.actor_instance
        && stored.once_name == claim.once_name)
}

pub(super) fn run_matches_expected_in(
    db: &Connection,
    run: RunId,
    expected_revision: u64,
    expected_claim: Option<Uuid>,
) -> Result<bool, String> {
    let row: Option<(u64, Option<String>)> = db
        .query_row(
            "SELECT revision,
                    CASE WHEN json_valid(request)
                         THEN CASE WHEN json_type(request, '$.pre_launch_claim') = 'object'
                                   THEN json_extract(request, '$.pre_launch_claim') END
                    END
             FROM agent_runs WHERE id = ?1",
            [run.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let Some((revision, raw_claim)) = row else {
        return Ok(false);
    };
    if revision != expected_revision {
        return Ok(false);
    }
    match expected_claim {
        Some(expected_claim_id) => Ok(raw_claim.is_some_and(|raw| {
            decode::<PreLaunchClaim>(&raw).is_ok_and(|claim| claim.claim_id == expected_claim_id)
        })),
        None => Ok(raw_claim.is_none()),
    }
}

pub(super) fn read_agent_run_in(db: &Connection, id: RunId) -> Result<Run, String> {
    Ok(read_agent_run(db, id)?)
}

/// A retained actor's semantic cursor and run transition share this
/// transaction. What it records is its provider's report.
pub(super) fn update_agent_run_in(
    tx: &Transaction<'_>,
    id: RunId,
    revision: u64,
    update: Update,
    now_ms: u64,
    stopping: bool,
    ended_turn: Option<EndedTurn>,
) -> Result<Run, String> {
    let settler = Settler::Provider { stopping };
    advance_agent_run_in(tx, id, revision, update, now_ms, settler, ended_turn)
}

/// Ends `run` as cancelled, for the reason `why`, if it still waits in its
/// agent's queue, proved unsent. Returns whether it did.
pub(super) fn withdraw_unsent_in(
    tx: &Transaction<'_>,
    run: RunId,
    why: &str,
    now_ms: u64,
) -> Result<bool, String> {
    if !run_is_unsent(tx, run)? {
        return Ok(false);
    }
    let revision = read_agent_run(tx, run)?.revision;
    let cancelled = Update::Finished {
        state: State::Cancelled,
        result: ResultSummary {
            diagnostic: Some(why.into()),
            ..Default::default()
        },
    };
    advance_agent_run_in(tx, run, revision, cancelled, now_ms, Settler::Daemon, None)?;
    Ok(true)
}

fn advance_agent_run_in(
    tx: &Transaction<'_>,
    id: RunId,
    revision: u64,
    update: Update,
    now_ms: u64,
    settler: Settler,
    ended_turn: Option<EndedTurn>,
) -> Result<Run, String> {
    let run = read_agent_run(tx, id)?;
    if run.revision != revision || run.state.is_terminal() {
        return Err("The agent run has already advanced or finished".into());
    }
    // Until a run carrying on an update's stopped turn is sent again, what a
    // provider reports of it is about the stopped turn, which already ended,
    // so it changes nothing. Once sent, a report may be the continuation's,
    // even before it started.
    if matches!(settler, Settler::Provider { .. }) && waits_to_go_on(tx, id)? {
        return Ok(run);
    }
    validate_run_update(&run, &update)?;
    apply_run_update(tx, run, update, now_ms, settler, ended_turn).map_err(Into::into)
}

fn read_agent_run(db: &Connection, id: RunId) -> Result<Run, ExecutionError> {
    read_execution_record(
        db,
        "SELECT record FROM agent_runs WHERE id = ?1",
        id.to_string(),
    )?
    .ok_or_else(|| ExecutionError::Reject(format!("No run has the ID {id}")))
}

fn validate_run_update(run: &Run, update: &Update) -> Result<(), &'static str> {
    match update {
        Update::Started { provider_key } => {
            if run.state != State::Accepted || provider_key.is_empty() || provider_key.len() > 1024
            {
                return Err("The provider start does not match an accepted run");
            }
        }
        Update::Waiting if run.state == State::Running => {}
        Update::Resumed if run.state == State::Waiting => {}
        Update::Finished { state, .. } if state.is_terminal() => {
            // A continuation keeps the old turn's key but can succeed only
            // once its provider has reported starting the new turn.
            if *state == State::Succeeded
                && (run.provider_key.is_none() || run.state == State::Accepted)
            {
                return Err("An unconfirmed provider turn cannot succeed");
            }
        }
        _ => return Err("The provider update does not match the agent run state"),
    }
    Ok(())
}

fn apply_run_update(
    tx: &Transaction<'_>,
    mut run: Run,
    update: Update,
    now_ms: u64,
    settler: Settler,
    ended_turn: Option<EndedTurn>,
) -> Result<Run, ExecutionError> {
    let id = run.id;
    let was_accepted = run.state == State::Accepted;
    let mut resolved_ended_turn = None;
    let mut was_limited = false;
    let mut provider_diagnostic = None;
    match update {
        Update::Started { provider_key } => {
            run.provider_key = Some(provider_key);
            // A run carrying on the turn an update stopped began then.
            run.started_ms.get_or_insert(now_ms);
            limits::went_on(tx, id, now_ms)?;
            run.state = State::Running;
        }
        Update::Waiting => run.state = State::Waiting,
        Update::Resumed => run.state = State::Running,
        Update::Finished { state, mut result } => {
            let stopped_by = run
                .result
                .diagnostic
                .clone()
                .filter(|said| said.starts_with(STOPPED_BY_ANOTHER));
            // One that waited for an agent slot starts no more.
            result.diagnostic.take_if(|said| said == WAITS_FOR_SLOT);
            let state = if matches!(settler, Settler::Provider { .. })
                && state == State::Failed
                && result
                    .diagnostic
                    .as_deref()
                    .is_some_and(|said| ProviderExit::said_in(said).is_some())
            {
                state_after_exit(tx, id)?
            } else {
                state
            };
            if state != State::Succeeded && ended_turn.is_some() {
                provider_diagnostic = result.diagnostic.clone();
            }
            // A provider failure from usage, sign-in, or (for automations)
            // capacity/connection, or a daemon launch failure before the
            // prompt was sent, holds the run instead of draining the queue.
            if matches!(settler, Settler::Provider { .. } | Settler::Daemon)
                && state == State::Failed
            {
                if let Some(held) = limits::hold(tx, &run, &result, now_ms, ended_turn, settler)? {
                    return Ok(held);
                }
                if matches!(settler, Settler::Provider { .. }) {
                    limits::say_why_over(tx, &run, &mut result)?;
                }
            }
            if matches!(settler, Settler::Provider { .. })
                && state != State::Succeeded
                && let Some(cut) = limits::ended_with_computer(tx, &run, now_ms)?
            {
                return Ok(cut);
            }
            let suspension = update_suspension(tx, id)?;
            // A run that was to go on past a usage limit ends as that stopped
            // it, not as an update did.
            let mut left = limits::left(tx, id)?;
            let limited = run.state == State::Accepted
                && left.as_ref().is_some_and(limits::Stopped::is_limited);
            was_limited = limited;
            resolved_ended_turn = if limited {
                match (
                    left.as_ref().and_then(limits::Stopped::ended_turn),
                    ended_turn,
                ) {
                    (Some(stored), Some(caller))
                        if matches!(settler, Settler::Provider { .. })
                            && caller.instance != stored.instance =>
                    {
                        Some(caller)
                    }
                    (Some(stored), Some(caller))
                        if caller.instance == stored.instance && caller.turn == stored.turn =>
                    {
                        Some(EndedTurn {
                            finished_at: stored.finished_at.or(caller.finished_at),
                            ..stored
                        })
                    }
                    (Some(stored), _) => Some(stored),
                    (None, caller) => caller,
                }
            } else {
                ended_turn
            };
            let carrying_on =
                run.state == State::Accepted && !limited && resumes_after_update(tx, id)?;
            let forgone = continuation_forgone(tx, id)?;
            let reported = matches!(settler, Settler::Provider { .. } | Settler::Lost { .. });
            // The turn a confirmed update stopped goes on after the update,
            // where it can, as this same run, as does one sent to carry on
            // such a turn whose provider was lost before it started.
            if reported
                && (matches!(state, State::Cancelled | State::Interrupted)
                    && continues_after_update(tx, &run)?
                    || state == State::Interrupted && carrying_on && !forgone)
            {
                return take_back_for_continuation_in(tx, run, result);
            }
            // One an update stopped after its dispatcher claimed it but
            // before its provider started it, whose daemon was lost before
            // anything said whether the provider got it, goes back to its
            // place in the queue, unsent, and is sent after the update as
            // though nobody had claimed it. Each provider says it started a
            // turn as it writes the prompt, and a retained provider that got
            // it still owns it at the next daemon, so this sends it twice
            // only if the daemon was lost between that write and recording
            // the start; leaving it ended would lose it, and a message with
            // it, without anyone asked to look. One its owner interrupted
            // stays stopped, as does one whose retained helper the next
            // daemon could not adopt: that helper may have taken it, so it
            // ends unconfirmed rather than going twice.
            if settler == (Settler::Lost { requeue: true })
                && state == State::Interrupted
                && run.state == State::Accepted
                && run.provider_key.is_none()
                && suspension == Some(UpdateSuspension::Stopped)
                && !carrying_on
                && !forgone
                && requeues_unstarted(tx, &run)?
            {
                if has_unconfirmed_retained_send_in(tx, id)? {
                    if let Ok(Some(attempt)) = unconfirmed_retained_attempt_in(tx, id) {
                        return take_back_for_retained_retry_in(tx, run, &attempt);
                    }
                } else {
                    return take_back_in(tx, run, false);
                }
            }
            // A run that fails or is cancelled before its provider started
            // the turn never gave the provider its prompt, when that is
            // proved. An interrupted one may have, so its message stays given,
            // as does one whose provider started its turn before an update
            // stopped it or whose prior retained-helper send may still arrive.
            if run.state == State::Accepted
                && run.provider_key.is_none()
                && matches!(state, State::Failed | State::Cancelled)
                && (settler != Settler::Close || run_is_unsent(tx, id)?)
                && !has_unconfirmed_retained_send_in(tx, id)?
            {
                let returned = super::mailbox::return_run_message_in(tx, id)?;
                if returned && result.diagnostic.as_deref() == Some(UNVERIFIED_BEHIND) {
                    result.diagnostic = Some(UNVERIFIED_BEHIND_MESSAGE.into());
                }
            }
            // What follows an update's stop is not for it to promise once
            // the agent closes, or its owner interrupted it and withdrew
            // their own queue.
            let stopped = if settler == Settler::Close || forgone {
                STOPPED_FOR_UPDATE_BRIEF
            } else {
                STOPPED_FOR_UPDATE
            };
            let (state, mut result) = match state {
                State::Failed | State::Cancelled if limited => match left.take() {
                    Some(left) if settler == Settler::PutAway => {
                        let reason = result.diagnostic.take();
                        let (state, mut ended) = left.end(state, result);
                        if let Some(reason) = reason {
                            limits::give_reason(&mut ended, reason);
                        }
                        (state, ended)
                    }
                    Some(left) => left.end(state, result),
                    None => (state, result),
                },
                // The turn a confirmed update stopped says why it stopped,
                // and a provider lost meanwhile is no unexplained loss.
                // One withdrawn while waiting to carry on an update's stopped
                // turn was never stopped for good by anything but the update,
                // nor was one whose owner's interrupt kept it from carrying on.
                State::Cancelled if carrying_on => {
                    result.diagnostic = Some(stopped.into());
                    (State::Cancelled, result)
                }
                State::Failed if carrying_on && stopped == STOPPED_FOR_UPDATE_BRIEF => {
                    result.diagnostic = Some(stopped.into());
                    (State::Cancelled, result)
                }
                State::Cancelled if suspension == Some(UpdateSuspension::Stopped) => {
                    result
                        .diagnostic
                        .take_if(|reason| reason == crate::agent_execution::CLOSED_UNREPORTED);
                    result.diagnostic.get_or_insert_with(|| stopped.into());
                    (State::Cancelled, result)
                }
                State::Interrupted
                    if reported
                        && (suspension == Some(UpdateSuspension::Stopped) || carrying_on) =>
                {
                    result.diagnostic = Some(STOPPED_FOR_UPDATE_UNCONFIRMED.into());
                    (State::Cancelled, result)
                }
                // A run that could not carry on the turn an update stopped
                // ended because of the update; the queue behind it goes on.
                State::Failed if carrying_on => {
                    let reason = result.diagnostic.take().unwrap_or_default();
                    let reason = reason.trim().trim_end_matches('.');
                    result.diagnostic = Some(if reason.is_empty() {
                        format!("{NOT_CONTINUED_AFTER_UPDATE}. {QUEUE_GOES_ON}")
                    } else {
                        format!("{NOT_CONTINUED_AFTER_UPDATE}: {reason}. {QUEUE_GOES_ON}")
                    });
                    (State::Cancelled, result)
                }
                // Nothing else says why, unless someone had asked it to stop.
                State::Cancelled
                    if settler == (Settler::Provider { stopping: true })
                        && result.diagnostic.as_deref().is_none_or(|reason| {
                            reason == crate::agent_execution::CLOSED_UNREPORTED
                        })
                        && !limits::stop_asked(tx, id)? =>
                {
                    result.diagnostic = Some(STOPPED_WITH_DAEMON.into());
                    (State::Cancelled, result)
                }
                _ => (state, result),
            };
            if let Some(left) = left {
                let provider = read_agent(tx, run.agent)?.spec.provider;
                let went_on = left.went_on_by_itself();
                result = left.followed_by(provider, result);
                // Nothing else in the result says that nobody asked for this.
                if result.diagnostic.is_none() {
                    result.diagnostic = went_on;
                }
            }
            if state == State::Succeeded && result.diagnostic.is_none() {
                result.diagnostic = started_on(&mut run);
            }
            if let Some(by) = stopped_by.filter(|_| state != State::Succeeded) {
                result.diagnostic = Some(match result.diagnostic.take() {
                    Some(ended) if !ended.starts_with(&by) => format!("{by}\n{ended}"),
                    _ => by,
                });
            }
            result.bound();
            run.result = result;
            run.state = state;
            run.finished_ms = Some(now_ms);
        }
    }
    run.revision = run
        .revision
        .checked_add(1)
        .ok_or("Agent run revision exhausted")?;
    let interrupted_before_send = was_accepted
        && run.state == State::Interrupted
        && run.started_ms.is_none()
        && run.provider_key.is_none();
    // A helper that outlived its daemon may have been handed the prompt.
    let may_have_prompt = interrupted_before_send && helper_may_have_prompt(tx, id)?;
    let ended_turn_json = match resolved_ended_turn {
        Some(ended_turn)
            if matches!(
                run.state,
                State::Failed | State::Cancelled | State::Interrupted
            ) && (was_limited || {
                let provider = read_agent(tx, run.agent)?.spec.provider;
                provider_diagnostic
                    .as_deref()
                    .or(run.result.diagnostic.as_deref())
                    .and_then(|diagnostic| Cause::of_failure(provider, diagnostic))
                    .is_some()
            }) && !is_person_interactive_run(tx, run.agent, id)? =>
        {
            Some(encode(&ended_turn)?)
        }
        _ => None,
    };
    tx.execute(
        "UPDATE agent_runs SET state = ?2, revision = ?3, record = ?4,
             request = CASE WHEN json_valid(request) THEN
                 CASE WHEN ?6 IS NOT NULL THEN
                     json_set(
                         CASE WHEN ?5 AND json_type(request, '$.pre_launch_claim') = 'object'
                              THEN json_set(
                                  json_remove(request, '$.pre_launch_claim', '$.retained_send_attempt'),
                                  '$.prompt_unsent',
                                  json('true')
                              )
                              ELSE json_remove(request, '$.pre_launch_claim', '$.retained_send_attempt')
                         END,
                         '$.ended_turn',
                         json(?6)
                     )
                 WHEN ?5 AND json_type(request, '$.pre_launch_claim') = 'object'
                      THEN json_set(
                          json_remove(request, '$.pre_launch_claim', '$.retained_send_attempt'),
                          '$.prompt_unsent',
                          json('true')
                      )
                 ELSE json_remove(request, '$.pre_launch_claim', '$.retained_send_attempt')
                 END
             ELSE request END
         WHERE id = ?1",
        params![
            id.to_string(),
            state_key(run.state),
            run.revision,
            run_over_stored(tx, &run)?,
            interrupted_before_send,
            ended_turn_json,
        ],
    )?;
    if may_have_prompt {
        tx.execute(
            "UPDATE agent_runs SET request = json_set(request, '$.prompt_may_be_sent', json('true'))
             WHERE id = ?1",
            [id.to_string()],
        )?;
    }
    super::automation_attention::stage(tx, &run)?;
    tx.execute(
        "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
        [],
    )?;
    Ok(run)
}

/// Whether `run` ended `Interrupted` while it still held a pre-send
/// [`PreLaunchClaim`], proving its prompt was never handed to a provider.
/// Kept beside the request, where older builds ignore it.
pub(super) fn interrupted_before_send(db: &Connection, run: RunId) -> Result<bool, String> {
    db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM agent_runs
         WHERE id = ?1 AND state = 'interrupted'
           AND json_valid(request)
           AND json_type(request, '$.prompt_unsent') = 'true')",
    )
    .and_then(|mut query| query.query_row([run.to_string()], |row| row.get(0)))
    .map_err(|error| error.to_string())
}

/// Whether a claimed `run` was offered to a helper that outlived its daemon,
/// so that its prompt may have arrived though nobody heard of it.
fn helper_may_have_prompt(db: &Connection, run: RunId) -> Result<bool, ExecutionError> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_runs
         WHERE id = ?1 AND json_valid(request)
           AND (json_type(request, '$.retained_send_attempt') IS NOT NULL
                OR json_extract(request, '$.pre_launch_claim.stage') = 'sending_retained'))",
        [run.to_string()],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

/// Whether `run` ended `Interrupted` and its prompt surely reached nobody:
/// [`interrupted_before_send`], without those a helper may have had.
pub(super) fn surely_unsent(db: &Connection, run: RunId) -> Result<bool, String> {
    if !interrupted_before_send(db, run)? {
        return Ok(false);
    }
    db.query_row(
        "SELECT json_type(request, '$.prompt_may_be_sent') IS NULL
         FROM agent_runs WHERE id = ?1",
        [run.to_string()],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

/// Whether `current` is `accepted` with only its provider-confirmed first
/// conversation identity (and for Codex, durable continuity) learned on the
/// exact same process.
fn learned_confirmed_session_identity(
    current: Option<&HostedSession>,
    accepted: Option<&HostedSession>,
) -> bool {
    matches!(
        (current, accepted),
        (
            Some(HostedSession::Chat(current)),
            Some(HostedSession::Chat(accepted))
        ) if accepted.launch.session_id.is_none() && confirmed_identity_update(accepted, current)
    )
}

/// Moving a pane changes presentation membership, not execution authority, and
/// a running chat may learn its provider-confirmed first conversation identity
/// after a run is accepted. Compare every other field, including the exact
/// process, launch and owner.
pub(super) fn same_dispatch_agent(current: &Agent, accepted: &Agent) -> bool {
    let mut expected = accepted.clone();
    expected.placement = current.placement.clone();
    if learned_confirmed_session_identity(current.session.as_ref(), accepted.session.as_ref()) {
        expected.session = current.session.clone();
    }
    current == &expected
}

/// Names the fields of `current` that differ from `accepted` when
/// [`same_dispatch_agent`] rejects a dispatch.
fn dispatch_agent_differences(current: &Agent, accepted: &Agent) -> Vec<&'static str> {
    let Agent {
        name,
        id,
        origin,
        spec,
        placement: _,
        session,
        console,
        created_ms,
        closed,
    } = current;
    let mut diffs = Vec::new();
    if name != &accepted.name {
        diffs.push("name");
    }
    if id != &accepted.id {
        diffs.push("id");
    }
    if origin != &accepted.origin {
        diffs.push("origin");
    }
    if spec != &accepted.spec {
        diffs.push("spec");
    }
    if session != &accepted.session
        && !learned_confirmed_session_identity(session.as_ref(), accepted.session.as_ref())
    {
        match (session, &accepted.session) {
            (Some(HostedSession::Chat(cur)), Some(HostedSession::Chat(acc))) => {
                let crate::chat::Session {
                    id: cur_id,
                    launch:
                        crate::chat::Launch {
                            provider: cur_provider,
                            recipe: cur_recipe,
                            session_id: cur_session_id,
                            draft_model: cur_draft_model,
                        },
                    proof: cur_proof,
                    terminal: cur_terminal,
                    owned_codex_listener: cur_listener,
                    native_continuity: cur_continuity,
                } = cur;
                if cur_id != &acc.id {
                    diffs.push("session.id");
                }
                if cur_proof != &acc.proof {
                    diffs.push("session.proof");
                }
                if cur_provider != &acc.launch.provider {
                    diffs.push("session.launch.provider");
                }
                if cur_recipe != &acc.launch.recipe {
                    diffs.push("session.launch.recipe");
                }
                if cur_session_id != &acc.launch.session_id {
                    diffs.push("session.launch.session_id");
                }
                if cur_draft_model != &acc.launch.draft_model {
                    diffs.push("session.launch.draft_model");
                }
                if cur_terminal != &acc.terminal {
                    diffs.push("session.terminal");
                }
                if cur_listener != &acc.owned_codex_listener {
                    diffs.push("session.owned_codex_listener");
                }
                if cur_continuity != &acc.native_continuity {
                    diffs.push("session.native_continuity");
                }
            }
            _ => diffs.push("session"),
        }
    }
    if console != &accepted.console {
        diffs.push("console");
    }
    if created_ms != &accepted.created_ms {
        diffs.push("created_ms");
    }
    if closed != &accepted.closed {
        diffs.push("closed");
    }
    diffs
}

fn state_key(state: State) -> &'static str {
    state.key()
}

/// [`Registry::agent_hold`], inside the caller's transaction.
fn agent_hold(db: &Connection, agent: &Agent) -> Result<Option<Hold>, String> {
    if let Origin::Automation { id } = agent.origin {
        let Some(saved) = super::automations::saved_definition(db, id)? else {
            return Ok(None);
        };
        // One on another account than an older automation names was sent there
        // because that one had no room.
        return Ok(saved
            .hold()
            .or_else(|| (agent.spec.account != saved.agent.account).then_some(Hold::Preferred)));
    }
    let first: Option<String> = db
        .query_row(
            "SELECT request FROM agent_runs WHERE agent = ?1 ORDER BY rowid LIMIT 1",
            [agent.id.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let Some(first) = first else {
        return Ok(None);
    };
    Ok(match decode::<Submit>(&first)?.destination {
        Destination::New(asked) if asked.account.is_none() => Some(Hold::Preferred),
        Destination::New(_) => Some(Hold::Pinned),
        // Its account is where it was kept, which nobody chose for it now.
        // The launch says as little as one resumed on the computer.
        Destination::Saved(..) | Destination::Existing(_) => None,
    })
}

/// The open agent bound to this exact process, or launching it.
pub(super) fn process_agent(
    tx: &Transaction<'_>,
    source: &HostedSession,
) -> Result<Option<Agent>, String> {
    tx.query_row(
        "SELECT a.record FROM live_agents a LEFT JOIN agent_launches p ON p.agent = a.id WHERE a.session_id = ?1 OR p.session_id = ?1",
        [source.id().to_string()],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(|e| e.to_string())?
    .map(|record| decode(&record))
    .transpose()
}

/// Whether the agent has work its bound process has not settled: a prompt
/// accepted and sent but not finished, or a launch still pending. A prompt
/// still queued unsent belongs to the agent, not to the process, and follows
/// it to a successor.
fn unsettled(tx: &Connection, agent: AgentId) -> Result<bool, String> {
    tx.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM agent_runs r WHERE r.agent = ?1
             AND r.state IN ('accepted', 'running', 'waiting') AND NOT ({UNSENT}))
         OR EXISTS(SELECT 1 FROM agent_launches WHERE agent = ?1)"
        ),
        [agent.to_string()],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

/// Records the directory an agent was accepted in. A caller that holds
/// another directory for the agent is refused: only a provider start that
/// judges the agent's path anew records a different one.
fn pin_agent_directory_in(
    tx: &Connection,
    id: AgentId,
    identity: crate::agent_execution::DirectoryIdentity,
) -> Result<(), String> {
    let previous = agent_directory_record(tx, id)?;
    if previous
        .as_deref()
        .map(decode::<crate::agent_execution::DirectoryIdentity>)
        .transpose()?
        .is_some_and(|previous| previous != identity)
    {
        return Err("The agent's approved directory identity cannot change".into());
    }
    if previous.is_none() {
        write_agent_directory(tx, id, &identity)?;
    }
    Ok(())
}

/// A saved automation can add evidence to a legacy reuse pin only while
/// its exact device and inode still match the pin.
pub(super) fn enrich_legacy_agent_directory(
    db: &Connection,
    id: AgentId,
    identity: &crate::host::automations::target::Identity,
) -> Result<(), String> {
    use crate::host::automations::target::Identity;
    if agent_directory_record(db, id)?
        .as_deref()
        .map(decode::<Identity>)
        .transpose()?
        .is_some_and(|previous| !previous.has_fingerprint() && previous.raw() == identity.raw())
    {
        write_agent_directory(db, id, identity)?;
    }
    Ok(())
}

fn agent_directory_record(db: &Connection, id: AgentId) -> Result<Option<String>, String> {
    db.query_row(
        "SELECT directory FROM agent_policies WHERE agent = ?1",
        [id.to_string()],
        |row| row.get::<_, Option<String>>(0),
    )
    .optional()
    .map_err(|error| error.to_string())
    .map(Option::flatten)
}

fn write_agent_directory(
    db: &Connection,
    id: AgentId,
    identity: &impl serde::Serialize,
) -> Result<(), String> {
    db.execute(
        "INSERT INTO agent_policies(agent, directory) VALUES (?1, ?2)
         ON CONFLICT(agent) DO UPDATE SET directory = excluded.directory",
        params![id.to_string(), encode(identity)?],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

/// Whether a daemon stop recorded that this open agent's bound process ended.
///
/// The stop stores the ended session ID as `process_end` in the agent's JSON
/// record, outside the `Agent` type, which also crosses IPC. It counts only
/// while it names the agent's current session, so binding a successor or
/// closing the agent ends it. Older builds ignore the key, and a record they
/// rewrite drops it, which only restores the older stop behavior.
pub(super) fn process_ended(tx: &Connection, agent: AgentId) -> Result<bool, String> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM agents WHERE id = ?1 AND closed = 0
             AND json_extract(record, '$.process_end') = session_id)",
        [agent.to_string()],
        |row| row.get(0),
    )
    .map_err(|e| e.to_string())
}

/// An accepted run no dispatcher has claimed: its prompt is proved unsent, so
/// it waits in its agent's queue, survives a restart, and a stop or a
/// resumption leaves it waiting. Expects the run's table alias `r`.
pub(super) const UNSENT: &str = "r.state = 'accepted'
    AND NOT EXISTS(SELECT 1 FROM agent_dispatches d WHERE d.run = r.id)";

/// A run that what its agent has behind it waits for. In a state only a later
/// release knows it may be under way too. Expects the run's table alias `e`.
const NOT_FINISHED: &str = "e.state NOT IN ('succeeded', 'failed', 'cancelled', 'interrupted')";

/// A run its automation's scheduler dispatches, rather than the courier: any
/// of an automation's, until what stopped one leaves it to go on. From then on
/// it waits in its agent's queue like any other. Expects the run's table alias
/// `r`.
const SCHEDULED: &str = "EXISTS(SELECT 1 FROM agents q WHERE q.id = r.agent
        AND json_extract(q.origin, '$.Automation') IS NOT NULL)
    AND NOT EXISTS(SELECT 1 FROM agent_run_limits l WHERE l.run = r.id)";

/// Whether something its account or model did once stopped `run`.
pub(super) fn run_was_held(db: &Connection, run: RunId) -> Result<bool, String> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_run_limits WHERE run = ?1)",
        [run.to_string()],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

fn run_is_unsent(db: &Connection, run: RunId) -> Result<bool, ExecutionError> {
    Ok(db.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM agent_runs r WHERE r.id = ?1 AND {UNSENT})"),
        [run.to_string()],
        |row| row.get(0),
    )?)
}

/// [`Registry::learn_saved_pane_identity`] inside the caller's transaction.
fn learn_saved_pane_identity_in(
    tx: &rusqlite::Transaction<'_>,
    saved: &crate::chat::Session,
) -> Result<bool, String> {
    let changed = super::views::learn_saved_chat_pane_identity(tx, saved)?;
    if changed {
        tx.execute(
            "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
            [],
        )
        .map_err(|error| error.to_string())?;
    }
    Ok(changed)
}

/// Saves `bound`'s conversation ID to its pane within the caller's
/// transaction, which stands without it where the pane cannot be read or
/// written. Returns whether the pane changed.
fn save_pane_identity_aside(
    tx: &mut rusqlite::Transaction<'_>,
    bound: &crate::chat::Session,
) -> Result<bool, String> {
    let pane = tx.savepoint().map_err(|error| error.to_string())?;
    match super::views::learn_saved_chat_pane_identity(&pane, bound) {
        Ok(changed) => {
            pane.commit().map_err(|error| error.to_string())?;
            Ok(changed)
        }
        Err(error) => {
            tracing::warn!(
                %error,
                chat = %bound.id,
                "cannot save the agent's conversation ID to its pane"
            );
            Ok(false)
        }
    }
}

/// The live agent bound to session `id`.
pub(super) fn agent_for_session_in(
    db: &Connection,
    id: crate::model::TerminalId,
) -> Result<Option<Agent>, String> {
    agent_for_session_at(db, id, super::SCHEMA_VERSION)
}

/// [`agent_for_session_in`] in a store at schema `version`, which a read-only
/// inspection of a predecessor's live store can neither migrate nor give the
/// `live_agents` view.
pub(super) fn agent_for_session_at(
    db: &Connection,
    id: crate::model::TerminalId,
    version: u32,
) -> Result<Option<Agent>, String> {
    db.prepare_cached(&format!(
        "SELECT record FROM {} WHERE session_id = ?1",
        live_agent_source(version)
    ))
    .and_then(|mut query| {
        query
            .query_row([id.to_string()], |row| row.get::<_, String>(0))
            .optional()
    })
    .map_err(|error| error.to_string())?
    .map(|record| decode(&record))
    .transpose()
}

pub(super) fn claim_agent_interaction_in(
    db: &Connection,
    id: AgentId,
    run: Option<RunId>,
) -> Result<(), String> {
    db.execute(
        "INSERT INTO agent_policies(agent, interactive, interactive_run) VALUES (?1, 1, ?2)
         ON CONFLICT(agent) DO UPDATE SET interactive = 1, interactive_run = excluded.interactive_run",
        params![id.to_string(), run.map(|run| run.to_string())],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

/// Whether a person has prompted `id` in its pane, taking it over.
pub(super) fn agent_is_interactive_in(db: &Connection, id: AgentId) -> Result<bool, String> {
    db.query_row(
        "SELECT interactive FROM agent_policies WHERE agent = ?1",
        [id.to_string()],
        |row| row.get(0),
    )
    .optional()
    .map(|value| value.unwrap_or(false))
    .map_err(|error| error.to_string())
}

/// Whether `run` is the person's own console prompt on an interactive `agent`.
fn is_person_interactive_run(
    db: &Connection,
    agent: AgentId,
    run: RunId,
) -> Result<bool, ExecutionError> {
    Ok(db.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM agent_policies
             WHERE agent = ?1 AND interactive = 1 AND interactive_run = ?2
         )",
        params![agent.to_string(), run.to_string()],
        |row| row.get(0),
    )?)
}

/// Whether nothing is left of the process that `run` of `agent` was sent to
/// before it was interrupted, so what it did is over, however it ended. True
/// where the agent has neither a process nor a launch, where a stop or
/// provider exit recorded that its process ended, where a terminal has an
/// observed end (`Exited`, `RelaunchAvailable` with `last_exit`, or `Failed`),
/// where all it has comes from before the computer last started, and where
/// another process has taken over since. A process this can't tell about may
/// still run. A stop is also recorded of a provider that outlived its daemon
/// with nobody left to reach it: it may finish the step it was in, but gets no
/// new work.
fn interrupted_process_gone(db: &Connection, agent: AgentId, run: RunId) -> Result<bool, String> {
    let (record, launch, succeeded): (String, Option<String>, bool) = db
        .query_row(
            "SELECT a.record, p.source, json_extract(r.request, '$.process_gone') IS NOT NULL
             FROM agents a JOIN agent_runs r ON r.agent = a.id
             LEFT JOIN agent_launches p ON p.agent = a.id
             WHERE a.id = ?1 AND r.id = ?2",
            [agent.to_string(), run.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|error| error.to_string())?;
    let launch = launch
        .map(|source| decode::<HostedSession>(&source))
        .transpose()?;
    let decoded: Agent = decode(&record)?;
    let bound = decoded
        .session
        .filter(|_| !succeeded)
        .map(|session| process_ended(db, agent).map(|ended| (!ended).then_some(session)))
        .transpose()?
        .flatten();
    let mut left = bound.iter().chain(&launch).peekable();
    if left.peek().is_none() {
        return Ok(true);
    }
    let current_boot = crate::model::current_boot_id().ok();
    let console = decoded.console.as_ref();
    Ok(left.all(|session| hosted_session_gone(session, console, current_boot.as_ref())))
}

/// Whether `terminal` has no live process left in `current_boot`.
/// `Exited`, `RelaunchAvailable` with an observed `last_exit`, and `Failed`
/// are proved gone even without a boot ID. `RelaunchAvailable` without a
/// `last_exit` carries neither exit proof nor a boot ID and fails closed
/// (`false`), while `Live` and `DetachedSameBoot` require a complete proof
/// from an earlier boot.
fn terminal_session_gone(
    terminal: &crate::model::TerminalSession,
    current_boot: Option<&crate::model::BootId>,
) -> bool {
    use crate::model::TerminalContinuity;
    match &terminal.continuity {
        TerminalContinuity::Exited { .. }
        | TerminalContinuity::RelaunchAvailable {
            last_exit: Some(_), ..
        }
        | TerminalContinuity::Failed { .. } => true,
        TerminalContinuity::RelaunchAvailable {
            last_exit: None, ..
        } => false,
        TerminalContinuity::Live { .. } | TerminalContinuity::DetachedSameBoot { .. } => {
            terminal.continuity.live_proof().is_some_and(|proof| {
                proof.is_complete() && current_boot.is_some_and(|boot| &proof.boot_id != boot)
            })
        }
    }
}

/// Whether `session` is proven to have no running provider process left.
/// Any missing, incomplete, or unreadable evidence fails closed (`false`).
fn hosted_session_gone(
    session: &HostedSession,
    console: Option<&crate::model::TerminalSession>,
    current_boot: Option<&crate::model::BootId>,
) -> bool {
    match session {
        HostedSession::Terminal(terminal) => terminal_session_gone(terminal, current_boot),
        HostedSession::Chat(chat) => {
            let Some(proof) = chat.proof.as_ref().filter(|proof| proof.is_complete()) else {
                return false;
            };
            let Some(boot) = current_boot else {
                return false;
            };
            if &proof.boot_id == boot {
                return false;
            }
            let terminal_in_boot = chat.terminal.as_deref().is_some_and(|terminal| {
                !terminal_session_gone(terminal, Some(boot))
                    && !matches!(
                        terminal.continuity,
                        crate::model::TerminalContinuity::RelaunchAvailable {
                            last_exit: None,
                            ..
                        }
                    )
            });
            let console_in_boot =
                console.is_some_and(|terminal| !terminal_session_gone(terminal, Some(boot)));
            let listener_in_boot = chat.owned_codex_listener.as_ref().is_some_and(|listener| {
                !listener.allocator.is_complete() || &listener.allocator.boot_id == boot
            });
            !(terminal_in_boot || console_in_boot || listener_in_boot)
        }
    }
}

fn note_interrupted_process_gone_sql(
    tx: &Transaction<'_>,
    agent: AgentId,
) -> rusqlite::Result<bool> {
    Ok(tx.execute(
        &format!(
            "UPDATE agent_runs AS r SET request = json_set(request, '$.process_gone', json('true'))
             WHERE r.agent = ?1 AND {UNACKNOWLEDGED_INTERRUPTION}
               AND json_extract(r.request, '$.process_gone') IS NULL"
        ),
        [agent.to_string()],
    )? > 0)
}

/// Remembers, for an interruption of `agent` that nobody has acknowledged,
/// that the process it was in is proved gone, before another takes its place
/// in the agent's record or once its provider exits or retires. Kept beside
/// the request, where older builds ignore it. Returns whether a run was newly
/// marked.
pub(super) fn note_interrupted_process_gone_in(
    tx: &Transaction<'_>,
    agent: AgentId,
) -> Result<bool, String> {
    note_interrupted_process_gone_sql(tx, agent).map_err(|error| error.to_string())
}

/// The same interruption blocks acceptance and determines standing. It holds
/// a slot too, unless its process is gone: see [`interrupted_process_gone`].
/// Its terminal result remains available even after acknowledgment.
const UNACKNOWLEDGED_INTERRUPTION: &str = "r.state = 'interrupted'
    AND NOT EXISTS(SELECT 1 FROM agent_run_continuations c WHERE c.interrupted = r.id)";

/// Why a prompt waiting behind a run that a stop cut short was not sent.
const STOPPED_BEHIND: &str = "Not sent: the agent's process stopped during the run ahead of it, whose effects may be incomplete. Inspect the conversation, then send it again";
/// The same for a run made of a message, which goes back to wait for the
/// conversation, so sending it again would repeat it.
const STOPPED_BEHIND_MESSAGE: &str = "Not run: the agent's process stopped during the run ahead of it, whose effects may be incomplete. The message waits for the conversation and arrives there once it runs again; do not send it again";

/// Why a prompt waiting behind a run interrupted without proof of its outcome
/// was not sent.
pub(crate) const UNVERIFIED_BEHIND: &str = "Not sent: the run ahead of it was interrupted without proof of its outcome. Inspect the conversation before continuing the agent";
/// [`UNVERIFIED_BEHIND`] of a run made of a message, which went back to wait
/// for the conversation: sent again, it would arrive twice.
const UNVERIFIED_BEHIND_MESSAGE: &str = "Not run: the run ahead of it was interrupted without proof of its outcome. The message waits for the conversation and arrives there once it runs again; do not send it again";

/// The earliest of `agent`'s runs that has not finished, if any.
fn active_run(db: &Connection, agent: AgentId) -> Result<Option<RunId>, String> {
    db.query_row(
        "SELECT id FROM agent_runs WHERE agent = ?1
         AND state IN ('accepted', 'running', 'waiting') ORDER BY rowid LIMIT 1",
        [agent.to_string()],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(|e| e.to_string())?
    .map(|id| id.parse().map_err(|_| "Invalid stored run ID".to_string()))
    .transpose()
}

/// Why a confirmed-stopped process ends its agent's execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProcessEnd {
    /// The user or caller closed the agent: its pane and record retire too.
    Closed,
    /// Daemon shutdown stopped it: the agent, pane and placement stay, so
    /// the conversation can resume in place under a successor process.
    Stopped,
}

/// An exact record lookup, including retired agents and archived automation
/// runs. Use live inventory for execution discovery.
pub(super) fn read_agent(db: &Connection, id: AgentId) -> Result<Agent, ExecutionError> {
    read_execution_record(
        db,
        "SELECT record FROM agents WHERE id = ?1",
        id.to_string(),
    )?
    .ok_or_else(|| ExecutionError::Reject(format!("No agent has the ID {id}")))
}

fn read_execution_record<T: serde::de::DeserializeOwned>(
    db: &Connection,
    query: &str,
    key: String,
) -> Result<Option<T>, ExecutionError> {
    let record: Option<String> = db.query_row(query, [key], |row| row.get(0)).optional()?;
    record
        .map(|record| decode(&record).map_err(ExecutionError::Reject))
        .transpose()
}

/// The linked worktree at `path`, by its canonical path, or `None` for the
/// project's main checkout. A path that is no checkout of the project, or no
/// longer exists, is refused.
pub(super) fn require_checkout(
    owner: &std::path::Path,
    path: &std::path::Path,
    repository: &std::path::Path,
) -> Result<Option<std::path::PathBuf>, String> {
    if owner != repository || !path.is_absolute() {
        return Err("The worktree belongs to another project or has an invalid path".into());
    }
    crate::workspace_model::canonical_checkout(repository, path)
        .map_err(|error| format!("The worktree cannot take an agent: {error}"))
}

fn is_project_agnostic_bot_agent(db: &Connection, origin: &Origin) -> Result<bool, String> {
    let Origin::Automation { id } = origin else {
        return Ok(false);
    };
    let flag: Option<i64> = db
        .query_row(
            "SELECT COALESCE(json_extract(record, '$.definition.project_agnostic'), 0)
             FROM automations WHERE id = ?1",
            [id.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    Ok(flag.unwrap_or(0) != 0)
}

/// As [`require_placement`], allowing project-agnostic bots to run in their
/// daemon-owned bot directory without an open project worktree view.
pub(super) fn require_agent_placement(db: &Connection, agent: &Agent) -> Result<(), String> {
    if is_project_agnostic_bot_agent(db, &agent.origin)? {
        return Ok(());
    }
    require_placement(db, &agent.placement, &agent.spec.target.repository)
}

/// Refuses a placement that is no longer open, so a removed channel or view
/// is never resurrected. A channel may be any open project's: an agent works
/// in its own project (`repository`) wherever its pane is shown. A worktree
/// view is always one of the agent's own project.
pub(super) fn require_placement(
    db: &Connection,
    placement: &Placement,
    repository: &std::path::Path,
) -> Result<(), String> {
    match placement {
        Placement::Channel(channel) => require_channel(db, *channel),
        Placement::Worktree {
            repository: owner,
            path,
        } => {
            if owner != repository || !path.is_absolute() {
                return Err(
                    "The worktree view belongs to another project or has an invalid path".into(),
                );
            }
            let path = path
                .to_str()
                .ok_or("The worktree view has an invalid path")?;
            if !super::views::store::worktree_exists(db, repository_key(repository)?, path)? {
                return Err("The target worktree view is no longer open".into());
            }
            Ok(())
        }
    }
}

fn channel_open(db: &Connection, channel: ChannelId) -> Result<bool, String> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM channels WHERE id = ?1)",
        [channel.to_string()],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

fn require_channel(db: &Connection, channel: ChannelId) -> Result<(), String> {
    if !channel_open(db, channel)? {
        return Err("The channel is no longer open".into());
    }
    Ok(())
}

/// Whether two terminal descriptors prove the same daemon-owned process
/// incarnation. Mutable foreground/transcript observations (`resume_hint`,
/// `transcript_path`) and client attachment (`Live` vs `DetachedSameBoot`) do
/// not change which authenticated process holds authority, while terminal
/// identity and a complete host proof must match.
pub(in crate::host) fn same_authenticated_terminal(
    a: &crate::model::TerminalSession,
    b: &crate::model::TerminalSession,
) -> bool {
    a.same_terminal(b)
        && a.continuity
            .live_proof()
            .is_some_and(|proof| b.continuity.can_resume_live(&proof))
}

/// Preserves dynamically observed `resume_hint` and `transcript_path` from
/// `existing` when adopting `next` for the same terminal and `next` carries
/// only absence or the launch-derived default hint.
pub(super) fn adopt_terminal_observations(
    existing: &crate::model::TerminalSession,
    next: &crate::model::TerminalSession,
) -> crate::model::TerminalSession {
    let mut adopted = next.clone();
    if adopted.same_terminal(existing) {
        if adopted.transcript_path.is_none() {
            adopted.transcript_path = existing.transcript_path.clone();
        }
        let launch_only = adopted.resume_hint.is_none()
            || adopted.resume_hint
                == crate::model::agent_recovery::observed_hint_from_launch(&adopted.launch);
        if launch_only && existing.resume_hint.is_some() {
            adopted.resume_hint = existing.resume_hint.clone();
        }
    }
    adopted
}

fn same_authenticated_session(expected: &HostedSession, stored: &HostedSession) -> bool {
    match (expected, stored) {
        (HostedSession::Terminal(expected), HostedSession::Terminal(stored)) => {
            same_authenticated_terminal(expected, stored)
        }
        _ => expected == stored,
    }
}

pub(super) fn encode<T: serde::Serialize>(value: &T) -> Result<String, String> {
    serde_json::to_string(value).map_err(|error| error.to_string())
}

pub(super) fn decode<T: serde::de::DeserializeOwned>(value: &str) -> Result<T, String> {
    serde_json::from_str(value)
        .map_err(|error| format!("Stored agent execution is unreadable: {error}"))
}

/// Agent work an update must let finish before it can install.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AgentUpdateHold {
    /// The hosted session that will deliver this agent's queued messages,
    /// when that is all it owes.
    pub(crate) session: Option<crate::model::TerminalId>,
    /// The fence when no such session is in the update's impact.
    pub(crate) blocker: String,
}

#[cfg(test)]
impl Registry {
    /// Refuse binding a console to any agent on this connection only. A
    /// trigger in the main schema would change the published layout, so the
    /// registry would refuse every earlier write before the console binding.
    pub(in crate::host) fn refuse_agent_console_for_test(&self) -> Result<(), String> {
        self.db
            .execute_batch(
                "CREATE TEMP TRIGGER refuse_console BEFORE UPDATE OF record ON main.agents
                 WHEN json_extract(NEW.record, '$.console') IS NOT NULL
                 BEGIN SELECT RAISE(ABORT, 'injected console publication failure'); END;",
            )
            .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests;
