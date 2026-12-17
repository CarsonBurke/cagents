//! Durable records and transitions for hosted agent execution.

mod admission;

pub(crate) use admission::{EARLIER_MESSAGES, QUEUE_FULL};
pub(super) use admission::{limit_reached, rehome_automation_agent};

use super::{Registry, repository_key};
use crate::{
    agent::Provider,
    agent_execution::{
        Accepted, Agent, Authority, HostedSession, Lineage, Origin, Placement, ResultSummary, Run,
        State, Submit, Update,
    },
    model::{AgentId, ChannelId, RunId, TerminalId},
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::collections::{BTreeMap, BTreeSet};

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
pub(super) fn awaits_continuation(db: &Connection, run: RunId) -> Result<bool, ExecutionError> {
    Ok(db.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM agent_runs r WHERE r.id = ?1 AND {AWAITS_CONTINUATION})"
        ),
        [run.to_string()],
        |row| row.get(0),
    )?)
}

/// Whether `run`'s owner interrupted it as an update stopped its turn, or as
/// it waited to carry that turn on, so that turn stays stopped.
fn continuation_forgone(db: &Connection, run: RunId) -> Result<bool, ExecutionError> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_run_update_forgone WHERE run = ?1)",
        [run.to_string()],
        |row| row.get(0),
    )?)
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

/// Takes `run`, whose turn a confirmed update stopped, back into its agent's
/// queue under the same ID, ahead of everything queued behind it, to carry
/// on with that turn once the update ends. It keeps its start and provider
/// key, as the provider had its prompt; what the stopped turn produced gives
/// way to what carrying on produces. The update's mark ends here, so a daemon
/// lost while the run carries on leaves it as any run under way.
fn take_back_for_continuation_in(tx: &Transaction<'_>, run: Run) -> Result<Run, ExecutionError> {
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

/// Takes `run` back into its agent's queue under the same ID, in its place,
/// either to carry on the turn an update stopped or, as an ordinary unsent
/// run, to be sent as though no dispatcher had claimed it.
fn take_back_in(tx: &Transaction<'_>, mut run: Run, carry_on: bool) -> Result<Run, ExecutionError> {
    run.state = State::Accepted;
    run.finished_ms = None;
    run.result = ResultSummary::default();
    run.revision = run
        .revision
        .checked_add(1)
        .ok_or("Agent run revision exhausted")?;
    let id = run.id.to_string();
    tx.execute(
        "UPDATE agent_runs SET state = 'accepted', revision = ?2, record = ?3 WHERE id = ?1",
        params![id, run.revision, encode(&run)?],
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
        tx.execute(
            "INSERT INTO agent_run_update_suspensions(run, marked_ms, stopped) VALUES (?1, ?2, 1)
             ON CONFLICT(run) DO UPDATE SET stopped = 1",
            params![run.to_string(), now_ms],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(Some(run))
    }

    /// Withdraws [`Self::mark_update_suspension`]'s mark when the provider
    /// refused to stop the run's turn, which goes on as before.
    pub(in crate::host) fn clear_update_suspension(&mut self, run: RunId) -> Result<(), String> {
        self.db
            .execute(
                "DELETE FROM agent_run_update_suspensions WHERE run = ?1",
                [run.to_string()],
            )
            .map(drop)
            .map_err(|error| error.to_string())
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
    pub(crate) fn active_agent_directories(&self) -> Result<Vec<std::path::PathBuf>, String> {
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
        records
            .iter()
            .map(|record| decode::<Agent>(record).map(|agent| agent.spec.target.directory))
            .collect()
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
    /// messaging it might never let the update start.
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
                 EXISTS(SELECT 1 FROM agent_launches p WHERE p.agent = a.id)
             FROM live_agents a WHERE (
                 EXISTS(SELECT 1 FROM agent_launches p WHERE p.agent = a.id)
                 OR EXISTS(SELECT 1 FROM agent_runs r WHERE r.agent = a.id AND
                     ((r.state = 'accepted' AND (a.session_id IS NULL OR NOT ({UNSENT})))
                      OR (a.session_id IS NULL AND r.state IN ('running', 'waiting'))))
             ) {target} ORDER BY a.id LIMIT ?1"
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
                    ))
                },
            )
            .map_err(|error| error.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| error.to_string())?;
        let mut holds = records
            .iter()
            .take(MAX_UPDATE_HOLDS)
            .map(|(record, session, launching)| {
                let agent: Agent = decode(record)?;
                Ok(AgentUpdateHold {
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
            .collect::<Result<Vec<_>, String>>()?;
        if records.len() > MAX_UPDATE_HOLDS {
            holds.push(AgentUpdateHold {
                session: None,
                blocker: "Additional agent launches must settle before updating".into(),
            });
        }
        Ok(holds)
    }

    /// Sessions whose accepted prompts can wait for the successor. A matching
    /// older run with an unproved outcome disables automatic dispatch even
    /// when its accepted successor is now the latest directory row.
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
                       (r.state IN ('running', 'waiting', 'interrupted')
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
                   EXISTS(SELECT 1 FROM agent_policies p WHERE p.agent = a.id AND p.interactive = 1)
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
                    ))
                },
            )
            .map_err(|error| error.to_string())?;
        let mut risks = BTreeMap::new();
        for record in records {
            let (record, run, queued_prompts, interactive) =
                record.map_err(|error| error.to_string())?;
            let agent: Agent = decode(&record)?;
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
        self.adopt_authenticated_agent_session_inner(retained, successor, None)
    }

    pub(in crate::host) fn adopt_authenticated_console_session(
        &mut self,
        retained: &[HostedSession],
        successor: &HostedSession,
        replacement: &super::console_relaunch::ConsoleRelaunch,
    ) -> Result<bool, String> {
        self.adopt_authenticated_agent_session_inner(retained, successor, Some(replacement))
    }

    fn adopt_authenticated_agent_session_inner(
        &mut self,
        retained: &[HostedSession],
        successor: &HostedSession,
        replacement: Option<&super::console_relaunch::ConsoleRelaunch>,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let changed =
            Self::adopt_authenticated_agent_session_in(&tx, retained, successor, replacement)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(changed)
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
        let limits = self.concurrency();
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
        let accepted = Self::submit_agent_in(&tx, origin, request, now, limits)?;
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
        let recognizes = |source: &HostedSession| source == successor || retained.contains(source);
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
                changed = agent.session.as_ref() != Some(successor);
                agent.session = Some(successor.clone());
                changed |= if let Some(intent) = replacement {
                    super::views::adopt_authenticated_agent_pane_with_console(
                        tx,
                        agent.id,
                        retained,
                        successor,
                        Some(&intent.console),
                    )?
                } else {
                    super::views::adopt_authenticated_agent_pane(tx, agent.id, retained, successor)?
                };
                tx.execute(
                    "UPDATE agents SET record = ?2 WHERE id = ?1",
                    params![agent.id.to_string(), encode(&agent)?],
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
        if !matches!(
            saved.launch.provider,
            Provider::Codex | Provider::Antigravity | Provider::Muse
        ) || saved.launch.session_id.is_none()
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
                    "SELECT a.record FROM live_agents a JOIN panes p
                     ON p.kind = 'chat' AND p.resource = a.session_id
                     WHERE p.provider_session IS NULL",
                )
                .map_err(|error| error.to_string())?;
            let rows = query
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|error| error.to_string())?;
            rows.map(|row| decode(&row.map_err(|error| error.to_string())?))
                .collect()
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
            match self.save_checkpoint_identity(chat.source.id, &issued, confirmed) {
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
        id: crate::model::TerminalId,
        issued: &[crate::chat::Session],
        confirmed: &str,
    ) -> Result<Option<bool>, String> {
        let learn = |current: &crate::chat::Session| {
            let mut learned = current.clone();
            learned.launch.session_id = Some(confirmed.to_owned());
            (issued.contains(current) && confirmed_identity_update(current, &learned))
                .then_some(learned)
        };
        // A pane showing another process leaves the agent unnamed too, rather
        // than saving an ID the chat is then reported unable to use.
        if let Some(current) = super::views::chat_pane_session(&self.db, id)?
            && current.launch.session_id.is_none()
            && learn(&current).is_none()
        {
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
            changed |= self.adopt_authenticated_agent_session(
                &[HostedSession::Chat(bound)],
                &HostedSession::Chat(learned),
            )?;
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
                let entry: super::NativeActorOwnership = decode(&encoded)?;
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
            || source.launch.provider != crate::agent::Provider::Claude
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
            || !matches!(
                current.native_continuity,
                crate::chat::NativeContinuity::ReconnectOnly
                    | crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 }
            )
            || !matches!(
                retirement_source.native_continuity,
                crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 }
            )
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
            params![agent.id.to_string(), encode(&agent)?, record],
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

    pub(in crate::host) fn claim_chat_interaction(
        &mut self,
        agent: &Agent,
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
        let detached = super::automations::detach_automation_chat(&tx, &current)?;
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

    pub(crate) fn agent_dispatch_is_authorized(
        &self,
        id: AgentId,
        run: RunId,
    ) -> Result<bool, String> {
        self.db.query_row("SELECT interactive = 0 OR interactive_run = ?2 FROM agent_policies WHERE agent = ?1",
            params![id.to_string(), run.to_string()], |row| row.get::<_, Option<bool>>(0))
            .optional().map(|value| value.map(|value| value.unwrap_or(false)).unwrap_or(true)).map_err(|error| error.to_string())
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
        require_placement(&tx, &agent.placement, &agent.spec.target.repository)?;
        tx.execute(
            "INSERT INTO agent_launches(agent, session_id, source) VALUES (?1, ?2, ?3)",
            params![id.to_string(), source.id().to_string(), encode(source)?],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())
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
        self.db
            .execute(
                "DELETE FROM agent_launches WHERE agent = ?1 AND source = ?2",
                params![id.to_string(), encode(source)?],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    /// A post-commit once-only fence, shared by interactive and scheduled
    /// dispatch. The caller performs no launch/send until this commit returns.
    /// An accepted-but-unproved run is never redispatched after a restart.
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
        if already_claimed {
            return Ok(false);
        }
        if !Self::automation_dispatch_allowed_in(&tx, accepted, &agent, now_ms)? {
            tx.commit().map_err(|error| error.to_string())?;
            return Ok(false);
        }
        require_placement(&tx, &agent.placement, &agent.spec.target.repository)?;
        let claimed = tx
            .execute(
                "INSERT OR IGNORE INTO agent_dispatches(run, claimed_at) VALUES (?1, ?2)",
                params![accepted.run.id.to_string(), now_ms],
            )
            .map_err(|error| error.to_string())?
            == 1;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(claimed)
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

    /// Retirement is exact-source fenced: a late close from the old daemon
    /// incarnation cannot revoke the authority of its authenticated successor.
    pub(crate) fn retire_agent_authority(&mut self, source: &HostedSession) -> Result<(), String> {
        self.db
            .execute(
                "DELETE FROM agent_authorities WHERE session_id = ?1 AND source = ?2",
                params![source.id().to_string(), encode(source)?],
            )
            .map_err(|error| error.to_string())?;
        Ok(())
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
        super::schema::require_current(&tx)?;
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

    /// The earliest unfinished run of the agent that was accepted before
    /// `run`, which `run` waits behind.
    pub(crate) fn run_ahead_of(&self, run: RunId) -> Result<Option<RunId>, String> {
        self.db
            .query_row(
                "SELECT e.id FROM agent_runs r JOIN agent_runs e ON e.agent = r.agent
                 WHERE r.id = ?1 AND e.rowid < r.rowid
                   AND e.state IN ('accepted', 'running', 'waiting')
                 ORDER BY e.rowid LIMIT 1",
                [run.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .map(|id| id.parse().map_err(|_| "Invalid stored run ID".to_string()))
            .transpose()
    }

    /// Each open agent's next queued prompt that nothing waits ahead of: an
    /// unsent accepted run, the agent's earliest unfinished one.
    pub(crate) fn queued_agent_runs(&self) -> Result<Vec<Accepted>, String> {
        let mut query = self
            .db
            .prepare(&format!(
                "SELECT r.record, a.record FROM agent_runs r JOIN live_agents a ON a.id = r.agent
                 WHERE {UNSENT}
                   AND NOT EXISTS(SELECT 1 FROM agent_runs e WHERE e.agent = r.agent
                       AND e.rowid < r.rowid AND e.state IN ('accepted', 'running', 'waiting'))
                 ORDER BY r.rowid"
            ))
            .map_err(|e| e.to_string())?;
        let rows = query
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|e| e.to_string())?;
        rows.iter()
            .map(|(run, agent)| {
                Ok(Accepted {
                    agent: decode(agent)?,
                    run: decode(run)?,
                    created: true,
                })
            })
            .collect()
    }

    /// Returns a claimed run to its agent's queue: its dispatcher found the
    /// provider busy before it sent anything. Only an accepted run qualifies.
    pub(crate) fn release_agent_dispatch(&mut self, run: RunId) -> Result<bool, String> {
        self.db
            .execute(
                "DELETE FROM agent_dispatches WHERE run = ?1
                 AND EXISTS(SELECT 1 FROM agent_runs WHERE id = ?1 AND state = 'accepted')",
                [run.to_string()],
            )
            .map(|deleted| deleted == 1)
            .map_err(|e| e.to_string())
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

    pub(crate) fn validate_agent_dispatch(&self, accepted: &Accepted) -> Result<(), String> {
        let agent = self.agent(accepted.agent.id)?;
        let run = self.agent_run(accepted.run.id)?;
        if agent.closed || run != accepted.run || !same_dispatch_agent(&agent, &accepted.agent) {
            return Err("The accepted execution changed before provider dispatch".into());
        }
        require_placement(&self.db, &agent.placement, &agent.spec.target.repository)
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

    /// The ID and state of the agent's latest run, without its record, or
    /// `None` for an agent that has no run.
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
        let run = run.parse().map_err(|_| "Stored agent run ID is invalid")?;
        let state = State::from_key(&state).ok_or("Stored agent run state is invalid")?;
        Ok(Some((run, state)))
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

    pub(crate) fn standing_agent_run_state(
        &self,
        agent: AgentId,
    ) -> Result<(RunId, State), String> {
        let (run, state): (String, String) =
            self.standing_agent_run_value(agent, "r.id, r.state", |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        let run = run.parse().map_err(|_| "Stored agent run ID is invalid")?;
        let state = State::from_key(&state).ok_or("Stored agent run state is invalid")?;
        Ok((run, state))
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
                "SELECT record FROM {source} WHERE (?1 IS NULL OR origin=?1)
                 ORDER BY rowid DESC LIMIT 1024"
            ))
            .map_err(|error| error.to_string())?;
        let records = statement
            .query_map([origin], |row| row.get::<_, String>(0))
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|error| error.to_string())?;
        records.iter().map(|record| decode(record)).collect()
    }

    /// The open agents hosting any of `sessions`, each read by its session.
    pub(crate) fn agents_hosting(
        &self,
        sessions: impl IntoIterator<Item = TerminalId>,
    ) -> Result<Vec<Agent>, String> {
        let mut statement = self
            .db
            .prepare_cached("SELECT record FROM live_agents WHERE session_id = ?1")
            .map_err(|error| error.to_string())?;
        let mut agents = Vec::new();
        for session in sessions.into_iter().collect::<BTreeSet<_>>() {
            let record = statement
                .query_row([session.to_string()], |row| row.get::<_, String>(0))
                .optional()
                .map_err(|error| error.to_string())?;
            if let Some(record) = record {
                agents.push(decode(&record)?);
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
    /// even when its provider has never been attached by a window. Later runs
    /// and provider titles do not rename the original delegated task.
    #[cfg(test)]
    pub(crate) fn agent_labels(&self) -> Result<Vec<(AgentId, String)>, String> {
        self.agent_labels_for_schema(super::SCHEMA_VERSION)
    }

    pub(super) fn agent_labels_for_schema(
        &self,
        version: u32,
    ) -> Result<Vec<(AgentId, String)>, String> {
        let source = live_agent_source(version);
        let mut query = self.db.prepare_cached(&format!(
            "SELECT a.record, (SELECT r.request FROM agent_runs r WHERE r.agent=a.id ORDER BY r.rowid LIMIT 1)
             FROM {source} a ORDER BY a.rowid DESC LIMIT 1024",
        )).map_err(|error| error.to_string())?;
        let rows = query
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })
            .map_err(|error| error.to_string())?;
        rows.map(|row| {
            let (agent, request) = row.map_err(|error| error.to_string())?;
            let agent: Agent = decode(&agent)?;
            let request: Option<Submit> = request.as_deref().map(decode).transpose()?;
            Ok((
                agent.id,
                crate::agent_execution::agent_label(
                    agent.name.as_deref().unwrap_or_default(),
                    request.as_ref().map(|request| request.prompt.as_str()),
                ),
            ))
        })
        .collect()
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
        require_placement(&tx, &agent.placement, &agent.spec.target.repository)?;
        // A pane written from the launch before its provider named the thread
        // learns the ID with the agent, in this transaction.
        // It is a repair, so a pane that cannot be read or written leaves the
        // binding to stand without it; the sequence advances below.
        if let HostedSession::Chat(bound) = &session {
            let pane = tx.savepoint().map_err(|error| error.to_string())?;
            match super::views::learn_saved_chat_pane_identity(&pane, bound) {
                Ok(_) => pane.commit().map_err(|error| error.to_string())?,
                Err(error) => tracing::warn!(
                    %error,
                    chat = %bound.id,
                    "cannot save the agent's conversation ID to its pane"
                ),
            }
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
                encode(&agent)?,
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
        require_placement(&tx, &agent.placement, &agent.spec.target.repository)?;
        agent.console = Some(console);
        Self::save_agent_console(&tx, &agent)?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(agent)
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

    fn save_agent_console(tx: &Transaction<'_>, agent: &Agent) -> Result<(), String> {
        tx.execute(
            "UPDATE agents SET record = ?2 WHERE id = ?1",
            params![agent.id.to_string(), encode(agent)?],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
            [],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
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
        self.end_agent_process(source, now_ms, ProcessEnd::Stopped, None)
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
                encode(&agent)?,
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
        let tx = self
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
                let records = tx.prepare(&format!("SELECT r.record, ({UNSENT}) FROM agent_runs r WHERE r.agent = ?1 AND r.state IN ('accepted', 'running', 'waiting')"))
                    .map_err(|e| e.to_string())?.query_map([agent.id.to_string()], |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)))
                    .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>).map_err(|e| e.to_string())?;
                // A stop leaves unsent queued prompts for the resumed
                // successor, unless it cut short the work they wait on: what
                // that did is unknown, so nothing more goes until someone has
                // looked. Closing the agent withdraws them with everything else.
                // A run a confirmed update stopped ended because of the
                // update, so the prompts behind it still go after it.
                let records = records
                    .into_iter()
                    .map(|(record, unsent)| {
                        let run: Run = decode(&record)?;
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
                        take_back_for_continuation_in(&tx, run)?;
                        changed = true;
                        continue;
                    }
                    // A claimed prompt may be with the provider, awaiting its
                    // acknowledgement, so only a queued one is proved unsent;
                    // one carrying on an update's stopped turn had its
                    // message taken already.
                    let returned = unsent
                        && run.provider_key.is_none()
                        && super::mailbox::return_run_message_in(&tx, run.id)?;
                    // Teardown was confirmed, so this is a deliberate stop, not
                    // lost evidence (`Interrupted`). Cancelled leaves the agent
                    // free to take new work; nothing resends this prompt.
                    run.state = State::Cancelled;
                    if pending.is_some() {
                        run.result.diagnostic = Some("The provider was retired before its launch could be bound; no prompt was submitted".into());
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
                    tx.execute("UPDATE agent_runs SET state = 'cancelled', revision = ?2, record = ?3 WHERE id = ?1",
                        params![run.id.to_string(), run.revision, encode(&run)?]).map_err(|e| e.to_string())?;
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
                        params![agent.id.to_string(), encode(&agent)?],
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
    pub(crate) fn adopt_successor(
        &mut self,
        predecessor: &crate::chat::Session,
        successor: &crate::chat::Session,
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
        tx.execute(
            "UPDATE agents SET record = ?2, session_id = ?3 WHERE id = ?1",
            params![
                agent.id.to_string(),
                encode(&agent)?,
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
    /// is left for that work's own recovery. Returns how many were rebound.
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
                params![agent.id.to_string(), encode(&agent)?],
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
            params![id.to_string(), encode(&agent)?],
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
        let records = self
            .db
            .prepare(
                &format!("SELECT r.record FROM agent_runs r WHERE r.state IN ('accepted', 'running', 'waiting')
                 AND NOT ({UNSENT})"),
            )
            .map_err(|error| error.to_string())?
            .query_map([], |row| row.get::<_, String>(0))
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|error| error.to_string())?;
        for record in records {
            let run: Run = decode(&record)?;
            let agent = self.agent(run.agent)?;
            let retained_actor = agent.session.as_ref().filter(|source| {
                matches!(source, HostedSession::Chat(chat) if
                    matches!(chat.native_continuity, crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 })
                    && chat.has_valid_native_continuity())
            });
            if !agent.closed
                && retained_actor.is_some_and(|source| {
                    retained
                        .runs
                        .iter()
                        .any(|(id, held)| *id == run.id && held == source)
                })
            {
                continue;
            }
            // A run a confirmed update stopped ended because of the update,
            // even when the daemon went before the provider said so: it
            // carries on its turn where it can, or else ends as stopped, and
            // its agent goes on to its queued prompts either way.
            // So does one sent to carry on such a turn before it started:
            // it is sent again, unless its owner interrupted it meanwhile.
            // One the update stopped before its provider started it goes
            // back to the queue, to be sent after the update, unless a
            // retained helper this daemon did not adopt may already have it.
            let suspension = update_suspension(&self.db, run.id)?;
            if suspension == Some(UpdateSuspension::Stopped)
                || run.state == State::Accepted && resumes_after_update(&self.db, run.id)?
            {
                self.advance_agent_run(
                    run.id,
                    run.revision,
                    Update::Finished {
                        state: State::Interrupted,
                        result: ResultSummary::default(),
                    },
                    now_ms,
                    Settler::Lost {
                        requeue: retained_actor
                            .is_none_or(|source| retained.actors.contains(source)),
                    },
                )?;
                continue;
            }
            let (state, diagnostic) = if let Some(suspension) = suspension {
                (State::Cancelled, suspension.unconfirmed())
            } else {
                (
                    State::Interrupted,
                    "The daemon restarted without proof of this prompt's final outcome. Its effects may have occurred; inspect the conversation before sending more work.",
                )
            };
            self.update_agent_run(
                run.id,
                run.revision,
                Update::Finished {
                    state,
                    result: ResultSummary {
                        diagnostic: Some(diagnostic.into()),
                        ..Default::default()
                    },
                },
                now_ms,
            )?;
        }
        Ok(())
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
        self.advance_agent_run(id, revision, update, now_ms, Settler::Provider)
    }

    /// Record a daemon-local observation under the same writer transaction
    /// that checks its binding. A retired or superseded observation is safe
    /// to acknowledge. A failed transaction is left with the caller to retry.
    pub(in crate::host) fn record_native_agent_run(
        &mut self,
        source: &crate::chat::Session,
        id: RunId,
        update: &Update,
        now_ms: u64,
    ) -> Result<bool, ExecutionError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run = read_agent_run(&tx, id)?;
        let agent = read_agent(&tx, run.agent)?;
        if run.id != id || agent.id != run.agent {
            return Err(ExecutionError::Reject(
                "Stored agent execution IDs disagree".into(),
            ));
        }
        if run.state.is_terminal()
            || agent.closed
            || !matches!(&agent.session, Some(HostedSession::Chat(bound))
                if crate::agent_execution::same_chat_process(bound, source))
            || awaits_continuation(&tx, id)?
        {
            return Ok(false);
        }
        if let Err(reason) = validate_run_update(&run, update) {
            tracing::warn!(%id, reason, "provider observation does not match the run");
            return Ok(false);
        }
        apply_run_update(&tx, run, update.clone(), now_ms, Settler::Provider)?;
        tx.commit()?;
        Ok(true)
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
        let run = advance_agent_run_in(&tx, id, revision, update, now_ms, settler)?;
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
    /// daemon found it, lost with its provider.
    Provider,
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
}

/// What the retained helpers a starting daemon adopted hold, as their
/// journals and attachments say.
#[derive(Debug, Default)]
pub(in crate::host) struct Retained {
    /// Each run a helper owns, once for each descriptor its conversation goes
    /// by.
    pub runs: Vec<(RunId, HostedSession)>,
    /// Each descriptor an adopted helper's conversation goes by, whether or
    /// not it owns a run.
    pub actors: Vec<HostedSession>,
}

/// A retained actor's semantic cursor and run transition share this
/// transaction. What it records is its provider's report.
pub(super) fn update_agent_run_in(
    tx: &Transaction<'_>,
    id: RunId,
    revision: u64,
    update: Update,
    now_ms: u64,
) -> Result<Run, String> {
    advance_agent_run_in(tx, id, revision, update, now_ms, Settler::Provider)
}

fn advance_agent_run_in(
    tx: &Transaction<'_>,
    id: RunId,
    revision: u64,
    update: Update,
    now_ms: u64,
    settler: Settler,
) -> Result<Run, String> {
    let run = read_agent_run(tx, id)?;
    if run.revision != revision || run.state.is_terminal() {
        return Err("The agent run has already advanced or finished".into());
    }
    // Until a run carrying on an update's stopped turn is sent again, what a
    // provider reports of it is about the stopped turn, which already ended,
    // so it changes nothing. Once sent, a report may be the continuation's,
    // even before it started.
    if settler == Settler::Provider && awaits_continuation(tx, id)? {
        return Ok(run);
    }
    validate_run_update(&run, &update)?;
    apply_run_update(tx, run, update, now_ms, settler).map_err(Into::into)
}

fn read_agent_run(db: &Connection, id: RunId) -> Result<Run, ExecutionError> {
    read_execution_record(
        db,
        "SELECT record FROM agent_runs WHERE id = ?1",
        id.to_string(),
    )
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
) -> Result<Run, ExecutionError> {
    let id = run.id;
    match update {
        Update::Started { provider_key } => {
            run.provider_key = Some(provider_key);
            // A run carrying on the turn an update stopped began then.
            run.started_ms.get_or_insert(now_ms);
            run.state = State::Running;
        }
        Update::Waiting => run.state = State::Waiting,
        Update::Resumed => run.state = State::Running,
        Update::Finished { state, mut result } => {
            let suspension = update_suspension(tx, id)?;
            let carrying_on = run.state == State::Accepted && resumes_after_update(tx, id)?;
            let forgone = continuation_forgone(tx, id)?;
            let reported = matches!(settler, Settler::Provider | Settler::Lost { .. });
            // The turn a confirmed update stopped goes on after the update,
            // where it can, as this same run, as does one sent to carry on
            // such a turn whose provider was lost before it started.
            if reported
                && (matches!(state, State::Cancelled | State::Interrupted)
                    && continues_after_update(tx, &run)?
                    || state == State::Interrupted && carrying_on && !forgone)
            {
                return take_back_for_continuation_in(tx, run);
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
                return take_back_in(tx, run, false);
            }
            // A run that fails or is cancelled before its provider started
            // the turn never gave the provider its prompt, when that is
            // proved. An interrupted one may have, so its message stays given,
            // as does one whose provider started its turn before an update
            // stopped it.
            if run.state == State::Accepted
                && run.provider_key.is_none()
                && matches!(state, State::Failed | State::Cancelled)
                && (settler != Settler::Close || run_is_unsent(tx, id)?)
            {
                super::mailbox::return_run_message_in(tx, id)?;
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
                _ => (state, result),
            };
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
    tx.execute(
        "UPDATE agent_runs SET state = ?2, revision = ?3, record = ?4 WHERE id = ?1",
        params![
            id.to_string(),
            state_key(run.state),
            run.revision,
            encode(&run)?
        ],
    )?;
    super::automation_attention::stage(tx, &run)?;
    tx.execute(
        "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
        [],
    )?;
    Ok(run)
}

/// Moving a pane changes presentation membership, not execution authority.
/// Compare every other field, including the exact session, launch and owner.
pub(super) fn same_dispatch_agent(current: &Agent, accepted: &Agent) -> bool {
    let mut expected = accepted.clone();
    expected.placement = current.placement.clone();
    current == &expected
}

fn state_key(state: State) -> &'static str {
    state.key()
}

/// The open agent bound to this exact process, or launching it.
fn process_agent(tx: &Transaction<'_>, source: &HostedSession) -> Result<Option<Agent>, String> {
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
/// resumption leaves it waiting. An automation's runs are its scheduler's to
/// dispatch and keep their own recovery. Expects the run's table alias `r`.
const UNSENT: &str = "r.state = 'accepted'
    AND NOT EXISTS(SELECT 1 FROM agent_dispatches d WHERE d.run = r.id)
    AND NOT EXISTS(SELECT 1 FROM agents q WHERE q.id = r.agent
        AND json_extract(q.origin, '$.Automation') IS NOT NULL)";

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

fn claim_agent_interaction_in(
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

/// The same interruption blocks acceptance, determines standing and holds a
/// slot. Its terminal result remains available even after acknowledgment.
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
    )
}

fn read_execution_record<T: serde::de::DeserializeOwned>(
    db: &Connection,
    query: &str,
    key: String,
) -> Result<T, ExecutionError> {
    let record: String = db.query_row(query, [key], |row| row.get(0))?;
    decode(&record).map_err(ExecutionError::Reject)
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

fn require_channel(db: &Connection, channel: ChannelId) -> Result<(), String> {
    let open: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM channels WHERE id = ?1)",
            [channel.to_string()],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if !open {
        return Err("The channel is no longer open".into());
    }
    Ok(())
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
mod tests {
    use super::super::MessageHandoff;
    use super::admission::MAX_QUEUED;
    use super::*;
    use crate::{
        agent::Provider,
        agent_execution::{
            AcceptanceError, Destination, MAX_CHILDREN, Spec, Surface, Target,
            concurrency::{self, Holder, LimitReached, Limits},
        },
        model::ProjectKind,
        workspace_model::ModelEdit,
    };

    #[test]
    fn archived_rows_do_not_consume_the_agent_inventory_limit() {
        let (mut registry, _, request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let session = source();
        let standalone = registry
            .bind_agent(accepted.agent.id, None, session)
            .unwrap();
        let origin = encode(&Origin::Automation {
            id: uuid::Uuid::new_v4(),
        })
        .unwrap();
        // Each archived row retains a distinct session ID.
        let inserted = registry
            .db
            .execute(
                "WITH RECURSIVE numbers(n) AS (
                 VALUES(1) UNION ALL SELECT n + 1 FROM numbers WHERE n < 1024
             ), archived(id, session) AS (
                 SELECT printf('00000000-0000-4000-8000-%012x', n),
                        printf('10000000-0000-4000-8000-%012x', n) FROM numbers
             )
             INSERT INTO agents(id,origin,record,session_id,closed,workspace_visible)
             SELECT archived.id, ?2, json_set(agents.record,
                    '$.id', archived.id, '$.origin', json(?2),
                    '$.session.Chat.id', archived.session, '$.process_end', archived.session),
                    archived.session, 0, 0
             FROM agents CROSS JOIN archived WHERE agents.id=?1",
                params![standalone.id.to_string(), origin],
            )
            .unwrap();
        assert_eq!(inserted, 1024);
        let live = std::slice::from_ref(&standalone);
        assert_eq!(registry.agents(None).unwrap().as_slice(), live);
        assert_eq!(registry.workspace_agents().unwrap().as_slice(), live);
        assert_eq!(registry.agent_labels().unwrap()[0].0, standalone.id);
        let archived: AgentId = "00000000-0000-4000-8000-000000000001".parse().unwrap();
        let history = registry.agent(archived).unwrap();
        assert_eq!(history.id, archived);
        assert!(
            registry
                .agent_for_session(history.session.unwrap().id())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_hosting_agent_without_a_run_has_no_latest_run_state() {
        let (mut registry, _, request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let hosting = registry
            .bind_agent(accepted.agent.id, None, source())
            .unwrap();
        assert_eq!(
            registry.latest_agent_run_state(hosting.id).unwrap(),
            Some((accepted.run.id, accepted.run.state))
        );
        // A live agent hosting another session, with no run of its own.
        let (agent, session) = (
            "00000000-0000-4000-8000-000000000001",
            "10000000-0000-4000-8000-000000000001",
        );
        registry
            .db
            .execute(
                "INSERT INTO agents(id,origin,record,session_id,closed,workspace_visible)
                 SELECT ?2, origin, json_set(record, '$.id', ?2, '$.session.Chat.id', ?3),
                        ?3, 0, 1
                 FROM agents WHERE id=?1",
                params![hosting.id.to_string(), agent, session],
            )
            .unwrap();
        let session: crate::model::TerminalId = session.parse().unwrap();
        let [runless] = registry
            .agents_hosting([session, hosting.session.as_ref().unwrap().id()])
            .unwrap()
            .into_iter()
            .filter(|found| found.id != hosting.id)
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        assert_eq!(runless.id, agent.parse().unwrap());
        assert_eq!(registry.latest_agent_run_state(runless.id).unwrap(), None);
    }

    #[test]
    fn execution_delta_carries_acceptance_and_run_transition_without_model_read() {
        let (mut registry, _, request) = fixture();
        registry.discard_execution_delta().unwrap();
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let (sequence, effects) = registry.execution_delta().unwrap();
        assert_eq!(sequence, registry.execution_sequence().unwrap());
        assert_eq!(effects.agents, vec![accepted.agent.clone()]);
        assert_eq!(effects.channels.len(), 1);
        assert_eq!(effects.channels[0].id, accepted.agent.channel().unwrap());
        assert!(effects.views.is_empty());
        assert!(registry.execution_delta().unwrap().1.is_empty());

        registry
            .update_agent_run(
                accepted.run.id,
                accepted.run.revision,
                Update::Started {
                    provider_key: "delta-fixture".into(),
                },
                2,
            )
            .unwrap();
        let (next, effects) = registry.execution_delta().unwrap();
        assert!(next > sequence);
        assert_eq!(effects.agents, vec![accepted.agent]);
        assert!(effects.views.is_empty());
        assert!(effects.channels.is_empty());
        assert!(registry.execution_delta().unwrap().1.is_empty());
    }

    fn delta_pane_fixture() -> (
        Registry,
        tempfile::TempDir,
        Accepted,
        HostedSession,
        crate::workspace_model::views::Scope,
    ) {
        use crate::{
            model::{CardId, CardKind},
            workspace_model::views::{Pane, Scope},
        };
        let (mut registry, directory, request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let source = source();
        registry
            .bind_agent(accepted.agent.id, None, source.clone())
            .unwrap();
        let scope = Scope::Channel(accepted.agent.channel().unwrap());
        let kind = match &source {
            HostedSession::Chat(chat) => CardKind::Chat(chat.clone()),
            HostedSession::Terminal(terminal) => CardKind::Terminal(terminal.clone()),
        };
        registry
            .apply(&ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![Pane {
                    id: CardId::from_uuid(accepted.agent.id.as_uuid()),
                    title: "Delta fixture".into(),
                    user_title: None,
                    agent_title: None,
                    width_fraction: 0.5,
                    pending_terminal_start: false,
                    kind,
                    scope: None,
                }],
                closed: vec![],
            })
            .unwrap();
        registry.discard_execution_delta().unwrap();
        (registry, directory, accepted, source, scope)
    }

    #[test]
    fn execution_delta_inventory_is_connection_local_and_reads_current_snapshot() {
        let (mut registry, directory, request) = fixture();
        let mut execution = registry.execution_connection().unwrap();
        let accepted = execution.submit_agent(&Origin::User, &request, 1).unwrap();
        let public_channel = ChannelId::new();
        registry
            .apply(&ModelEdit::CreateChannel {
                id: public_channel,
                repository: directory.path().into(),
                title: "Other connection".into(),
                title_source: Default::default(),
                checkout: None,
            })
            .unwrap();
        let (sequence, effects) = execution.execution_delta().unwrap();
        assert_eq!(sequence, registry.execution_sequence().unwrap());
        assert_eq!(effects.channels.len(), 1);
        assert_eq!(effects.channels[0].id, accepted.agent.channel().unwrap());
        assert_eq!(effects.agents, vec![accepted.agent]);
        assert!(registry.execution_delta().unwrap().1.is_empty());
    }

    #[test]
    fn execution_delta_scope_delete_and_recreate_keeps_logical_revision_basis() {
        let (mut registry, _, accepted, _, scope) = delta_pane_fixture();
        let before = registry.view_revision(&scope).unwrap();
        let channel = accepted.agent.channel().unwrap();
        let tx = registry.db.transaction().unwrap();
        tx.execute(
            "DELETE FROM view_scopes WHERE channel=?1",
            [channel.to_string()],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO view_scopes(channel,revision) VALUES(?1,?2)",
            params![channel.to_string(), before + 1],
        )
        .unwrap();
        tx.execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
            .unwrap();
        tx.commit().unwrap();
        let (_, effects) = registry.execution_delta().unwrap();
        assert_eq!(
            effects.views,
            vec![crate::workspace_model::delta::ViewRevision {
                scope,
                before: Some(before),
                after: Some(before + 1),
            }]
        );
        assert_eq!(
            effects.closed,
            vec![crate::model::CardId::from_uuid(accepted.agent.id.as_uuid())]
        );
    }

    #[test]
    fn execution_delta_retirement_carries_scope_revision_closed_id_and_removed_agent() {
        let (mut registry, _, accepted, source, scope) = delta_pane_fixture();
        let before = registry.view_revision(&scope).unwrap();
        assert!(registry.retire_agent_process(&source, 3).unwrap());
        let (_, effects) = registry.execution_delta().unwrap();
        assert_eq!(
            effects.closed,
            vec![crate::model::CardId::from_uuid(accepted.agent.id.as_uuid())]
        );
        assert_eq!(effects.removed_agents, vec![accepted.agent.id]);
        assert!(effects.agents.is_empty());
        assert_eq!(
            effects.views,
            vec![crate::workspace_model::delta::ViewRevision {
                scope: scope.clone(),
                before: Some(before),
                after: Some(registry.view_revision(&scope).unwrap()),
            }]
        );
        assert!(effects.views[0].after.unwrap() > before);
        assert!(registry.execution_delta().unwrap().1.is_empty());
    }

    #[test]
    fn execution_retirement_fences_a_delayed_seed_before_announcement() {
        use crate::workspace_model::views::Scope;

        let (mut execution, directory, accepted, source, original_scope) = delta_pane_fixture();
        let saved_pane = execution
            .view_snapshot(&original_scope)
            .unwrap()
            .0
            .unwrap()
            .panes
            .remove(0);
        let retired_pane = saved_pane.id;
        let mut window = execution.execution_connection().unwrap();
        let destination = ChannelId::new();
        window
            .apply(&ModelEdit::CreateChannel {
                id: destination,
                repository: directory.path().into(),
                title: "Delayed window seed".into(),
                title_source: Default::default(),
                checkout: None,
            })
            .unwrap();

        // Execution commits before announcing, so another WAL connection can
        // deliver an already queued seed from an independent window meanwhile.
        // The retirement must fence the card even in this other scope.
        assert!(execution.retire_agent_process(&source, 3).unwrap());
        let destination = Scope::Channel(destination);
        assert!(
            !window
                .apply(&ModelEdit::SeedView {
                    scope: destination.clone(),
                    panes: vec![saved_pane],
                    closed: vec![],
                })
                .unwrap()
                .changed
        );
        assert!(
            window
                .view_snapshot(&destination)
                .unwrap()
                .0
                .unwrap()
                .panes
                .is_empty()
        );

        let (_, effects) = execution.execution_delta().unwrap();
        assert_eq!(effects.closed, vec![retired_pane]);
        assert_eq!(effects.removed_agents, vec![accepted.agent.id]);
        assert_eq!(effects.views.len(), 1);
        assert_eq!(effects.views[0].scope, original_scope);
        assert!(execution.execution_delta().unwrap().1.is_empty());
    }

    #[test]
    fn execution_delta_rolls_back_with_failed_retirement() {
        let (mut registry, _, _, source, scope) = delta_pane_fixture();
        let before = registry.view_snapshot(&scope).unwrap();
        registry
            .db
            .execute_batch(
                "CREATE TEMP TRIGGER refuse_delta_close
            BEFORE UPDATE ON agents WHEN NEW.closed=1 BEGIN
            SELECT RAISE(ABORT,'delta fixture refuses close'); END;",
            )
            .unwrap();
        assert!(
            registry
                .retire_agent_process(&source, 3)
                .unwrap_err()
                .contains("delta fixture")
        );
        assert_eq!(registry.view_snapshot(&scope).unwrap(), before);
        assert!(registry.execution_delta().unwrap().1.is_empty());
        registry
            .db
            .execute_batch("DROP TRIGGER refuse_delta_close")
            .unwrap();
        assert!(registry.retire_agent_process(&source, 4).unwrap());
        assert!(!registry.execution_delta().unwrap().1.is_empty());
    }

    #[test]
    fn execution_delta_rebinds_only_the_changed_scope_and_agent() {
        let (mut registry, _, accepted, source, scope) = delta_pane_fixture();
        registry.stop_agent_process(&source, 2).unwrap();
        registry.discard_execution_delta().unwrap();
        let before = registry.view_revision(&scope).unwrap();
        let HostedSession::Chat(previous) = source else {
            unreachable!()
        };
        let mut successor = previous.clone();
        successor.id = crate::model::TerminalId::new();
        assert!(registry.adopt_successor(&previous, &successor).unwrap());
        let (_, effects) = registry.execution_delta().unwrap();
        assert!(effects.closed.is_empty());
        assert!(effects.removed_agents.is_empty());
        assert_eq!(
            effects.views,
            vec![crate::workspace_model::delta::ViewRevision {
                scope: scope.clone(),
                before: Some(before),
                after: Some(registry.view_revision(&scope).unwrap()),
            }]
        );
        assert_eq!(
            effects.agents,
            vec![registry.agent(accepted.agent.id).unwrap()]
        );
        assert_eq!(
            effects.agents[0].session,
            Some(HostedSession::Chat(successor))
        );
    }

    #[test]
    fn a_managed_view_handoff_requires_exact_proof_in_both_directions() {
        use crate::model::{TerminalContinuity, TerminalSession};
        use crate::workspace_model::views::ManagedDisplayIndex;

        let (mut registry, _, accepted, source, scope) = delta_pane_fixture();
        let HostedSession::Chat(chat) = &source else {
            unreachable!()
        };
        let proof = chat.proof.clone().unwrap();
        let terminal = TerminalSession {
            id: TerminalId::new(),
            launch: chat.launch.terminal_recipe().unwrap(),
            continuity: TerminalContinuity::Live {
                host_session_id: proof.host_session_id,
                boot_id: proof.boot_id,
                host_incarnation: proof.host_incarnation,
            },
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            resume_hint: None,
            transcript_path: None,
        };
        let cli = HostedSession::Terminal(terminal.clone());
        let original_pane = registry
            .view_snapshot(&scope)
            .unwrap()
            .0
            .unwrap()
            .panes
            .remove(0);
        assert!(registry.handoff_agent_session(&source, &cli).is_err());
        registry.stop_agent_process(&source, 2).unwrap();

        let mut wrong = terminal.clone();
        wrong.launch.arguments.push("--another-launch".into());
        assert!(
            registry
                .handoff_agent_session(&source, &HostedSession::Terminal(wrong))
                .is_err()
        );
        assert!(registry.handoff_agent_session(&source, &cli).unwrap());

        let assert_projection = |registry: &Registry, expected: &HostedSession| {
            let model = registry.model().unwrap();
            let agent = registry.agent(accepted.agent.id).unwrap();
            let display = ManagedDisplayIndex::new(&model);
            let pane = display.resolve(&agent).unwrap().pane.unwrap();
            assert_eq!(pane.id, original_pane.id);
            assert_eq!(pane.width_fraction, original_pane.width_fraction);
            assert_eq!(agent.placement, scope);
            assert_eq!(agent.session.as_ref(), Some(expected));
            assert!(display.permits_projection(&agent, &pane));
            assert_eq!(registry.agent_run(accepted.run.id).unwrap(), accepted.run);
        };
        assert_projection(&registry, &cli);

        let mut resumed = chat.clone();
        resumed.id = terminal.id;
        let mut wrong = resumed.clone();
        wrong.proof.as_mut().unwrap().host_incarnation =
            crate::model::HostIncarnation::new("other-daemon");
        registry.stop_agent_process(&cli, 3).unwrap();
        assert!(
            registry
                .handoff_agent_session(&cli, &HostedSession::Chat(wrong))
                .is_err()
        );
        assert_projection(&registry, &cli);
        let mut wrong = resumed.clone();
        wrong.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        assert!(
            registry
                .handoff_agent_session(&cli, &HostedSession::Chat(wrong))
                .is_err()
        );
        assert_projection(&registry, &cli);
        // The terminal's exit can reach the saved view while the native
        // provider is still starting. Its recorded source still owns the pane.
        let live = registry
            .view_snapshot(&scope)
            .unwrap()
            .0
            .unwrap()
            .panes
            .remove(0);
        publish_console(&mut registry, &scope, &live, &ended_console(&live)).unwrap();
        let resumed = HostedSession::Chat(resumed);
        assert!(registry.handoff_agent_session(&cli, &resumed).unwrap());
        assert_projection(&registry, &resumed);
        assert!(!registry.handoff_agent_session(&cli, &resumed).unwrap());
        assert!(!registry.agent_process_ended(accepted.agent.id).unwrap());
    }

    #[test]
    fn a_shared_codex_console_keeps_its_native_agent_and_requires_the_current_pair() {
        use crate::model::{CardId, CardKind, TerminalContinuity, TerminalSession};
        use crate::workspace_model::views::{ManagedDisplayIndex, Pane, Scope};

        let (mut registry, _directory, mut request) = fixture();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.provider = Provider::Codex;
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let HostedSession::Chat(mut chat) = source() else {
            unreachable!()
        };
        chat.launch.provider = Provider::Codex;
        chat.launch.recipe.program = "codex".into();
        let native = HostedSession::Chat(chat.clone());
        registry
            .bind_agent(accepted.agent.id, None, native.clone())
            .unwrap();
        let scope = Scope::Channel(accepted.agent.channel().unwrap());
        let pane = Pane {
            id: CardId::from_uuid(accepted.agent.id.as_uuid()),
            title: "Codex fixture".into(),
            user_title: None,
            agent_title: None,
            width_fraction: 1.0,
            pending_terminal_start: false,
            kind: CardKind::Chat(chat.clone()),
            scope: None,
        };
        registry
            .apply(&ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![pane.clone()],
                closed: vec![],
            })
            .unwrap();
        let proof = chat.proof.clone().unwrap();
        let console = TerminalSession {
            id: chat.id,
            launch: chat.launch.terminal_recipe().unwrap(),
            continuity: TerminalContinuity::Live {
                host_session_id: proof.host_session_id,
                boot_id: proof.boot_id,
                host_incarnation: proof.host_incarnation,
            },
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            resume_hint: None,
            transcript_path: None,
        };
        let mut unproved = console.clone();
        unproved.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: unproved.launch.clone(),
            last_exit: None,
        };
        assert!(
            registry
                .bind_handoff_console(&chat, None, &unproved, true)
                .is_err()
        );
        assert!(
            registry
                .bind_handoff_console(&chat, None, &console, false)
                .unwrap()
        );
        assert!(
            !registry
                .bind_handoff_console(&chat, None, &console, false)
                .unwrap()
        );
        let mut replacement = console.clone();
        replacement
            .launch
            .arguments
            .push("--fixture-replacement".into());
        assert!(
            registry
                .bind_handoff_console(&chat, None, &replacement, false)
                .is_err()
        );
        assert!(
            registry
                .bind_handoff_console(&chat, Some(&console), &replacement, false)
                .unwrap()
        );
        let model = registry.model().unwrap();
        let agent = registry.agent(accepted.agent.id).unwrap();
        assert_eq!(agent.session, Some(native));
        assert_eq!(agent.console, Some(replacement.clone()));
        let display = ManagedDisplayIndex::new(&model);
        assert!(display.permits_projection(&agent, &pane));
        let replaced = Pane {
            kind: CardKind::Terminal(console),
            ..pane.clone()
        };
        assert!(!display.permits_projection(&agent, &replaced));
        let terminal = Pane {
            kind: CardKind::Terminal(replacement.clone()),
            ..pane
        };
        assert!(display.permits_projection(&agent, &terminal));
        assert_eq!(
            registry.view_snapshot(&scope).unwrap().0.unwrap().panes[0].kind,
            CardKind::Chat(chat.clone()),
        );
        assert!(
            registry
                .bind_handoff_console(&chat, None, &replacement, true)
                .unwrap()
        );
        assert!(
            !registry
                .bind_handoff_console(&chat, None, &replacement, true)
                .unwrap()
        );
        assert_eq!(
            registry.view_snapshot(&scope).unwrap().0.unwrap().panes,
            vec![terminal]
        );
    }

    #[test]
    fn unstarted_automation_close_requires_exact_failed_dispatch_and_no_custody() {
        for case in [
            "unstarted",
            "pending",
            "bound",
            "interactive",
            "newer_accepted",
            "newer_failed",
            "started",
            "interrupted",
            "unclaimed",
            "cancelled",
            "changed_run",
            "user_owned",
            "rollback",
        ] {
            let (mut registry, _directory, request) = fixture();
            let origin = if case == "user_owned" {
                Origin::User
            } else {
                Origin::Automation {
                    id: uuid::Uuid::new_v4(),
                }
            };
            let accepted = registry.submit_agent(&origin, &request, 1).unwrap();
            // This model-only fixture installs the dispatch claim directly;
            // the private-daemon contract exercises the real claim/launcher.
            if case != "unclaimed" {
                registry
                    .db
                    .execute(
                        "INSERT INTO agent_dispatches(run, claimed_at) VALUES (?1, 2)",
                        [accepted.run.id.to_string()],
                    )
                    .unwrap();
            }
            let current = if case == "started" {
                registry
                    .update_agent_run(
                        accepted.run.id,
                        accepted.run.revision,
                        Update::Started {
                            provider_key: "confirmed-provider-turn".into(),
                        },
                        3,
                    )
                    .unwrap()
            } else {
                accepted.run
            };
            let state = match case {
                "interrupted" => State::Interrupted,
                "cancelled" => State::Cancelled,
                _ => State::Failed,
            };
            let mut failed = registry
                .update_agent_run(
                    current.id,
                    current.revision,
                    Update::Finished {
                        state,
                        result: ResultSummary {
                            diagnostic: Some("Original provider startup failure".into()),
                            ..Default::default()
                        },
                    },
                    4,
                )
                .unwrap();
            let expected_agent = registry.agent(accepted.agent.id).unwrap();
            match case {
                "pending" => registry
                    .reserve_agent_launch(accepted.agent.id, &source())
                    .unwrap(),
                "bound" => {
                    registry
                        .bind_agent(accepted.agent.id, None, source())
                        .unwrap();
                }
                "interactive" => registry
                    .claim_agent_interaction(accepted.agent.id, None)
                    .unwrap(),
                "newer_accepted" | "newer_failed" => {
                    let next = registry
                        .submit_agent(
                            &origin,
                            &Submit {
                                destination: Destination::Existing(accepted.agent.id),
                                idempotency_key: "newer-acceptance".into(),
                                ..request.clone()
                            },
                            5,
                        )
                        .unwrap();
                    if case == "newer_failed" {
                        registry
                            .update_agent_run(
                                next.run.id,
                                next.run.revision,
                                Update::Finished {
                                    state: State::Failed,
                                    result: ResultSummary::default(),
                                },
                                6,
                            )
                            .unwrap();
                    }
                }
                "changed_run" => failed.result.diagnostic = Some("Stale receipt".into()),
                "rollback" => registry.db.execute_batch("CREATE TRIGGER refuse_empty_close BEFORE UPDATE OF closed ON agents BEGIN SELECT RAISE(FAIL, 'fixture close failure'); END;").unwrap(),
                _ => {}
            }
            let before_agent = registry.agent(accepted.agent.id).unwrap();
            let before_run = registry.agent_run(current.id).unwrap();
            let before_model = registry.model().unwrap();
            let before_pending = registry.pending_agent_launch(accepted.agent.id).unwrap();
            let result = registry.close_unstarted_automation_agent(&expected_agent, &failed);
            assert_eq!(result.is_ok(), case == "unstarted", "{case}: {result:?}");
            if case == "unstarted" {
                assert!(registry.agent(accepted.agent.id).unwrap().closed);
            } else {
                assert_eq!(
                    registry.agent(accepted.agent.id).unwrap(),
                    before_agent,
                    "{case}"
                );
                assert_eq!(registry.model().unwrap(), before_model, "{case}");
            }
            assert_eq!(
                registry.agent_run(current.id).unwrap(),
                before_run,
                "{case}"
            );
            assert_eq!(
                registry.pending_agent_launch(accepted.agent.id).unwrap(),
                before_pending,
                "{case}"
            );
        }
    }

    fn source() -> HostedSession {
        HostedSession::Chat(crate::chat::Session {
            native_continuity: Default::default(),
            id: crate::model::TerminalId::new(),
            launch: crate::chat::Launch {
                provider: Provider::Claude,
                recipe: crate::model::LaunchRecipe {
                    program: "claude".into(),
                    arguments: Vec::new(),
                    working_directory: "/fixture".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: Some(uuid::Uuid::new_v4().to_string()),
                draft_model: None,
            },
            proof: Some(crate::model::HostSessionProof {
                host_session_id: crate::model::HostSessionId::new("host"),
                boot_id: crate::model::BootId::new("boot"),
                host_incarnation: crate::model::HostIncarnation::new("old"),
            }),
            terminal: None,
            owned_codex_listener: None,
        })
    }

    #[test]
    fn removed_completed_previous_boot_execution_archives_without_borrowing_cleanup_authority() {
        use crate::daemon::holder_registry::{Kind, Process, Record};
        use crate::workspace_model::views::{Pane, Scope};
        for case in 0..13 {
            let (mut registry, directory, request) = fixture();
            let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
            let emptied = super::super::views::EmptiedView::plant(&mut registry);
            let HostedSession::Chat(mut current) = source() else {
                unreachable!()
            };
            current.native_continuity =
                crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
            let boot = current.proof.as_ref().unwrap().boot_id.clone();
            let mut historical = current.clone();
            historical.proof.as_mut().unwrap().boot_id = "previous-kernel-boot".into();
            historical.launch.session_id = None;
            if case == 1 {
                historical.proof.as_mut().unwrap().boot_id = boot.clone();
            }
            if case == 4 {
                historical
                    .launch
                    .recipe
                    .arguments
                    .push("different-recipe".into());
            }
            let original = HostedSession::Chat(historical.clone());
            registry
                .bind_agent(accepted.agent.id, None, original.clone())
                .unwrap();
            registry.fresh_agent_authority(&original).unwrap();
            if case != 2 {
                let started = registry
                    .update_agent_run(
                        accepted.run.id,
                        accepted.run.revision,
                        Update::Started {
                            provider_key: "unit-fixture-confirmed-turn".into(),
                        },
                        2,
                    )
                    .unwrap();
                registry
                    .update_agent_run(
                        accepted.run.id,
                        started.revision,
                        Update::Finished {
                            state: State::Succeeded,
                            result: ResultSummary {
                                text: "Preserve completed work".into(),
                                ..Default::default()
                            },
                        },
                        2,
                    )
                    .unwrap();
            }
            let actor = uuid::Uuid::new_v4();
            let owner = Record {
                version: 4,
                build: None,
                kind: Kind::Native,
                application: crate::instance::APPLICATION_ID.into(),
                boot: boot.clone(),
                terminal: current.id,
                holder: Process { pid: 42, start: 1 },
                root: Process { pid: 43, start: 2 },
            };
            let mut pending = current.clone();
            if case >= 11 {
                pending.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
            }
            registry
                .register_pending_native_actor_ownership(
                    actor,
                    &owner,
                    &pending,
                    Err("unit fixture has no account authority"),
                )
                .unwrap();
            let ownership = registry.native_actor_ownership(actor).unwrap().unwrap();
            if case == 3 {
                registry
                    .apply(&ModelEdit::SeedView {
                        scope: Scope::Channel(accepted.agent.channel().unwrap()),
                        panes: vec![Pane {
                            id: crate::model::CardId::from_uuid(accepted.agent.id.as_uuid()),
                            title: "Saved conversation".into(),
                            user_title: None,
                            agent_title: None,
                            pending_terminal_start: false,
                            width_fraction: 0.5,
                            kind: crate::model::CardKind::Chat(historical),
                            scope: None,
                        }],
                        closed: vec![],
                    })
                    .unwrap();
            }
            if case == 5 {
                let mut unrelated = current.clone();
                unrelated
                    .launch
                    .recipe
                    .arguments
                    .push("unrelated-owner".into());
                registry
                    .fresh_agent_authority(&HostedSession::Chat(unrelated))
                    .unwrap();
            }
            if case == 6 {
                let mut other = owner.clone();
                other.holder.start += 1;
                registry
                    .register_pending_native_actor_ownership(
                        uuid::Uuid::new_v4(),
                        &other,
                        &current,
                        Err("unit fixture has no account authority"),
                    )
                    .unwrap();
            }
            if case == 8 || case >= 11 {
                registry
                    .fresh_agent_authority(&HostedSession::Chat(pending.clone()))
                    .unwrap();
            }
            if case == 9 {
                let mut other = owner.clone();
                other.terminal = crate::model::TerminalId::new();
                let mut other_source = current.clone();
                other_source.id = other.terminal;
                let other_actor = uuid::Uuid::new_v4();
                registry
                    .register_pending_native_actor_ownership(
                        other_actor,
                        &other,
                        &other_source,
                        Err("unit fixture has no account authority"),
                    )
                    .unwrap();
                registry
                    .db
                    .execute(
                        "UPDATE native_actor_ownerships SET actor=?1 WHERE actor=?2",
                        params![uuid::Uuid::new_v4().to_string(), other_actor.to_string()],
                    )
                    .unwrap();
            }
            if case == 7 {
                registry.db.execute_batch("CREATE TRIGGER reject_history_archive BEFORE UPDATE OF closed ON agents BEGIN SELECT RAISE(FAIL, 'fixture archive failure'); END;").unwrap();
            }
            let mut issued = vec![current.clone()];
            if case == 11 {
                issued.push(pending);
            }
            if case == 10 {
                let mut earlier = current.clone();
                earlier.proof.as_mut().unwrap().host_incarnation =
                    "earlier-current-boot-owner".into();
                registry
                    .fresh_agent_authority(&HostedSession::Chat(earlier.clone()))
                    .unwrap();
                issued.push(earlier);
            }
            let before = registry.agent(accepted.agent.id).unwrap();
            let run = registry.agent_run(accepted.run.id).unwrap();
            let authority = registry
                .retained_agent_authority_source(current.id)
                .unwrap();
            // Archival looks for the conversation's pane in occupied views only.
            let result = emptied.unreadable_during(&mut registry, |registry| {
                registry.archive_previous_boot_execution(&ownership, &boot, &issued, &current)
            });
            match case {
                7 => assert!(
                    result.unwrap_err().contains("fixture archive failure"),
                    "case {case}"
                ),
                9 => assert_eq!(
                    result.unwrap_err(),
                    "Historical cleanup census key changed its actor identity",
                    "case {case}"
                ),
                _ => assert_eq!(
                    result.unwrap_or_else(|error| panic!("case {case}: {error}")),
                    case == 0 || case == 8 || case == 11,
                    "case {case}"
                ),
            }
            let mut expected = before.clone();
            expected.closed = case == 0 || case == 8 || case == 11;
            assert_eq!(
                registry.agent(accepted.agent.id).unwrap(),
                expected,
                "original descriptor preserved, case {case}"
            );
            assert_eq!(registry.agent_run(accepted.run.id).unwrap(), run);
            assert_eq!(
                registry
                    .retained_agent_authority_source(current.id)
                    .unwrap(),
                if case == 0 { None } else { authority }
            );
            assert_eq!(
                registry.native_actor_ownership(actor).unwrap().as_ref(),
                Some(&ownership)
            );
            assert!(
                registry.native_actor_retirement(actor).unwrap().is_none(),
                "archival is not retirement proof"
            );
            if case == 8 || case == 11 {
                // Production calls this only after verified helper retirement.
                // Archival itself retained the current source capability.
                registry
                    .retire_agent_process(&HostedSession::Chat(current.clone()), 3)
                    .unwrap();
                assert!(
                    registry
                        .retained_agent_authority_source(current.id)
                        .unwrap()
                        .is_none()
                );
            }
            if case == 7 {
                // Remove only our injected fault after proving full rollback;
                // the normal reopen must still enforce the published layout.
                registry
                    .db
                    .execute_batch("DROP TRIGGER reject_history_archive;")
                    .unwrap();
            }
            drop(registry);
            let registry = Registry::at(&directory.path().join("model.sqlite3"))
                .unwrap_or_else(|error| panic!("reopen case {case}: {error}"));
            assert_eq!(registry.agent(accepted.agent.id).unwrap(), expected);
            assert_eq!(registry.agent_run(accepted.run.id).unwrap(), run);
        }
    }

    #[test]
    fn archived_history_resume_witness_rechecks_only_exact_retired_history() {
        use crate::daemon::holder_registry::{Kind, Process, Record};
        use crate::workspace_model::views::{Pane, Scope};
        use std::os::unix::fs::MetadataExt;
        // Typed durable-model qualification only. Runtime still requires the
        // independently authenticated private VerifiedRetirement and account.
        for pending_only in [false, true] {
            for case in 0..9 {
                let (mut registry, directory, request) = fixture();
                let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
                let emptied = super::super::views::EmptiedView::plant(&mut registry);
                let HostedSession::Chat(mut current) = source() else {
                    unreachable!()
                };
                current.native_continuity =
                    crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
                current.launch.recipe.working_directory = directory.path().into();
                let boot = current.proof.as_ref().unwrap().boot_id.clone();
                let mut historical = current.clone();
                historical.proof.as_mut().unwrap().boot_id = "previous-kernel-boot".into();
                historical.launch.session_id = None;
                registry
                    .bind_agent(accepted.agent.id, None, HostedSession::Chat(historical))
                    .unwrap();
                let started = registry
                    .update_agent_run(
                        accepted.run.id,
                        accepted.run.revision,
                        Update::Started {
                            provider_key: "model-fixture-completed-turn".into(),
                        },
                        2,
                    )
                    .unwrap();
                registry
                    .update_agent_run(
                        accepted.run.id,
                        started.revision,
                        Update::Finished {
                            state: State::Succeeded,
                            result: ResultSummary::default(),
                        },
                        3,
                    )
                    .unwrap();
                let metadata = std::fs::metadata(directory.path()).unwrap();
                let scope = crate::account::scope::LaunchAccountScope {
                    provider: Provider::Claude,
                    canonical_home: directory.path().canonicalize().unwrap(),
                    device: metadata.dev(),
                    inode: metadata.ino(),
                    registered_id: None,
                    purge_ids: vec![],
                };
                let actor = uuid::Uuid::new_v4();
                let owner = Record {
                    version: 4,
                    build: None,
                    kind: Kind::Native,
                    application: crate::instance::APPLICATION_ID.into(),
                    boot: boot.clone(),
                    terminal: current.id,
                    holder: Process { pid: 42, start: 1 },
                    root: Process { pid: 43, start: 2 },
                };
                let mut pending = current.clone();
                if pending_only {
                    pending.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
                }
                registry
                    .register_pending_native_actor_ownership(actor, &owner, &pending, Ok(&scope))
                    .unwrap();
                registry
                    .fresh_agent_authority(&HostedSession::Chat(pending.clone()))
                    .unwrap();
                let ownership = registry.native_actor_ownership(actor).unwrap().unwrap();
                assert!(
                    registry
                        .archive_previous_boot_execution(
                            &ownership,
                            &boot,
                            &[current.clone(), pending.clone()],
                            &current
                        )
                        .unwrap()
                );
                registry
                    .commit_native_actor_retirement(
                        actor,
                        &owner,
                        &current,
                        Ok(&scope),
                        current.launch.session_id.as_deref(),
                    )
                    .unwrap();
                let retirement = registry.native_actor_retirement(actor).unwrap().unwrap();
                assert!(
                    registry
                        .archived_history(&current, &ownership, &retirement, &boot)
                        .unwrap()
                        .is_none(),
                    "current authority must retire separately"
                );
                registry
                    .retire_agent_process(&HostedSession::Chat(current.clone()), 4)
                    .unwrap();
                // The lookup searches occupied views only for the history's pane.
                let witness = emptied.unreadable_during(&mut registry, |registry| {
                    registry
                        .archived_history(&current, &ownership, &retirement, &boot)
                        .unwrap()
                        .unwrap()
                });
                assert!(witness.matches(&current, &ownership, &retirement));
                match case {
                    0 => {}
                    1 => {
                        registry
                            .fresh_agent_authority(&HostedSession::Chat(current.clone()))
                            .unwrap();
                    }
                    2 => {
                        let mut agent = registry.agent(accepted.agent.id).unwrap();
                        agent.closed = false;
                        registry
                            .db
                            .execute(
                                "UPDATE agents SET closed=0,record=?1 WHERE id=?2",
                                params![encode(&agent).unwrap(), agent.id.to_string()],
                            )
                            .unwrap();
                    }
                    3 => {
                        let mut run = registry.agent_run(accepted.run.id).unwrap();
                        run.state = State::Running;
                        registry
                            .db
                            .execute(
                                "UPDATE agent_runs SET state='running',record=?1 WHERE id=?2",
                                params![encode(&run).unwrap(), run.id.to_string()],
                            )
                            .unwrap();
                    }
                    4 => {
                        registry
                            .apply(&ModelEdit::SeedView {
                                scope: Scope::Channel(accepted.agent.channel().unwrap()),
                                panes: vec![Pane {
                                    id: crate::model::CardId::new(),
                                    title: "Restored history".into(),
                                    user_title: None,
                                    agent_title: None,
                                    pending_terminal_start: false,
                                    width_fraction: 0.5,
                                    kind: crate::model::CardKind::Chat(current.clone()),
                                    scope: None,
                                }],
                                closed: vec![],
                            })
                            .unwrap();
                    }
                    5 => {
                        registry
                            .db
                            .execute(
                                "DELETE FROM native_actor_retirements WHERE actor=?1",
                                [actor.to_string()],
                            )
                            .unwrap();
                    }
                    6 => {
                        registry
                            .db
                            .execute("UPDATE metadata SET sequence=sequence+1", [])
                            .unwrap();
                    }
                    7 | 8 => {
                        let mut other = owner.clone();
                        other.holder.start += 1;
                        let mut other_source = pending.clone();
                        if case == 8 {
                            other.terminal = crate::model::TerminalId::new();
                            other_source.id = other.terminal;
                        }
                        registry
                            .register_pending_native_actor_ownership(
                                uuid::Uuid::new_v4(),
                                &other,
                                &other_source,
                                Ok(&scope),
                            )
                            .unwrap();
                    }
                    _ => unreachable!(),
                }
                assert_eq!(
                    registry.recheck_archived_history(&witness).is_ok(),
                    case == 0 || case == 6,
                    "pending_only={pending_only} case={case}"
                );
            }
        }
    }

    #[test]
    fn startup_preserves_only_exact_helper_proven_run_and_session_pairs() {
        for mismatch in 0..6 {
            let (mut registry, _directory, request) = fixture();
            let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
            // A claimed run may have reached its provider; only an unclaimed
            // one is proved unsent, and waits instead.
            assert!(registry.claim_agent_dispatch(&accepted, 1).unwrap());
            let mut source = source();
            let HostedSession::Chat(chat) = &mut source else {
                unreachable!()
            };
            chat.native_continuity =
                crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
            assert!(chat.has_valid_native_continuity());
            registry
                .bind_agent(accepted.agent.id, None, source.clone())
                .unwrap();
            let mut retained = source.clone();
            let HostedSession::Chat(chat) = &mut retained else {
                unreachable!()
            };
            let mut run = accepted.run.id;
            match mismatch {
                0 => {}
                1 => run = RunId::new(),
                2 => {
                    chat.proof.as_mut().unwrap().host_incarnation =
                        crate::model::HostIncarnation::new("stale")
                }
                3 => {
                    chat.launch
                        .recipe
                        .environment
                        .insert("CLAUDE_CONFIG_DIR".into(), "/other-account".into());
                }
                4 => chat.native_continuity = Default::default(),
                5 => chat.launch.session_id = Some(uuid::Uuid::new_v4().to_string()),
                _ => unreachable!(),
            }
            registry
                .interrupt_unproven_agent_runs_except(
                    2,
                    &Retained {
                        runs: vec![(run, retained.clone())],
                        actors: vec![retained],
                    },
                )
                .unwrap();
            assert_eq!(
                registry.agent_run(accepted.run.id).unwrap().state,
                if mismatch == 0 {
                    State::Accepted
                } else {
                    State::Interrupted
                },
                "retained mismatch case {mismatch}"
            );
            if mismatch == 0 {
                registry.interrupt_unproven_agent_runs(3).unwrap();
                assert_eq!(
                    registry.agent_run(accepted.run.id).unwrap().state,
                    State::Interrupted
                );
            }
        }
    }

    #[test]
    fn legacy_open_presentation_close_preflight_is_read_only_and_repeats_commit_predicate() {
        let (mut registry, _directory, accepted, pane) = console_pane_fixture();
        let scope =
            crate::workspace_model::views::Scope::Channel(accepted.agent.channel().unwrap());
        registry
            .apply(&ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![ended_console(&pane)],
                closed: vec![],
            })
            .unwrap();
        let agent = registry.agent(accepted.agent.id).unwrap();
        assert!(!agent.closed);
        let before = registry.model().unwrap();
        let run = registry.agent_run(accepted.run.id).unwrap();
        assert!(
            registry
                .preflight_agent_close(&Origin::User, agent.id)
                .unwrap_err()
                .contains("historical generation proof")
        );
        assert!(
            registry
                .preflight_agent_retirement(agent.session.as_ref().unwrap())
                .unwrap_err()
                .contains("historical generation proof")
        );
        assert_eq!(registry.model().unwrap(), before);
        assert_eq!(registry.agent_run(accepted.run.id).unwrap(), run);
        assert_eq!(registry.agent(agent.id).unwrap(), agent);
        registry
            .apply(&ModelEdit::ChangeView {
                scope: scope.clone(),
                expected_revision: registry.view_revision(&scope).unwrap(),
                operation: uuid::Uuid::new_v4(),
                change: crate::workspace_model::views::Change::Remove { id: pane.id },
            })
            .unwrap();
        assert_eq!(
            registry
                .preflight_agent_close(&Origin::User, agent.id)
                .unwrap(),
            agent
        );
        registry
            .preflight_agent_retirement(agent.session.as_ref().unwrap())
            .unwrap();
    }

    fn closed_pane_fixture() -> (
        Registry,
        tempfile::TempDir,
        Accepted,
        crate::workspace_model::views::Pane,
    ) {
        let (mut registry, directory, request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let session = source();
        registry
            .bind_agent(accepted.agent.id, None, session.clone())
            .unwrap();
        let started = registry
            .update_agent_run(
                accepted.run.id,
                accepted.run.revision,
                Update::Started {
                    provider_key: "confirmed".into(),
                },
                2,
            )
            .unwrap();
        registry
            .update_agent_run(
                accepted.run.id,
                started.revision,
                Update::Finished {
                    state: State::Succeeded,
                    result: ResultSummary {
                        text: "Preserved review report".into(),
                        ..Default::default()
                    },
                },
                3,
            )
            .unwrap();
        let HostedSession::Chat(session) = session else {
            unreachable!()
        };
        let pane = crate::workspace_model::views::Pane {
            id: crate::model::CardId::from_uuid(accepted.agent.id.as_uuid()),
            title: "Review".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            kind: crate::model::CardKind::Chat(session),
            scope: None,
        };
        (registry, directory, accepted, pane)
    }

    fn console_pane_fixture() -> (
        Registry,
        tempfile::TempDir,
        Accepted,
        crate::workspace_model::views::Pane,
    ) {
        use crate::model::{TerminalContinuity, TerminalSession};
        let (mut registry, directory, accepted, mut pane) = closed_pane_fixture();
        let retained = registry.agent(accepted.agent.id).unwrap().session.unwrap();
        let HostedSession::Chat(chat) = &retained else {
            unreachable!()
        };
        let proof = chat.proof.clone().unwrap();
        let console = TerminalSession {
            id: chat.id,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: chat.launch.recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::Live {
                host_session_id: proof.host_session_id,
                boot_id: proof.boot_id,
                host_incarnation: proof.host_incarnation,
            },
        };
        registry
            .bind_agent_console(accepted.agent.id, &retained, console.clone())
            .unwrap();
        pane.kind = crate::model::CardKind::Terminal(console);
        (registry, directory, accepted, pane)
    }
    fn publish_console(
        registry: &mut Registry,
        scope: &crate::workspace_model::views::Scope,
        before: &crate::workspace_model::views::Pane,
        pane: &crate::workspace_model::views::Pane,
    ) -> Result<super::super::Applied, String> {
        registry.apply(&ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: registry.view_revision(scope)?,
            operation: uuid::Uuid::new_v4(),
            change: crate::workspace_model::views::Change::Update {
                before: before.clone(),
                pane: pane.clone(),
            },
        })
    }
    fn ended_console(
        pane: &crate::workspace_model::views::Pane,
    ) -> crate::workspace_model::views::Pane {
        let mut ended = pane.clone();
        let crate::model::CardKind::Terminal(session) = &mut ended.kind else {
            unreachable!()
        };
        session.continuity = crate::model::TerminalContinuity::RelaunchAvailable {
            recipe: session.launch.clone(),
            last_exit: Some(crate::model::TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 4,
            }),
        };
        ended
    }

    /// A message to `agent`, bound to `source`, and the run it becomes.
    fn message_run(
        registry: &mut Registry,
        agent: &Agent,
        source: &HostedSession,
        now: u64,
    ) -> (crate::agent_execution::mailbox::Message, Accepted) {
        use crate::agent_execution::mailbox::{Message, Party, State as Mail};
        let lineage = crate::agent_execution::Lineage(source.id());
        let message = Message {
            id: crate::model::MessageId::new(),
            from: Party::user(),
            to: Party {
                lineage: Some(lineage),
                session: Some(source.id()),
                title: None,
                device: None,
            },
            reply_to: None,
            body: "Check the tests too".into(),
            wait_until_ms: None,
            state: Mail::Pending,
            created_ms: now,
        };
        registry.post_message(&message).unwrap();
        let handoff = hand_message(registry, agent, source, &message, now);
        let MessageHandoff::Accepted(accepted) = handoff else {
            panic!("the pending message becomes a run: {handoff:?}");
        };
        (message, *accepted)
    }

    /// A pending message to `agent`, bound to `source`, as `message_run`
    /// leaves it, without handing it over.
    fn pending_message(
        registry: &mut Registry,
        source: &HostedSession,
        body: &str,
        now: u64,
    ) -> crate::agent_execution::mailbox::Message {
        use crate::agent_execution::mailbox::{Message, Party, State as Mail};
        let message = Message {
            id: crate::model::MessageId::new(),
            from: Party::user(),
            to: Party {
                lineage: Some(crate::agent_execution::Lineage(source.id())),
                session: Some(source.id()),
                title: None,
                device: None,
            },
            reply_to: None,
            body: body.into(),
            wait_until_ms: None,
            state: Mail::Pending,
            created_ms: now,
        };
        registry.post_message(&message).unwrap();
        message
    }

    /// Hands `message` to `agent` as the courier does.
    fn hand_message(
        registry: &mut Registry,
        agent: &Agent,
        source: &HostedSession,
        message: &crate::agent_execution::mailbox::Message,
        now: u64,
    ) -> MessageHandoff {
        let request = Submit {
            name: None,
            destination: Destination::Existing(agent.id),
            prompt: message.body.clone(),
            idempotency_key: format!("{}{}", super::super::MESSAGE_RUN_KEY, message.id),
        };
        registry
            .hand_message_to_agent(message.id, source.id(), &agent.origin, &request, now)
            .unwrap()
    }

    /// An agent bound to a provider, whose first run is in a turn.
    fn agent_in_a_turn(registry: &mut Registry, request: &Submit) -> (Accepted, HostedSession) {
        let accepted = registry.submit_agent(&Origin::User, request, 1).unwrap();
        let source = source();
        registry
            .bind_agent(accepted.agent.id, None, source.clone())
            .unwrap();
        registry.register_agent_authority(&source).unwrap();
        registry
            .update_agent_run(
                accepted.run.id,
                accepted.run.revision,
                Update::Started {
                    provider_key: "turn".into(),
                },
                2,
            )
            .unwrap();
        (accepted, source)
    }

    fn follow_up(agent: AgentId, key: &str) -> Submit {
        Submit {
            name: None,
            destination: Destination::Existing(agent),
            prompt: format!("Follow up {key}"),
            idempotency_key: key.into(),
        }
    }

    #[test]
    fn messages_and_follow_ups_become_runs_in_the_order_they_were_accepted() {
        use crate::agent_execution::mailbox::State as Mail;
        let (mut registry, _directory, request) = fixture();
        let (first, source) = agent_in_a_turn(&mut registry, &request);
        let agent = &first.agent;
        // Two messages wait to be handed over, as when the courier has not
        // reached them yet.
        let earlier = pending_message(&mut registry, &source, "First", 3);
        let later = pending_message(&mut registry, &source, "Second", 3);

        // The later message waits behind the earlier one.
        assert!(matches!(
            hand_message(&mut registry, agent, &source, &later, 4),
            MessageHandoff::Behind
        ));
        assert_eq!(message_state(&registry, &later), Mail::Pending);
        // So does a client's follow-up accepted after both, unaccepted.
        let before = registry.model().unwrap();
        assert_eq!(
            registry
                .submit_agent(&Origin::User, &follow_up(agent.id, "after"), 4)
                .unwrap_err()
                .to_string(),
            EARLIER_MESSAGES
        );
        assert_eq!(registry.model().unwrap(), before);

        let MessageHandoff::Accepted(m1) = hand_message(&mut registry, agent, &source, &earlier, 5)
        else {
            panic!("the earlier message goes first");
        };
        let MessageHandoff::Accepted(m2) = hand_message(&mut registry, agent, &source, &later, 6)
        else {
            panic!("then the later one");
        };
        let prompt = registry
            .submit_agent(&Origin::User, &follow_up(agent.id, "after"), 7)
            .unwrap();
        let order: Vec<_> = registry
            .unfinished_agent_runs(agent.id)
            .unwrap()
            .into_iter()
            .map(|run| run.id)
            .collect();
        // Each starts only once every run accepted before it has ended.
        assert_eq!(order, [first.run.id, m1.run.id, m2.run.id, prompt.run.id]);
    }

    #[test]
    fn a_follow_up_waits_only_for_messages_its_agent_takes_as_runs() {
        let (mut registry, _directory, mut request) = fixture();
        let (first, source) = agent_in_a_turn(&mut registry, &request);
        // A second open agent in the same lineage: a message to it names no
        // one agent, so it arrives as a message, never as a run.
        request.idempotency_key = "second".into();
        let second = registry.submit_agent(&Origin::User, &request, 2).unwrap();
        let other = self::source();
        registry
            .bind_agent(second.agent.id, None, other.clone())
            .unwrap();
        registry
            .db
            .execute(
                "INSERT INTO session_lineages(session_id, lineage) VALUES (?1, ?2)",
                params![other.id().to_string(), source.id().to_string()],
            )
            .unwrap();
        let agent = registry.agent(first.agent.id).unwrap();
        assert!(!registry.takes_messages_as_runs(&agent).unwrap());
        pending_message(&mut registry, &source, "For the lineage", 3);

        let queued = registry
            .submit_agent(&Origin::User, &follow_up(agent.id, "not-held"), 4)
            .unwrap();
        assert!(registry.agent_run_is_queued(queued.run.id).unwrap());

        // Once the lineage has only that agent, the message is its run to
        // take, and a follow-up waits for it.
        registry
            .db
            .execute(
                "UPDATE agents SET closed = 1 WHERE id = ?1",
                [second.agent.id.to_string()],
            )
            .unwrap();
        assert!(registry.takes_messages_as_runs(&agent).unwrap());
        assert_eq!(
            registry
                .submit_agent(&Origin::User, &follow_up(agent.id, "held"), 5)
                .unwrap_err()
                .to_string(),
            EARLIER_MESSAGES
        );
    }

    #[test]
    fn a_withdrawn_message_run_gives_its_message_back() {
        use crate::agent_execution::mailbox::State as Mail;
        let (mut registry, _directory, request) = fixture();
        let (first, source) = agent_in_a_turn(&mut registry, &request);
        let (message, queued) = message_run(&mut registry, &first.agent, &source, 3);
        assert_eq!(message_state(&registry, &message), Mail::Delivered);
        // As an interrupt withdraws the prompts waiting behind the run.
        registry
            .update_agent_run(
                queued.run.id,
                queued.run.revision,
                Update::Finished {
                    state: State::Cancelled,
                    result: Default::default(),
                },
                4,
            )
            .unwrap();
        assert_eq!(
            message_state(&registry, &message),
            Mail::Pending,
            "the message was never sent, so it still arrives"
        );
    }

    /// A daemon that frames messages in other words than the one that made
    /// a message's run still finds that run, rather than refusing the key.
    #[test]
    fn a_message_run_is_found_by_its_message_whatever_its_prompt_says() {
        let (mut registry, _directory, request) = fixture();
        let (first, source) = agent_in_a_turn(&mut registry, &request);
        let (message, queued) = message_run(&mut registry, &first.agent, &source, 3);
        let reworded = Submit {
            name: None,
            destination: Destination::Existing(first.agent.id),
            prompt: format!("{} (framed differently)", message.body),
            idempotency_key: format!("{}{}", super::super::MESSAGE_RUN_KEY, message.id),
        };
        let found = registry
            .previous_agent_acceptance(&first.agent.origin, &reworded)
            .unwrap()
            .expect("the message's run");
        assert_eq!(found.run.id, queued.run.id);
        // Only the prompt: another destination is other work.
        let elsewhere = Submit {
            destination: Destination::Existing(AgentId::new()),
            ..reworded
        };
        assert!(
            registry
                .previous_agent_acceptance(&first.agent.origin, &elsewhere)
                .is_err()
        );
        // Any other key still requires the same request.
        let changed = Submit {
            prompt: "Something else".into(),
            ..request.clone()
        };
        assert!(
            registry
                .previous_agent_acceptance(&Origin::User, &changed)
                .is_err()
        );
    }

    /// A session's follow-up is kept under its session, but the caller's
    /// key alone still names it: a retry from another session of the same
    /// lineage, or of one an older daemon kept as it came, finds that run.
    #[test]
    fn a_follow_up_is_found_by_its_callers_key_from_any_session() {
        use crate::agent_execution::owner_run_key;
        let (mut registry, _directory, request) = fixture();
        let (first, _) = agent_in_a_turn(&mut registry, &request);
        let origin = &first.agent.origin;
        let (sent, relaunched) = (TerminalId::new(), TerminalId::new());
        let follow_up = |key: String| Submit {
            name: None,
            destination: Destination::Existing(first.agent.id),
            prompt: "Build on the review".into(),
            idempotency_key: key,
        };
        let long = "k".repeat(240);
        for (kept, key) in [
            (owner_run_key(sent, "follow-up"), "follow-up"),
            // As a daemon from before runs kept their session accepted it.
            ("older".to_owned(), "older"),
            (owner_run_key(sent, &long), long.as_str()),
            (long.replace('k', "o"), &*long.replace('k', "o")),
        ] {
            let accepted = registry.submit_agent(origin, &follow_up(kept), 3).unwrap();
            assert!(accepted.created);
            let retried = follow_up(owner_run_key(relaunched, key));
            let found = registry
                .previous_agent_acceptance(origin, &retried)
                .unwrap()
                .unwrap_or_else(|| panic!("the run of {key}"));
            assert_eq!(found.run.id, accepted.run.id);
            let again = registry.submit_agent(origin, &retried, 4).unwrap();
            assert_eq!((again.run.id, again.created), (accepted.run.id, false));
        }
        // Only the caller's key: another key is another request, and the
        // same key with other words is refused as before.
        assert!(
            registry
                .previous_agent_acceptance(origin, &follow_up(owner_run_key(relaunched, "up")))
                .unwrap()
                .is_none()
        );
        let mut reworded = follow_up(owner_run_key(relaunched, "follow-up"));
        reworded.prompt = "Something else".into();
        assert!(
            registry
                .previous_agent_acceptance(origin, &reworded)
                .is_err()
        );
        // Nor across lineages.
        assert!(
            registry
                .previous_agent_acceptance(
                    &Origin::Child {
                        parent: crate::agent_execution::Lineage(relaunched)
                    },
                    &follow_up(owner_run_key(relaunched, "follow-up"))
                )
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_message_waits_for_a_free_agent_slot_then_becomes_a_run() {
        use crate::agent_execution::mailbox::State as Mail;
        let (mut registry, _directory, mut request) = fixture();
        let (accepted, source) = agent_in_a_turn(&mut registry, &request);
        let run = registry.agent_run(accepted.run.id).unwrap();
        registry
            .update_agent_run(
                run.id,
                run.revision,
                Update::Finished {
                    state: State::Succeeded,
                    result: Default::default(),
                },
                2,
            )
            .unwrap();
        // Other agents of the same owner take every slot.
        let mut others = Vec::new();
        for index in 0..concurrency::DEFAULT_PER_CALLER {
            request.idempotency_key = format!("other-{index}");
            others.push(registry.submit_agent(&Origin::User, &request, 3).unwrap());
        }

        let message = pending_message(&mut registry, &source, "When you can", 4);
        let before = registry.model().unwrap();
        assert!(matches!(
            hand_message(&mut registry, &accepted.agent, &source, &message, 5),
            MessageHandoff::NoSlot
        ));
        assert_eq!(message_state(&registry, &message), Mail::Pending);
        assert_eq!(registry.model().unwrap(), before, "nothing was accepted");

        let other = &others[0];
        registry
            .update_agent_run(
                other.run.id,
                other.run.revision,
                Update::Finished {
                    state: State::Cancelled,
                    result: Default::default(),
                },
                6,
            )
            .unwrap();
        let MessageHandoff::Accepted(run) =
            hand_message(&mut registry, &accepted.agent, &source, &message, 7)
        else {
            panic!("a freed slot takes the message");
        };
        assert_eq!(run.agent.id, accepted.agent.id);
        assert_eq!(message_state(&registry, &message), Mail::Delivered);
    }

    #[test]
    fn an_agent_holds_at_most_max_queued_prompts_behind_its_run() {
        use crate::agent_execution::mailbox::State as Mail;
        let (mut registry, _directory, request) = fixture();
        let (first, source) = agent_in_a_turn(&mut registry, &request);
        for index in 0..MAX_QUEUED {
            let queued = registry
                .submit_agent(
                    &Origin::User,
                    &follow_up(first.agent.id, &format!("q{index}")),
                    3,
                )
                .unwrap();
            assert!(registry.agent_run_is_queued(queued.run.id).unwrap());
        }
        let before = registry.model().unwrap();
        let refusal = registry
            .submit_agent(&Origin::User, &follow_up(first.agent.id, "one-too-many"), 4)
            .unwrap_err();
        assert!(refusal.to_string().starts_with(QUEUE_FULL), "{refusal}");
        assert!(
            refusal.to_string().contains(&MAX_QUEUED.to_string()),
            "{refusal}"
        );
        assert_eq!(registry.model().unwrap(), before);

        // A message waits for room rather than being refused.
        let message = pending_message(&mut registry, &source, "Later", 5);
        assert!(matches!(
            hand_message(&mut registry, &first.agent, &source, &message, 6),
            MessageHandoff::QueueFull
        ));
        assert_eq!(message_state(&registry, &message), Mail::Pending);
    }

    fn message_state(
        registry: &Registry,
        message: &crate::agent_execution::mailbox::Message,
    ) -> crate::agent_execution::mailbox::State {
        registry.message(message.id).unwrap().unwrap().state
    }

    #[test]
    fn a_message_run_that_ends_unsent_gives_its_message_back() {
        use crate::agent_execution::mailbox::State as Mail;
        for (end, cut_short) in [
            (ProcessEnd::Stopped, true),
            (ProcessEnd::Stopped, false),
            (ProcessEnd::Closed, true),
        ] {
            let (mut registry, _directory, request) = fixture();
            let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
            let source = source();
            registry
                .bind_agent(accepted.agent.id, None, source.clone())
                .unwrap();
            registry.register_agent_authority(&source).unwrap();
            let first = registry
                .update_agent_run(
                    accepted.run.id,
                    accepted.run.revision,
                    Update::Started {
                        provider_key: "turn".into(),
                    },
                    2,
                )
                .unwrap();
            if !cut_short {
                registry
                    .update_agent_run(
                        first.id,
                        first.revision,
                        Update::Finished {
                            state: State::Succeeded,
                            result: Default::default(),
                        },
                        3,
                    )
                    .unwrap();
            }
            // Behind a running turn the message waits as an unsent run; with
            // none ahead, nothing has claimed it yet either.
            let (message, queued) = message_run(&mut registry, &accepted.agent, &source, 4);
            assert!(registry.agent_run_is_queued(queued.run.id).unwrap());
            assert_eq!(message_state(&registry, &message), Mail::Delivered);

            assert!(registry.end_agent_process(&source, 5, end, None).unwrap());
            let run = registry.agent_run(queued.run.id).unwrap();
            if end == ProcessEnd::Stopped && !cut_short {
                // Nothing was cut short, so it waits for the resumed process.
                assert_eq!(run.state, State::Accepted);
                assert_eq!(message_state(&registry, &message), Mail::Delivered);
                continue;
            }
            assert_eq!(run.state, State::Cancelled, "{end:?}");
            if end == ProcessEnd::Stopped {
                assert_eq!(
                    run.result.diagnostic.as_deref(),
                    Some(STOPPED_BEHIND_MESSAGE)
                );
            }
            assert_eq!(
                message_state(&registry, &message),
                Mail::Pending,
                "{end:?}: a message whose run never reached the provider waits again"
            );
        }
    }

    #[test]
    fn a_message_run_the_provider_started_keeps_its_message_given() {
        use crate::agent_execution::mailbox::State as Mail;
        let (mut registry, _directory, request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let source = source();
        registry
            .bind_agent(accepted.agent.id, None, source.clone())
            .unwrap();
        let first = registry
            .update_agent_run(
                accepted.run.id,
                accepted.run.revision,
                Update::Started {
                    provider_key: "turn".into(),
                },
                2,
            )
            .unwrap();
        registry
            .update_agent_run(
                first.id,
                first.revision,
                Update::Finished {
                    state: State::Succeeded,
                    result: Default::default(),
                },
                3,
            )
            .unwrap();
        let (message, run) = message_run(&mut registry, &accepted.agent, &source, 4);
        let started = registry
            .update_agent_run(
                run.run.id,
                run.run.revision,
                Update::Started {
                    provider_key: "message-turn".into(),
                },
                5,
            )
            .unwrap();
        registry
            .update_agent_run(
                started.id,
                started.revision,
                Update::Finished {
                    state: State::Failed,
                    result: Default::default(),
                },
                6,
            )
            .unwrap();
        assert_eq!(
            message_state(&registry, &message),
            Mail::Delivered,
            "the provider had the prompt, so giving the message again would repeat it"
        );

        // A run that fails before its provider starts it gives the message
        // back, as a failed reopening does.
        let (message, run) = message_run(&mut registry, &accepted.agent, &source, 7);
        registry
            .update_agent_run(
                run.run.id,
                run.run.revision,
                Update::Finished {
                    state: State::Failed,
                    result: Default::default(),
                },
                8,
            )
            .unwrap();
        assert_eq!(message_state(&registry, &message), Mail::Pending);
    }

    #[test]
    fn a_claimed_message_run_ended_by_a_stop_or_close_keeps_its_message_given() {
        use crate::agent_execution::mailbox::State as Mail;
        for end in [ProcessEnd::Stopped, ProcessEnd::Closed] {
            for close in [false, true] {
                if close && end == ProcessEnd::Stopped {
                    continue;
                }
                let (mut registry, _directory, request) = fixture();
                let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
                let source = source();
                registry
                    .bind_agent(accepted.agent.id, None, source.clone())
                    .unwrap();
                registry.register_agent_authority(&source).unwrap();
                let first = registry
                    .update_agent_run(
                        accepted.run.id,
                        accepted.run.revision,
                        Update::Started {
                            provider_key: "turn".into(),
                        },
                        2,
                    )
                    .unwrap();
                registry
                    .update_agent_run(
                        first.id,
                        first.revision,
                        Update::Finished {
                            state: State::Succeeded,
                            result: Default::default(),
                        },
                        3,
                    )
                    .unwrap();
                // Its dispatcher claimed it and wrote the prompt; the
                // provider has not acknowledged the turn yet.
                let (message, run) = message_run(&mut registry, &accepted.agent, &source, 4);
                assert!(registry.claim_agent_dispatch(&run, 5).unwrap());
                assert!(!registry.agent_run_is_queued(run.run.id).unwrap());

                if close {
                    let current = registry.agent_run(run.run.id).unwrap();
                    registry.cancel_agent_run_at_close(&current, 6).unwrap();
                } else {
                    assert!(registry.end_agent_process(&source, 6, end, None).unwrap());
                }
                assert_eq!(
                    registry.agent_run(run.run.id).unwrap().state,
                    State::Cancelled
                );
                assert_eq!(
                    message_state(&registry, &message),
                    Mail::Delivered,
                    "{end:?} close={close}: the provider may have the prompt, so giving the message again could repeat it"
                );
            }
        }
    }

    /// A daemon stop ends the exact provider's authority and turn but keeps
    /// the agent, its pane and its channel, so the conversation resumes in
    /// place; an explicit Close of the same state still retires all three.
    #[test]
    fn daemon_stop_keeps_the_agent_pane_and_channel_that_close_retires() {
        use crate::workspace_model::views::Scope;
        for end in [ProcessEnd::Stopped, ProcessEnd::Closed] {
            let (mut registry, directory, request) = fixture();
            let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
            let source = source();
            registry
                .bind_agent(accepted.agent.id, None, source.clone())
                .unwrap();
            registry.register_agent_authority(&source).unwrap();
            let started = registry
                .update_agent_run(
                    accepted.run.id,
                    accepted.run.revision,
                    Update::Started {
                        provider_key: "turn".into(),
                    },
                    2,
                )
                .unwrap();
            assert_eq!(started.state, State::Running);
            let HostedSession::Chat(chat) = &source else {
                unreachable!()
            };
            let channel = accepted.agent.channel().unwrap();
            let scope = Scope::Channel(channel);
            let pane = crate::workspace_model::views::Pane {
                id: crate::model::CardId::from_uuid(accepted.agent.id.as_uuid()),
                title: "Mid-turn agent".into(),
                user_title: None,
                agent_title: None,
                pending_terminal_start: false,
                width_fraction: 0.5,
                kind: crate::model::CardKind::Chat(chat.clone()),
                scope: None,
            };
            registry
                .apply(&ModelEdit::SeedView {
                    scope: scope.clone(),
                    panes: vec![pane.clone()],
                    closed: vec![],
                })
                .unwrap();

            assert!(registry.end_agent_process(&source, 5, end, None).unwrap());

            let agent = registry.agent(accepted.agent.id).unwrap();
            let view = super::super::views::read(&registry.db, &scope).unwrap();
            let run = registry.agent_run(accepted.run.id).unwrap();
            // Either way the old descriptor can never act again, and the
            // interrupted prompt is finished rather than left for a resend.
            assert!(registry.retained_agent_authority(chat.id).is_err());
            assert_eq!(run.state, State::Cancelled);
            if end == ProcessEnd::Closed {
                assert!(agent.closed);
                assert!(view.panes.is_empty());
                assert!(view.retired.contains(&pane.id));
                continue;
            }
            assert!(!agent.closed, "a daemon stop must not close the agent");
            assert_eq!(agent.session.as_ref(), Some(&source));
            assert_eq!(view.panes, vec![pane.clone()], "the pane stays in place");
            assert!(view.retired.is_empty());
            assert!(registry.model().unwrap().channel(channel).is_some());
            assert!(
                run.result.diagnostic.as_deref().is_some_and(
                    |text| text.contains("process stopped before this prompt finished")
                ),
                "{run:?}"
            );

            // Startup repeats the stop for every same-boot retirement receipt
            // and interrupts unproven runs; neither may close or re-announce.
            drop(registry);
            let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
            let sequence = registry.execution_sequence().unwrap();
            assert!(!registry.stop_agent_process(&source, 6).unwrap());
            registry.interrupt_unproven_agent_runs(7).unwrap();
            assert_eq!(registry.execution_sequence().unwrap(), sequence);
            assert!(!registry.agent(accepted.agent.id).unwrap().closed);
            assert_eq!(
                super::super::views::read(&registry.db, &scope)
                    .unwrap()
                    .panes,
                vec![pane.clone()]
            );
            assert_eq!(registry.agent_run(accepted.run.id).unwrap(), run);
            // The stop recorded that the process ended: closing needs no
            // teardown proof from it.
            assert!(registry.agent_process_ended(accepted.agent.id).unwrap());
            // Lookups by session still find it, so its card can close it.
            assert_eq!(
                registry.agent_for_session(chat.id).unwrap().map(|a| a.id),
                Some(accepted.agent.id)
            );
            assert_eq!(
                registry.active_agent_directories().unwrap(),
                vec![directory.path().to_owned()],
                "its directory stays protected for the resume"
            );
            assert!(registry.cleanup_execution_is_quiescent().unwrap());
            // Moving the stopped card keeps the stop record.
            let moved = other_channel(&mut registry, directory.path());
            registry
                .apply(&ModelEdit::ChangeView {
                    scope: scope.clone(),
                    expected_revision: registry.view_revision(&scope).unwrap(),
                    operation: uuid::Uuid::new_v4(),
                    change: crate::workspace_model::views::Change::Transfer {
                        id: pane.id,
                        destination: moved.clone(),
                        before: None,
                    },
                })
                .unwrap();
            assert_eq!(registry.agent(accepted.agent.id).unwrap().placement, moved);
            assert!(registry.agent_process_ended(accepted.agent.id).unwrap());
            let scope = moved;

            // The resumed conversation's process takes over the same agent
            // and pane, now that the stop proved its predecessor ended.
            let mut successor = chat.clone();
            successor.id = crate::model::TerminalId::new();
            if let Some(proof) = &mut successor.proof {
                proof.host_incarnation = crate::model::HostIncarnation::new("new");
            }
            let mut other = registry;
            assert!(other.adopt_successor(chat, &successor).unwrap());
            let agent = other.agent(accepted.agent.id).unwrap();
            assert_eq!(agent.session, Some(HostedSession::Chat(successor.clone())));
            assert_eq!(
                other.agent_for_session(successor.id).unwrap().map(|a| a.id),
                Some(accepted.agent.id)
            );
            assert!(other.agent_for_session(chat.id).unwrap().is_none());
            assert!(!other.agent_process_ended(accepted.agent.id).unwrap());
            let view = super::super::views::read(&other.db, &scope).unwrap();
            assert_eq!(view.panes.len(), 1);
            assert_eq!(view.panes[0].id, pane.id);
            assert_eq!(
                view.panes[0].kind,
                crate::model::CardKind::Chat(successor.clone())
            );
            assert!(
                !other.adopt_successor(chat, &successor).unwrap(),
                "a second adoption finds no agent on the predecessor"
            );
            // The adopted agent takes new work.
            let follow_up = Submit {
                destination: Destination::Existing(accepted.agent.id),
                idempotency_key: "after-restart".into(),
                ..request.clone()
            };
            other.submit_agent(&Origin::User, &follow_up, 8).unwrap();
        }
    }

    #[test]
    fn a_successor_cannot_adopt_a_predecessor_that_still_holds_authority() {
        let (mut registry, _directory, request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let source = source();
        registry
            .bind_agent(accepted.agent.id, None, source.clone())
            .unwrap();
        registry.register_agent_authority(&source).unwrap();
        let HostedSession::Chat(chat) = &source else {
            unreachable!()
        };
        let mut successor = chat.clone();
        successor.id = crate::model::TerminalId::new();
        assert!(
            registry
                .adopt_successor(chat, &successor)
                .unwrap_err()
                .contains("may still be running")
        );
        let mut provider = successor.clone();
        provider.launch.provider = Provider::Codex;
        assert!(registry.adopt_successor(chat, &provider).is_err());
        assert!(registry.adopt_successor(chat, chat).is_err());
        // A run left unsettled (no stop recorded it) also refuses.
        registry.stop_agent_process(&source, 2).unwrap();
        let follow_up = Submit {
            destination: Destination::Existing(accepted.agent.id),
            idempotency_key: "unsettled".into(),
            ..request
        };
        let follow_up = registry.submit_agent(&Origin::User, &follow_up, 3).unwrap();
        // Claimed, so it may have been sent to the stopped process.
        assert!(registry.claim_agent_dispatch(&follow_up, 3).unwrap());
        assert!(
            registry
                .adopt_successor(chat, &successor)
                .unwrap_err()
                .contains("unsettled work")
        );
        assert_eq!(
            registry.agent(accepted.agent.id).unwrap().session,
            Some(source.clone())
        );
        // Closing the stopped process's card still retires the agent, though
        // its row no longer names the process.
        assert!(registry.retire_agent_process(&source, 4).unwrap());
        assert!(registry.agent(accepted.agent.id).unwrap().closed);
        assert!(!registry.agent_process_ended(accepted.agent.id).unwrap());
    }

    /// The stop marker lives only in the stored JSON. A build without it, and
    /// the IPC `Agent`, must read such a record unchanged.
    #[test]
    fn a_stop_marker_is_invisible_to_the_agent_shape_older_builds_decode() {
        let (mut registry, _directory, request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let stopped = source();
        registry
            .bind_agent(accepted.agent.id, None, stopped.clone())
            .unwrap();
        registry.stop_agent_process(&stopped, 2).unwrap();
        let record: String = registry
            .db
            .query_row(
                "SELECT record FROM agents WHERE id = ?1",
                [accepted.agent.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        let raw: serde_json::Value = serde_json::from_str(&record).unwrap();
        assert_eq!(raw["process_end"], stopped.id().to_string());
        // `Agent` is the shape every older build decodes; it gains no field.
        let decoded: Agent = decode(&record).unwrap();
        assert_eq!(decoded, registry.agent(accepted.agent.id).unwrap());
        assert!(!encode(&decoded).unwrap().contains("process_end"));
    }

    #[test]
    fn a_successor_bound_to_another_agent_is_refused_readably() {
        let (mut registry, _directory, request) = fixture();
        let first = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let stopped = source();
        registry
            .bind_agent(first.agent.id, None, stopped.clone())
            .unwrap();
        let HostedSession::Chat(chat) = &stopped else {
            unreachable!()
        };
        registry.stop_agent_process(&stopped, 3).unwrap();
        let second = registry
            .submit_agent(
                &Origin::User,
                &Submit {
                    idempotency_key: "second".into(),
                    ..request
                },
                4,
            )
            .unwrap();
        let other = source();
        registry
            .bind_agent(second.agent.id, None, other.clone())
            .unwrap();
        let HostedSession::Chat(taken) = &other else {
            unreachable!()
        };
        let mut successor = taken.clone();
        successor.launch = chat.launch.clone();
        assert!(
            registry
                .adopt_successor(chat, &successor)
                .unwrap_err()
                .contains("another agent")
        );
        assert!(registry.agent_process_ended(first.agent.id).unwrap());
    }

    #[test]
    fn ended_console_provenance_survives_batched_and_late_hints_move_and_restart() {
        use crate::workspace_model::views::{Change, Scope};
        for process_retirement in [false, true] {
            let (mut registry, directory, accepted, pane) = console_pane_fixture();
            let scope = Scope::Channel(accepted.agent.channel().unwrap());
            registry
                .apply(&ModelEdit::SeedView {
                    scope: scope.clone(),
                    panes: vec![pane.clone()],
                    closed: vec![],
                })
                .unwrap();
            let target = other_channel(&mut registry, directory.path());
            registry
                .apply(&ModelEdit::ChangeView {
                    scope: scope.clone(),
                    expected_revision: registry.view_revision(&scope).unwrap(),
                    operation: uuid::Uuid::new_v4(),
                    change: Change::Transfer {
                        id: pane.id,
                        destination: target.clone(),
                        before: None,
                    },
                })
                .unwrap();
            let mut ended = ended_console(&pane);
            let crate::model::CardKind::Terminal(session) = &mut ended.kind else {
                unreachable!()
            };
            session.resume_hint = Some("batched final provider session hint".into());
            session.transcript_path = Some(directory.path().join("console.log"));
            publish_console(&mut registry, &target, &pane, &ended).unwrap();
            let mut late = ended.clone();
            let crate::model::CardKind::Terminal(session) = &mut late.kind else {
                unreachable!()
            };
            session.resume_hint = Some("late final provider session hint".into());
            late.title = "Completed console".into();
            publish_console(&mut registry, &target, &ended, &late).unwrap();
            let run = registry.agent_run(accepted.run.id).unwrap();
            drop(registry);
            let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
            if process_retirement {
                let source = registry.agent(accepted.agent.id).unwrap().session.unwrap();
                assert!(registry.retire_agent_process(&source, 5).unwrap());
            } else {
                registry
                    .close_agent(&Origin::User, accepted.agent.id)
                    .unwrap();
            }
            let view = super::super::views::read(&registry.db, &target).unwrap();
            assert!(view.panes.is_empty());
            assert!(view.retired.contains(&pane.id));
            assert!(registry.agent(accepted.agent.id).unwrap().closed);
            assert_eq!(registry.agent_run(accepted.run.id).unwrap(), run);
            let marker_count: u64 = registry
                .db
                .query_row(
                    "SELECT count(*) FROM shared_view_terminal_sources",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                marker_count, 0,
                "pane removal cascades exact generation annotation"
            );
            registry
                .close_agent(&Origin::User, accepted.agent.id)
                .unwrap();
        }
    }

    #[test]
    fn repeated_closed_agent_repairs_proven_console_but_refuses_unproven_historical_end() {
        use crate::workspace_model::views::Scope;
        for proven in [false, true] {
            let (mut registry, _directory, accepted, pane) = console_pane_fixture();
            registry
                .close_agent(&Origin::User, accepted.agent.id)
                .unwrap();
            let scope = Scope::Channel(accepted.agent.channel().unwrap());
            let ended = ended_console(&pane);
            registry
                .apply(&ModelEdit::SeedView {
                    scope: scope.clone(),
                    panes: vec![if proven { pane.clone() } else { ended.clone() }],
                    closed: vec![],
                })
                .unwrap();
            if proven {
                publish_console(&mut registry, &scope, &pane, &ended).unwrap();
            }
            if !proven {
                // Upgrade an older store containing only the already-ended
                // descriptor. Migration must not invent historical proof.
                let legacy =
                    super::super::automation_proposals::published_fixture_from_rows(&registry, 12);
                drop(registry);
                registry = Registry::at(&legacy).unwrap();
            }
            let before = registry.model().unwrap();
            let run = registry.agent_run(accepted.run.id).unwrap();
            let result = registry.close_agent(&Origin::User, accepted.agent.id);
            if proven {
                result.unwrap();
                assert!(
                    super::super::views::read(&registry.db, &scope)
                        .unwrap()
                        .panes
                        .is_empty()
                );
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .contains("historical generation proof is unavailable")
                );
                assert_eq!(
                    registry.model().unwrap(),
                    before,
                    "missing proof cannot report successful retirement or alter durable state"
                );
                assert_eq!(
                    super::super::views::read(&registry.db, &scope)
                        .unwrap()
                        .panes,
                    vec![ended]
                );
            }
            assert_eq!(registry.agent_run(accepted.run.id).unwrap(), run);
        }
    }

    #[test]
    fn ended_console_successors_survive_old_close_and_stale_updates_are_refused() {
        use crate::workspace_model::views::Scope;
        for stale_before in [false, true] {
            let (mut registry, _directory, accepted, pane) = console_pane_fixture();
            let scope = Scope::Channel(accepted.agent.channel().unwrap());
            registry
                .apply(&ModelEdit::SeedView {
                    scope: scope.clone(),
                    panes: vec![pane.clone()],
                    closed: vec![],
                })
                .unwrap();
            let ended = ended_console(&pane);
            publish_console(&mut registry, &scope, &pane, &ended).unwrap();
            let mut successor = pane.clone();
            let crate::model::CardKind::Terminal(session) = &mut successor.kind else {
                unreachable!()
            };
            let crate::model::TerminalContinuity::Live {
                host_incarnation, ..
            } = &mut session.continuity
            else {
                unreachable!()
            };
            *host_incarnation = crate::model::HostIncarnation::new("successor-generation");
            publish_console(&mut registry, &scope, &ended, &successor).unwrap();
            let successor_end = ended_console(&successor);
            let before = registry.model().unwrap();
            let updated = publish_console(
                &mut registry,
                &scope,
                if stale_before { &pane } else { &successor },
                &successor_end,
            );
            let retained = if stale_before {
                assert!(
                    updated
                        .unwrap_err()
                        .contains(Registry::VIEW_SOURCE_CONFLICT)
                );
                assert_eq!(registry.model().unwrap(), before);
                successor
            } else {
                updated.unwrap();
                successor_end
            };
            // The old agent can close, but neither a proved successor nor a
            // refused stale update grants ownership of the successor's pane.
            assert!(
                registry
                    .close_agent(&Origin::User, accepted.agent.id)
                    .unwrap()
                    .closed
            );
            assert_eq!(
                super::super::views::read(&registry.db, &scope)
                    .unwrap()
                    .panes,
                vec![retained]
            );
        }
    }

    #[test]
    fn ended_console_annotation_and_presentation_roll_back_in_one_transaction() {
        use crate::workspace_model::views::Scope;
        let (mut registry, _directory, accepted, pane) = console_pane_fixture();
        let scope = Scope::Channel(accepted.agent.channel().unwrap());
        registry
            .apply(&ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![pane.clone()],
                closed: vec![],
            })
            .unwrap();
        let before = registry.model().unwrap();
        registry.db.execute_batch("CREATE TRIGGER reject_ended_view BEFORE UPDATE ON view_scopes BEGIN SELECT RAISE(FAIL,'fixture ended view failure'); END;").unwrap();
        assert!(publish_console(&mut registry, &scope, &pane, &ended_console(&pane)).is_err());
        assert_eq!(registry.model().unwrap(), before);
        let count: u64 = registry
            .db
            .query_row(
                "SELECT count(*) FROM shared_view_terminal_sources",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            count, 0,
            "failed view publication cannot leave a provenance marker"
        );
    }

    #[test]
    fn close_retires_only_its_current_shared_pane_and_keeps_report_durably() {
        use crate::workspace_model::views::{Change, Scope};
        let (mut registry, directory, accepted, pane) = closed_pane_fixture();
        let source = Scope::Channel(accepted.agent.channel().unwrap());
        let target = other_channel(&mut registry, directory.path());
        let mut other = pane.clone();
        other.id = crate::model::CardId::new();
        let crate::model::CardKind::Chat(session) = &mut other.kind else {
            unreachable!()
        };
        session.id = crate::model::TerminalId::new();
        for (scope, panes) in [
            (source.clone(), vec![pane.clone()]),
            (target.clone(), vec![other.clone()]),
        ] {
            registry
                .apply(&ModelEdit::SeedView {
                    scope,
                    panes,
                    closed: vec![],
                })
                .unwrap();
        }
        registry
            .apply(&ModelEdit::ChangeView {
                scope: source.clone(),
                expected_revision: registry.view_revision(&source).unwrap(),
                operation: uuid::Uuid::new_v4(),
                change: Change::Transfer {
                    id: pane.id,
                    destination: target.clone(),
                    before: None,
                },
            })
            .unwrap();
        let run = registry.agent_run(accepted.run.id).unwrap();
        registry
            .close_agent(&Origin::User, accepted.agent.id)
            .unwrap();
        let view = super::super::views::read(&registry.db, &target).unwrap();
        assert_eq!(view.panes, vec![other]);
        assert!(view.retired.contains(&pane.id));
        assert!(registry.agent(accepted.agent.id).unwrap().closed);
        assert_eq!(registry.agent_run(accepted.run.id).unwrap(), run);
        let sequence = registry.execution_sequence().unwrap();
        registry
            .close_agent(&Origin::User, accepted.agent.id)
            .unwrap();
        assert_eq!(registry.execution_sequence().unwrap(), sequence);
        // An old window cannot republish the retired descriptor on reconnect.
        registry
            .apply(&ModelEdit::SeedView {
                scope: target.clone(),
                panes: vec![pane],
                closed: vec![],
            })
            .unwrap();
        drop(registry);
        let registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        assert_eq!(
            super::super::views::read(&registry.db, &target).unwrap(),
            view
        );
        assert_eq!(registry.agent_run(accepted.run.id).unwrap(), run);
    }

    #[test]
    fn repeated_close_repairs_old_stale_panes_but_keeps_replacement_resources() {
        use crate::workspace_model::views::Scope;
        let (mut registry, _directory, accepted, pane) = closed_pane_fixture();
        let scope = Scope::Channel(accepted.agent.channel().unwrap());
        // Simulate the older close implementation, which left no pane tombstone.
        registry
            .close_agent(&Origin::User, accepted.agent.id)
            .unwrap();
        registry
            .apply(&ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![pane.clone()],
                closed: vec![],
            })
            .unwrap();
        assert!(
            registry
                .close_agent(
                    &Origin::Child {
                        parent: Lineage(crate::model::TerminalId::new())
                    },
                    accepted.agent.id
                )
                .is_err()
        );
        registry
            .close_agent(&Origin::User, accepted.agent.id)
            .unwrap();
        assert!(
            super::super::views::read(&registry.db, &scope)
                .unwrap()
                .panes
                .is_empty()
        );

        for replacement in 0..3 {
            let (mut registry, _directory, accepted, mut pane) = closed_pane_fixture();
            let scope = Scope::Channel(accepted.agent.channel().unwrap());
            let crate::model::CardKind::Chat(session) = &mut pane.kind else {
                unreachable!()
            };
            match replacement {
                0 => session.id = crate::model::TerminalId::new(),
                1 => {
                    session.proof.as_mut().unwrap().host_incarnation =
                        crate::model::HostIncarnation::new("successor")
                }
                2 => session
                    .launch
                    .recipe
                    .arguments
                    .push("--different-owner".into()),
                _ => unreachable!(),
            }
            registry
                .apply(&ModelEdit::SeedView {
                    scope: scope.clone(),
                    panes: vec![pane.clone()],
                    closed: vec![],
                })
                .unwrap();
            registry
                .close_agent(&Origin::User, accepted.agent.id)
                .unwrap();
            assert_eq!(
                super::super::views::read(&registry.db, &scope)
                    .unwrap()
                    .panes,
                vec![pane]
            );
        }
    }

    #[test]
    fn pane_retirement_and_agent_close_roll_back_together() {
        use crate::workspace_model::views::Scope;
        let (mut registry, _directory, accepted, pane) = closed_pane_fixture();
        let scope = Scope::Channel(accepted.agent.channel().unwrap());
        registry
            .apply(&ModelEdit::SeedView {
                scope,
                panes: vec![pane],
                closed: vec![],
            })
            .unwrap();
        let before = registry.model().unwrap();
        registry.db.execute_batch("CREATE TRIGGER reject_agent_close BEFORE UPDATE OF closed ON agents BEGIN SELECT RAISE(FAIL, 'fixture close failure'); END;").unwrap();
        assert!(
            registry
                .close_agent(&Origin::User, accepted.agent.id)
                .is_err()
        );
        assert_eq!(registry.model().unwrap(), before);
    }

    #[test]
    fn process_retirement_and_automation_attention_commit_or_roll_back_together() {
        let (mut registry, _directory, request) = fixture();
        let Destination::New(spec) = request.destination else {
            unreachable!()
        };
        let definition = serde_json::from_value(serde_json::json!({
            "name":"Fixture", "prompt":"Fixture prompt", "agent":spec,
            "schedule":{"pattern":{"daily":{"hour":9,"minute":0}},"timezone":"UTC"},
            "session_mode":"fresh","precheck":null
        }))
        .unwrap();
        let automation = registry
            .create_automation(
                definition,
                100,
                crate::automations::DirectoryIdentity {
                    device: 1,
                    inode: 1,
                },
            )
            .unwrap();
        let accepted = registry
            .claim_automation(
                automation.id,
                1,
                None,
                crate::automations::Trigger::Manual {
                    request: uuid::Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap()
            .accepted
            .unwrap();
        let retained = source();
        registry
            .bind_agent(accepted.agent.id, None, retained.clone())
            .unwrap();
        let started = registry
            .update_agent_run(
                accepted.run.id,
                accepted.run.revision,
                Update::Started {
                    provider_key: "fixture".into(),
                },
                300,
            )
            .unwrap();
        let waiting = registry
            .update_agent_run(started.id, started.revision, Update::Waiting, 400)
            .unwrap();
        let original = registry
            .pending_automation_attention(100)
            .unwrap()
            .remove(0);
        registry
            .db
            .execute_batch(
                "CREATE TEMP TRIGGER fail_attention BEFORE INSERT ON automation_run_attention
            BEGIN SELECT RAISE(ABORT, 'fixture attention staging failure'); END;",
            )
            .unwrap();
        assert!(registry.retire_agent_process(&retained, 500).is_err());
        assert_eq!(registry.agent_run(waiting.id).unwrap(), waiting);
        assert!(!registry.agent(accepted.agent.id).unwrap().closed);
        let pending = registry.pending_automation_attention(100).unwrap();
        assert_eq!(pending[0].receipt, original.receipt);
        assert_eq!(
            pending[0].event, original.event,
            "failed replacement retains the previous edge"
        );
        registry
            .db
            .execute_batch("DROP TRIGGER fail_attention")
            .unwrap();
        assert!(registry.retire_agent_process(&retained, 500).unwrap());
        assert!(registry.agent(accepted.agent.id).unwrap().closed);
        let cancelled = registry.agent_run(waiting.id).unwrap();
        assert_eq!(cancelled.state, State::Cancelled);
        let pending = registry.pending_automation_attention(100).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].receipt.run, waiting.id);
        assert_eq!(pending[0].receipt.revision, cancelled.revision);
        assert_eq!(
            pending[0].event.evidence.kind,
            crate::notifications::Kind::Cancelled
        );
        assert_eq!(pending[0].event.source_session, Some(retained.id()));
        assert!(!registry.ack_automation_attention(original.receipt).unwrap());
    }

    #[test]
    fn process_retirement_commits_closed_agent_and_moved_pane_together() {
        use crate::workspace_model::views::{Change, Scope};
        for reject_close in [false, true] {
            let (mut registry, directory, accepted, pane) = closed_pane_fixture();
            let initial = Scope::Channel(accepted.agent.channel().unwrap());
            let moved = other_channel(&mut registry, directory.path());
            registry
                .apply(&ModelEdit::SeedView {
                    scope: initial.clone(),
                    panes: vec![pane.clone()],
                    closed: vec![],
                })
                .unwrap();
            registry
                .apply(&ModelEdit::ChangeView {
                    scope: initial.clone(),
                    expected_revision: registry.view_revision(&initial).unwrap(),
                    operation: uuid::Uuid::new_v4(),
                    change: Change::Transfer {
                        id: pane.id,
                        destination: moved.clone(),
                        before: None,
                    },
                })
                .unwrap();
            let before = registry.model().unwrap();
            let run = registry.agent_run(accepted.run.id).unwrap();
            let retained = registry.agent(accepted.agent.id).unwrap().session.unwrap();
            if reject_close {
                registry.db.execute_batch("CREATE TRIGGER reject_process_retirement BEFORE UPDATE OF closed ON agents BEGIN SELECT RAISE(FAIL, 'fixture close failure'); END;").unwrap();
                assert!(registry.retire_agent_process(&retained, 4).is_err());
                assert_eq!(registry.model().unwrap(), before);
            } else {
                assert!(registry.retire_agent_process(&retained, 4).unwrap());
                let view = super::super::views::read(&registry.db, &moved).unwrap();
                assert!(view.panes.is_empty());
                assert!(view.retired.contains(&pane.id));
                assert!(registry.agent(accepted.agent.id).unwrap().closed);
                assert_eq!(registry.agent_run(accepted.run.id).unwrap(), run);
                drop(registry);
                let registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
                assert_eq!(
                    super::super::views::read(&registry.db, &moved).unwrap(),
                    view
                );
                assert!(registry.agent(accepted.agent.id).unwrap().closed);
                assert_eq!(registry.agent_run(accepted.run.id).unwrap(), run);
            }
        }
    }

    #[test]
    fn automatic_cleanup_waits_for_accepted_dispatch_and_bound_ownership_retirement() {
        let (mut registry, _directory, request) = fixture();
        assert!(registry.cleanup_execution_is_quiescent().unwrap());
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        assert!(!registry.cleanup_execution_is_quiescent().unwrap());
        registry.claim_agent_dispatch(&accepted, 2).unwrap();
        let session = source();
        registry
            .reserve_agent_launch(accepted.agent.id, &session)
            .unwrap();
        assert!(!registry.cleanup_execution_is_quiescent().unwrap());
        registry
            .bind_agent(accepted.agent.id, None, session)
            .unwrap();
        let started = registry
            .update_agent_run(
                accepted.run.id,
                accepted.run.revision,
                Update::Started {
                    provider_key: "confirmed".into(),
                },
                3,
            )
            .unwrap();
        registry
            .update_agent_run(
                accepted.run.id,
                started.revision,
                Update::Finished {
                    state: State::Succeeded,
                    result: Default::default(),
                },
                4,
            )
            .unwrap();
        // A completed turn is not proof that its provider process has ended.
        assert!(!registry.cleanup_execution_is_quiescent().unwrap());
        registry
            .close_agent(&Origin::User, accepted.agent.id)
            .unwrap();
        assert!(registry.cleanup_execution_is_quiescent().unwrap());
    }

    #[test]
    fn update_holds_include_accepted_dispatch_and_unbound_provider_work() {
        let (mut registry, _directory, mut request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let session = source();
        let assert_held = |registry: &Registry, by: Option<crate::model::TerminalId>| {
            let holds = registry.agent_update_holds(None).unwrap();
            assert_eq!(holds.len(), 1);
            assert!(holds[0].blocker.contains(&accepted.agent.id.to_string()));
            assert_eq!(holds[0].session, by);
        };
        assert_held(&registry, None);
        registry.claim_agent_dispatch(&accepted, 2).unwrap();
        assert_held(&registry, None);
        registry
            .reserve_agent_launch(accepted.agent.id, &session)
            .unwrap();
        // A launch still being confirmed is not yet any session's work.
        assert_held(&registry, None);
        registry
            .bind_agent(accepted.agent.id, None, session.clone())
            .unwrap();
        // Bound, its accepted run is the work its own session delivers next.
        assert_held(&registry, Some(session.id()));
        registry
            .update_agent_run(
                accepted.run.id,
                accepted.run.revision,
                Update::Started {
                    provider_key: "confirmed".into(),
                },
                3,
            )
            .unwrap();
        assert!(registry.agent_update_holds(None).unwrap().is_empty());

        // A message queued unsent behind the running turn is durable and
        // follows the agent to the successor daemon, so it holds nothing.
        let follow_up = Submit {
            name: None,
            destination: Destination::Existing(accepted.agent.id),
            prompt: "and then this".into(),
            idempotency_key: "queued-follow-up".into(),
        };
        let queued = registry.submit_agent(&Origin::User, &follow_up, 4).unwrap();
        assert_eq!(queued.run.state, State::Accepted);
        assert!(registry.agent_run_is_queued(queued.run.id).unwrap());
        assert!(registry.agent_update_holds(None).unwrap().is_empty());
        // Once a dispatcher claims it, its delivery is in flight and is
        // never redispatched after a restart: the session waits for it.
        assert!(registry.claim_agent_dispatch(&queued, 5).unwrap());
        assert_held(&registry, Some(session.id()));
        // A dispatcher that finds the provider busy returns it to the queue.
        assert!(registry.release_agent_dispatch(queued.run.id).unwrap());
        assert!(registry.agent_update_holds(None).unwrap().is_empty());

        request.idempotency_key = "unbound-provider".into();
        let unbound = registry.submit_agent(&Origin::User, &request, 6).unwrap();
        registry
            .update_agent_run(
                unbound.run.id,
                unbound.run.revision,
                Update::Started {
                    provider_key: "unbound".into(),
                },
                7,
            )
            .unwrap();
        let holds = registry.agent_update_holds(None).unwrap();
        let unbound_hold = holds
            .iter()
            .find(|hold| hold.blocker.contains(&unbound.agent.id.to_string()))
            .unwrap();
        assert_eq!(holds.len(), 1);
        assert_eq!(unbound_hold.session, None);
    }

    #[test]
    fn an_unsent_queue_proves_update_readiness_only_after_a_confirmed_outcome() {
        for ending in [State::Cancelled, State::Interrupted] {
            let (mut registry, _directory, request) = fixture();
            let first = registry.submit_agent(&Origin::User, &request, 1).unwrap();
            let session = source();
            registry
                .bind_agent(first.agent.id, None, session.clone())
                .unwrap();
            let started = registry
                .update_agent_run(
                    first.run.id,
                    first.run.revision,
                    Update::Started {
                        provider_key: "confirmed".into(),
                    },
                    2,
                )
                .unwrap();
            let followup = Submit {
                name: None,
                destination: Destination::Existing(first.agent.id),
                prompt: "Still waiting to be sent".into(),
                idempotency_key: "queued-for-update".into(),
            };
            let queued = registry.submit_agent(&Origin::User, &followup, 3).unwrap();
            assert!(registry.agent_queues_ready_for_update().unwrap().is_empty());
            registry
                .update_agent_run(
                    first.run.id,
                    started.revision,
                    Update::Finished {
                        state: ending,
                        result: Default::default(),
                    },
                    4,
                )
                .unwrap();
            assert_eq!(
                registry.latest_agent_run(first.agent.id).unwrap(),
                queued.run
            );
            let ready = registry.agent_queues_ready_for_update().unwrap();
            if ending == State::Cancelled {
                assert_eq!(ready, BTreeSet::from([session.id()]));
                assert!(registry.claim_agent_dispatch(&queued, 5).unwrap());
                assert!(registry.agent_queues_ready_for_update().unwrap().is_empty());
            } else {
                assert!(ready.is_empty());
            }
        }
    }

    #[test]
    fn every_recorded_run_transition_advances_the_model_sequence() {
        let (mut registry, _directory, request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let mut sequence = registry.execution_sequence().unwrap();
        let mut revision = accepted.run.revision;
        for update in [
            Update::Started {
                provider_key: "provider".into(),
            },
            Update::Waiting,
            Update::Resumed,
            Update::Finished {
                state: State::Succeeded,
                result: Default::default(),
            },
        ] {
            revision = registry
                .update_agent_run(accepted.run.id, revision, update, 2)
                .unwrap()
                .revision;
            let next = registry.execution_sequence().unwrap();
            assert_eq!(next, sequence + 1, "each transition is one model edge");
            sequence = next;
        }
        // A rejected (stale or settled) update records nothing and so must not
        // produce an edge that watchers would mistake for a transition.
        assert!(
            registry
                .update_agent_run(accepted.run.id, revision, Update::Waiting, 3)
                .is_err()
        );
        assert_eq!(registry.execution_sequence().unwrap(), sequence);
    }

    #[test]
    fn resident_release_retires_only_its_own_completed_writer_capability() {
        let (mut registry, _directory, _) = fixture();
        let source = source();
        let token = registry.register_agent_authority(&source).unwrap();
        assert!(
            registry
                .inspect_resident_release(&source, ResidentRelease::ReadOnlyHistory)
                .is_err()
        );
        registry
            .inspect_resident_release(&source, ResidentRelease::CompletedWriter)
            .unwrap();
        assert!(
            registry.execution_origin(&token).is_ok(),
            "inspection cannot revoke a capability"
        );
        let mut confirmed = source.clone();
        let HostedSession::Chat(session) = &mut confirmed else {
            unreachable!()
        };
        session.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        registry
            .retire_resident_release(&confirmed, ResidentRelease::CompletedWriter)
            .unwrap();
        assert!(registry.execution_origin(&token).is_err());
        assert!(
            registry
                .retained_agent_authority_source(source.id())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn resident_release_preserves_successor_capability() {
        let (mut registry, _directory, _) = fixture();
        let source = source();
        let mut successor = source.clone();
        let HostedSession::Chat(session) = &mut successor else {
            unreachable!()
        };
        session.proof.as_mut().unwrap().host_incarnation =
            crate::model::HostIncarnation::new("successor");
        let token = registry.fresh_agent_authority(&successor).unwrap();
        assert!(
            registry
                .retire_resident_release(&source, ResidentRelease::CompletedWriter)
                .is_err()
        );
        assert!(registry.execution_origin(&token).is_ok());
        assert_eq!(
            registry
                .retained_agent_authority_source(source.id())
                .unwrap(),
            Some(successor)
        );
    }

    #[test]
    fn resident_release_preserves_managed_pending_and_delegated_work() {
        for (delegated, bound) in [(false, false), (false, true), (true, false)] {
            let (mut registry, _directory, request) = fixture();
            let source = source();
            let token = registry.register_agent_authority(&source).unwrap();
            let origin = if delegated {
                registry.execution_origin(&token).unwrap()
            } else {
                Origin::User
            };
            let accepted = registry.submit_agent(&origin, &request, 1).unwrap();
            if !delegated {
                registry
                    .reserve_agent_launch(accepted.agent.id, &source)
                    .unwrap();
                if bound {
                    registry
                        .bind_agent(accepted.agent.id, None, source.clone())
                        .unwrap();
                }
            }
            assert!(
                registry
                    .retire_resident_release(&source, ResidentRelease::CompletedWriter)
                    .is_err()
            );
            assert!(registry.execution_origin(&token).is_ok());
            assert_eq!(
                registry.latest_agent_run(accepted.agent.id).unwrap().state,
                State::Accepted
            );
        }
    }

    #[test]
    fn authority_retirement_and_proved_successor_are_exact_source_fenced() {
        let (mut registry, _directory, _) = fixture();
        let source = source();
        let authority = registry.register_agent_authority(&source).unwrap();
        let mut successor = source.clone();
        let HostedSession::Chat(next) = &mut successor else {
            unreachable!()
        };
        next.proof.as_mut().unwrap().host_incarnation = crate::model::HostIncarnation::new("next");
        assert!(registry.register_agent_authority(&successor).is_err());
        let mut unrelated = successor.clone();
        let HostedSession::Chat(other) = &mut unrelated else {
            unreachable!()
        };
        other.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        assert!(registry.adopt_agent_authority(&source, &unrelated).is_err());
        assert!(registry.adopt_agent_authority(&source, &successor).unwrap());
        assert!(!registry.adopt_agent_authority(&source, &successor).unwrap());
        assert_eq!(
            registry.register_agent_authority(&successor).unwrap(),
            authority
        );
        registry.retire_agent_authority(&source).unwrap();
        assert_eq!(
            registry.checked_agent_authority_source(&authority).unwrap(),
            Some(successor.clone())
        );
        registry.retire_agent_authority(&successor).unwrap();
        assert!(registry.execution_origin(&authority).is_err());
        assert!(registry.checked_agent_authority_source(&authority).is_err());
    }

    #[test]
    fn authenticated_adoption_keeps_pending_launch_private_and_advances_bound_identity_atomically()
    {
        let (mut registry, _directory, request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let source = source();
        registry
            .reserve_agent_launch(accepted.agent.id, &source)
            .unwrap();
        let token = registry.register_agent_authority(&source).unwrap();
        let mut next = source.clone();
        let HostedSession::Chat(session) = &mut next else {
            unreachable!()
        };
        session.proof.as_mut().unwrap().host_incarnation =
            crate::model::HostIncarnation::new("next");
        assert!(
            !registry
                .adopt_authenticated_agent_session(std::slice::from_ref(&source), &next)
                .unwrap()
        );
        assert!(
            registry.agent(accepted.agent.id).unwrap().session.is_none(),
            "pending launch is never published by adoption"
        );
        assert_eq!(
            registry.pending_agent_launch(accepted.agent.id).unwrap(),
            Some(next.clone())
        );
        assert_eq!(
            registry.checked_agent_authority_source(&token).unwrap(),
            Some(next.clone())
        );
        registry
            .bind_agent(accepted.agent.id, None, next.clone())
            .unwrap();
        let mut final_source = next.clone();
        let HostedSession::Chat(session) = &mut final_source else {
            unreachable!()
        };
        session.proof.as_mut().unwrap().host_incarnation =
            crate::model::HostIncarnation::new("final");
        registry.db.execute_batch("CREATE TRIGGER reject_adoption BEFORE UPDATE ON agents BEGIN SELECT RAISE(ABORT, 'fixture failed ownership commit'); END;").unwrap();
        assert!(
            registry
                .adopt_authenticated_agent_session(std::slice::from_ref(&next), &final_source)
                .is_err()
        );
        assert_eq!(
            registry.agent(accepted.agent.id).unwrap().session,
            Some(next.clone())
        );
        assert_eq!(
            registry.checked_agent_authority_source(&token).unwrap(),
            Some(next.clone())
        );
        registry
            .db
            .execute_batch("DROP TRIGGER reject_adoption;")
            .unwrap();
        assert!(
            registry
                .adopt_authenticated_agent_session(std::slice::from_ref(&source), &final_source)
                .is_err(),
            "a stale unrelated source cannot rotate current authority"
        );
        assert!(
            registry
                .adopt_authenticated_agent_session(std::slice::from_ref(&next), &final_source)
                .unwrap()
        );
        assert_eq!(
            registry.agent(accepted.agent.id).unwrap().session,
            Some(final_source.clone())
        );
        assert_eq!(
            registry.checked_agent_authority_source(&token).unwrap(),
            Some(final_source)
        );
        assert_eq!(
            registry.agent_run(accepted.run.id).unwrap(),
            accepted.run,
            "adoption never resends or settles the accepted prompt"
        );
    }

    #[test]
    fn codex_identity_update_requires_the_owned_threads_first_id() {
        let codex = owned_codex();
        let thread = uuid::Uuid::new_v4().to_string();
        let learned = |source: &crate::chat::Session| {
            let mut next = source.clone();
            next.launch.session_id = Some(thread.clone());
            next
        };
        assert!(confirmed_identity_update(&codex, &learned(&codex)));
        let mut durable = learned(&codex);
        durable.native_continuity = crate::chat::NativeContinuity::Durable {
            provider_version: "0.157.1".into(),
        };
        assert!(confirmed_identity_update(&codex, &durable));
        let mut invalid_continuity = durable.clone();
        invalid_continuity.native_continuity = crate::chat::NativeContinuity::Durable {
            provider_version: String::new(),
        };
        assert!(!confirmed_identity_update(&codex, &invalid_continuity));
        invalid_continuity.native_continuity =
            crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        assert!(!confirmed_identity_update(&codex, &invalid_continuity));
        // A begun thread never changes its ID.
        let mut begun = codex.clone();
        begun.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        assert!(!confirmed_identity_update(&begun, &learned(&begun)));
        // Anything else changing is not identity learning.
        let mut changed = learned(&codex);
        changed.launch.recipe.arguments.push("--model".into());
        assert!(!confirmed_identity_update(&codex, &changed));
        let mut reproved = learned(&codex);
        reproved.proof = None;
        assert!(!confirmed_identity_update(&codex, &reproved));
        // A shared or external server's thread is not this conversation's.
        let mut shared = codex.clone();
        shared.owned_codex_listener = None;
        assert!(!confirmed_identity_update(&shared, &learned(&shared)));
        let mut unproved = codex.clone();
        unproved.proof = None;
        assert!(!confirmed_identity_update(&unproved, &learned(&unproved)));
        let mut invalid = codex.clone();
        invalid.launch.session_id = Some("not-a-thread".into());
        assert!(!confirmed_identity_update(&codex, &invalid));
        // Plain Claude sessions do not learn this way.
        let HostedSession::Chat(mut claude) = source() else {
            unreachable!()
        };
        claude.launch.session_id = None;
        assert!(!confirmed_identity_update(&claude, &learned(&claude)));
    }

    #[test]
    fn acp_identity_update_learns_first_id_from_the_same_actor() {
        for provider in [Provider::Antigravity, Provider::Muse] {
            let HostedSession::Chat(mut source) = source() else {
                unreachable!()
            };
            source.launch.provider = provider;
            source.launch.recipe.program = provider.executable().into();
            source.launch.session_id = None;
            let named = |id: &str| crate::chat::Session {
                launch: crate::chat::Launch {
                    session_id: Some(id.into()),
                    ..source.launch.clone()
                },
                ..source.clone()
            };
            let current = named("opaque-session-id");
            assert!(crate::chat::is_first_stable_identity_update(
                &source, &current
            ));
            assert!(!confirmed_identity_update(&current, &named("another-id")));
            for id in ["", "control\n", &"x".repeat(257)] {
                assert!(!confirmed_identity_update(&source, &named(id)));
            }
            let mut changed = current;
            changed.launch.recipe.working_directory = "/elsewhere".into();
            assert!(!confirmed_identity_update(&source, &changed));
            changed.launch.recipe = source.launch.recipe.clone();
            changed.proof = None;
            assert!(!confirmed_identity_update(&source, &changed));
        }
    }

    /// A daemon-hosted Codex thread on its own listener, before its provider
    /// names the thread.
    fn owned_codex() -> crate::chat::Session {
        let HostedSession::Chat(mut codex) = source() else {
            unreachable!()
        };
        codex.launch.provider = Provider::Codex;
        codex.launch.recipe.program = "codex".into();
        codex.launch.recipe.arguments = vec!["--remote".into(), "unix://".into()];
        codex.launch.session_id = None;
        let proof = codex.proof.clone().unwrap();
        assert!(codex.claim_owned_codex_listener(std::path::Path::new("/run/fixture"), &proof));
        codex
    }

    fn with_thread(source: &crate::chat::Session, thread: &str) -> crate::chat::Session {
        let mut named = source.clone();
        named.launch.session_id = Some(thread.into());
        named
    }

    /// #3095: an abandoned update's checkpoint was the only record of the
    /// threads its Codex agents had begun, so their restored chats started
    /// over and retired the agents.
    #[test]
    fn abandoned_checkpoint_identities_reach_only_chats_still_showing_their_process() {
        use crate::{
            model::{CardId, CardKind},
            upgrade::handoff,
            workspace_model::views::{Pane, Scope},
        };
        let (mut registry, _directory, mut request) = fixture();
        if let Destination::New(spec) = &mut request.destination {
            spec.provider = Provider::Codex;
        }
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let agent_chat = owned_codex();
        registry
            .bind_agent(
                accepted.agent.id,
                None,
                HostedSession::Chat(agent_chat.clone()),
            )
            .unwrap();
        // A chat pane no agent owns.
        let plain = owned_codex();
        // A pane since reset to a draft that would start a new conversation.
        let drafted = owned_codex();
        let mut draft = drafted.clone();
        draft.proof = None;
        // A pane that learned its ID from a window already.
        let known = owned_codex();
        // A chat no pane or agent shows any more.
        let closed = owned_codex();
        // An agent whose own pane was reset to a draft.
        request.idempotency_key = "second-request".into();
        let reset = registry.submit_agent(&Origin::User, &request, 2).unwrap();
        let reset_chat = owned_codex();
        registry
            .bind_agent(
                reset.agent.id,
                None,
                HostedSession::Chat(reset_chat.clone()),
            )
            .unwrap();
        let mut reset_draft = reset_chat.clone();
        reset_draft.proof = None;
        let thread = |_| uuid::Uuid::new_v4().to_string();
        let threads: Vec<String> = (0..6).map(thread).collect();
        let pane = |id: CardId, chat: &crate::chat::Session| Pane {
            id,
            title: "Codex".into(),
            user_title: None,
            agent_title: None,
            width_fraction: 0.25,
            pending_terminal_start: false,
            kind: CardKind::Chat(chat.clone()),
            scope: None,
        };
        let agent_pane = CardId::from_uuid(accepted.agent.id.as_uuid());
        registry
            .apply(&ModelEdit::SeedView {
                scope: Scope::Channel(accepted.agent.channel().unwrap()),
                panes: vec![
                    pane(agent_pane, &agent_chat),
                    pane(CardId::new(), &plain),
                    pane(CardId::new(), &draft),
                    pane(CardId::new(), &with_thread(&known, &threads[3])),
                ],
                closed: vec![],
            })
            .unwrap();
        registry
            .apply(&ModelEdit::SeedView {
                scope: Scope::Channel(reset.agent.channel().unwrap()),
                panes: vec![pane(
                    CardId::from_uuid(reset.agent.id.as_uuid()),
                    &reset_draft,
                )],
                closed: vec![],
            })
            .unwrap();
        let checkpoint: Vec<_> = [&agent_chat, &plain, &drafted, &known, &closed, &reset_chat]
            .into_iter()
            .zip(&threads)
            .map(|(source, thread)| handoff::Chat {
                source: source.clone(),
                previous_sources: Vec::new(),
                launch: with_thread(source, thread).launch,
            })
            .collect();

        let saved = registry.save_checkpoint_identities(&checkpoint);
        assert_eq!(
            saved,
            IdentityWriteback {
                written: vec![agent_chat.id, plain.id],
                unrecoverable: vec![drafted.id, reset_chat.id],
                failed: Vec::new(),
            }
        );
        let learned = with_thread(&agent_chat, &threads[0]);
        assert_eq!(
            registry.agent(accepted.agent.id).unwrap().session,
            Some(HostedSession::Chat(learned.clone()))
        );
        let shown = |id| super::super::views::chat_pane_session(&registry.db, id).unwrap();
        assert_eq!(shown(agent_chat.id), Some(learned));
        assert_eq!(shown(plain.id), Some(with_thread(&plain, &threads[1])));
        assert_eq!(shown(drafted.id), Some(draft));
        assert_eq!(shown(known.id), Some(with_thread(&known, &threads[3])));
        // Its agent is left as unnamed as the pane that reopens it.
        assert_eq!(
            registry.agent(reset.agent.id).unwrap().session,
            Some(HostedSession::Chat(reset_chat.clone()))
        );
        assert_eq!(shown(reset_chat.id), Some(reset_draft));
        // Every later start reads the same archive and changes nothing.
        assert_eq!(
            registry.save_checkpoint_identities(&checkpoint),
            IdentityWriteback {
                written: Vec::new(),
                unrecoverable: vec![drafted.id, reset_chat.id],
                failed: Vec::new(),
            }
        );
    }

    /// A Codex agent bound to an owned listener before its provider names the
    /// thread: the agent, its descriptor without and with the thread, its
    /// pane's ID and its channel.
    struct UnnamedCodexAgent {
        agent: AgentId,
        unnamed: crate::chat::Session,
        named: crate::chat::Session,
        pane: crate::model::CardId,
        scope: crate::workspace_model::views::Scope,
    }

    fn unnamed_codex_agent(
        registry: &mut Registry,
        request: &mut Submit,
        key: &str,
    ) -> UnnamedCodexAgent {
        if let Destination::New(spec) = &mut request.destination {
            spec.provider = Provider::Codex;
        }
        request.idempotency_key = key.into();
        let accepted = registry.submit_agent(&Origin::User, request, 1).unwrap();
        let unnamed = owned_codex();
        registry
            .bind_agent(
                accepted.agent.id,
                None,
                HostedSession::Chat(unnamed.clone()),
            )
            .unwrap();
        let mut named = with_thread(&unnamed, &uuid::Uuid::new_v4().to_string());
        // What a verified Codex holder's confirmation saves with the ID.
        named.native_continuity = crate::chat::NativeContinuity::Durable {
            provider_version: "0.157.1".into(),
        };
        UnnamedCodexAgent {
            agent: accepted.agent.id,
            pane: crate::model::CardId::from_uuid(accepted.agent.id.as_uuid()),
            scope: crate::workspace_model::views::Scope::Channel(accepted.agent.channel().unwrap()),
            unnamed,
            named,
        }
    }

    fn chat_pane(
        id: crate::model::CardId,
        chat: &crate::chat::Session,
    ) -> crate::workspace_model::views::Pane {
        crate::workspace_model::views::Pane {
            id,
            title: "Codex".into(),
            user_title: None,
            agent_title: None,
            width_fraction: 0.25,
            pending_terminal_start: false,
            kind: crate::model::CardKind::Chat(chat.clone()),
            scope: None,
        }
    }

    /// The pane's saved descriptor and its `provider_session` column.
    fn saved_chat_pane(
        registry: &Registry,
        id: crate::model::CardId,
    ) -> (crate::chat::Session, Option<String>) {
        let (descriptor, provider_session): (String, Option<String>) = registry
            .db
            .query_row(
                "SELECT descriptor, provider_session FROM panes WHERE id = ?1",
                [id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let crate::model::CardKind::Chat(chat) = serde_json::from_str(&descriptor).unwrap() else {
            panic!("a chat pane");
        };
        (chat, provider_session)
    }

    /// Drops the thread ID from a pane's saved row, as a daemon before #3095's
    /// fixes left the panes a window wrote from an agent it read too early.
    fn forget_pane_thread(registry: &Registry, id: crate::model::CardId) {
        let (mut chat, _) = saved_chat_pane(registry, id);
        chat.launch.session_id = None;
        chat.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
        registry
            .db
            .execute(
                "UPDATE panes SET descriptor = ?2, provider_session = NULL WHERE id = ?1",
                params![
                    id.to_string(),
                    serde_json::to_string(&crate::model::CardKind::Chat(chat)).unwrap()
                ],
            )
            .unwrap();
    }

    /// #3095: the provider named a Codex agent's thread before its pane
    /// existed, then a window wrote the pane from the agent it had read
    /// before that. Recovery reads the pane once the process is gone.
    #[test]
    fn a_pane_written_without_its_agents_thread_id_takes_it_and_never_gives_it_up() {
        use crate::workspace_model::views::Change;
        let (mut registry, _directory, mut request) = fixture();
        let codex = unnamed_codex_agent(&mut registry, &mut request, "first-request");
        assert!(
            registry
                .adopt_authenticated_agent_session(
                    &[HostedSession::Chat(codex.unnamed.clone())],
                    &HostedSession::Chat(codex.named.clone()),
                )
                .unwrap()
        );
        assert!(
            super::super::views::chat_pane_session(&registry.db, codex.unnamed.id)
                .unwrap()
                .is_none()
        );
        registry
            .apply(&ModelEdit::SeedView {
                scope: codex.scope.clone(),
                panes: vec![chat_pane(codex.pane, &codex.unnamed)],
                closed: vec![],
            })
            .unwrap();
        let thread = codex.named.launch.session_id.clone();
        assert_eq!(
            saved_chat_pane(&registry, codex.pane),
            (codex.named.clone(), thread.clone())
        );

        // A window that saw the ID writes the pane without it, with a title.
        let current = |registry: &Registry| {
            registry
                .view_snapshot(&codex.scope)
                .unwrap()
                .0
                .unwrap()
                .panes
                .into_iter()
                .find(|pane| pane.id == codex.pane)
                .unwrap()
        };
        let before = current(&registry);
        let view = registry.view_snapshot(&codex.scope).unwrap().0.unwrap();
        let mut stale = chat_pane(codex.pane, &codex.unnamed);
        stale.title = "Renamed".into();
        registry
            .apply(&ModelEdit::ChangeView {
                scope: codex.scope.clone(),
                expected_revision: view.revision,
                operation: uuid::Uuid::new_v4(),
                change: Change::Update {
                    before: before.clone(),
                    pane: stale,
                },
            })
            .unwrap();
        assert_eq!(
            saved_chat_pane(&registry, codex.pane),
            (codex.named.clone(), thread.clone()),
            "the stale write keeps the ID"
        );
        assert_eq!(
            current(&registry).title,
            "Renamed",
            "the rest of the write applies"
        );

        // A write that only drops the ID changes nothing stored, but the new
        // revision sends the window back the pane it lacks.
        let before = current(&registry);
        let view = registry.view_snapshot(&codex.scope).unwrap().0.unwrap();
        let mut dropped = chat_pane(codex.pane, &codex.unnamed);
        dropped.title = before.title.clone();
        registry
            .apply(&ModelEdit::ChangeView {
                scope: codex.scope.clone(),
                expected_revision: view.revision,
                operation: uuid::Uuid::new_v4(),
                change: Change::Update {
                    before: before.clone(),
                    pane: dropped,
                },
            })
            .unwrap();
        let after = registry.view_snapshot(&codex.scope).unwrap().0.unwrap();
        assert!(after.revision > view.revision);
        assert_eq!(current(&registry), before);

        // Resetting the pane to a draft changes its proof, which is not
        // giving up an ID and stands.
        let before = current(&registry);
        let view = registry.view_snapshot(&codex.scope).unwrap().0.unwrap();
        let mut draft = codex.unnamed.clone();
        draft.proof = None;
        registry
            .apply(&ModelEdit::ChangeView {
                scope: codex.scope.clone(),
                expected_revision: view.revision,
                operation: uuid::Uuid::new_v4(),
                change: Change::Update {
                    before: before.clone(),
                    pane: crate::workspace_model::views::Pane {
                        kind: crate::model::CardKind::Chat(draft.clone()),
                        ..before
                    },
                },
            })
            .unwrap();
        assert_eq!(saved_chat_pane(&registry, codex.pane), (draft, None));
    }

    /// The holder confirms a thread the agent already saved: its pane, written
    /// without the ID, takes it then. A confirmation naming another thread
    /// saves nothing.
    #[test]
    fn a_confirmation_the_agent_already_holds_reaches_its_pane() {
        let (mut registry, _directory, mut request) = fixture();
        let codex = unnamed_codex_agent(&mut registry, &mut request, "first-request");
        assert!(
            registry
                .adopt_authenticated_agent_session(
                    &[HostedSession::Chat(codex.unnamed.clone())],
                    &HostedSession::Chat(codex.named.clone()),
                )
                .unwrap()
        );
        registry
            .apply(&ModelEdit::SeedView {
                scope: codex.scope.clone(),
                panes: vec![chat_pane(codex.pane, &codex.unnamed)],
                closed: vec![],
            })
            .unwrap();
        forget_pane_thread(&registry, codex.pane);
        let confirm = |registry: &mut Registry, thread: &str| {
            crate::host::agent_execution::persist_confirmed_identity(
                registry,
                &codex.unnamed,
                Some(thread.into()),
                codex.named.native_continuity.clone(),
                crate::host::agent_execution::IdentityPublication::Live,
            )
            .unwrap()
        };
        assert!(!confirm(&mut registry, &uuid::Uuid::new_v4().to_string()));
        assert_eq!(saved_chat_pane(&registry, codex.pane).1, None);
        let thread = codex.named.launch.session_id.clone().unwrap();
        assert!(confirm(&mut registry, &thread));
        assert_eq!(
            saved_chat_pane(&registry, codex.pane),
            (codex.named.clone(), Some(thread.clone()))
        );
        assert!(
            !confirm(&mut registry, &thread),
            "repeating changes nothing"
        );
    }

    #[test]
    fn late_identity_confirmation_keeps_a_stopped_agent_stopped() {
        use crate::host::agent_execution::{IdentityPublication, persist_confirmed_identity};

        let (mut registry, _directory, mut request) = fixture();
        let codex = unnamed_codex_agent(&mut registry, &mut request, "stopped-before-identity");
        let source = HostedSession::Chat(codex.unnamed.clone());
        assert!(registry.stop_agent_process(&source, 2).unwrap());

        assert!(
            !persist_confirmed_identity(
                &mut registry,
                &codex.unnamed,
                codex.named.launch.session_id,
                codex.named.native_continuity,
                IdentityPublication::Live,
            )
            .unwrap()
        );
        assert!(registry.agent_process_ended(codex.agent).unwrap());
    }

    /// A Claude conversation can be cleared or replaced under the same process,
    /// so a write dropping a Claude pane's ID stands, and neither the pane nor
    /// its agent's record gives the ID back.
    #[test]
    fn a_claude_pane_that_drops_its_conversation_is_not_given_it_back() {
        use crate::workspace_model::views::{Change, Scope};
        let (mut registry, _directory, request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let HostedSession::Chat(mut named) = source() else {
            unreachable!()
        };
        named.native_continuity =
            crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        registry
            .bind_agent(accepted.agent.id, None, HostedSession::Chat(named.clone()))
            .unwrap();
        let mut cleared = named.clone();
        cleared.launch.session_id = None;
        assert!(crate::chat::is_confirmed_identity_update(&cleared, &named));
        let scope = Scope::Channel(accepted.agent.channel().unwrap());
        let pane = crate::model::CardId::from_uuid(accepted.agent.id.as_uuid());
        registry
            .apply(&ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![chat_pane(pane, &cleared)],
                closed: vec![],
            })
            .unwrap();
        assert_eq!(saved_chat_pane(&registry, pane), (cleared.clone(), None));
        assert!(
            !registry.learn_saved_pane_identity(&named).unwrap(),
            "the agent's record does not name the pane's conversation"
        );
        assert_eq!(registry.save_agent_pane_identities().written, Vec::new());

        let view = registry.view_snapshot(&scope).unwrap().0.unwrap();
        let before = view.panes[0].clone();
        registry
            .apply(&ModelEdit::ChangeView {
                scope: scope.clone(),
                expected_revision: view.revision,
                operation: uuid::Uuid::new_v4(),
                change: Change::Update {
                    before: before.clone(),
                    pane: chat_pane(pane, &named),
                },
            })
            .unwrap();
        let view = registry.view_snapshot(&scope).unwrap().0.unwrap();
        registry
            .apply(&ModelEdit::ChangeView {
                scope: scope.clone(),
                expected_revision: view.revision,
                operation: uuid::Uuid::new_v4(),
                change: Change::Update {
                    before: view.panes[0].clone(),
                    pane: chat_pane(pane, &cleared),
                },
            })
            .unwrap();
        assert_eq!(saved_chat_pane(&registry, pane), (cleared, None));
    }

    /// The provider can name the thread while the launch is still pending,
    /// with a pane already showing that launch; binding saves the ID to both.
    #[test]
    fn binding_saves_an_identity_confirmed_during_the_pending_launch_to_the_pane() {
        let (mut registry, _directory, mut request) = fixture();
        if let Destination::New(spec) = &mut request.destination {
            spec.provider = Provider::Codex;
        }
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let unnamed = owned_codex();
        let mut named = with_thread(&unnamed, &uuid::Uuid::new_v4().to_string());
        named.native_continuity = crate::chat::NativeContinuity::Durable {
            provider_version: "0.157.1".into(),
        };
        let initial = HostedSession::Chat(unnamed.clone());
        registry
            .reserve_agent_launch(accepted.agent.id, &initial)
            .unwrap();
        let pane = crate::model::CardId::from_uuid(accepted.agent.id.as_uuid());
        registry
            .apply(&ModelEdit::SeedView {
                scope: crate::workspace_model::views::Scope::Channel(
                    accepted.agent.channel().unwrap(),
                ),
                panes: vec![chat_pane(pane, &unnamed)],
                closed: vec![],
            })
            .unwrap();
        registry
            .adopt_authenticated_agent_session(
                std::slice::from_ref(&initial),
                &HostedSession::Chat(named.clone()),
            )
            .unwrap();
        assert_eq!(saved_chat_pane(&registry, pane).1, None);
        let bound = registry
            .bind_agent(accepted.agent.id, None, initial)
            .unwrap();
        assert_eq!(bound.session, Some(HostedSession::Chat(named.clone())));
        let thread = named.launch.session_id.clone();
        assert_eq!(saved_chat_pane(&registry, pane), (named, thread));
    }

    /// A daemon start repairs the panes earlier daemons left without their
    /// open agent's ID, and leaves alone what is not that same process.
    #[test]
    fn start_saves_open_agents_ids_only_to_panes_showing_their_process() {
        let (mut registry, _directory, mut request) = fixture();
        let damaged = unnamed_codex_agent(&mut registry, &mut request, "damaged");
        let closed = unnamed_codex_agent(&mut registry, &mut request, "closed");
        let reproved = unnamed_codex_agent(&mut registry, &mut request, "reproved");
        let mut drafted = reproved.unnamed.clone();
        drafted.proof = None;
        for codex in [&damaged, &closed, &reproved] {
            registry
                .apply(&ModelEdit::SeedView {
                    scope: codex.scope.clone(),
                    panes: vec![chat_pane(codex.pane, &codex.unnamed)],
                    closed: vec![],
                })
                .unwrap();
            assert!(
                registry
                    .adopt_authenticated_agent_session(
                        &[HostedSession::Chat(codex.unnamed.clone())],
                        &HostedSession::Chat(codex.named.clone()),
                    )
                    .unwrap()
            );
            forget_pane_thread(&registry, codex.pane);
        }
        registry
            .db
            .execute(
                "UPDATE panes SET descriptor = ?2 WHERE id = ?1",
                params![
                    reproved.pane.to_string(),
                    serde_json::to_string(&crate::model::CardKind::Chat(drafted.clone())).unwrap()
                ],
            )
            .unwrap();
        let closed_pane = saved_chat_pane(&registry, closed.pane);
        registry
            .db
            .execute(
                "UPDATE agents SET closed = 1 WHERE id = ?1",
                [closed.agent.to_string()],
            )
            .unwrap();

        let saved = registry.save_agent_pane_identities();
        assert_eq!(
            saved,
            PaneIdentityWriteback {
                written: vec![damaged.unnamed.id],
                ..Default::default()
            }
        );
        let thread = damaged.named.launch.session_id.clone();
        assert_eq!(
            saved_chat_pane(&registry, damaged.pane),
            (damaged.named.clone(), thread)
        );
        assert_eq!(saved_chat_pane(&registry, closed.pane), closed_pane);
        assert_eq!(saved_chat_pane(&registry, reproved.pane), (drafted, None));
        // A later start finds nothing more to save.
        assert_eq!(
            registry.save_agent_pane_identities(),
            PaneIdentityWriteback::default()
        );
    }

    #[test]
    fn binding_preserves_identity_confirmed_during_pending_launch() {
        for provider in [Provider::Claude, Provider::Codex] {
            let (mut registry, _directory, request) = fixture();
            let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
            let HostedSession::Chat(mut initial) = source() else {
                unreachable!()
            };
            let confirmed = initial.launch.session_id.take().unwrap();
            if provider == Provider::Codex {
                initial.launch.provider = provider;
                initial.launch.recipe.program = "codex".into();
                initial.launch.recipe.arguments = vec!["--remote".into(), "unix://".into()];
                let proof = initial.proof.clone().unwrap();
                assert!(
                    initial
                        .claim_owned_codex_listener(std::path::Path::new("/run/fixture"), &proof)
                );
            } else {
                initial.native_continuity =
                    crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
            }
            let initial = HostedSession::Chat(initial);
            registry
                .reserve_agent_launch(accepted.agent.id, &initial)
                .unwrap();
            let mut learned = initial.clone();
            let HostedSession::Chat(chat) = &mut learned else {
                unreachable!()
            };
            chat.launch.session_id = Some(confirmed);
            if provider == Provider::Codex {
                chat.native_continuity = crate::chat::NativeContinuity::Durable {
                    provider_version: "0.157.1".into(),
                };
            }
            registry
                .adopt_authenticated_agent_session(std::slice::from_ref(&initial), &learned)
                .unwrap();
            // The startup reply was captured before the daemon persisted confirmation.
            let bound = registry
                .bind_agent(accepted.agent.id, None, initial)
                .unwrap();
            assert_eq!(bound.session, Some(learned));
        }
    }

    #[test]
    fn approved_directory_identity_survives_reopen_and_refuses_replacement() {
        let (mut registry, directory, request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let identity = crate::agent_execution::DirectoryIdentity::from_metadata(
            &std::fs::metadata(directory.path()).unwrap(),
        );
        registry
            .pin_agent_directory(accepted.agent.id, identity)
            .unwrap();
        let changed = crate::agent_execution::DirectoryIdentity {
            inode: identity.inode.wrapping_add(1),
            ..identity
        };
        assert!(
            registry
                .pin_agent_directory(accepted.agent.id, changed)
                .is_err()
        );
        drop(registry);
        let registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        assert_eq!(
            registry.agent_directory(accepted.agent.id).unwrap(),
            Some(identity)
        );
        let context = crate::chat::protocol::ExecutionContext::restored(identity);
        context.verify_directory(directory.path()).unwrap();
        let replacement = tempfile::tempdir().unwrap();
        assert!(context.verify_directory(replacement.path()).is_err());
    }

    /// #4327: the directory a new agent was checked in is recorded in the
    /// transaction that accepts it, so no accepted agent is without one, and a
    /// later start that judges another directory records that one instead.
    #[test]
    fn a_new_agents_directory_is_recorded_as_it_is_accepted() {
        let (mut registry, directory, request) = fixture();
        let identity = crate::agent_execution::DirectoryIdentity::from_metadata(
            &std::fs::metadata(directory.path()).unwrap(),
        );
        let accepted = registry
            .submit_agent_with_spec(&Origin::User, &request, None, Some(identity), None, 1)
            .unwrap();
        assert_eq!(
            registry.agent_directory(accepted.agent.id).unwrap(),
            Some(identity)
        );
        // Repeating the request accepts nothing new and records nothing.
        let other = crate::agent_execution::DirectoryIdentity {
            inode: identity.inode.wrapping_add(1),
            ..identity
        };
        let repeated = registry
            .submit_agent_with_spec(&Origin::User, &request, None, Some(other), None, 2)
            .unwrap();
        assert!(!repeated.created);
        assert_eq!(
            registry.agent_directory(accepted.agent.id).unwrap(),
            Some(identity)
        );
        registry
            .record_agent_directory(accepted.agent.id, other)
            .unwrap();
        assert_eq!(
            registry.agent_directory(accepted.agent.id).unwrap(),
            Some(other)
        );
    }

    /// A channel beside the agent's own, to move its pane into: worktree
    /// views take no new pane.
    fn other_channel(
        registry: &mut Registry,
        repository: &std::path::Path,
    ) -> crate::workspace_model::views::Scope {
        let id = ChannelId::new();
        registry
            .apply(&ModelEdit::CreateChannel {
                id,
                repository: repository.into(),
                title: "Other".into(),
                title_source: Default::default(),
                checkout: None,
            })
            .unwrap();
        crate::workspace_model::views::Scope::Channel(id)
    }

    fn fixture() -> (Registry, tempfile::TempDir, Submit) {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let directory = tempfile::tempdir_in(parent).unwrap();
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let repository = directory.path().to_owned();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: repository.clone(),
                name: "Fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let request = Submit {
            name: None,
            destination: Destination::New(Spec {
                provider: Provider::Claude,
                account: None,
                target: Target {
                    repository: repository.clone(),
                    directory: repository,
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            }),
            prompt: "Read the fixture".into(),
            idempotency_key: "first-request".into(),
        };
        (registry, directory, request)
    }

    /// A registry with a Git project of one linked worktree, and a request
    /// for an agent placed in the checkout at `path`.
    fn checkout_fixture() -> (
        Registry,
        tempfile::TempDir,
        crate::workspace_model::CheckoutFixture,
        impl Fn(&std::path::Path, &str) -> Submit,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let checkout = crate::workspace_model::CheckoutFixture::new();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: checkout.repository.clone(),
                name: "Fixture".into(),
                kind: ProjectKind::Git,
            })
            .unwrap();
        let repository = checkout.repository.clone();
        let request = move |path: &std::path::Path, key: &str| Submit {
            name: None,
            destination: Destination::New(Spec {
                provider: Provider::Claude,
                account: None,
                target: Target {
                    repository: repository.clone(),
                    directory: path.into(),
                    placement: Some(Placement::Worktree {
                        repository: repository.clone(),
                        path: path.into(),
                    }),
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            }),
            prompt: "Read the fixture".into(),
            idempotency_key: key.into(),
        };
        (registry, directory, checkout, request)
    }

    /// Worktree strips take no new pane, so an agent placed in a linked
    /// worktree, however its path is spelled, starts in that worktree's one
    /// channel, named after its branch; one placed in the main checkout
    /// starts a channel of its own, as one placed nowhere does.
    #[test]
    fn work_placed_in_a_worktree_starts_in_its_checkouts_channel() {
        let (mut registry, _directory, checkout, request) = checkout_fixture();
        let linked = registry
            .submit_agent(&Origin::User, &request(&checkout.linked, "linked"), 1)
            .unwrap();
        let channel = linked.agent.channel().expect("the worktree's channel");
        assert_eq!(
            linked.agent.spec.target.placement,
            Some(Placement::Channel(channel))
        );
        let alias = checkout.directory.path().join("alias");
        std::os::unix::fs::symlink(&checkout.linked, &alias).unwrap();
        for (path, key) in [(alias, "alias"), (checkout.linked.join("."), "dot")] {
            let again = registry
                .submit_agent(&Origin::User, &request(&path, key), 2)
                .unwrap();
            assert_eq!(again.agent.channel(), Some(channel), "{key}");
        }
        let model = registry.model().unwrap();
        assert_eq!(model.channels.len(), 1);
        assert_eq!(
            model.channels[0].checkout.as_deref(),
            Some(checkout.linked.as_path())
        );
        assert_eq!(model.channels[0].title, "feature");

        let main = registry
            .submit_agent(&Origin::User, &request(&checkout.main, "main"), 3)
            .unwrap();
        let own = main.agent.channel().expect("a channel of its own");
        let model = registry.model().unwrap();
        assert_eq!(model.channels.len(), 2);
        let own = model.channels.iter().find(|c| c.id == own).unwrap();
        assert_eq!(own.checkout, None);
        assert_eq!(own.title, "Read the fixture");
    }

    /// A placement in a directory that is no checkout of the project is
    /// refused, and the refusal leaves no channel behind.
    #[test]
    fn a_refused_worktree_placement_leaves_no_channel() {
        let (mut registry, _directory, checkout, request) = checkout_fixture();
        let elsewhere = tempfile::tempdir().unwrap();
        for path in [
            elsewhere.path().to_owned(),
            checkout.directory.path().join("gone"),
        ] {
            assert!(
                registry
                    .submit_agent(&Origin::User, &request(&path, "elsewhere"), 1)
                    .is_err(),
                "{path:?}"
            );
        }
        assert!(registry.model().unwrap().channels.is_empty());
    }

    #[test]
    fn implicit_agent_channel_is_created_once_through_retry_and_closes_with_its_project() {
        let (mut registry, directory, request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let channel = accepted.agent.channel().unwrap();
        let retried = registry.submit_agent(&Origin::User, &request, 2).unwrap();
        assert!(!retried.created);
        assert_eq!(retried.agent.id, accepted.agent.id);
        assert_eq!(retried.run.id, accepted.run.id);
        let model = registry.model().unwrap();
        assert_eq!(model.channels.len(), 1);
        assert_eq!(model.channels[0].id, channel);
        registry
            .apply(&ModelEdit::CloseProject {
                repository: directory.path().into(),
            })
            .unwrap();
        assert!(registry.model().unwrap().channels.is_empty());
    }

    #[test]
    fn failed_implicit_agent_acceptance_rolls_back_its_channel() {
        let (mut registry, _directory, request) = fixture();
        let before = registry.model().unwrap();
        registry
            .db
            .execute_batch(
                "CREATE TEMP TRIGGER refuse_run BEFORE INSERT ON main.agent_runs
             BEGIN SELECT RAISE(ABORT, 'fixture run failure'); END;",
            )
            .unwrap();
        let error = registry
            .submit_agent(&Origin::User, &request, 1)
            .unwrap_err();
        assert!(error.to_string().contains("fixture run failure"));
        let after = registry.model().unwrap();
        assert_eq!(after.sequence, before.sequence);
        assert!(after.channels.is_empty() && after.agents.is_empty());
        registry
            .db
            .execute_batch("DROP TRIGGER temp.refuse_run;")
            .unwrap();
        assert!(
            registry
                .submit_agent(&Origin::User, &request, 2)
                .unwrap()
                .created
        );
    }

    /// A new agent placed in the main checkout's strip starts in a channel of
    /// its own, with or without the strip; only an agent the startup repair
    /// left in a strip still needs that strip open for a follow-up.
    #[test]
    fn a_worktree_placement_starts_in_a_channel_and_follow_ups_need_the_open_strip() {
        let (mut registry, directory, mut request) = fixture();
        let scope = Placement::Worktree {
            repository: directory.path().into(),
            path: directory.path().into(),
        };
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.target.placement = Some(scope.clone());
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let channel = accepted.agent.channel().expect("a channel of its own");
        assert_eq!(registry.model().unwrap().channels.len(), 1);
        assert_eq!(registry.model().unwrap().channels[0].id, channel);

        registry
            .apply(&ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![],
                closed: vec![],
            })
            .unwrap();
        require_placement(&registry.db, &scope, directory.path()).unwrap();
        let foreign = tempfile::tempdir().unwrap();
        assert!(require_placement(&registry.db, &scope, foreign.path()).is_err());
        let missing = Placement::Worktree {
            repository: directory.path().into(),
            path: directory.path().join("missing-view"),
        };
        assert!(require_placement(&registry.db, &missing, directory.path()).is_err());
        registry
            .db
            .execute(
                "DELETE FROM view_scopes WHERE id=?1",
                [super::super::views::store::scope_id(&registry.db, &scope)
                    .unwrap()
                    .unwrap()],
            )
            .unwrap();
        assert!(
            require_placement(&registry.db, &scope, directory.path()).is_err(),
            "a removed view is never resurrected by a follow-up"
        );
        let mut retry = request.clone();
        retry.idempotency_key = "missing-view".into();
        let Destination::New(spec) = &mut retry.destination else {
            unreachable!()
        };
        spec.target.placement = Some(missing);
        assert!(registry.submit_agent(&Origin::User, &retry, 2).is_err());
        assert_eq!(registry.model().unwrap().agents.len(), 1);
        assert_eq!(registry.model().unwrap().channels.len(), 1);
    }

    #[test]
    fn durable_legacy_channel_records_preserve_retry_identity_after_reopen() {
        let (mut registry, directory, request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let mut old_agent = serde_json::to_value(&accepted.agent).unwrap();
        old_agent.as_object_mut().unwrap().remove("placement");
        old_agent["channel"] = serde_json::to_value(accepted.agent.channel().unwrap()).unwrap();
        old_agent["spec"]["target"]
            .as_object_mut()
            .unwrap()
            .remove("placement");
        old_agent["spec"]["target"]["channel"] = serde_json::Value::Null;
        let mut old_request = serde_json::to_value(&request).unwrap();
        let target = &mut old_request["destination"]["New"]["target"];
        target.as_object_mut().unwrap().remove("placement");
        target["channel"] = serde_json::Value::Null;
        registry
            .db
            .execute(
                "UPDATE agents SET record=?2 WHERE id=?1",
                params![accepted.agent.id.to_string(), old_agent.to_string()],
            )
            .unwrap();
        registry
            .db
            .execute(
                "UPDATE agent_runs SET request=?2 WHERE id=?1",
                params![accepted.run.id.to_string(), old_request.to_string()],
            )
            .unwrap();
        drop(registry);
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let retried = registry.submit_agent(&Origin::User, &request, 2).unwrap();
        assert!(!retried.created);
        assert_eq!(retried.agent, accepted.agent);
        assert_eq!(retried.run.id, accepted.run.id);
        assert_eq!(registry.model().unwrap().channels.len(), 1);
    }

    #[test]
    fn legacy_registry_migrates_names_and_enforces_uniqueness_at_the_store() {
        let (mut registry, _directory, request) = fixture();
        let first = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let mut legacy = serde_json::to_value(&first.agent).unwrap();
        legacy.as_object_mut().unwrap().remove("name");
        registry
            .db
            .execute(
                "UPDATE agents SET record=?2 WHERE id=?1",
                params![first.agent.id.to_string(), legacy.to_string()],
            )
            .unwrap();
        let legacy = super::super::automation_proposals::published_fixture_from_rows(&registry, 9);
        drop(registry);
        let mut registry = Registry::at(&legacy).unwrap();
        assert_eq!(registry.agent(first.agent.id).unwrap().name, None);
        let mut named = request;
        named.name = Some("reviewer".into());
        named.idempotency_key = "named".into();
        let named = registry.submit_agent(&Origin::User, &named, 2).unwrap();
        let mut changed = first.agent;
        changed.name = named.agent.name;
        assert!(
            registry
                .db
                .execute(
                    "UPDATE agents SET record=?2 WHERE id=?1",
                    params![changed.id.to_string(), encode(&changed).unwrap()]
                )
                .is_err()
        );
        assert_eq!(registry.agent(changed.id).unwrap().name, None);
    }

    #[test]
    fn invalid_names_are_rejected_before_acceptance() {
        let (mut registry, _directory, mut request) = fixture();
        for name in [
            "",
            "Reviewer",
            "1reviewer",
            "two words",
            "équipe",
            "../reviewer",
            "abcdef00-0000-4000-8000-000000000001",
            &"x".repeat(65),
        ] {
            request.name = Some(name.into());
            assert!(
                registry.submit_agent(&Origin::User, &request, 1).is_err(),
                "{name:?}"
            );
        }
        assert!(registry.agents(None).unwrap().is_empty());
        request.name = Some("reviewer-2_api".into());
        assert!(registry.submit_agent(&Origin::User, &request, 2).is_ok());
    }

    #[test]
    fn an_unnamed_agent_is_labelled_by_its_task_alone() {
        // `cagents agent spawn` without `--name`, as the website scene's
        // Codex chat is started: its panes and chips read as its task, not
        // as the placeholder "an agent · task".
        let (mut registry, _directory, mut request) = fixture();
        request.prompt = "Add a regression test for the refresh race.\nThen run it".into();
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        assert_eq!(
            registry.agent_labels().unwrap(),
            vec![(
                accepted.agent.id,
                "Add a regression test for the refresh race".into()
            )]
        );
    }

    #[test]
    fn unloaded_agent_labels_use_the_first_accepted_task_and_survive_reconnect() {
        use crate::workspace_model::metadata::{Query, Reply};

        let (mut registry, directory, mut request) = fixture();
        request.name = Some("reviewer".into());
        request.prompt = "Review the one-row cards\nCheck the narrow layout too".into();
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        assert!(accepted.agent.session.is_none());
        assert!(registry.model().unwrap().views.is_empty());
        let expected = vec![(
            accepted.agent.id,
            "reviewer · Review the one-row cards".into(),
        )];
        assert_eq!(registry.agent_labels().unwrap(), expected);

        request.name = None;
        request.destination = Destination::Existing(accepted.agent.id);
        request.idempotency_key = "follow-up".into();
        request.prompt = "A later task does not rename the agent".into();
        registry.submit_agent(&Origin::User, &request, 2).unwrap();
        drop(registry);

        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        assert_eq!(registry.agent_labels().unwrap(), expected);
        let identity = registry.model().unwrap().identity;
        assert_eq!(
            registry.metadata(Query::AgentLabels).unwrap(),
            Reply::AgentLabels {
                identity,
                labels: expected,
            }
        );
        for run in registry.unfinished_agent_runs(accepted.agent.id).unwrap() {
            registry.cancel_agent_run_at_close(&run, 3).unwrap();
        }
        registry
            .close_agent(&Origin::User, accepted.agent.id)
            .unwrap();
        assert!(registry.agent_labels().unwrap().is_empty());
    }

    #[test]
    fn names_are_durable_owner_scoped_retry_stable_and_reusable_after_close() {
        let (mut registry, directory, mut request) = fixture();
        request.name = Some("reviewer".into());
        let first = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        assert!(registry.claim_agent_dispatch(&first, 1).unwrap());
        assert_eq!(first.agent.name.as_deref(), Some("reviewer"));
        assert_eq!(
            registry
                .submit_agent(&Origin::User, &request, 2)
                .unwrap()
                .agent
                .id,
            first.agent.id
        );
        request.idempotency_key = "second".into();
        let before = registry.model().unwrap();
        assert!(
            registry
                .submit_agent(&Origin::User, &request, 3)
                .unwrap_err()
                .to_string()
                .contains("named reviewer")
        );
        assert_eq!(
            registry.model().unwrap(),
            before,
            "name rejection reserves no channel or capacity"
        );
        let other = Origin::Automation {
            id: uuid::Uuid::new_v4(),
        };
        assert!(registry.submit_agent(&other, &request, 4).is_ok());
        drop(registry);
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        assert_eq!(registry.agent(first.agent.id).unwrap().name, request.name);
        assert!(registry.submit_agent(&Origin::User, &request, 5).is_err());
        registry.interrupt_unproven_agent_runs(6).unwrap();
        registry.close_agent(&Origin::User, first.agent.id).unwrap();
        let replacement = registry.submit_agent(&Origin::User, &request, 7).unwrap();
        assert_ne!(replacement.agent.id, first.agent.id);
        assert_eq!(replacement.agent.name, request.name);
        let mut legacy = serde_json::to_value(&request).unwrap();
        legacy.as_object_mut().unwrap().remove("name");
        assert_eq!(serde_json::from_value::<Submit>(legacy).unwrap().name, None);
        let mut legacy = serde_json::to_value(&first.agent).unwrap();
        legacy.as_object_mut().unwrap().remove("name");
        assert_eq!(serde_json::from_value::<Agent>(legacy).unwrap().name, None);
    }

    #[test]
    fn failed_acceptance_rolls_back_its_fresh_channel_and_capacity_reservation() {
        let (mut registry, _directory, request) = fixture();
        let before = registry.model().unwrap();
        registry
            .db
            .execute_batch(
                "CREATE TRIGGER refuse_run BEFORE INSERT ON agent_runs
             BEGIN SELECT RAISE(ABORT, 'fixture write failure'); END;",
            )
            .unwrap();
        assert!(
            registry
                .submit_agent(&Origin::User, &request, 10)
                .unwrap_err()
                .to_string()
                .contains("fixture write failure")
        );
        assert_eq!(registry.model().unwrap(), before);
        assert_eq!(
            registry
                .db
                .query_row("SELECT count(*) FROM agents", [], |row| row
                    .get::<_, u64>(0))
                .unwrap(),
            0
        );
        registry
            .db
            .execute_batch("DROP TRIGGER refuse_run")
            .unwrap();
        assert!(
            registry
                .submit_agent(&Origin::User, &request, 20)
                .unwrap()
                .created
        );
    }

    #[test]
    fn future_registry_schema_is_refused_without_modifying_it() {
        let (registry, directory, _) = fixture();
        let future_version = super::super::SCHEMA_VERSION + 1;
        registry
            .db
            .pragma_update(None, "user_version", future_version)
            .unwrap();
        drop(registry);
        let path = directory.path().join("model.sqlite3");
        let error = Registry::at(&path)
            .err()
            .expect("future schema must be refused");
        assert!(error.contains("newer"));
        let db = Connection::open(path).unwrap();
        assert_eq!(
            db.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .unwrap(),
            future_version
        );
    }

    #[test]
    fn acceptance_is_durable_and_retries_do_not_create_another_channel_or_run() {
        let (mut registry, directory, mut request) = fixture();
        assert_eq!(
            registry
                .db
                .pragma_query_value(None, "synchronous", |row| row.get::<_, i64>(0))
                .unwrap(),
            2
        );
        let accepted = registry.submit_agent(&Origin::User, &request, 10).unwrap();
        assert!(accepted.created);
        assert_eq!(accepted.run.state, State::Accepted);
        drop(registry);
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        assert_eq!(
            registry
                .db
                .pragma_query_value(None, "synchronous", |row| row.get::<_, i64>(0))
                .unwrap(),
            2
        );
        let retried = registry.submit_agent(&Origin::User, &request, 20).unwrap();
        assert!(!retried.created);
        assert_eq!(retried.agent, accepted.agent);
        assert_eq!(retried.run, accepted.run);
        assert_eq!(registry.model().unwrap().channels.len(), 1);
        request.prompt = "Different effects".into();
        assert!(
            registry
                .submit_agent(&Origin::User, &request, 30)
                .unwrap_err()
                .to_string()
                .contains("different")
        );
        assert_eq!(registry.model().unwrap().channels.len(), 1);
    }

    #[test]
    fn committed_dispatch_claim_is_once_only_and_restart_never_reauthorizes_it() {
        let (mut registry, directory, request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 10).unwrap();
        assert!(registry.claim_agent_dispatch(&accepted, 11).unwrap());
        assert!(!registry.claim_agent_dispatch(&accepted, 12).unwrap());
        drop(registry);
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        assert!(!registry.claim_agent_dispatch(&accepted, 13).unwrap());
        registry.interrupt_unproven_agent_runs(14).unwrap();
        assert_eq!(
            registry.agent_run(accepted.run.id).unwrap().state,
            State::Interrupted
        );
        assert!(registry.claim_agent_dispatch(&accepted, 15).is_err());
        let retry = registry.submit_agent(&Origin::User, &request, 16).unwrap();
        assert!(!retry.created);
        assert!(!registry.claim_agent_dispatch(&retry, 17).unwrap());
    }

    #[test]
    fn rejected_capacity_and_missing_channel_leave_no_partial_acceptance() {
        let (mut registry, _directory, mut request) = fixture();
        for index in 0..concurrency::DEFAULT_PER_CALLER {
            request.idempotency_key = index.to_string();
            registry.submit_agent(&Origin::User, &request, 10).unwrap();
        }
        let model = registry.model().unwrap();
        request.idempotency_key = "over-limit".into();
        assert!(
            registry
                .submit_agent(&Origin::User, &request, 20)
                .unwrap_err()
                .to_string()
                .contains("concurrency")
        );
        assert_eq!(registry.model().unwrap(), model);
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.target.placement = Some(Placement::Channel(ChannelId::new()));
        assert!(
            registry
                .submit_agent(
                    &Origin::Automation {
                        id: uuid::Uuid::new_v4()
                    },
                    &request,
                    20
                )
                .unwrap_err()
                .to_string()
                .contains("channel")
        );
        assert_eq!(registry.model().unwrap(), model);
    }

    fn finish_capacity_run(registry: &mut Registry, accepted: &Accepted) -> Run {
        let running = registry
            .update_agent_run(
                accepted.run.id,
                accepted.run.revision,
                Update::Started {
                    provider_key: format!("fixture-turn-{}", accepted.run.id),
                },
                20,
            )
            .unwrap();
        registry
            .update_agent_run(
                running.id,
                running.revision,
                Update::Finished {
                    state: State::Succeeded,
                    result: Default::default(),
                },
                30,
            )
            .unwrap()
    }

    fn capacity_child_origin(registry: &mut Registry) -> Origin {
        let authority = registry.register_agent_authority(&source()).unwrap();
        let origin = registry.execution_origin(&authority).unwrap();
        assert!(matches!(origin, Origin::Child { .. }));
        origin
    }

    #[test]
    fn user_retains_100_completed_conversations_with_names_ownership_and_retries() {
        let (mut registry, directory, mut request) = fixture();
        let origin = registry.execution_origin(&Authority::default()).unwrap();
        assert_eq!(origin, Origin::User);
        let mut completed = Vec::new();
        let mut first_request = None;
        for index in 0..100 {
            request.idempotency_key = format!("user-{index}");
            request.name = Some(format!("conversation-{index}"));
            let accepted = registry.submit_agent(&origin, &request, 10).unwrap();
            assert!(accepted.created);
            let finished = finish_capacity_run(&mut registry, &accepted);
            if index == 0 {
                first_request = Some(request.clone());
            }
            completed.push((accepted.agent, finished));
        }
        drop(registry);
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        assert_eq!(registry.agents(Some(&origin)).unwrap().len(), 100);
        assert_eq!(registry.model().unwrap().channels.len(), 100);
        for (agent, run) in &completed {
            assert!(!agent.closed);
            assert_eq!(agent.origin, Origin::User);
            assert_eq!(registry.agent(agent.id).unwrap(), *agent);
            assert_eq!(registry.agent_run(run.id).unwrap(), *run);
            assert_eq!(run.state, State::Succeeded);
        }
        let first_request = first_request.unwrap();
        let retried = registry.submit_agent(&origin, &first_request, 40).unwrap();
        assert!(!retried.created);
        assert_eq!(retried.agent, completed[0].0);
        assert_eq!(retried.run, completed[0].1);
        let before = registry.model().unwrap();
        let mut changed = first_request.clone();
        changed.prompt = "Different work".into();
        assert!(
            registry
                .submit_agent(&origin, &changed, 41)
                .unwrap_err()
                .to_string()
                .contains("idempotency")
        );
        let mut duplicate_name = first_request;
        duplicate_name.idempotency_key = "duplicate-name".into();
        assert!(
            registry
                .submit_agent(&origin, &duplicate_name, 42)
                .unwrap_err()
                .to_string()
                .contains("named conversation-0")
        );
        let child = capacity_child_origin(&mut registry);
        let foreign = Submit {
            name: None,
            destination: Destination::Existing(completed[0].0.id),
            prompt: "Foreign caller".into(),
            idempotency_key: "foreign".into(),
        };
        assert!(
            registry
                .submit_agent(&child, &foreign, 43)
                .unwrap_err()
                .to_string()
                .contains("does not own")
        );
        assert_eq!(registry.model().unwrap(), before);
        assert_eq!(registry.agents(Some(&origin)).unwrap().len(), 100);
    }

    #[test]
    fn child_keeps_64_open_conversation_limit_after_completion() {
        let (mut registry, _directory, mut request) = fixture();
        let origin = capacity_child_origin(&mut registry);
        let mut last = None;
        for index in 0..MAX_CHILDREN {
            request.idempotency_key = format!("delegated-{index}");
            let accepted = registry.submit_agent(&origin, &request, 10).unwrap();
            finish_capacity_run(&mut registry, &accepted);
            last = Some(accepted.agent.id);
        }
        let retry = registry.submit_agent(&origin, &request, 40).unwrap();
        assert!(!retry.created);
        assert_eq!(Some(retry.agent.id), last);
        let before = registry.model().unwrap();
        request.idempotency_key = "delegated-over-limit".into();
        assert!(
            registry
                .submit_agent(&origin, &request, 41)
                .unwrap_err()
                .to_string()
                .contains("child limit")
        );
        assert_eq!(registry.agents(Some(&origin)).unwrap().len(), MAX_CHILDREN);
        assert_eq!(registry.model().unwrap(), before);
        assert!(
            registry
                .agents(Some(&origin))
                .unwrap()
                .iter()
                .all(|agent| !agent.closed)
        );
        // A full delegated scope does not consume the user's open quota.
        assert!(
            registry
                .submit_agent(&Origin::User, &request, 42)
                .unwrap()
                .created
        );
    }

    #[test]
    fn every_origin_keeps_eight_concurrent_or_uncertain_runs() {
        for kind in 0..3 {
            let (mut registry, _directory, mut request) = fixture();
            let origin = match kind {
                0 => registry.execution_origin(&Authority::default()).unwrap(),
                1 => capacity_child_origin(&mut registry),
                _ => Origin::Automation {
                    id: uuid::Uuid::new_v4(),
                },
            };
            let mut holders = Vec::new();
            for index in 0..concurrency::DEFAULT_PER_CALLER {
                request.idempotency_key = format!("active-{index}");
                let accepted = registry.submit_agent(&origin, &request, 10).unwrap();
                holders.push(Holder {
                    agent: accepted.agent.id,
                    run: accepted.run.id,
                    state: [
                        State::Accepted,
                        State::Running,
                        State::Waiting,
                        State::Interrupted,
                    ][index % 4],
                });
                match index % 4 {
                    0 => {} // Accepted work still has an owner.
                    1 | 2 => {
                        let run = registry
                            .update_agent_run(
                                accepted.run.id,
                                1,
                                Update::Started {
                                    provider_key: format!("turn-{index}"),
                                },
                                11,
                            )
                            .unwrap();
                        if index % 4 == 2 {
                            registry
                                .update_agent_run(run.id, run.revision, Update::Waiting, 12)
                                .unwrap();
                        }
                    }
                    _ => {
                        registry
                            .update_agent_run(
                                accepted.run.id,
                                1,
                                Update::Finished {
                                    state: State::Interrupted,
                                    result: Default::default(),
                                },
                                12,
                            )
                            .unwrap();
                    }
                }
            }
            assert!(
                !registry
                    .submit_agent(&origin, &request, 15)
                    .unwrap()
                    .created
            );
            let before = registry.model().unwrap();
            request.idempotency_key = "ninth".into();
            let AcceptanceError::LimitReached(refusal) =
                registry.submit_agent(&origin, &request, 20).unwrap_err()
            else {
                panic!("the ninth run is refused for the caller's limit");
            };
            assert_eq!(
                refusal,
                LimitReached {
                    scope: concurrency::Scope::Caller,
                    running: concurrency::DEFAULT_PER_CALLER,
                    limit: concurrency::DEFAULT_PER_CALLER,
                    yours: concurrency::DEFAULT_PER_CALLER,
                    holders,
                }
            );
            assert_eq!(registry.model().unwrap(), before);
            assert_eq!(
                registry.agents(Some(&origin)).unwrap().len(),
                concurrency::DEFAULT_PER_CALLER
            );
        }
    }

    #[test]
    fn global_32_run_limit_spans_user_child_and_automation_origins() {
        let (mut registry, _directory, mut request) = fixture();
        let origins = [
            registry.execution_origin(&Authority::default()).unwrap(),
            capacity_child_origin(&mut registry),
            capacity_child_origin(&mut registry),
            Origin::Automation {
                id: uuid::Uuid::new_v4(),
            },
        ];
        let mut first = None;
        for (scope, origin) in origins.iter().enumerate() {
            for index in 0..concurrency::DEFAULT_PER_CALLER {
                request.idempotency_key = format!("global-{scope}-{index}");
                let accepted = registry.submit_agent(origin, &request, 10).unwrap();
                if first.is_none() {
                    first = Some(accepted);
                }
            }
        }
        assert_eq!(
            registry.agents(None).unwrap().len(),
            concurrency::DEFAULT_TOTAL
        );
        let other = Origin::Automation {
            id: uuid::Uuid::new_v4(),
        };
        let before = registry.model().unwrap();
        request.idempotency_key = "global-over-limit".into();
        let AcceptanceError::LimitReached(refusal) =
            registry.submit_agent(&other, &request, 20).unwrap_err()
        else {
            panic!("the 33rd run is refused for the global limit");
        };
        assert_eq!(refusal.scope, concurrency::Scope::Global);
        assert_eq!(refusal.running, concurrency::DEFAULT_TOTAL);
        assert_eq!(refusal.limit, concurrency::DEFAULT_TOTAL);
        // The other callers' runs are counted, not named.
        assert_eq!(refusal.yours, 0);
        assert!(refusal.holders.is_empty());
        assert_eq!(registry.model().unwrap(), before);
        finish_capacity_run(&mut registry, &first.unwrap());
        assert!(registry.submit_agent(&other, &request, 40).unwrap().created);
        // Completed conversation remains open alongside the 32 owned runs.
        assert_eq!(
            registry.agents(None).unwrap().len(),
            concurrency::DEFAULT_TOTAL + 1
        );
    }

    /// An agent whose run was interrupted stands at that run, though a
    /// prompt queued behind it is later: the interrupted run keeps its slot
    /// and the agent waits for an acknowledgment. This is what
    /// `agent close --interrupted` looks for.
    #[test]
    fn an_interrupted_run_is_where_its_agent_stands_despite_a_later_queued_run() {
        let (mut registry, _directory, request) = fixture();
        let head = registry.submit_agent(&Origin::User, &request, 10).unwrap();
        let follow_up = Submit {
            name: None,
            destination: Destination::Existing(head.agent.id),
            prompt: "after".into(),
            idempotency_key: "queued-behind".into(),
        };
        let queued = registry
            .submit_agent(&Origin::User, &follow_up, 11)
            .unwrap();
        assert_eq!(
            registry.standing_agent_run(head.agent.id).unwrap().id,
            queued.run.id
        );
        registry
            .update_agent_run(
                head.run.id,
                1,
                Update::Finished {
                    state: State::Interrupted,
                    result: Default::default(),
                },
                12,
            )
            .unwrap();
        assert_eq!(
            registry.latest_agent_run(head.agent.id).unwrap().id,
            queued.run.id
        );
        let standing = registry.standing_agent_run(head.agent.id).unwrap();
        assert_eq!(
            (standing.id, standing.state),
            (head.run.id, State::Interrupted)
        );
        assert!(registry.agent_has_unverified_run(head.agent.id).unwrap());
    }

    /// A run an update stopped after its dispatcher claimed it, but before
    /// its provider started it, goes back to its place in the queue at
    /// whichever daemon serves next, unsent and without acknowledgment, and
    /// its queue stays queued behind it.
    #[test]
    fn a_run_an_update_stopped_before_it_started_goes_back_to_its_queue() {
        let (mut registry, _directory, spawn) = fixture();
        let head = registry.submit_agent(&Origin::User, &spawn, 10).unwrap();
        let agent = head.agent.id;
        let queued = registry
            .submit_agent(&Origin::User, &follow_up(agent, "behind"), 11)
            .unwrap();
        // Nothing was sent yet, so the update holds it like the rest.
        assert_eq!(registry.mark_update_suspension(agent, 11).unwrap(), None);
        assert!(registry.claim_agent_dispatch(&head, 12).unwrap());
        for _ in 0..2 {
            assert_eq!(
                registry.mark_update_suspension(agent, 13).unwrap(),
                Some(head.run.id)
            );
        }
        // The other unexplained loss still needs someone to look.
        let (mut other, _other_directory, other_spawn) = fixture();
        let lost = other.submit_agent(&Origin::User, &other_spawn, 10).unwrap();
        assert!(other.claim_agent_dispatch(&lost, 12).unwrap());
        other.interrupt_unproven_agent_runs(14).unwrap();
        assert_eq!(
            other.agent_run(lost.run.id).unwrap().state,
            State::Interrupted
        );
        assert!(other.agent_has_unverified_run(lost.agent.id).unwrap());

        registry.interrupt_unproven_agent_runs(14).unwrap();
        let requeued = registry.agent_run(head.run.id).unwrap();
        assert_eq!(requeued.state, State::Accepted);
        assert_eq!(requeued.result.diagnostic, None);
        assert!(registry.agent_run_is_queued(head.run.id).unwrap());
        // It is sent as itself, not to carry on a turn it never had.
        assert!(!resumes_after_update(&registry.db, head.run.id).unwrap());
        assert!(!registry.agent_has_unverified_run(agent).unwrap());
        assert!(registry.agent_run_is_queued(queued.run.id).unwrap());
        assert_eq!(
            registry.run_ahead_of(queued.run.id).unwrap(),
            Some(head.run.id)
        );
        assert_eq!(update_suspension(&registry.db, head.run.id).unwrap(), None);
        // A later daemon finds it as any queued run.
        registry.interrupt_unproven_agent_runs(15).unwrap();
        assert_eq!(registry.agent_run(head.run.id).unwrap(), requeued);
    }

    /// A run an update stopped before its provider reported starting it,
    /// in a conversation whose retained helper may have taken its prompt,
    /// goes back to its queue only when the next daemon adopted that helper,
    /// which then owns it if it took it. One whose helper the next daemon
    /// could not adopt ends unconfirmed instead of going twice, and the
    /// queue behind it goes on.
    #[test]
    fn a_run_whose_retained_helper_was_not_adopted_is_not_sent_again() {
        for adopted in [false, true] {
            let (mut registry, _directory, spawn) = fixture();
            let head = registry.submit_agent(&Origin::User, &spawn, 10).unwrap();
            let agent = head.agent.id;
            let queued = registry
                .submit_agent(&Origin::User, &follow_up(agent, "behind"), 11)
                .unwrap();
            let mut retained = source();
            let HostedSession::Chat(chat) = &mut retained else {
                unreachable!()
            };
            chat.native_continuity =
                crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
            assert!(chat.has_valid_native_continuity());
            assert!(registry.claim_agent_dispatch(&head, 12).unwrap());
            registry.bind_agent(agent, None, retained.clone()).unwrap();
            assert_eq!(
                registry.mark_update_suspension(agent, 13).unwrap(),
                Some(head.run.id)
            );

            // The adopted helper owns no run: it never took the prompt.
            let adoption = Retained {
                runs: Vec::new(),
                actors: if adopted { vec![retained] } else { Vec::new() },
            };
            registry
                .interrupt_unproven_agent_runs_except(14, &adoption)
                .unwrap();
            let run = registry.agent_run(head.run.id).unwrap();
            if adopted {
                assert_eq!(run.state, State::Accepted, "{run:?}");
                assert!(registry.agent_run_is_queued(head.run.id).unwrap());
                assert_eq!(
                    registry.run_ahead_of(queued.run.id).unwrap(),
                    Some(head.run.id)
                );
            } else {
                assert_eq!(run.state, State::Cancelled, "{run:?}");
                assert_eq!(
                    run.result.diagnostic.as_deref(),
                    Some(STOPPED_FOR_UPDATE_UNCONFIRMED)
                );
                assert!(!registry.agent_run_is_queued(head.run.id).unwrap());
                assert_eq!(registry.run_ahead_of(queued.run.id).unwrap(), None);
            }
            assert!(registry.agent_run_is_queued(queued.run.id).unwrap());
            assert!(!registry.agent_has_unverified_run(agent).unwrap());
        }
    }

    /// Its owner interrupted the agent, and with it a run an update stopped
    /// before its provider started it, before the daemon was lost. The next
    /// daemon does not send that run: it ends stopped, and the queue goes on.
    #[test]
    fn a_run_its_owner_interrupted_before_the_daemon_was_lost_stays_stopped() {
        let (mut registry, _directory, spawn) = fixture();
        let head = registry.submit_agent(&Origin::User, &spawn, 10).unwrap();
        let agent = head.agent.id;
        let queued = registry
            .submit_agent(&Origin::User, &follow_up(agent, "behind"), 11)
            .unwrap();
        assert!(registry.claim_agent_dispatch(&head, 12).unwrap());
        assert_eq!(
            registry.mark_update_suspension(agent, 13).unwrap(),
            Some(head.run.id)
        );
        assert!(
            registry
                .forgo_update_continuations(agent, 14)
                .unwrap()
                .stopping
        );

        registry.interrupt_unproven_agent_runs(15).unwrap();
        let stopped = registry.agent_run(head.run.id).unwrap();
        assert_eq!(stopped.state, State::Cancelled, "{stopped:?}");
        assert!(!registry.agent_run_is_queued(head.run.id).unwrap());
        assert!(!registry.agent_has_unverified_run(agent).unwrap());
        assert!(registry.agent_run_is_queued(queued.run.id).unwrap());
        assert_eq!(registry.run_ahead_of(queued.run.id).unwrap(), None);
    }

    /// The provider's own report that the turn stopped says the update did
    /// it; a refused stop leaves the run as any other.
    #[test]
    fn an_update_suspension_explains_the_reported_stop_and_ends_with_its_run() {
        let (mut registry, _directory, spawn) = fixture();
        let head = registry.submit_agent(&Origin::User, &spawn, 10).unwrap();
        let agent = head.agent.id;
        assert!(registry.claim_agent_dispatch(&head, 11).unwrap());
        let claimed = registry.agent_run(head.run.id).unwrap();
        let started = registry
            .update_agent_run(
                head.run.id,
                claimed.revision,
                Update::Started {
                    provider_key: "turn".into(),
                },
                12,
            )
            .unwrap();
        assert_eq!(
            registry.mark_update_suspension(agent, 13).unwrap(),
            Some(head.run.id)
        );
        registry.clear_update_suspension(head.run.id).unwrap();
        assert_eq!(update_suspension(&registry.db, head.run.id).unwrap(), None);
        registry.mark_update_suspension(agent, 14).unwrap();
        let stopped = registry
            .update_agent_run(
                head.run.id,
                started.revision,
                Update::Finished {
                    state: State::Cancelled,
                    result: ResultSummary::default(),
                },
                15,
            )
            .unwrap();
        assert_eq!(
            stopped.result.diagnostic.as_deref(),
            Some(STOPPED_FOR_UPDATE)
        );
        assert_eq!(update_suspension(&registry.db, head.run.id).unwrap(), None);
    }

    /// A turn the update carries to the next daemon with no way to record
    /// its end settles there without blocking the queue; a source that
    /// refuses to prepare withdraws the mark and the run stays as any other.
    #[test]
    fn a_run_an_update_carried_settles_without_blocking_its_queue() {
        let (mut registry, _directory, spawn) = fixture();
        let head = registry.submit_agent(&Origin::User, &spawn, 10).unwrap();
        let agent = head.agent.id;
        let queued = registry
            .submit_agent(&Origin::User, &follow_up(agent, "behind"), 11)
            .unwrap();
        let carry = [(head.run.id, UpdateSuspension::Carried)];
        // Not yet running: nothing is carried.
        assert!(
            registry
                .mark_update_carried_runs(&carry, 11)
                .unwrap()
                .is_empty()
        );
        assert_eq!(update_suspension(&registry.db, head.run.id).unwrap(), None);
        assert!(registry.claim_agent_dispatch(&head, 12).unwrap());
        let claimed = registry.agent_run(head.run.id).unwrap();
        registry
            .update_agent_run(
                head.run.id,
                claimed.revision,
                Update::Started {
                    provider_key: "turn".into(),
                },
                12,
            )
            .unwrap();
        let marked = registry.mark_update_carried_runs(&carry, 13).unwrap();
        assert_eq!(marked, [head.run.id]);
        assert_eq!(
            update_suspension(&registry.db, head.run.id).unwrap(),
            Some(UpdateSuspension::Carried)
        );
        registry.clear_update_carried_runs(&marked).unwrap();
        assert_eq!(update_suspension(&registry.db, head.run.id).unwrap(), None);
        // A run whose process the update stops is marked as stopped.
        let stop = [(head.run.id, UpdateSuspension::Stopped)];
        let marked = registry.mark_update_carried_runs(&stop, 13).unwrap();
        assert_eq!(
            update_suspension(&registry.db, head.run.id).unwrap(),
            Some(UpdateSuspension::Stopped)
        );
        registry.clear_update_carried_runs(&marked).unwrap();
        assert_eq!(update_suspension(&registry.db, head.run.id).unwrap(), None);
        // A stop the update made stays a stop when it later carries the run.
        registry.mark_update_suspension(agent, 13).unwrap();
        let marked = registry.mark_update_carried_runs(&carry, 13).unwrap();
        assert!(marked.is_empty());
        registry.clear_update_carried_runs(&marked).unwrap();
        assert_eq!(
            update_suspension(&registry.db, head.run.id).unwrap(),
            Some(UpdateSuspension::Stopped)
        );
        registry.clear_update_suspension(head.run.id).unwrap();
        registry.mark_update_carried_runs(&carry, 13).unwrap();

        registry.interrupt_unproven_agent_runs(14).unwrap();
        let carried = registry.agent_run(head.run.id).unwrap();
        assert_eq!(carried.state, State::Cancelled);
        assert_eq!(
            carried.result.diagnostic.as_deref(),
            Some(CARRIED_THROUGH_UPDATE)
        );
        assert!(!registry.agent_has_unverified_run(agent).unwrap());
        assert!(registry.agent_run_is_queued(queued.run.id).unwrap());
    }

    /// An older daemon has no marks, and settles what remains running as
    /// it always did.
    #[test]
    fn downgrading_drops_update_suspensions() {
        let (mut registry, directory, spawn) = fixture();
        let head = registry.submit_agent(&Origin::User, &spawn, 10).unwrap();
        assert!(registry.claim_agent_dispatch(&head, 11).unwrap());
        registry
            .mark_update_suspension(head.agent.id, 12)
            .unwrap()
            .unwrap();
        drop(registry);
        let path = directory.path().join("model.sqlite3");
        assert_eq!(
            super::super::schema::downgrade(&path, 38).unwrap(),
            Some(super::super::SCHEMA_VERSION)
        );
        let db = Connection::open(&path).unwrap();
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM sqlite_schema WHERE name LIKE 'agent_run_update_suspension%'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
        drop(db);
        let mut registry = Registry::at(&path).unwrap();
        assert_eq!(update_suspension(&registry.db, head.run.id).unwrap(), None);
        registry.interrupt_unproven_agent_runs(13).unwrap();
        assert_eq!(
            registry.agent_run(head.run.id).unwrap().state,
            State::Interrupted
        );
    }

    /// A bound agent whose turn a confirmed update stopped, with a prompt
    /// queued behind it.
    fn turn_an_update_stopped(
        registry: &mut Registry,
        spawn: &Submit,
    ) -> (Accepted, RunId, HostedSession) {
        let (head, source) = agent_in_a_turn(registry, spawn);
        let queued = registry
            .submit_agent(&Origin::User, &follow_up(head.agent.id, "behind"), 3)
            .unwrap();
        assert_eq!(
            registry.mark_update_suspension(head.agent.id, 4).unwrap(),
            Some(head.run.id)
        );
        (head, queued.run.id, source)
    }

    /// Checks `run` went back to the head of its agent's queue, unfinished,
    /// to carry on its turn, keeping the queue behind it.
    fn assert_carries_on(registry: &Registry, run: &Run, queued: RunId) {
        assert_eq!(run.state, State::Accepted, "{run:?}");
        assert_eq!(run.started_ms, Some(2));
        assert_eq!(run.provider_key.as_deref(), Some("turn"));
        assert_eq!(run.finished_ms, None);
        assert_eq!(run.result, ResultSummary::default());
        assert_eq!(registry.agent_run(run.id).unwrap(), *run);
        assert!(registry.agent_run_resumes_after_update(run.id).unwrap());
        assert_eq!(update_suspension(&registry.db, run.id).unwrap(), None);
        assert!(registry.agent_run_is_queued(run.id).unwrap());
        assert!(registry.agent_run_is_queued(queued).unwrap());
        assert_eq!(registry.run_ahead_of(queued).unwrap(), Some(run.id));
        assert!(!registry.agent_has_unverified_run(run.agent).unwrap());
    }

    /// The provider's report that the update stopped the turn takes the run
    /// back to carry on, as the same run; the continuation's outcome is the
    /// run's, and its first start stands.
    #[test]
    fn a_turn_an_update_stopped_carries_on_as_the_same_run() {
        let (mut registry, _directory, spawn) = fixture();
        let (head, queued, _source) = turn_an_update_stopped(&mut registry, &spawn);
        let running = registry.agent_run(head.run.id).unwrap();
        let back = registry
            .report_agent_run(
                head.run.id,
                running.revision,
                Update::Finished {
                    state: State::Cancelled,
                    result: ResultSummary {
                        text: "partial".into(),
                        ..Default::default()
                    },
                },
                5,
            )
            .unwrap();
        assert_eq!(back.revision, running.revision + 1);
        assert_carries_on(&registry, &back, queued);
        // A stopped turn's late outcome is no outcome of the run, which
        // still carries on.
        for late in [State::Succeeded, State::Failed, State::Cancelled] {
            assert_eq!(
                registry
                    .report_agent_run(
                        head.run.id,
                        back.revision,
                        Update::Finished {
                            state: late,
                            result: ResultSummary::default(),
                        },
                        6,
                    )
                    .unwrap(),
                back
            );
        }
        assert_carries_on(&registry, &back, queued);
        let again = Accepted {
            agent: registry.agent(head.agent.id).unwrap(),
            run: back.clone(),
            created: true,
        };
        assert!(registry.claim_agent_dispatch(&again, 6).unwrap());
        assert!(!registry.agent_run_is_queued(head.run.id).unwrap());
        let carrying_on = registry
            .report_agent_run(
                head.run.id,
                back.revision,
                Update::Started {
                    provider_key: "continued".into(),
                },
                7,
            )
            .unwrap();
        assert_eq!(carrying_on.started_ms, Some(2));
        let done = registry
            .report_agent_run(
                head.run.id,
                carrying_on.revision,
                Update::Finished {
                    state: State::Succeeded,
                    result: ResultSummary {
                        text: "finished".into(),
                        ..Default::default()
                    },
                },
                8,
            )
            .unwrap();
        assert_eq!(done.state, State::Succeeded);
        assert_eq!(done.result.text, "finished");
        assert!(
            !registry
                .agent_run_resumes_after_update(head.run.id)
                .unwrap()
        );
        assert!(registry.agent_run_is_queued(queued).unwrap());
        assert_eq!(registry.run_ahead_of(queued).unwrap(), None);
    }

    /// A daemon lost before the provider reported the stop leaves the run
    /// to carry on with the next, as does a graceful stop of its process.
    #[test]
    fn a_turn_an_update_stopped_carries_on_after_a_restart_or_its_process_stopping() {
        for stop in [false, true] {
            let (mut registry, _directory, spawn) = fixture();
            let (head, queued, source) = turn_an_update_stopped(&mut registry, &spawn);
            if stop {
                assert!(registry.stop_agent_process(&source, 5).unwrap());
                assert!(registry.agent_process_ended(head.agent.id).unwrap());
            } else {
                registry.interrupt_unproven_agent_runs(5).unwrap();
            }
            let back = registry.agent_run(head.run.id).unwrap();
            assert_carries_on(&registry, &back, queued);
            // Settling again changes nothing.
            registry.interrupt_unproven_agent_runs(6).unwrap();
            assert_eq!(registry.agent_run(head.run.id).unwrap(), back);
        }
    }

    /// A turn ends as stopped, without carrying on, where its owner decides
    /// what the agent does next: a person took it over, or its owner
    /// interrupted it too. A lost provider's interruption is the update's,
    /// and either way the queue behind it needs nobody to look first.
    #[test]
    fn a_turn_an_update_stopped_ends_as_stopped_where_it_cannot_carry_on() {
        for (case, interrupted) in [
            ("interactive", false),
            ("interactive", true),
            ("owner", false),
            ("owner", true),
        ] {
            let (mut registry, _directory, spawn) = fixture();
            let (head, queued, _source) = turn_an_update_stopped(&mut registry, &spawn);
            let diagnostic = if case == "owner" {
                assert_eq!(
                    registry
                        .forgo_update_continuations(head.agent.id, 5)
                        .unwrap(),
                    Forgone {
                        ended: false,
                        stopping: true
                    }
                );
                // The update's mark stays, so the run still ends as the
                // update's, but nothing carries it on.
                assert_eq!(
                    update_suspension(&registry.db, head.run.id).unwrap(),
                    Some(UpdateSuspension::Stopped)
                );
                Some(if interrupted {
                    STOPPED_FOR_UPDATE_UNCONFIRMED
                } else {
                    STOPPED_FOR_UPDATE_BRIEF
                })
            } else {
                registry
                    .claim_agent_interaction(head.agent.id, None)
                    .unwrap();
                Some(if interrupted {
                    STOPPED_FOR_UPDATE_UNCONFIRMED
                } else {
                    STOPPED_FOR_UPDATE
                })
            };
            let running = registry.agent_run(head.run.id).unwrap();
            let ended = registry
                .report_agent_run(
                    head.run.id,
                    running.revision,
                    Update::Finished {
                        state: if interrupted {
                            State::Interrupted
                        } else {
                            State::Cancelled
                        },
                        result: ResultSummary::default(),
                    },
                    5,
                )
                .unwrap();
            assert_eq!(ended.state, State::Cancelled, "{case}");
            assert_eq!(ended.result.diagnostic.as_deref(), diagnostic, "{case}");
            assert!(
                !registry
                    .agent_run_resumes_after_update(head.run.id)
                    .unwrap()
            );
            assert!(!registry.agent_has_unverified_run(head.agent.id).unwrap());
            assert!(registry.agent_run_is_queued(queued).unwrap());
        }
    }

    /// An owner interrupting an agent whose run waits to carry on the turn
    /// an update stopped ends that run as the update stopped it, and the
    /// queue goes on. A turn the update carries keeps its mark.
    #[test]
    fn interrupting_a_run_waiting_to_carry_on_ends_it_as_stopped() {
        let (mut registry, _directory, spawn) = fixture();
        let (head, queued, _source) = turn_an_update_stopped(&mut registry, &spawn);
        let running = registry.agent_run(head.run.id).unwrap();
        let back = registry
            .report_agent_run(
                head.run.id,
                running.revision,
                Update::Finished {
                    state: State::Cancelled,
                    result: ResultSummary::default(),
                },
                5,
            )
            .unwrap();
        assert_carries_on(&registry, &back, queued);
        assert_eq!(
            registry
                .forgo_update_continuations(head.agent.id, 6)
                .unwrap(),
            Forgone {
                ended: true,
                stopping: false
            }
        );
        let ended = registry.agent_run(head.run.id).unwrap();
        assert_eq!(ended.state, State::Cancelled);
        assert_eq!(ended.revision, back.revision + 1);
        assert_eq!(
            ended.result.diagnostic.as_deref(),
            Some(STOPPED_FOR_UPDATE_BRIEF)
        );
        assert!(
            !registry
                .agent_run_resumes_after_update(head.run.id)
                .unwrap()
        );
        assert!(!registry.agent_has_unverified_run(head.agent.id).unwrap());
        assert!(registry.agent_run_is_queued(queued).unwrap());
        assert_eq!(registry.run_ahead_of(queued).unwrap(), None);
        // Nothing is left to forgo.
        assert_eq!(
            registry
                .forgo_update_continuations(head.agent.id, 7)
                .unwrap(),
            Forgone {
                ended: false,
                stopping: false
            }
        );

        let (mut registry, _directory, spawn) = fixture();
        let (head, _source) = agent_in_a_turn(&mut registry, &spawn);
        assert_eq!(
            registry
                .mark_update_carried_runs(&[(head.run.id, UpdateSuspension::Carried)], 4)
                .unwrap(),
            vec![head.run.id]
        );
        assert_eq!(
            registry
                .forgo_update_continuations(head.agent.id, 5)
                .unwrap(),
            Forgone {
                ended: false,
                stopping: false
            }
        );
        assert_eq!(
            update_suspension(&registry.db, head.run.id).unwrap(),
            Some(UpdateSuspension::Carried)
        );
    }

    /// A daemon lost after it sent a run to carry on its turn, before the
    /// provider started it, leaves the run to be sent again by the next, even
    /// when a second update stopped it meanwhile, or its retained provider
    /// was lost; unless its owner interrupted it, when it ends as stopped.
    /// Either way the queue needs nobody to look first.
    #[test]
    fn a_continuation_lost_before_it_started_is_sent_again() {
        for case in ["restart", "second update", "lost provider", "forgone"] {
            let (mut registry, _directory, spawn) = fixture();
            let (head, queued, _source) = turn_an_update_stopped(&mut registry, &spawn);
            registry.interrupt_unproven_agent_runs(5).unwrap();
            let back = registry.agent_run(head.run.id).unwrap();
            let claim = Accepted {
                agent: registry.agent(head.agent.id).unwrap(),
                run: back.clone(),
                created: true,
            };
            assert!(registry.claim_agent_dispatch(&claim, 6).unwrap());
            match case {
                "second update" => assert_eq!(
                    registry.mark_update_suspension(head.agent.id, 7).unwrap(),
                    Some(head.run.id)
                ),
                "forgone" => assert_eq!(
                    registry
                        .forgo_update_continuations(head.agent.id, 7)
                        .unwrap(),
                    Forgone {
                        ended: false,
                        stopping: true
                    }
                ),
                _ => {}
            }
            if case == "lost provider" {
                registry
                    .report_agent_run(
                        head.run.id,
                        back.revision,
                        Update::Finished {
                            state: State::Interrupted,
                            result: ResultSummary::default(),
                        },
                        8,
                    )
                    .unwrap();
            } else {
                registry.interrupt_unproven_agent_runs(8).unwrap();
            }
            let run = registry.agent_run(head.run.id).unwrap();
            assert!(
                !registry.agent_has_unverified_run(head.agent.id).unwrap(),
                "{case}"
            );
            if case == "forgone" {
                assert_eq!(run.state, State::Cancelled, "{case}");
                assert_eq!(
                    run.result.diagnostic.as_deref(),
                    Some(STOPPED_FOR_UPDATE_UNCONFIRMED),
                    "{case}"
                );
                assert_eq!(registry.run_ahead_of(queued).unwrap(), None);
            } else {
                assert_eq!(run.revision, back.revision + 1, "{case}");
                assert_carries_on(&registry, &run, queued);
            }
        }
    }

    /// A run a dispatcher already claimed to carry on its turn is that
    /// dispatcher's to end: forgoing it tells the dispatcher to send nothing.
    /// A daemon lost while its owner's interrupt stopped a turn the update
    /// stopped too still settles that run as the update's.
    #[test]
    fn forgoing_a_claimed_or_lost_continuation_keeps_the_queue_going() {
        let (mut registry, _directory, spawn) = fixture();
        let (head, queued, _source) = turn_an_update_stopped(&mut registry, &spawn);
        registry.interrupt_unproven_agent_runs(5).unwrap();
        let back = registry.agent_run(head.run.id).unwrap();
        let claim = Accepted {
            agent: registry.agent(head.agent.id).unwrap(),
            run: back.clone(),
            created: true,
        };
        assert!(registry.claim_agent_dispatch(&claim, 6).unwrap());
        assert_eq!(
            registry
                .forgo_update_continuations(head.agent.id, 7)
                .unwrap(),
            Forgone {
                ended: false,
                stopping: true
            }
        );
        assert!(
            registry
                .agent_run_continuation_forgone(head.run.id)
                .unwrap()
        );
        assert_eq!(registry.agent_run(head.run.id).unwrap(), back);
        // The dispatcher's refusal ends it as the update stopped it.
        let ended = registry
            .update_agent_run(
                head.run.id,
                back.revision,
                Update::Finished {
                    state: State::Cancelled,
                    result: ResultSummary {
                        diagnostic: Some("its owner interrupted it".into()),
                        ..Default::default()
                    },
                },
                8,
            )
            .unwrap();
        assert_eq!(
            ended.result.diagnostic.as_deref(),
            Some(STOPPED_FOR_UPDATE_BRIEF)
        );
        assert!(
            !registry
                .agent_run_continuation_forgone(head.run.id)
                .unwrap()
        );
        assert!(registry.agent_run_is_queued(queued).unwrap());
        assert_eq!(registry.run_ahead_of(queued).unwrap(), None);

        let (mut registry, _directory, spawn) = fixture();
        let (head, queued, _source) = turn_an_update_stopped(&mut registry, &spawn);
        assert_eq!(
            registry
                .forgo_update_continuations(head.agent.id, 5)
                .unwrap(),
            Forgone {
                ended: false,
                stopping: true
            }
        );
        registry.interrupt_unproven_agent_runs(6).unwrap();
        let ended = registry.agent_run(head.run.id).unwrap();
        assert_eq!(ended.state, State::Cancelled, "{ended:?}");
        assert_eq!(
            ended.result.diagnostic.as_deref(),
            Some(STOPPED_FOR_UPDATE_UNCONFIRMED)
        );
        assert!(!registry.agent_has_unverified_run(head.agent.id).unwrap());
        assert!(registry.agent_run_is_queued(queued).unwrap());
        assert_eq!(registry.run_ahead_of(queued).unwrap(), None);

        // Closing the agent promises nothing of what was queued.
        let (mut registry, _directory, spawn) = fixture();
        let (head, _queued, _source) = turn_an_update_stopped(&mut registry, &spawn);
        let running = registry.agent_run(head.run.id).unwrap();
        let closed = registry.cancel_agent_run_at_close(&running, 5).unwrap();
        assert_eq!(closed.state, State::Cancelled);
        assert_eq!(
            closed.result.diagnostic.as_deref(),
            Some(STOPPED_FOR_UPDATE_BRIEF)
        );
    }

    /// A run that cannot carry on its turn, as when its conversation cannot
    /// reopen, ends as the update stopped it, and the queue goes on.
    #[test]
    fn a_turn_that_cannot_carry_on_ends_as_stopped_and_frees_its_queue() {
        let (mut registry, _directory, spawn) = fixture();
        let (head, queued, _source) = turn_an_update_stopped(&mut registry, &spawn);
        let running = registry.agent_run(head.run.id).unwrap();
        let back = registry
            .report_agent_run(
                head.run.id,
                running.revision,
                Update::Finished {
                    state: State::Cancelled,
                    result: ResultSummary::default(),
                },
                5,
            )
            .unwrap();
        let ended = registry
            .update_agent_run(
                head.run.id,
                back.revision,
                Update::Finished {
                    state: State::Failed,
                    result: ResultSummary {
                        diagnostic: Some(
                            "Cannot reopen the agent's conversation: it is gone.".into(),
                        ),
                        ..Default::default()
                    },
                },
                6,
            )
            .unwrap();
        assert_eq!(ended.state, State::Cancelled);
        assert_eq!(
            ended.result.diagnostic.as_deref(),
            Some(
                "Stopped by a cagents update, which could not continue it: Cannot reopen the agent's conversation: it is gone. Prompts queued behind it are sent after the update, in order"
            )
        );
        assert!(
            !registry
                .agent_run_resumes_after_update(head.run.id)
                .unwrap()
        );
        assert!(!registry.agent_has_unverified_run(head.agent.id).unwrap());
        assert!(registry.agent_run_is_queued(queued).unwrap());
        assert_eq!(registry.run_ahead_of(queued).unwrap(), None);
    }

    /// An older daemon would send a run waiting to carry on its turn as its
    /// prompt again, so downgrading ends it as the update stopped it.
    #[test]
    fn downgrading_ends_runs_waiting_to_carry_on() {
        let (mut registry, directory, spawn) = fixture();
        let (head, queued, _source) = turn_an_update_stopped(&mut registry, &spawn);
        registry.interrupt_unproven_agent_runs(5).unwrap();
        let back = registry.agent_run(head.run.id).unwrap();
        assert!(
            registry
                .agent_run_resumes_after_update(head.run.id)
                .unwrap()
        );
        drop(registry);
        let path = directory.path().join("model.sqlite3");
        assert_eq!(
            super::super::schema::downgrade(&path, 40).unwrap(),
            Some(super::super::SCHEMA_VERSION)
        );
        let db = Connection::open(&path).unwrap();
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM sqlite_schema WHERE name LIKE 'agent_run_update_resumption%'
                     OR name LIKE 'agent_run_update_forgone%'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
        drop(db);
        let registry = Registry::at(&path).unwrap();
        let ended = registry.agent_run(head.run.id).unwrap();
        assert_eq!(ended.state, State::Cancelled);
        assert_eq!(ended.revision, back.revision + 1);
        assert!(ended.finished_ms.is_some());
        assert_eq!(ended.result.diagnostic.as_deref(), Some(STOPPED_FOR_UPDATE));
        assert!(!registry.agent_has_unverified_run(head.agent.id).unwrap());
        assert!(registry.agent_run_is_queued(queued).unwrap());
        assert_eq!(registry.run_ahead_of(queued).unwrap(), None);
    }

    #[test]
    fn continuation_replaces_the_uncertain_slot_and_keeps_the_old_run() {
        let (mut registry, directory, mut spawn) = fixture();
        let head = registry.submit_agent(&Origin::User, &spawn, 10).unwrap();
        let agent = head.agent.id;
        let queued = registry
            .submit_agent(&Origin::User, &follow_up(agent, "before-restart"), 11)
            .unwrap();
        assert!(registry.claim_agent_dispatch(&head, 12).unwrap());
        registry.interrupt_unproven_agent_runs(13).unwrap();
        let interrupted = registry.agent_run(head.run.id).unwrap();
        for index in 1..concurrency::DEFAULT_PER_CALLER {
            spawn.idempotency_key = format!("other-{index}");
            registry.submit_agent(&Origin::User, &spawn, 14).unwrap();
        }
        spawn.idempotency_key = "needs-a-slot".into();
        let AcceptanceError::LimitReached(refusal) = registry
            .submit_agent(&Origin::User, &spawn, 15)
            .unwrap_err()
        else {
            panic!("the interrupted run already holds the slot");
        };
        assert_eq!(refusal.running, concurrency::DEFAULT_PER_CALLER);
        assert!(
            refusal
                .holders
                .iter()
                .any(|holder| holder.run == interrupted.id)
        );

        let request = follow_up(agent, "continue");
        let refuse = registry
            .submit_agent(&Origin::User, &request, 15)
            .unwrap_err()
            .to_string();
        assert!(
            refuse.contains("interrupted without proof of its outcome"),
            "{refuse}"
        );
        assert!(refuse.contains(&format!("--acknowledge-interrupted {}", interrupted.id)));

        let submit = |registry: &mut Registry, origin: &Origin, acknowledges| {
            registry.submit_agent_with_spec(origin, &request, None, None, Some(acknowledges), 16)
        };
        let foreign = capacity_child_origin(&mut registry);
        assert!(
            submit(&mut registry, &foreign, interrupted.id)
                .unwrap_err()
                .to_string()
                .contains("does not own")
        );
        assert!(submit(&mut registry, &Origin::User, queued.run.id).is_err());

        let pending = source();
        registry.reserve_agent_launch(agent, &pending).unwrap();
        assert!(
            submit(&mut registry, &Origin::User, interrupted.id)
                .unwrap_err()
                .to_string()
                .contains("unresolved provider launch")
        );
        assert_eq!(registry.standing_agent_run(agent).unwrap(), interrupted);
        registry
            .clear_quiescent_agent_launch(agent, &pending)
            .unwrap();

        // Both a discarded queued run and the slot transfer wait for the
        // continuation to commit successfully.
        registry
            .db
            .execute_batch(
                "CREATE TEMP TRIGGER refuse_continuation BEFORE INSERT ON agent_run_continuations
             BEGIN SELECT RAISE(ABORT, 'fixture refused continuation'); END;",
            )
            .unwrap();
        assert!(submit(&mut registry, &Origin::User, interrupted.id).is_err());
        assert_eq!(
            registry.agent_run(queued.run.id).unwrap().state,
            State::Accepted
        );
        assert_eq!(registry.standing_agent_run(agent).unwrap(), interrupted);
        registry
            .db
            .execute_batch("DROP TRIGGER refuse_continuation;")
            .unwrap();

        let accepted = submit(&mut registry, &Origin::User, interrupted.id).unwrap();
        assert_eq!(accepted.agent.id, agent);
        let queued = registry.agent_run(queued.run.id).unwrap();
        assert_eq!(queued.state, State::Failed);
        assert_eq!(queued.result.diagnostic.as_deref(), Some(UNVERIFIED_BEHIND));
        assert!(!registry.agent_has_unverified_run(agent).unwrap());
        assert_eq!(registry.agent_run(interrupted.id).unwrap(), interrupted);
        assert_eq!(registry.standing_agent_run(agent).unwrap(), accepted.run);
        assert_eq!(
            registry.unfinished_agent_runs(agent).unwrap().as_slice(),
            std::slice::from_ref(&accepted.run)
        );

        let AcceptanceError::LimitReached(refusal) = registry
            .submit_agent(&Origin::User, &spawn, 17)
            .unwrap_err()
        else {
            panic!("the continuation must take exactly the interrupted run's slot");
        };
        assert_eq!(refusal.running, concurrency::DEFAULT_PER_CALLER);
        assert!(
            refusal
                .holders
                .iter()
                .any(|holder| holder.run == accepted.run.id)
        );
        assert!(
            !refusal
                .holders
                .iter()
                .any(|holder| holder.run == interrupted.id)
        );

        drop(registry);
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let retry = submit(&mut registry, &Origin::User, interrupted.id).unwrap();
        assert!(!retry.created);
        assert_eq!(retry.run, accepted.run);
        assert!(registry.submit_agent(&Origin::User, &request, 18).is_err());

        finish_capacity_run(&mut registry, &accepted);
        assert!(
            registry
                .submit_agent(&Origin::User, &spawn, 31)
                .unwrap()
                .created
        );
        let next = registry
            .submit_agent(&Origin::User, &follow_up(agent, "ordinary"), 32)
            .unwrap_err();
        assert!(matches!(next, AcceptanceError::LimitReached(_)));
    }

    #[test]
    fn an_old_acknowledgment_cannot_clear_a_new_interruption() {
        let (mut registry, directory, request) = fixture();
        let first = registry.submit_agent(&Origin::User, &request, 10).unwrap();
        assert!(registry.claim_agent_dispatch(&first, 11).unwrap());
        registry.interrupt_unproven_agent_runs(12).unwrap();

        let follow_up = follow_up(first.agent.id, "continue");
        let continue_run = |registry: &mut Registry, request: &Submit, interrupted| {
            registry.submit_agent_with_spec(
                &Origin::User,
                request,
                None,
                None,
                Some(interrupted),
                13,
            )
        };
        let second = continue_run(&mut registry, &follow_up, first.run.id).unwrap();
        assert!(registry.claim_agent_dispatch(&second, 14).unwrap());
        registry.interrupt_unproven_agent_runs(15).unwrap();

        let retry = continue_run(&mut registry, &follow_up, first.run.id).unwrap();
        assert!(!retry.created);
        assert_eq!(retry.run.id, second.run.id);
        assert_eq!(retry.run.state, State::Interrupted);
        let different = Submit {
            idempotency_key: "different".into(),
            ..follow_up.clone()
        };
        let stale = continue_run(&mut registry, &different, first.run.id).unwrap_err();
        assert!(
            stale
                .to_string()
                .contains(&format!("--acknowledge-interrupted {}", second.run.id))
        );
        let third = continue_run(&mut registry, &different, second.run.id).unwrap();
        drop(registry);
        let db = directory.path().join("model.sqlite3");
        Registry::downgrade_at(&db, 36).unwrap();
        let mut registry = Registry::at(&db).unwrap();
        for (request, interrupted, continuation) in [
            (&follow_up, first.run.id, second.run.id),
            (&different, second.run.id, third.run.id),
        ] {
            let retry = continue_run(&mut registry, request, interrupted).unwrap();
            assert!(!retry.created);
            assert_eq!(retry.run.id, continuation);
        }
        assert!(!registry.agent_has_unverified_run(first.agent.id).unwrap());
        assert_eq!(
            registry.standing_agent_run(first.agent.id).unwrap(),
            third.run
        );
        for run in [first.run.id, second.run.id] {
            assert_eq!(registry.agent_run(run).unwrap().state, State::Interrupted);
        }
    }

    /// Configured limits replace the defaults in every connection opened
    /// from the registry, as soon as they change.
    #[test]
    fn configured_limits_replace_the_defaults_in_every_connection() {
        let (mut registry, directory, mut request) = fixture();
        let configuration = directory.path().join("configuration");
        registry.use_concurrency(concurrency::Setting::in_directory(configuration.clone()));
        concurrency::save_to(
            &configuration,
            Limits {
                per_caller: 2,
                total: 3,
            },
        )
        .unwrap();
        let mut connection = registry.execution_connection().unwrap();
        let automation = Origin::Automation {
            id: uuid::Uuid::new_v4(),
        };
        for index in 0..2 {
            request.idempotency_key = format!("configured-{index}");
            registry.submit_agent(&Origin::User, &request, 10).unwrap();
        }
        request.idempotency_key = "configured-caller".into();
        let refused = connection
            .submit_agent(&Origin::User, &request, 11)
            .unwrap_err();
        assert!(
            matches!(&refused, AcceptanceError::LimitReached(refusal)
                if refusal.scope == concurrency::Scope::Caller && refusal.limit == 2),
            "{refused}"
        );
        request.idempotency_key = "configured-third".into();
        let third = connection.submit_agent(&automation, &request, 12).unwrap();
        request.idempotency_key = "configured-total".into();
        let refused = registry
            .submit_agent(&automation, &request, 13)
            .unwrap_err();
        assert!(
            matches!(&refused, AcceptanceError::LimitReached(refusal)
                if refusal.scope == concurrency::Scope::Global
                    && refusal.running == 3
                    && refusal.limit == 3
                    // Only the automation's own run is named.
                    && refusal.holders.iter().map(|holder| holder.run).eq([third.run.id])),
            "{refused}"
        );
        // Raising the limits admits the same request at once, unchanged.
        concurrency::save_to(
            &configuration,
            Limits {
                per_caller: 8,
                total: 50,
            },
        )
        .unwrap();
        assert!(
            connection
                .submit_agent(&automation, &request, 14)
                .unwrap()
                .created
        );
    }

    #[test]
    fn competing_transactions_preserve_child_and_user_run_boundaries() {
        for child_limit in [true, false] {
            let (mut registry, _directory, mut request) = fixture();
            let origin = if child_limit {
                capacity_child_origin(&mut registry)
            } else {
                Origin::User
            };
            let count = if child_limit {
                MAX_CHILDREN - 1
            } else {
                concurrency::DEFAULT_PER_CALLER - 1
            };
            for index in 0..count {
                request.idempotency_key = format!("before-race-{index}");
                let accepted = registry.submit_agent(&origin, &request, 10).unwrap();
                if child_limit {
                    finish_capacity_run(&mut registry, &accepted);
                }
            }
            let before = registry.model().unwrap();
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let mut workers = Vec::new();
            for index in 0..2 {
                let mut connection = registry.execution_connection().unwrap();
                let mut request = request.clone();
                request.idempotency_key = format!("race-{index}");
                let origin = origin.clone();
                let barrier = barrier.clone();
                workers.push(std::thread::spawn(move || {
                    barrier.wait();
                    connection.submit_agent(&origin, &request, 40)
                }));
            }
            let results = workers
                .into_iter()
                .map(|worker| worker.join())
                .collect::<Vec<_>>();
            let results = results.into_iter().map(Result::unwrap).collect::<Vec<_>>();
            assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
            let rejected = results
                .iter()
                .find_map(|result| result.as_ref().err())
                .unwrap();
            assert!(rejected.to_string().contains(if child_limit {
                "child limit"
            } else {
                "concurrency limit"
            }));
            assert_eq!(registry.agents(Some(&origin)).unwrap().len(), count + 1);
            assert_eq!(
                registry.model().unwrap().channels.len(),
                before.channels.len() + 1
            );
        }
    }

    #[test]
    fn exact_turn_and_revision_keep_late_results_from_overwriting_another_run() {
        let (mut registry, _directory, request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 10).unwrap();
        assert!(
            registry
                .update_agent_run(
                    accepted.run.id,
                    1,
                    Update::Finished {
                        state: State::Succeeded,
                        result: Default::default(),
                    },
                    20
                )
                .is_err()
        );
        let started = registry
            .update_agent_run(
                accepted.run.id,
                1,
                Update::Started {
                    provider_key: "provider-first".into(),
                },
                20,
            )
            .unwrap();
        let finished = registry
            .update_agent_run(
                started.id,
                started.revision,
                Update::Finished {
                    state: State::Succeeded,
                    result: Default::default(),
                },
                30,
            )
            .unwrap();
        let followup = Submit {
            name: None,
            destination: Destination::Existing(accepted.agent.id),
            prompt: "Next".into(),
            idempotency_key: "next".into(),
        };
        let next = registry.submit_agent(&Origin::User, &followup, 40).unwrap();
        assert!(
            registry
                .update_agent_run(
                    finished.id,
                    finished.revision,
                    Update::Finished {
                        state: State::Failed,
                        result: Default::default(),
                    },
                    50
                )
                .is_err()
        );
        assert_eq!(registry.agent_run(next.run.id).unwrap(), next.run);
        assert_eq!(registry.agent_run(finished.id).unwrap(), finished);
        assert!(
            registry
                .submit_agent(
                    &Origin::Automation {
                        id: uuid::Uuid::new_v4()
                    },
                    &followup,
                    60
                )
                .unwrap_err()
                .to_string()
                .contains("own")
        );
    }
}
