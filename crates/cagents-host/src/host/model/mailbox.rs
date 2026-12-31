//! Messages left for a session's lineage, and the key that seals them.
//! A message is pending until the courier gives it to a live conversation or
//! its recipient reads it; either settles it once.

pub(crate) use crate::agent_execution::mailbox::DeliveredFrames;

use super::Registry;
use crate::{
    agent_execution::{
        AcceptanceError, Lineage,
        mailbox::{FrameEvidence, Inbox, MAX_PENDING, Message, Party, Receipt, State},
    },
    model::{MIN_ID_PREFIX, MessageId, TerminalId, id_prefix},
};
use rusqlite::{
    Connection, Row, TransactionBehavior, params,
    types::{ToSql, ToSqlOutput},
};
use std::collections::{BTreeMap, BTreeSet};

// Preserve SQLite's primary error class before its diagnostic becomes text.
// Busy snapshots and shared-cache locks have extended codes in these classes.
pub(super) fn store_error(error: rusqlite::Error) -> AcceptanceError {
    if store_busy(&error) {
        AcceptanceError::StoreBusy(error.to_string())
    } else {
        AcceptanceError::Invalid(error.to_string())
    }
}

fn store_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    )
}

fn row_constraint(error: &rusqlite::Error) -> bool {
    error.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation)
}

pub(crate) use crate::agent_execution::MESSAGE_RUN_KEY;
const _: () = assert!(
    const_str_eq(MESSAGE_RUN_KEY, "cagents-message:"),
    "the returned-message lookup and its index spell out the message run key"
);

const fn const_str_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// Returns the message `run` was made of to its recipient's queue, in the
/// transaction that ends the run unsent: its prompt never reached the
/// provider, so the message has not been received. The courier then gives it
/// to the conversation as a message, as it would to a person's. A message
/// claimed by a conversation already belongs to a separate hand-over.
pub(super) fn return_run_message_in(
    db: &Connection,
    run: crate::model::RunId,
) -> Result<bool, super::ExecutionError> {
    db.execute(
        "UPDATE messages SET state = 'pending', delivered_session = NULL, settled_ms = NULL
         WHERE state = 'delivered' AND delivery_claim IS NULL AND id = (
             SELECT substr(idempotency_key, length(?2) + 1) FROM agent_runs
             WHERE id = ?1 AND substr(idempotency_key, 1, length(?2)) = ?2)",
        params![run.to_string(), MESSAGE_RUN_KEY],
    )
    .map(|changed| changed == 1)
    .map_err(Into::into)
}

/// Counts the message `run` was made of as read, in the transaction that ends
/// the run for good: [`return_run_message_in`] then returns it to no queue.
pub(super) fn read_run_message_in(
    db: &Connection,
    run: crate::model::RunId,
) -> Result<(), super::ExecutionError> {
    db.execute(
        "UPDATE messages SET state = 'read'
         WHERE state = 'delivered' AND delivery_claim IS NULL AND id = (
             SELECT substr(idempotency_key, length(?2) + 1) FROM agent_runs
             WHERE id = ?1 AND substr(idempotency_key, 1, length(?2)) = ?2)",
        params![run.to_string(), MESSAGE_RUN_KEY],
    )
    .map(|_| ())
    .map_err(Into::into)
}

/// Records the removal notice for a dropped waiting message run inside the
/// same transaction that cancels the run.
///
/// Returns `(local_posted, cross_device)`:
/// - `local_posted` is `true` when a local `pending` reply was inserted and
///   `mail_posted` should be notified after commit.
/// - `cross_device` is `Some(device)` when a durable cross-device reply blob
///   was stored on the original `state = 'read'` row and that device's relay
///   watcher should be woken after commit.
pub(super) fn record_removed_run_reply_in(
    tx: &rusqlite::Transaction<'_>,
    run_key: &str,
    agent_label: &str,
    agent_title: Option<&str>,
    agent_session: Option<TerminalId>,
    now_ms: u64,
) -> Result<(bool, Option<String>), String> {
    use rusqlite::OptionalExtension;
    let Some(orig_id) = run_key
        .strip_prefix(MESSAGE_RUN_KEY)
        .and_then(|id| id.parse::<MessageId>().ok())
    else {
        return Ok((false, None));
    };
    let row: Option<(Message, Option<String>)> = tx
        .query_row(
            &format!("SELECT {COLUMNS}, carried_from FROM messages WHERE id = ?1"),
            [orig_id.to_string()],
            |row| Ok((message(row)?, row.get::<_, Option<String>>(12)?)),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let Some((orig, carried_from)) = row else {
        return Ok((false, None));
    };
    let awaited = orig.wait_until_ms.is_some_and(|until| until > now_ms);
    if orig.from.is_cagents() || (orig.from.is_user() && !awaited) {
        return Ok((false, None));
    }
    let reply_id = removal_reply_id(orig_id);
    // Named, since a reply passed on to another computer loses which message
    // it answers.
    let body = format!(
        "The person removed your message {} from the queue of {agent_label}'s chat before it was sent, so the agent won't get it.",
        crate::agent_execution::mailbox::short(orig_id),
    );
    let Some(device) = carried_from else {
        let cagents = Party::cagents();
        let inserted = tx
            .execute(
                "INSERT INTO messages(id, sender_lineage, sender_session, sender_title,
                     recipient_lineage, reply_to, body, wait_until_ms, state, created_ms,
                     exact_recipient, sender_device, carried_from)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, 'pending', ?8, NULL, NULL, NULL)
                 ON CONFLICT(id) DO NOTHING",
                params![
                    reply_id.to_string(),
                    Recipient(cagents.lineage),
                    cagents.session.map(|id| id.to_string()),
                    cagents.title,
                    Recipient(orig.from.lineage),
                    orig_id.to_string(),
                    body,
                    now_ms as i64,
                ],
            )
            .map_err(|error| error.to_string())?;
        if inserted > 0
            && let Some(lineage) = orig.from.lineage
        {
            tx.execute(
                "INSERT INTO mailbox_attention_heads(lineage, message)
                 SELECT ?1, ?2 WHERE NOT EXISTS(SELECT 1 FROM messages asked
                     WHERE asked.id = ?3 AND asked.wait_until_ms > ?4)
                 ON CONFLICT(lineage) DO UPDATE SET message = excluded.message",
                params![
                    lineage.to_string(),
                    reply_id.to_string(),
                    orig_id.to_string(),
                    now_ms as i64,
                ],
            )
            .map_err(|error| error.to_string())?;
        }
        return Ok((inserted > 0, None));
    };
    // A device takes an answer only from the session it wrote to.
    let Some(lineage) = orig.to.lineage else {
        return Ok((false, None));
    };
    let pending = PendingDeviceRemovalReply {
        reply_id,
        original_id: orig_id,
        lineage,
        session: agent_session,
        title: agent_title.map(str::to_owned),
        body,
        claim_blob: Vec::new(),
    };
    let blob = encode_device_removal_reply(&pending)?;
    let updated = tx
        .execute(
            "UPDATE messages SET state = 'read', delivery_claim = ?2
             WHERE id = ?1 AND state IN ('delivered', 'read')",
            params![orig_id.to_string(), blob],
        )
        .map_err(|error| error.to_string())?;
    Ok((false, (updated > 0).then_some(device)))
}

/// Marks message `?1` read by session `?2` at `?3`. One still pending is
/// settled by the read; one already handed to a conversation keeps where and
/// when it was given, and is read there: should that hand-over be refused
/// afterwards, the courier must not give it again. Read before it arrived, a
/// message a run was made of is returned to no queue either.
const READ_UPDATE: &str = "UPDATE messages SET state = 'read', delivery_claim = NULL,
         delivered_session = CASE state WHEN 'pending' THEN ?2 ELSE delivered_session END,
         settled_ms = CASE state WHEN 'pending' THEN ?3 ELSE settled_ms END
     WHERE id = ?1 AND state IN ('pending', 'delivered')";
/// [`READ_UPDATE`] for a message of recipient `?4` only.
const READ_UPDATE_IN_LINEAGE: &str = "UPDATE messages SET state = 'read', delivery_claim = NULL,
         delivered_session = CASE state WHEN 'pending' THEN ?2 ELSE delivered_session END,
         settled_ms = CASE state WHEN 'pending' THEN ?3 ELSE settled_ms END
     WHERE id = ?1 AND state IN ('pending', 'delivered') AND recipient_lineage IS ?4";

/// Whether message `m` already became an agent run once, which ended unsent
/// and gave it back: it then arrives as a message, out of the order runs keep.
/// The prefix condition lets SQLite seek by the computed key in the partial index.
const RETURNED: &str = "EXISTS(SELECT 1 FROM agent_runs given
    WHERE given.idempotency_key GLOB 'cagents-message:*'
      AND given.idempotency_key = 'cagents-message:' || m.id)";

/// Pending messages a recipient may now receive, including returned messages.
/// Callers ordering new runs also exclude `RETURNED`.
/// Expects the message alias `m` and the parameter `:now`.
const ELIGIBLE_PENDING: &str = "m.state = 'pending'
    AND NOT EXISTS(SELECT 1 FROM messages asked WHERE asked.id = m.reply_to
        AND asked.wait_until_ms > :now)";

fn prepare_delivery_claim(db: &Connection) -> rusqlite::Result<rusqlite::CachedStatement<'_>> {
    db.prepare_cached(&format!(
        "UPDATE messages AS m SET state = 'delivered', delivered_session = :session,
             settled_ms = :now, delivery_claim = :claim WHERE m.id = :id AND {ELIGIBLE_PENDING}
             AND (m.exact_recipient IS NULL OR m.exact_recipient = :session)"
    ))
}

/// What [`Registry::withdraw_cagents_messages`] withdrew.
pub(crate) struct Withdrawn {
    pub(crate) messages: usize,
    /// The runs that waited to be sent.
    pub(crate) runs: usize,
}

const DISPATCHED_LOCAL_TAG: u8 = 0x01;
const DISPATCHED_RETAINED_TAG: u8 = 0x02;

/// Prefix of a durable cross-device removal reply stored in `messages.delivery_claim`
/// on the `state = 'read'` original message row.
pub(in crate::host) const REMOVED_DEVICE_REPLY_PREFIX: &[u8] = b"removed-device-reply:v1:";

/// Fixed namespace for deterministic removal-reply message IDs so repeated
/// local or cross-device delivery attempts keep the reply once.
const REMOVAL_REPLY_NS: [u8; 16] = [
    0x6f, 0x1c, 0x9a, 0x2e, 0x3b, 0x47, 0x4d, 0x8a, 0x9c, 0x5e, 0x2e, 0x7f, 0x4a, 0x1d, 0x8b, 0x30,
];

/// Deterministic non-v4 message ID for cagents' removal notice answering `original`.
pub(crate) fn removal_reply_id(original: MessageId) -> MessageId {
    use sha2::{Digest as _, Sha256};
    let mut hash = Sha256::new();
    hash.update(b"cagents removal reply v1\0");
    hash.update(REMOVAL_REPLY_NS);
    hash.update(original.as_uuid().as_bytes());
    let digest = hash.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    MessageId::from_uuid(uuid::Builder::from_custom_bytes(bytes).into_uuid())
}

/// Durable cross-device removal reply stored on a `state = 'read'` carried
/// message until the relay watcher delivers it to the originating device.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(in crate::host) struct PendingDeviceRemovalReply {
    pub(in crate::host) reply_id: MessageId,
    pub(in crate::host) original_id: MessageId,
    pub(in crate::host) lineage: Lineage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::host) session: Option<TerminalId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::host) title: Option<String>,
    pub(in crate::host) body: String,
    /// Raw `messages.delivery_claim` bytes read from SQLite, used for exact
    /// compare-and-clear once the remote device accepts or permanently refuses.
    #[serde(skip)]
    pub(in crate::host) claim_blob: Vec<u8>,
}

fn encode_device_removal_reply(reply: &PendingDeviceRemovalReply) -> Result<Vec<u8>, String> {
    let mut blob = Vec::from(REMOVED_DEVICE_REPLY_PREFIX);
    serde_json::to_writer(&mut blob, reply).map_err(|error| error.to_string())?;
    Ok(blob)
}

fn decode_device_removal_reply(blob: &[u8]) -> Option<PendingDeviceRemovalReply> {
    let json = blob.strip_prefix(REMOVED_DEVICE_REPLY_PREFIX)?;
    let mut reply: PendingDeviceRemovalReply = serde_json::from_slice(json).ok()?;
    reply.claim_blob = blob.to_vec();
    Some(reply)
}

/// The durable `delivery_claim` blob held by a claimed mailbox hand-over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaimToken {
    /// `[epoch(16) | nonce(16)]`: claimed before reaching any provider or socket.
    PreDispatch([u8; 32]),
    /// `[epoch(16) | nonce(16) | 0x01]`: dispatched to an actor that cannot
    /// deduplicate a replay across a daemon restart (local/Codex/legacy).
    DispatchedLocal([u8; 33]),
    /// `[epoch(16) | nonce(16) | 0x02 | actor_instance(16)]`: dispatched to a
    /// retained `takes_once` helper whose `Once` journal deduplicates replays.
    DispatchedRetained([u8; 49]),
}

impl ClaimToken {
    fn pre_dispatch(epoch: uuid::Uuid) -> Self {
        let mut token = [0u8; 32];
        token[..16].copy_from_slice(epoch.as_bytes());
        token[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        Self::PreDispatch(token)
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        match self {
            Self::PreDispatch(bytes) => bytes,
            Self::DispatchedLocal(bytes) => bytes,
            Self::DispatchedRetained(bytes) => bytes,
        }
    }

    fn dispatched(&self, target: DispatchTarget) -> Option<Self> {
        let Self::PreDispatch(pre) = self else {
            return None;
        };
        Some(match target {
            DispatchTarget::Irrevocable => {
                let mut token = [0u8; 33];
                token[..32].copy_from_slice(pre);
                token[32] = DISPATCHED_LOCAL_TAG;
                Self::DispatchedLocal(token)
            }
            DispatchTarget::Retained(actor_instance) => {
                let mut token = [0u8; 49];
                token[..32].copy_from_slice(pre);
                token[32] = DISPATCHED_RETAINED_TAG;
                token[33..49].copy_from_slice(actor_instance.as_bytes());
                Self::DispatchedRetained(token)
            }
        })
    }
}

/// What kind of actor is about to receive a claimed courier prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DispatchTarget {
    /// Local actor (Codex, unit tests) or legacy remote actor without `takes_once`.
    Irrevocable,
    /// Retained remote helper that supports `Once` deduplication under this instance ID.
    Retained(uuid::Uuid),
}

/// A surviving 49-byte `DispatchedRetained` claim whose exact helper
/// `(session, actor_instance)` is live and must be queried via
/// `taken_and_pending` outside the registry lock before settling or resetting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::host) struct LiveRetainedClaim {
    pub(in crate::host) id: MessageId,
    pub(in crate::host) claim: Vec<u8>,
    pub(in crate::host) session: TerminalId,
    pub(in crate::host) actor_instance: uuid::Uuid,
}

/// Outcome of recovering unfinished mailbox delivery claims from earlier
/// daemon epochs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::host) struct RecoveryResult {
    /// Whether at least one claim belongs to a deferred session (still being
    /// adopted or deferred by Pass 1) and must be rechecked on retry.
    pub(in crate::host) deferred: bool,
    /// Surviving 49-byte `DispatchedRetained` claims left untouched in SQLite
    /// (`state = 'delivered'`) for the caller to classify via
    /// `handle.taken_and_pending(&names)` outside the registry lock and then
    /// settle with [`Registry::settle_live_retained_claims`].
    pub(in crate::host) live_retained: Vec<LiveRetainedClaim>,
}

/// Outcome of [`Registry::claim_messages_for_hook`].
#[derive(Debug)]
pub(in crate::host) enum HookClaim {
    /// No eligible messages remained, or the hook stopped listening and any
    /// committed claim was rolled back cleanly.
    None,
    /// Eligible messages were claimed and the hook is still listening.
    Claimed(ConversationClaim),
    /// The hook stopped listening after the claim committed and the immediate
    /// rollback failed (for example `SQLITE_BUSY`); the caller must route this
    /// claim to `settle_hook_claim(..., ReturnPending)`.
    Abandoned(ConversationClaim),
}

/// The messages actually claimed by one conversation hand-over.
#[derive(Debug)]
pub(crate) struct ConversationClaim {
    pub(crate) ids: Vec<MessageId>,
    pub(crate) session: TerminalId,
    token: ClaimToken,
}

/// An unsettled ordinary conversation hand-over left by an earlier courier.
pub(crate) struct OrphanedConversationClaim {
    pub(crate) claim: ConversationClaim,
    pub(crate) settled_ms: u64,
    pub(crate) messages: Vec<Message>,
    /// When siblings from the same `(session, settled_ms)` batch were already
    /// settled or read before recovery, the full batch in delivery order
    /// (normalized to pending state) for `delivered_frames` lookup.
    pub(crate) settled_batch: Vec<Message>,
}

const ORPHANED_CLAIM: &str = "state = 'delivered' AND typeof(delivery_claim) = 'blob'
     AND length(delivery_claim) = 32 AND substr(delivery_claim, 1, 16) <> ?1";

impl ConversationClaim {
    /// The claim of those among `ids`, and that of the others.
    pub(crate) fn partition(self, ids: &[MessageId]) -> (Self, Self) {
        let (among, others) = self.ids.into_iter().partition(|id| ids.contains(id));
        let claim = |ids| Self {
            ids,
            session: self.session,
            token: self.token,
        };
        (claim(among), claim(others))
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ClaimOutcome {
    KeepDelivered,
    ReturnPending,
}

pub(crate) struct DeliveryHead {
    pub(crate) message: Message,
    pub(crate) exact: Option<TerminalId>,
}

/// Whether a message to `agent`'s conversation waits to be delivered. A
/// follow-up given to that agent then goes behind it, so messages and
/// prompts reach the agent in the order they were accepted.
pub(super) fn messages_wait_for_agent(
    db: &Connection,
    agent: crate::model::AgentId,
    now: u64,
) -> Result<bool, String> {
    db.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM live_agents a JOIN messages m
                 ON m.recipient_lineage = coalesce(
                     (SELECT lineage FROM session_lineages WHERE session_id = a.session_id),
                     a.session_id)
             WHERE a.id = :agent AND m.exact_recipient IS NULL
                 AND {ELIGIBLE_PENDING} AND NOT {RETURNED})"
        ),
        rusqlite::named_params! {":agent": agent.to_string(), ":now": now as i64},
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

/// Whether a message to the same recipient, sent before `id`, waits to be
/// delivered: `id` then waits behind it.
fn earlier_message_waits(db: &Connection, id: MessageId, now: u64) -> Result<bool, String> {
    db.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM messages later JOIN messages m
                 ON m.recipient_lineage = later.recipient_lineage
                 AND (m.created_ms, m.rowid) < (later.created_ms, later.rowid)
             WHERE later.id = :id AND m.exact_recipient IS NULL
                 AND {ELIGIBLE_PENDING} AND NOT {RETURNED})"
        ),
        rusqlite::named_params! {":id": id.to_string(), ":now": now as i64},
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

/// Whether a session waits for the answer to a message that its recipient,
/// who is also that of `id`, has yet to be given.
fn recipient_is_awaited(db: &Connection, id: MessageId, now: u64) -> Result<bool, String> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM messages given JOIN messages m
             ON m.recipient_lineage = given.recipient_lineage
         WHERE given.id = ?1 AND m.state = 'pending' AND m.wait_until_ms > ?2
           AND NOT EXISTS(SELECT 1 FROM messages reply WHERE reply.reply_to = m.id))",
        params![id.to_string(), now as i64],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

/// Whether a session currently waits for `agent` to answer a question that
/// has yet to reach its provider: either a question already queued as an
/// unsent run of `agent` (whose message counts as delivered by then), or a
/// pending question waiting in `agent`'s inbox behind its queued work.
pub(super) fn agent_is_awaited(
    db: &Connection,
    agent: crate::model::AgentId,
    now: u64,
) -> Result<bool, String> {
    let queued_question: bool = db
        .query_row(
            &format!(
                "SELECT EXISTS(
                     SELECT 1 FROM live_agents a
                     JOIN agent_runs r ON r.agent = a.id
                     JOIN messages m
                         ON m.id = substr(r.idempotency_key, length(:prefix) + 1)
                     WHERE a.id = :agent
                       AND {unsent}
                       AND r.idempotency_key GLOB 'cagents-message:*'
                       AND m.state = 'delivered'
                       AND m.delivery_claim IS NULL
                       AND m.wait_until_ms > :now
                       AND NOT EXISTS(SELECT 1 FROM messages reply WHERE reply.reply_to = m.id)
                 )",
                unsent = super::execution::UNSENT,
            ),
            rusqlite::named_params! {
                ":agent": agent.to_string(),
                ":prefix": MESSAGE_RUN_KEY,
                ":now": now as i64,
            },
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if queued_question {
        return Ok(true);
    }
    let Some(record) = super::execution::read_workspace_agent(db, agent)? else {
        return Ok(false);
    };
    if !super::lineage::takes_messages_as_runs_in(db, &record)? {
        return Ok(false);
    }
    db.query_row(
        &format!(
            "SELECT EXISTS(
                 SELECT 1 FROM live_agents a
                 JOIN messages m
                     ON m.recipient_lineage = coalesce(
                         (SELECT lineage FROM session_lineages WHERE session_id = a.session_id),
                         a.session_id)
                 WHERE a.id = :agent
                   AND a.session_id IS NOT NULL
                   AND m.exact_recipient IS NULL
                   AND {ELIGIBLE_PENDING}
                   AND NOT {RETURNED}
                   AND m.wait_until_ms > :now
                   AND NOT EXISTS(SELECT 1 FROM messages reply WHERE reply.reply_to = m.id)
             )"
        ),
        rusqlite::named_params! {
            ":agent": agent.to_string(),
            ":now": now as i64,
        },
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

/// How handing a pending message to its recipient agent fared.
#[derive(Debug)]
pub(crate) enum MessageHandoff {
    /// The message is settled and `Accepted` is the run it became.
    Accepted(Box<crate::agent_execution::Accepted>),
    /// The message is already settled or still held for a waiting asker.
    Unavailable,
    /// An earlier message to the same recipient has not reached it yet.
    Behind,
    /// Every agent slot is taken.
    NoSlot,
    /// The agent's queue of waiting prompts is full.
    QueueFull,
}

/// How many messages `cagents inbox --all` lists.
const RECENT: usize = 50;

pub(super) fn migrate(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    let current: u32 = tx
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|error| error.to_string())?;
    if current < 5 {
        // SQLite draws `randomblob` from the operating system's entropy.
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS mailbox_key(
                 key INTEGER PRIMARY KEY CHECK(key = 0),
                 secret BLOB NOT NULL CHECK(length(secret) = 32)
             ) STRICT;
             INSERT OR IGNORE INTO mailbox_key(key, secret) VALUES (0, randomblob(32));
             CREATE TABLE IF NOT EXISTS messages(
                 id TEXT PRIMARY KEY,
                 sender_lineage TEXT,
                 sender_session TEXT,
                 sender_title TEXT,
                 recipient_lineage TEXT,
                 delivered_session TEXT,
                 reply_to TEXT,
                 body TEXT NOT NULL,
                 wait_until_ms INTEGER,
                 state TEXT NOT NULL CHECK(state IN ('pending', 'delivered', 'read')),
                 created_ms INTEGER NOT NULL,
                 settled_ms INTEGER
             ) STRICT;
             CREATE INDEX IF NOT EXISTS messages_by_recipient
                 ON messages(recipient_lineage, state, created_ms);
             CREATE INDEX IF NOT EXISTS messages_pending
                 ON messages(created_ms) WHERE state = 'pending';
             CREATE INDEX IF NOT EXISTS messages_by_reply ON messages(reply_to);",
        )
        .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// Eligible arrival heads are notification evidence, not read receipts.
/// Normal posts advance atomically; held replies are admitted only while
/// still pending after release. Partial reads never manufacture an arrival.
pub(super) fn migrate_attention(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS mailbox_attention_heads(
        lineage TEXT PRIMARY KEY, message TEXT NOT NULL
    ) STRICT;
    INSERT OR IGNORE INTO mailbox_attention_heads(lineage,message)
        SELECT recipient_lineage,id FROM messages WHERE rowid IN (
            SELECT MAX(m.rowid) FROM messages m LEFT JOIN messages asked ON asked.id=m.reply_to
            WHERE m.recipient_lineage IS NOT NULL
              AND (m.reply_to IS NULL
                   OR (asked.id IS NOT NULL AND (asked.wait_until_ms IS NULL
                       OR asked.wait_until_ms <= m.created_ms
                       OR (m.state != 'pending' AND m.settled_ms >= asked.wait_until_ms)))
                   OR (asked.id IS NULL AND m.state='pending'))
            GROUP BY m.recipient_lineage
        );",
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// A lineage column; NULL stands for the user.
struct Recipient(Option<Lineage>);

impl ToSql for Recipient {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(match self.0 {
            Some(lineage) => ToSqlOutput::from(lineage.to_string()),
            None => ToSqlOutput::from(rusqlite::types::Null),
        })
    }
}

/// Counts the messages left through a registry and the connections opened
/// from it, so a thread can wait for the next without holding the registry.
/// Anything else that should end such a wait, such as a peer being
/// forgotten or the daemon stopping, notifies it too. Changes to the live
/// sessions are counted apart, for a relay that lists them.
#[derive(Default)]
pub(crate) struct MailPosted {
    generations: std::sync::Mutex<Generations>,
    changed: std::sync::Condvar,
}

/// How many notifications there have been of each kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Generations {
    pub(crate) mail: u64,
    pub(crate) sessions: u64,
}

impl MailPosted {
    fn locked(&self) -> std::sync::MutexGuard<'_, Generations> {
        self.generations.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn notify(&self) {
        self.locked().mail += 1;
        self.changed.notify_all();
    }

    /// A session started, ended or changed what a listing says of it.
    pub(crate) fn notify_sessions(&self) {
        self.locked().sessions += 1;
        self.changed.notify_all();
    }

    pub(crate) fn generations(&self) -> Generations {
        *self.locked()
    }

    /// Waits until a notification of mail after `seen`, or `deadline`.
    pub(crate) fn wait_past(&self, seen: u64, deadline: std::time::Instant) {
        self.wait_while(deadline, |now| now.mail == seen);
    }

    /// Waits until a notification of either kind after `seen`, or
    /// `deadline`.
    pub(crate) fn wait_past_either(&self, seen: Generations, deadline: std::time::Instant) {
        self.wait_while(deadline, |now| now == seen);
    }

    fn wait_while(&self, deadline: std::time::Instant, unchanged: impl Fn(Generations) -> bool) {
        let timeout = deadline.saturating_duration_since(std::time::Instant::now());
        drop(
            self.changed
                .wait_timeout_while(self.locked(), timeout, |now| unchanged(*now))
                .unwrap_or_else(|p| p.into_inner()),
        );
    }
}

/// How a message comes to be recorded.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Posting<'a> {
    /// Left here, and recorded as a new message.
    New,
    /// Named by whoever left it, who may leave it again.
    Once,
    /// Carried from the linked device it names, which may give it again.
    Carried(&'a str),
}

pub(super) const COLUMNS: &str =
    "id, sender_lineage, sender_session, sender_title, recipient_lineage,
     delivered_session, reply_to, body, wait_until_ms, state, created_ms, sender_device";

// Group only the pending index. An index ordered by recipient across all states
// can satisfy GROUP BY but reads settled mail too.
const ELIGIBLE_ATTENTION: &str =
    "SELECT p.recipient_lineage AS lineage, MAX(p.rowid) AS message_rowid
    FROM messages p INDEXED BY messages_pending LEFT JOIN messages asked ON asked.id = p.reply_to
    WHERE p.state = 'pending' AND p.recipient_lineage IS NOT NULL
      AND p.exact_recipient IS NULL AND (asked.wait_until_ms IS NULL OR asked.wait_until_ms <= ?1)
    GROUP BY p.recipient_lineage";

fn attention_heads(
    db: &Connection,
    now: u64,
) -> Result<(BTreeMap<Lineage, MessageId>, bool), String> {
    let mut query = db
        .prepare_cached(&format!(
            "SELECT eligible.lineage,
                 CASE WHEN eligible.message_rowid <= COALESCE(previous.rowid, 0)
                      THEN h.message END
             FROM ({ELIGIBLE_ATTENTION}) eligible
             LEFT JOIN mailbox_attention_heads h ON h.lineage = eligible.lineage
             LEFT JOIN messages previous ON previous.id = h.message"
        ))
        .map_err(|e| e.to_string())?;
    let rows = query
        .query_map([now as i64], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .map_err(|e| e.to_string())?;
    let mut heads = BTreeMap::new();
    let mut needs_advance = false;
    for row in rows {
        let (lineage, message) = row.map_err(|e| e.to_string())?;
        if let Some(message) = message {
            heads.insert(
                Lineage(lineage.parse().map_err(|e: uuid::Error| e.to_string())?),
                message.parse().map_err(|e: uuid::Error| e.to_string())?,
            );
        } else {
            needs_advance = true;
        }
    }
    Ok((heads, needs_advance))
}

pub(super) fn message(row: &Row<'_>) -> rusqlite::Result<Message> {
    fn id<T: std::str::FromStr>(row: &Row<'_>, column: usize) -> rusqlite::Result<Option<T>> {
        row.get::<_, Option<String>>(column)?
            .map(|value| {
                value.parse().map_err(|_| {
                    rusqlite::Error::FromSqlConversionFailure(
                        column,
                        rusqlite::types::Type::Text,
                        format!("stored message ID `{value}` is invalid").into(),
                    )
                })
            })
            .transpose()
    }
    Ok(Message {
        id: id(row, 0)?.ok_or(rusqlite::Error::InvalidColumnType(
            0,
            "id".into(),
            rusqlite::types::Type::Null,
        ))?,
        from: Party {
            lineage: id::<TerminalId>(row, 1)?.map(Lineage),
            session: id(row, 2)?,
            title: row.get(3)?,
            device: row.get(11)?,
        },
        to: Party {
            lineage: id::<TerminalId>(row, 4)?.map(Lineage),
            session: id(row, 5)?,
            title: None,
            device: None,
        },
        reply_to: id(row, 6)?,
        body: row.get(7)?,
        wait_until_ms: row.get::<_, Option<i64>>(8)?.map(|ms| ms as u64),
        state: match row.get::<_, String>(9)?.as_str() {
            "pending" => State::Pending,
            "delivered" => State::Delivered,
            _ => State::Read,
        },
        created_ms: row.get::<_, i64>(10)? as u64,
    })
}

// Leave room for the correlated server envelope and the authenticated
// recipient session added to pending copies after selection. The body and
// metadata are measured together, so large historical titles also fit safely.
const INBOX_MESSAGE_BYTES: usize = crate::terminal::ipc::MAX_FRAME_BYTES - 4096;

fn select_messages(
    db: &Connection,
    recipient: Option<Lineage>,
    session: Option<TerminalId>,
    query: &Inbox,
) -> Result<Vec<Message>, AcceptanceError> {
    let recent = query.all && query.replies_to.is_none();
    let (filter, limit) = match (&query.replies_to, query.all) {
        (Some(_), _) => (
            "AND reply_to = ?2 AND state = 'pending'",
            MAX_PENDING as i64,
        ),
        (None, true) => ("AND ?2 IS NULL", RECENT as i64),
        (None, false) => ("AND ?2 IS NULL AND state = 'pending'", MAX_PENDING as i64),
    };
    // Pending batches start with the oldest records so new arrivals cannot
    // displace messages between reads. History still selects the newest first.
    let order = if recent { "DESC" } else { "ASC" };
    let mut statement = db
        .prepare_cached(&format!(
            "SELECT {COLUMNS} FROM messages WHERE recipient_lineage IS ?1 {filter}
             AND (exact_recipient IS NULL OR exact_recipient = ?4)
             ORDER BY created_ms {order}, rowid {order} LIMIT ?3"
        ))
        .map_err(store_error)?;
    let rows = statement
        .query_map(
            params![
                Recipient(recipient),
                query.replies_to.map(|id| id.to_string()),
                limit,
                session.map(|id| id.to_string()),
            ],
            message,
        )
        .map_err(store_error)?;
    let mut messages = Vec::new();
    let mut bytes = 0;
    for row in rows {
        let message = row.map_err(store_error)?;
        let size =
            postcard::experimental::serialized_size(&message).map_err(|error| error.to_string())?;
        if size > INBOX_MESSAGE_BYTES - bytes {
            if messages.is_empty() {
                return Err(format!(
                    "Message {} cannot fit in an inbox reply; its state is unchanged",
                    message.id
                )
                .into());
            }
            break;
        }
        bytes += size;
        messages.push(message);
    }
    if recent {
        messages.reverse();
    }
    Ok(messages)
}

/// Whether this user message was already posted under its stable ID. The
/// courier may since have moved it to the session that resumed its
/// recipient's conversation.
fn has_user_message(db: &Connection, message: &Message) -> Result<bool, AcceptanceError> {
    use rusqlite::OptionalExtension;
    let existing = db
        .query_row(
            "SELECT recipient_lineage IS ?2
                 AND sender_lineage IS NULL AND sender_device IS NULL AND body = ?3
             FROM messages WHERE id = ?1",
            params![
                message.id.to_string(),
                Recipient(message.to.lineage),
                message.body,
            ],
            |row| row.get::<_, bool>(0),
        )
        .optional()
        .map_err(store_error)?;
    match existing {
        Some(false) => Err("This feedback ID already belongs to another message".into()),
        Some(true) => Ok(true),
        None => Ok(false),
    }
}

/// The database of delivered messages that belongs to the one at `registry`.
pub(in crate::host) fn delivered_frames_beside(registry: &std::path::Path) -> std::path::PathBuf {
    registry.with_extension("mailbox-frames.sqlite3")
}

fn open_delivered_frames(path: &std::path::Path) -> Result<DeliveredFrames, String> {
    super::schema::prepare_file(path)?;
    DeliveredFrames::open(path, super::BUSY_TIMEOUT).map_err(|error| error.to_string())
}

/// Opens the copy at `path` as a start does.
pub(in crate::host) fn try_delivered_frames(path: &std::path::Path) -> Result<(), String> {
    open_delivered_frames(path).map(drop)
}

/// Writes to the copy at `path` as deliveries do, which never change a row.
pub(in crate::host) fn try_writing_delivered_frames(path: &std::path::Path) -> Result<(), String> {
    let frames = open_delivered_frames(path)?;
    let (first, second) = (TerminalId::new(), TerminalId::new());
    let rows = [(first, [1; 32]), (first, [2; 32]), (second, [1; 32])];
    for (recipient, digest) in rows {
        let evidence = FrameEvidence {
            digest,
            lengths: vec![1],
        };
        if !frames.record(recipient, &evidence)? {
            return Err("a delivery isn't recorded".into());
        }
    }
    for (recipient, digest) in rows {
        frames.forget(recipient, digest)?;
    }
    Ok(())
}

impl Registry {
    pub(crate) fn open_delivered_frames(&self) -> Result<DeliveredFrames, String> {
        let path = std::path::absolute(delivered_frames_beside(&self.path))
            .map_err(|error| error.to_string())?;
        open_delivered_frames(&path)
    }

    /// The key that seals delivered messages, made when the store was.
    pub(crate) fn mailbox_key(&self) -> Result<[u8; 32], String> {
        let secret: Vec<u8> = self
            .db
            .query_row("SELECT secret FROM mailbox_key WHERE key = 0", [], |row| {
                row.get(0)
            })
            .map_err(|error| error.to_string())?;
        secret
            .try_into()
            .map_err(|_| "The stored mailbox key is invalid".to_owned())
    }

    /// Records a new message, unless its recipient already has as many
    /// waiting as it may. The user reads messages only when they choose to,
    /// so each sender has its own allowance there and one cannot use up
    /// everyone's.
    pub(crate) fn post_message(&mut self, message: &Message) -> Result<(), AcceptanceError> {
        self.post_routed_message(message, None, Posting::New)
            .map(drop)
    }

    /// Records a message whose ID its sender chose, unless it was kept already:
    /// a sender that did not hear it was leaves it again.
    pub(crate) fn keep_message_once(&mut self, message: &Message) -> Result<(), AcceptanceError> {
        self.keep_message_once_if_new(message).map(drop)
    }

    pub(crate) fn keep_message_once_if_new(
        &mut self,
        message: &Message,
    ) -> Result<bool, AcceptanceError> {
        self.post_routed_message(message, None, Posting::Once)
    }

    /// Records mail `device` carried here for a session of this computer,
    /// unless it was kept already: the device gives it again until it hears
    /// it was kept. A reply to it goes back to the device. Returns whether it
    /// was new here.
    pub(crate) fn keep_carried_message(
        &mut self,
        message: &Message,
        device: &str,
    ) -> Result<bool, AcceptanceError> {
        self.post_routed_message(message, None, Posting::Carried(device))
    }

    /// The current daemon alone can hand this raw user message to its exact
    /// session. The stable ID also lets the candidate retry after a crash.
    pub(crate) fn post_exact_user_message(
        &mut self,
        message: &Message,
        session: TerminalId,
    ) -> Result<(), AcceptanceError> {
        self.post_routed_message(message, Some(session), Posting::New)
            .map(drop)
    }

    #[cfg(test)]
    pub(crate) fn has_user_message(&self, message: &Message) -> Result<bool, AcceptanceError> {
        has_user_message(&self.db, message)
    }

    /// Returns whether `message` was recorded now rather than before.
    fn post_routed_message(
        &mut self,
        message: &Message,
        exact_recipient: Option<TerminalId>,
        posting: Posting<'_>,
    ) -> Result<bool, AcceptanceError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(store_error)?;
        if exact_recipient.is_some() && has_user_message(&tx, message)? {
            return Ok(false);
        }
        if posting != Posting::New
            && tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM messages WHERE id = ?1)",
                    [message.id.to_string()],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(store_error)?
        {
            return Ok(false);
        }
        let pending: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM messages
                 WHERE recipient_lineage IS ?1 AND state = 'pending'
                   AND (?1 IS NOT NULL OR sender_lineage IS ?2)
                   AND (exact_recipient IS NULL OR exact_recipient = ?3)",
                params![
                    Recipient(message.to.lineage),
                    Recipient(message.from.lineage),
                    exact_recipient.map(|id| id.to_string()),
                ],
                |row| row.get(0),
            )
            .map_err(store_error)?;
        if pending as usize >= MAX_PENDING {
            return Err(AcceptanceError::MailboxFull(match message.to.lineage {
                Some(_) => format!(
                    "{} already has {MAX_PENDING} messages waiting; try again once it has read them",
                    message.to.label()
                ),
                None => format!(
                    "The user has not read your last {MAX_PENDING} messages; try again once they have read them"
                ),
            }));
        }
        #[cfg(test)]
        super::pause(super::Pause::MailboxRead);
        tx.execute(
            "INSERT INTO messages(id, sender_lineage, sender_session, sender_title,
                 recipient_lineage, reply_to, body, wait_until_ms, state, created_ms, exact_recipient,
                 sender_device, carried_from)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', ?9, ?10, ?11, ?12)",
            params![
                message.id.to_string(),
                Recipient(message.from.lineage),
                message.from.session.map(|id| id.to_string()),
                message.from.title,
                Recipient(message.to.lineage),
                message.reply_to.map(|id| id.to_string()),
                message.body,
                message.wait_until_ms.map(|ms| ms as i64),
                message.created_ms as i64,
                exact_recipient.map(|id| id.to_string()),
                message.from.device,
                match posting {
                    Posting::Carried(device) => Some(device),
                    Posting::New | Posting::Once => None,
                },
            ],
        )
        .map_err(store_error)?;
        if let Some(lineage) = message.to.lineage
            && exact_recipient.is_none()
        {
            tx.execute(
                "INSERT INTO mailbox_attention_heads(lineage,message)
                SELECT ?1,?2 WHERE NOT EXISTS(SELECT 1 FROM messages asked
                    WHERE asked.id=?3 AND asked.wait_until_ms > ?4)
                ON CONFLICT(lineage) DO UPDATE SET message=excluded.message",
                params![
                    lineage.to_string(),
                    message.id.to_string(),
                    message.reply_to.map(|id| id.to_string()),
                    message.created_ms as i64
                ],
            )
            .map_err(store_error)?;
        }
        tx.commit().map_err(store_error)?;
        self.mail_posted.notify();
        Ok(true)
    }

    /// Has this connection tell `posted`'s waiters of the mail it leaves, so
    /// a waiter outlives the connection it began beside.
    pub(crate) fn share_mail_posted(&mut self, posted: std::sync::Arc<MailPosted>) {
        self.mail_posted = posted;
    }

    /// Actual unread recipients, including temporarily held replies. This
    /// controls retirement independently from arrival eligibility.
    pub(crate) fn pending_message_lineages(
        &self,
    ) -> Result<std::collections::BTreeSet<Lineage>, String> {
        self.pending_message_lineages_with_exact(false)
    }

    pub(crate) fn pending_message_lineages_including_exact(
        &self,
    ) -> Result<std::collections::BTreeSet<Lineage>, String> {
        self.pending_message_lineages_with_exact(true)
    }

    fn pending_message_lineages_with_exact(
        &self,
        include_exact: bool,
    ) -> Result<std::collections::BTreeSet<Lineage>, String> {
        let mut query = self
            .db
            .prepare_cached(
                "SELECT DISTINCT recipient_lineage FROM messages INDEXED BY messages_pending
                 WHERE state = 'pending' AND recipient_lineage IS NOT NULL
                   AND (?1 OR exact_recipient IS NULL)",
            )
            .map_err(|e| e.to_string())?;
        query
            .query_map([include_exact], |row| row.get::<_, String>(0))
            .map_err(|e| e.to_string())?
            .map(|row| {
                Ok(Lineage(
                    row.map_err(|e| e.to_string())?
                        .parse()
                        .map_err(|e: uuid::Error| e.to_string())?,
                ))
            })
            .collect()
    }

    /// Moves pending exact-session messages whose session no longer runs to
    /// the live session of the same lineage, which resumed that conversation
    /// after a restart or reopen. When more than one session of the lineage
    /// is hosted, prefers `preferred`, then a session with an open pane, then
    /// the newest in lineage succession. Messages with no live successor keep
    /// waiting for their session.
    #[cfg(test)]
    pub(crate) fn retarget_exact_messages(
        &mut self,
        live: &BTreeMap<TerminalId, Lineage>,
    ) -> Result<(), String> {
        self.retarget_exact_messages_preferring(live, &BTreeMap::new())
    }

    pub(crate) fn retarget_exact_messages_preferring(
        &mut self,
        live: &BTreeMap<TerminalId, Lineage>,
        preferred: &BTreeMap<Lineage, TerminalId>,
    ) -> Result<(), String> {
        let stranded = {
            let mut query = self
                .db
                .prepare_cached(
                    "SELECT DISTINCT recipient_lineage, exact_recipient FROM messages
                     INDEXED BY messages_pending
                     WHERE state = 'pending' AND exact_recipient IS NOT NULL",
                )
                .map_err(|error| error.to_string())?;
            query
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
                .map_err(|error| error.to_string())?
        };
        for (lineage, exact) in stranded {
            if exact
                .parse::<TerminalId>()
                .is_ok_and(|exact| live.contains_key(&exact))
            {
                continue;
            }
            let Ok(lineage_id) = lineage.parse::<TerminalId>().map(Lineage) else {
                continue;
            };
            let candidates: Vec<TerminalId> = live
                .iter()
                .filter(|(_, member)| **member == lineage_id)
                .map(|(session, _)| *session)
                .collect();
            let Some(successor) = (match candidates.as_slice() {
                [] => None,
                [only] => Some(*only),
                many => preferred
                    .get(&lineage_id)
                    .copied()
                    .filter(|id| many.contains(id))
                    .or_else(|| {
                        let succession = self.lineage_succession(lineage_id).unwrap_or_default();
                        many.iter().copied().min_by_key(|session| {
                            let has_pane =
                                self.chat_pane_descriptor(*session).ok().flatten().is_some();
                            let rank = succession
                                .iter()
                                .position(|id| id == session)
                                .unwrap_or(usize::MAX);
                            (!has_pane, rank, *session)
                        })
                    }),
            }) else {
                continue;
            };
            self.db
                .execute(
                    "UPDATE messages SET exact_recipient = ?3
                     WHERE state = 'pending' AND recipient_lineage = ?1 AND exact_recipient = ?2",
                    params![lineage, exact, successor.to_string()],
                )
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    /// Protect a live author with feedback waiting, without reserving
    /// capacity for other sessions of its lineage.
    pub(crate) fn exact_feedback_waits(
        &self,
        lineage: Lineage,
        session: TerminalId,
    ) -> Result<bool, String> {
        self.db
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM messages
                 WHERE state = 'pending' AND recipient_lineage = ?1 AND exact_recipient = ?2)",
            )
            .and_then(|mut query| {
                query.query_row(params![lineage.to_string(), session.to_string()], |row| {
                    row.get(0)
                })
            })
            .map_err(|error| error.to_string())
    }

    /// Admit newly eligible pending arrivals under the caller's existing
    /// registry lock. A reply read during its hold is never admitted later.
    /// Newer ordinary arrival heads cover older held replies on release.
    pub(crate) fn reconcile_message_attention(
        &mut self,
        now: u64,
    ) -> Result<BTreeMap<Lineage, MessageId>, String> {
        let (heads, needs_advance) = attention_heads(&self.db, now)?;
        if !needs_advance {
            return Ok(heads);
        }

        // Recompute eligibility after reserving the writer. A competing inbox
        // read may have settled a released reply since the read above.
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        tx.prepare_cached(&format!(
            "INSERT INTO mailbox_attention_heads(lineage,message)
             SELECT recipient_lineage,id FROM messages WHERE rowid IN (
                 SELECT message_rowid FROM ({ELIGIBLE_ATTENTION})
             )
             ON CONFLICT(lineage) DO UPDATE SET message=excluded.message
             WHERE (SELECT rowid FROM messages WHERE id=excluded.message) >
                 COALESCE((SELECT rowid FROM messages WHERE id=mailbox_attention_heads.message),0)"
        ))
        .and_then(|mut query| query.execute([now as i64]))
        .map_err(|e| e.to_string())?;
        let (heads, _) = attention_heads(&tx, now)?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(heads)
    }

    /// The message `recipient` received whose ID begins with `handle`.
    #[cfg(test)]
    pub(crate) fn received_message(
        &self,
        recipient: Option<Lineage>,
        handle: &str,
    ) -> Result<Message, AcceptanceError> {
        self.received_session_message(recipient, None, handle)
    }

    pub(crate) fn received_session_message(
        &self,
        recipient: Option<Lineage>,
        session: Option<TerminalId>,
        handle: &str,
    ) -> Result<Message, AcceptanceError> {
        let Some(handle) = id_prefix(handle) else {
            return Err(format!(
                "No message {handle} was left for you; name one by at least {MIN_ID_PREFIX} characters of its ID"
            )
            .into());
        };
        let mut statement = self
            .db
            .prepare_cached(&format!(
                "SELECT {COLUMNS} FROM messages
                 WHERE recipient_lineage IS ?1 AND substr(id, 1, length(?2)) = ?2
                   AND (exact_recipient IS NULL OR exact_recipient = ?3)
                 LIMIT 2"
            ))
            .map_err(store_error)?;
        let found: Vec<Message> = statement
            .query_map(
                params![
                    Recipient(recipient),
                    handle,
                    session.map(|id| id.to_string())
                ],
                message,
            )
            .and_then(Iterator::collect)
            .map_err(store_error)?;
        match <[Message; 1]>::try_from(found) {
            Ok([message]) => Ok(message),
            Err(found) if found.is_empty() => {
                Err(format!("No message {handle} was left for you").into())
            }
            Err(_) => {
                Err(format!("Several messages begin with {handle}; give more of the ID").into())
            }
        }
    }

    /// The oldest pending message each lineage may now receive, and when the
    /// next reply held for a waiting asker is released. One at a time: the
    /// next waits for the turn this one starts to finish. A message to the
    /// user is never delivered: the user reads it.
    #[cfg(test)]
    pub(crate) fn deliverable_messages(
        &self,
        now: u64,
    ) -> Result<(Vec<Message>, Option<u64>), String> {
        let everyone = self.pending_message_lineages_including_exact()?;
        let (messages, released) = self.delivery_heads(now, &everyone)?;
        Ok((
            messages.into_iter().map(|head| head.message).collect(),
            released,
        ))
    }

    /// The recipients of pending messages that something here could take one
    /// for: those with a conversation, as `hosted` names them, and those with an
    /// open agent, whose conversation a message opens. Mail for any other waits
    /// until it is back, which can take as long as mail is kept, and most of it
    /// can be such.
    pub(crate) fn reachable_recipients(
        &self,
        hosted: &std::collections::BTreeSet<Lineage>,
    ) -> Result<std::collections::BTreeSet<Lineage>, String> {
        let waiting = self.pending_message_lineages_including_exact()?;
        let mut has_agent = self
            .db
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM live_agents WHERE session_id = ?1)
                     OR EXISTS(SELECT 1 FROM session_lineages l
                               JOIN live_agents a ON a.session_id = l.session_id
                               WHERE l.lineage = ?1)",
            )
            .map_err(|error| error.to_string())?;
        let mut reachable = std::collections::BTreeSet::new();
        for lineage in waiting {
            if hosted.contains(&lineage)
                || has_agent
                    .query_row([lineage.to_string()], |row| row.get::<_, bool>(0))
                    .map_err(|error| error.to_string())?
            {
                reachable.insert(lineage);
            }
        }
        Ok(reachable)
    }

    /// The oldest pending message each of `recipients` may now receive, and when
    /// the next reply held for any waiting asker is released. What cagents
    /// itself sent is in a line of its own: it can have to wait for a turn to
    /// end that another's message may join.
    pub(crate) fn delivery_heads(
        &self,
        now: u64,
        recipients: &std::collections::BTreeSet<Lineage>,
    ) -> Result<(Vec<DeliveryHead>, Option<u64>), String> {
        let released: Option<i64> = self
            .db
            .prepare_cached(
                "SELECT MIN(asked.wait_until_ms) FROM messages m
                 JOIN messages asked ON asked.id = m.reply_to
                 WHERE m.state = 'pending' AND asked.wait_until_ms > ?1",
            )
            .and_then(|mut released| released.query_row([now as i64], |row| row.get(0)))
            .map_err(|error| error.to_string())?;
        let released = released.map(|ms| ms as u64);
        if recipients.is_empty() {
            return Ok((Vec::new(), released));
        }
        let recipients: Vec<String> = recipients.iter().map(Lineage::to_string).collect();
        let recipients = serde_json::to_string(&recipients).map_err(|error| error.to_string())?;
        let mut statement = self
            .db
            .prepare_cached(&format!(
                "SELECT {COLUMNS}, exact_recipient FROM messages WHERE rowid IN (
                     SELECT message_rowid FROM (
                         SELECT m.rowid AS message_rowid, row_number() OVER (
                             PARTITION BY m.recipient_lineage, m.exact_recipient, {RETURNED},
                                 m.sender_lineage IS NULL AND m.sender_session IS NULL
                                     AND m.sender_title IS ?2
                             ORDER BY m.created_ms, m.rowid
                         ) AS position
                         FROM messages m INDEXED BY messages_pending
                         LEFT JOIN messages asked ON asked.id = m.reply_to
                         WHERE m.state = 'pending'
                           AND m.recipient_lineage IN (SELECT value FROM json_each(?3))
                           AND (asked.wait_until_ms IS NULL OR asked.wait_until_ms <= ?1)
                     ) WHERE position = 1
                 )
                 ORDER BY created_ms, recipient_lineage"
            ))
            .map_err(|error| error.to_string())?;
        let messages = statement
            .query_map(
                params![now as i64, Party::cagents().title, recipients],
                |row| {
                    let exact = row
                        .get::<_, Option<String>>(12)?
                        .map(|id| {
                            id.parse::<TerminalId>().map_err(|error| {
                                rusqlite::Error::FromSqlConversionFailure(
                                    12,
                                    rusqlite::types::Type::Text,
                                    Box::new(error),
                                )
                            })
                        })
                        .transpose()?;
                    Ok(DeliveryHead {
                        message: message(row)?,
                        exact,
                    })
                },
            )
            .and_then(Iterator::collect)
            .map_err(|error| error.to_string())?;
        Ok((messages, released))
    }

    /// The oldest message to `agent`'s conversation that waits to become one
    /// of its runs, as `messages_wait_for_agent` finds them.
    pub(crate) fn next_message_in_line(
        &self,
        agent: crate::model::AgentId,
        now: u64,
    ) -> Result<Option<Message>, String> {
        use rusqlite::OptionalExtension;
        self.db
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM messages WHERE rowid = (
                         SELECT m.rowid FROM live_agents a JOIN messages m
                             ON m.recipient_lineage = coalesce(
                                 (SELECT lineage FROM session_lineages WHERE session_id = a.session_id),
                                 a.session_id)
                         WHERE a.id = :agent AND m.exact_recipient IS NULL
                             AND {ELIGIBLE_PENDING} AND NOT {RETURNED}
                         ORDER BY m.created_ms, m.rowid LIMIT 1)"
                ),
                rusqlite::named_params! {":agent": agent.to_string(), ":now": now as i64},
                message,
            )
            .optional()
            .map_err(|error| error.to_string())
    }

    /// Settles a message as given to `session`. False when it was already
    /// settled, by another delivery or by its recipient reading it.
    pub(crate) fn deliver_message(
        &mut self,
        id: MessageId,
        session: TerminalId,
        now: u64,
    ) -> Result<bool, String> {
        let claim = self.deliver_messages(&[id], session, now, uuid::Uuid::new_v4())?;
        if claim.ids.is_empty() {
            return Ok(false);
        }
        self.settle_conversation_claim(&claim, ClaimOutcome::KeepDelivered)?;
        Ok(true)
    }

    /// Every pending message `lineage` may now receive, oldest first: what
    /// the courier hands its conversation together, in one prompt. A reply
    /// held for an asker still waiting on it stays out, as it does of
    /// [`Self::deliverable_messages`].
    pub(crate) fn deliverable_to(
        &self,
        lineage: Lineage,
        now: u64,
    ) -> Result<Vec<Message>, String> {
        let mut statement = self
            .db
            .prepare_cached(&format!(
                "SELECT {COLUMNS} FROM messages m
                 WHERE m.recipient_lineage = :lineage AND m.exact_recipient IS NULL
                     AND {ELIGIBLE_PENDING}
                 ORDER BY m.created_ms, m.rowid LIMIT :limit"
            ))
            .map_err(|error| error.to_string())?;
        statement
            .query_map(
                rusqlite::named_params! {
                    ":lineage": lineage.to_string(),
                    ":now": now as i64,
                    ":limit": MAX_PENDING as i64,
                },
                message,
            )
            .and_then(Iterator::collect)
            .map_err(|error| error.to_string())
    }

    /// Atomically claims all eligible `ids` for `session` and returns them
    /// in the order given. A reply held for a waiting asker stays pending.
    ///
    /// Runs under WAL `PRAGMA synchronous=NORMAL`: `PreDispatch` is strictly
    /// transient before [`Self::mark_claim_dispatched`] (which commits `FULL`
    /// and syncs both commits together). A process crash keeps `PreDispatch`
    /// in the page cache for recovery back to `'pending'`, and a power loss
    /// before dispatch leaves the message `'pending'` (or recovers
    /// `PreDispatch` to `'pending'`).
    pub(crate) fn deliver_messages(
        &mut self,
        ids: &[MessageId],
        session: TerminalId,
        now: u64,
        courier: uuid::Uuid,
    ) -> Result<ConversationClaim, String> {
        // A courier's identity followed by the hand-over's identity. Legacy
        // tokens were a single UUID, even for acknowledged deliveries.
        let token = ClaimToken::pre_dispatch(courier);
        let settled = self.commit_without_sync(|tx| {
            let mut settled = Vec::with_capacity(ids.len());
            {
                let mut update = prepare_delivery_claim(tx).map_err(|error| error.to_string())?;
                let session = session.to_string();
                for id in ids {
                    if update
                        .execute(rusqlite::named_params! {
                            ":id": id.to_string(), ":session": session, ":now": now as i64,
                            ":claim": token.as_bytes(),
                        })
                        .map_err(|error| error.to_string())?
                        == 1
                    {
                        settled.push(*id);
                    }
                }
            }
            Ok(settled)
        })?;
        Ok(ConversationClaim {
            ids: settled,
            session,
            token,
        })
    }

    /// Promotes a `PreDispatch` (32-byte) claim to `DispatchedLocal` (33-byte)
    /// or `DispatchedRetained` (49-byte) immediately before handing the prompt
    /// to the provider. Updates `claim.token` and `claim.ids` in place to the
    /// subset still claimed (excluding any marked `'read'` by a racing inbox
    /// read) and returns that subset. On SQLite error, leaves `claim` at its
    /// 32-byte `PreDispatch` token so the caller can release it back to pending.
    pub(crate) fn mark_claim_dispatched(
        &mut self,
        claim: &mut ConversationClaim,
        target: DispatchTarget,
    ) -> Result<Vec<MessageId>, AcceptanceError> {
        let Some(next) = claim.token.dispatched(target) else {
            return Err(AcceptanceError::Invalid(
                "Only a pre-dispatch claim can be marked dispatched".into(),
            ));
        };
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(store_error)?;
        let mut still_claimed = Vec::with_capacity(claim.ids.len());
        {
            let mut update = tx
                .prepare_cached(
                    "UPDATE messages SET delivery_claim = ?3
                     WHERE id = ?1 AND state = 'delivered' AND delivery_claim = ?2",
                )
                .map_err(store_error)?;
            for &id in &claim.ids {
                if update
                    .execute(params![
                        id.to_string(),
                        claim.token.as_bytes(),
                        next.as_bytes(),
                    ])
                    .map_err(store_error)?
                    == 1
                {
                    still_claimed.push(id);
                }
            }
        }
        tx.commit().map_err(store_error)?;
        claim.token = next;
        claim.ids = still_claimed.clone();
        Ok(still_claimed)
    }

    /// Atomically claims the eligible `ids` for `session`'s terminal hook with
    /// a 32-byte `PreDispatch` token so a daemon crash or dropped socket before
    /// the reply flushes leaves them recoverable. Storage can be busy for
    /// longer than the hook `listens`: nothing is kept claimed for one that
    /// has stopped. If `!listens()` trips after commit and immediate rollback
    /// fails (for example `SQLITE_BUSY`), returns [`HookClaim::Abandoned`] so
    /// the caller can queue a retry through `settle_hook_claim`.
    pub(in crate::host) fn claim_messages_for_hook(
        &mut self,
        ids: &[MessageId],
        session: TerminalId,
        now: u64,
        claim_epoch: uuid::Uuid,
        listens: impl Fn() -> bool,
    ) -> Result<HookClaim, String> {
        let token = ClaimToken::pre_dispatch(claim_epoch);
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if !listens() {
            return Ok(HookClaim::None);
        }
        let mut settled = Vec::with_capacity(ids.len());
        {
            let mut update = prepare_delivery_claim(&tx).map_err(|error| error.to_string())?;
            let session = session.to_string();
            for id in ids {
                if update
                    .execute(rusqlite::named_params! {
                        ":id": id.to_string(), ":session": session, ":now": now as i64,
                        ":claim": token.as_bytes(),
                    })
                    .map_err(|error| error.to_string())?
                    == 1
                {
                    settled.push(*id);
                }
            }
        }
        tx.commit().map_err(|error| error.to_string())?;
        if settled.is_empty() {
            return Ok(HookClaim::None);
        }
        let claim = ConversationClaim {
            ids: settled,
            session,
            token,
        };
        if listens() {
            return Ok(HookClaim::Claimed(claim));
        }
        // The commit itself outlasted the hook, which dropped them: return our
        // exact claim back to pending, or return `Abandoned(claim)` if rollback
        // fails so the courier's claim-retry queue releases it without waiting
        // for a daemon restart.
        let rolled_back = (|| -> rusqlite::Result<()> {
            let tx = self
                .db
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            for id in &claim.ids {
                tx.execute(
                    "UPDATE messages SET state = 'pending', delivered_session = NULL,
                         settled_ms = NULL, delivery_claim = NULL
                     WHERE id = ?1 AND state = 'delivered' AND delivery_claim = ?2",
                    params![id.to_string(), claim.token.as_bytes()],
                )?;
            }
            tx.commit()
        })();
        match rolled_back {
            Ok(()) => Ok(HookClaim::None),
            Err(error) => {
                tracing::warn!(
                    %error,
                    session = %claim.session,
                    "cannot immediately roll back abandoned hook claim; deferring release"
                );
                Ok(HookClaim::Abandoned(claim))
            }
        }
    }

    /// Settles this hand-over alone. An inbox receipt or a newer hand-over
    /// may have superseded it while the conversation was answering.
    ///
    /// - [`ClaimOutcome::KeepDelivered`] only clears `delivery_claim = NULL`
    ///   on rows already durably `'delivered'` by [`Self::mark_claim_dispatched`],
    ///   so it commits under WAL `PRAGMA synchronous=NORMAL` (zero extra fsync).
    /// - [`ClaimOutcome::ReturnPending`] flips a refused message back to
    ///   `'pending'` and MUST stay `PRAGMA synchronous=FULL` so a refused
    ///   message is never lost across power failure.
    pub(crate) fn settle_conversation_claim(
        &mut self,
        claim: &ConversationClaim,
        outcome: ClaimOutcome,
    ) -> Result<(), AcceptanceError> {
        let relax_sync = matches!(outcome, ClaimOutcome::KeepDelivered);
        self.try_claim_op_with_sync(relax_sync, |db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut failed_row = None;
            {
                let sql = match outcome {
                    ClaimOutcome::KeepDelivered => {
                        "UPDATE messages SET delivery_claim = NULL
                     WHERE id = ?1 AND state = 'delivered' AND delivery_claim = ?2"
                    }
                    ClaimOutcome::ReturnPending => {
                        "UPDATE messages SET state = 'pending',
                         delivered_session = NULL, settled_ms = NULL, delivery_claim = NULL
                     WHERE id = ?1 AND state = 'delivered' AND delivery_claim = ?2"
                    }
                };
                let mut update = tx.prepare_cached(sql)?;
                for id in &claim.ids {
                    match update.execute(params![id.to_string(), claim.token.as_bytes()]) {
                        Ok(_) => {}
                        // Keep valid rows settled even when one message keeps
                        // failing. Retrying the claim only touches rows that
                        // still carry its token.
                        Err(error) if row_constraint(&error) && !tx.is_autocommit() => {
                            failed_row.get_or_insert(error);
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
            tx.commit()?;
            failed_row.map_or(Ok(()), Err)
        })
    }

    /// Unsettled ordinary conversation hand-overs left by earlier couriers,
    /// grouped by claim token, delivered session and claim timestamp, with
    /// each batch ordered as `deliverable_to` delivered it.
    pub(crate) fn orphaned_conversation_claims(
        &mut self,
        courier: uuid::Uuid,
    ) -> Result<Vec<OrphanedConversationClaim>, AcceptanceError> {
        let epoch = courier.as_bytes().as_slice();
        self.try_claim_op(|db| {
            let mut grouped: BTreeMap<_, Vec<Message>> = BTreeMap::new();
            {
                let mut query = db.prepare_cached(&format!(
                    "SELECT {COLUMNS}, delivery_claim, settled_ms FROM messages
                     WHERE {ORPHANED_CLAIM} AND exact_recipient IS NULL
                     ORDER BY created_ms, rowid"
                ))?;
                let rows = query.query_map([epoch], |row| {
                    let msg = message(row)?;
                    let raw_token: Vec<u8> = row.get(12)?;
                    let token = <[u8; 32]>::try_from(raw_token).map_err(|_| {
                        rusqlite::Error::FromSqlConversionFailure(
                            12,
                            rusqlite::types::Type::Blob,
                            "stored delivery claim is not 32 bytes".into(),
                        )
                    })?;
                    let settled_ms: Option<i64> = row.get(13)?;
                    Ok((msg, token, settled_ms))
                })?;
                for row in rows {
                    let (mut msg, token, settled_ms) = row?;
                    let (Some(session), Some(settled_ms)) =
                        (msg.to.session, settled_ms.map(|ms| ms as u64))
                    else {
                        continue;
                    };
                    msg.state = State::Pending;
                    grouped
                        .entry((token, session, settled_ms))
                        .or_default()
                        .push(msg);
                }
            }
            if grouped.is_empty() {
                return Ok(Vec::new());
            }
            let mut siblings = db.prepare_cached(&format!(
                "SELECT {COLUMNS} FROM messages
                 WHERE delivered_session = ?1 AND settled_ms = ?2
                   AND exact_recipient IS NULL AND state IN ('delivered', 'read')
                   AND (delivery_claim IS NULL OR delivery_claim = ?3)
                   AND recipient_lineage IS ?4
                 ORDER BY created_ms, rowid"
            ))?;
            let mut claims = Vec::with_capacity(grouped.len());
            for ((token, session, settled_ms), messages) in grouped {
                let ids = messages.iter().map(|msg| msg.id).collect();
                let is_cagents = messages.first().is_some_and(|msg| msg.from.is_cagents());
                let recipient_lineage = messages.first().and_then(|msg| msg.to.lineage);
                let mut batch: Vec<Message> = siblings
                    .query_map(
                        params![
                            session.to_string(),
                            settled_ms as i64,
                            token.as_slice(),
                            Recipient(recipient_lineage),
                        ],
                        message,
                    )?
                    .collect::<rusqlite::Result<Vec<_>>>()?
                    .into_iter()
                    .filter(|msg| msg.from.is_cagents() == is_cagents)
                    .collect();
                let settled_batch = if batch.len() > messages.len() {
                    for msg in &mut batch {
                        msg.state = State::Pending;
                    }
                    batch
                } else {
                    Vec::new()
                };
                claims.push(OrphanedConversationClaim {
                    claim: ConversationClaim {
                        ids,
                        session,
                        token: ClaimToken::PreDispatch(token),
                    },
                    settled_ms,
                    messages,
                    settled_batch,
                });
            }
            Ok(claims)
        })
    }

    /// Recover hand-overs whose answers were never durably settled by a
    /// previous daemon epoch:
    /// - 32-byte `PreDispatch` claims (both ordinary and exact-recipient) never
    ///   reached a provider or hook socket and return to `pending`, except
    ///   ordinary (`exact_recipient IS NULL`) claims whose `delivered_session`
    ///   is in `deferred_sessions` (deferred during Pass 1 or still being
    ///   adopted), which stay untouched and report `deferred = true`.
    /// - 33-byte `DispatchedLocal` claims reached an actor with no surviving
    ///   `Once` journal and stay `delivered` to prevent double-sends.
    /// - 49-byte `DispatchedRetained` claims defer while their session is in
    ///   `deferred_sessions`; when that exact `actor_instance` is live in
    ///   `live_takes_once_actors`, they stay untouched in SQLite and are
    ///   returned in [`RecoveryResult::live_retained`] so the caller can query
    ///   `handle.taken_and_pending` outside the registry lock and settle them
    ///   via [`Self::settle_live_retained_claims`]; if that helper exited or was
    ///   replaced, they stay `delivered` with `delivery_claim = NULL`.
    pub(in crate::host) fn recover_conversation_claims(
        &mut self,
        courier: uuid::Uuid,
        live_takes_once_actors: &BTreeMap<TerminalId, uuid::Uuid>,
        deferred_sessions: &BTreeSet<TerminalId>,
    ) -> Result<RecoveryResult, AcceptanceError> {
        const CANDIDATES: &str =
            "SELECT rowid, id, delivered_session, exact_recipient, delivery_claim FROM messages
             WHERE state = 'delivered' AND typeof(delivery_claim) = 'blob'
               AND length(delivery_claim) IN (32, 33, 49)
               AND substr(delivery_claim, 1, 16) <> ?1
             ORDER BY rowid";
        const RESET_ROW: &str = "UPDATE messages
             SET state = 'pending', delivered_session = NULL, settled_ms = NULL,
                 delivery_claim = NULL
             WHERE rowid = ?1 AND state = 'delivered' AND delivery_claim = ?2";
        const KEEP_ROW: &str = "UPDATE messages
             SET delivery_claim = NULL
             WHERE rowid = ?1 AND state = 'delivered' AND delivery_claim = ?2";
        let epoch = courier.as_bytes().as_slice();
        let mut deferred = false;
        let mut live_retained = Vec::new();
        self.try_claim_op(|db| {
            let rows = db
                .prepare(CANDIDATES)?
                .query_map([epoch], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Vec<u8>>(4)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if rows.is_empty() {
                return Ok(());
            }
            let mut reset = db.prepare(RESET_ROW)?;
            let mut keep = db.prepare(KEEP_ROW)?;
            let mut failure = None;
            for (rowid, id_text, delivered_session, exact_recipient, claim) in rows {
                let session = delivered_session
                    .as_deref()
                    .and_then(|id| id.parse::<TerminalId>().ok());
                let reset_to_pending = match claim.as_slice() {
                    bytes if bytes.len() == 32 => {
                        if exact_recipient.is_none()
                            && session.is_some_and(|id| deferred_sessions.contains(&id))
                        {
                            deferred = true;
                            continue;
                        }
                        true
                    }
                    bytes if bytes.len() == 33 && bytes[32] == DISPATCHED_LOCAL_TAG => false,
                    bytes if bytes.len() == 49 && bytes[32] == DISPATCHED_RETAINED_TAG => {
                        if session.is_some_and(|id| deferred_sessions.contains(&id)) {
                            deferred = true;
                            continue;
                        }
                        let instance: [u8; 16] = bytes[33..49]
                            .try_into()
                            .expect("49-byte claim carries a 16-byte actor instance");
                        let instance = uuid::Uuid::from_bytes(instance);
                        if let Some(session) = session
                            && live_takes_once_actors.get(&session) == Some(&instance)
                            && let Ok(id) = id_text.parse::<MessageId>()
                        {
                            live_retained.push(LiveRetainedClaim {
                                id,
                                claim,
                                session,
                                actor_instance: instance,
                            });
                            continue;
                        }
                        false
                    }
                    _ => continue,
                };
                let statement = if reset_to_pending {
                    &mut reset
                } else {
                    &mut keep
                };
                match statement.execute(params![rowid, claim.as_slice()]) {
                    Ok(_) => {}
                    Err(error) if row_constraint(&error) => {
                        failure.get_or_insert(error);
                    }
                    Err(error) => return Err(error),
                }
            }
            failure.map_or(Ok(()), Err)
        })?;
        Ok(RecoveryResult {
            deferred,
            live_retained,
        })
    }

    /// Completes phase 2 of surviving 49-byte `DispatchedRetained` recovery
    /// inside a single `BEGIN IMMEDIATE` transaction, compare-and-updating on
    /// each row's exact 49-byte `delivery_claim` blob:
    /// - `taken` entries settle directly as `delivered` (`delivery_claim = NULL`)
    ///   without ever passing through `pending`.
    /// - `untaken` entries return to `pending` so the courier redelivers them.
    ///
    /// Returns whether at least one row transitioned back to `pending`.
    pub(in crate::host) fn settle_live_retained_claims(
        &mut self,
        taken: &[LiveRetainedClaim],
        untaken: &[LiveRetainedClaim],
    ) -> Result<bool, AcceptanceError> {
        if taken.is_empty() && untaken.is_empty() {
            return Ok(false);
        }
        let mut returned_pending = false;
        self.try_claim_op(|db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut failed_row = None;
            {
                let mut keep = tx.prepare_cached(
                    "UPDATE messages SET delivery_claim = NULL
                     WHERE id = ?1 AND state = 'delivered' AND delivery_claim = ?2",
                )?;
                for entry in taken {
                    match keep.execute(params![entry.id.to_string(), entry.claim.as_slice()]) {
                        Ok(_) => {}
                        Err(error) if row_constraint(&error) && !tx.is_autocommit() => {
                            failed_row.get_or_insert(error);
                        }
                        Err(error) => return Err(error),
                    }
                }
                let mut reset = tx.prepare_cached(
                    "UPDATE messages
                     SET state = 'pending', delivered_session = NULL, settled_ms = NULL,
                         delivery_claim = NULL
                     WHERE id = ?1 AND state = 'delivered' AND delivery_claim = ?2",
                )?;
                for entry in untaken {
                    match reset.execute(params![entry.id.to_string(), entry.claim.as_slice()]) {
                        Ok(changed) => {
                            returned_pending |= changed > 0;
                        }
                        Err(error) if row_constraint(&error) && !tx.is_autocommit() => {
                            failed_row.get_or_insert(error);
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
            tx.commit()?;
            failed_row.map_or(Ok(()), Err)
        })?;
        Ok(returned_pending)
    }

    /// Durable removal replies waiting to be sent back to `device` over its
    /// relay connection, oldest original message first.
    pub(in crate::host) fn pending_device_removal_replies(
        &self,
        device: &str,
    ) -> Result<Vec<PendingDeviceRemovalReply>, String> {
        let mut statement = self
            .db
            .prepare_cached(
                "SELECT delivery_claim FROM messages
                 WHERE state = 'read' AND carried_from = ?1
                   AND typeof(delivery_claim) = 'blob'
                 ORDER BY created_ms, rowid",
            )
            .map_err(|error| error.to_string())?;
        let blobs = statement
            .query_map([device], |row| row.get::<_, Vec<u8>>(0))
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|error| error.to_string())?;
        Ok(blobs
            .into_iter()
            .filter_map(|blob| decode_device_removal_reply(&blob))
            .collect())
    }

    /// Clears a durable cross-device removal reply once the remote device has
    /// accepted it or permanently refused it, matching its exact stored blob.
    pub(in crate::host) fn clear_device_removal_reply(
        &mut self,
        original_id: MessageId,
        claim_blob: &[u8],
    ) -> Result<(), String> {
        self.db
            .execute(
                "UPDATE messages SET delivery_claim = NULL
                 WHERE id = ?1 AND state = 'read' AND delivery_claim = ?2",
                params![original_id.to_string(), claim_blob],
            )
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// A conversation has already answered. Queue a retry on contention so
    /// the registry and the sender need not wait out the normal busy timeout.
    fn try_claim_op<T>(
        &mut self,
        op: impl FnOnce(&mut Connection) -> rusqlite::Result<T>,
    ) -> Result<T, AcceptanceError> {
        self.try_claim_op_with_sync(false, op)
    }

    fn try_claim_op_with_sync<T>(
        &mut self,
        normal_sync: bool,
        op: impl FnOnce(&mut Connection) -> rusqlite::Result<T>,
    ) -> Result<T, AcceptanceError> {
        let mut db =
            super::PragmaOverride::set(&mut self.db, "busy_timeout", 0).map_err(store_error)?;
        let (result, sync_restored) = if normal_sync {
            let mut synced = super::PragmaOverride::set(&mut db, "synchronous", "NORMAL")
                .map_err(store_error)?;
            let result = op(&mut synced);
            let sync_restored = synced.restore();
            (result, sync_restored)
        } else {
            (op(&mut db), Ok(()))
        };
        let restored = db.restore();
        match (result, sync_restored, restored) {
            (Ok(value), Ok(()), Ok(())) => Ok(value),
            (Err(error), _, _) | (Ok(_), Err(error), _) | (Ok(_), Ok(()), Err(error)) => {
                Err(store_error(error))
            }
        }
    }

    /// Settles a pending message as given to its recipient agent and accepts
    /// `request`, the message's prompt, as that agent's next run, in one
    /// transaction: neither the message nor the run exists without the other.
    /// A message that must wait, behind an earlier one or for room, stays
    /// pending. One a follow-up goes behind `waits_for_slot` as a run instead,
    /// as the follow-up does.
    ///
    /// While a session waits for the recipient's answer, the recipient takes
    /// its messages past the agent limit: the asker holds a slot itself, and
    /// with every slot held by askers none of them would get an answer. This
    /// only starts agents that are already open, one run each.
    pub(crate) fn hand_message_to_agent(
        &mut self,
        id: MessageId,
        session: TerminalId,
        origin: &crate::agent_execution::Origin,
        request: &crate::agent_execution::Submit,
        waits_for_slot: bool,
        now: u64,
    ) -> Result<MessageHandoff, String> {
        use super::execution::QUEUE_FULL;
        use crate::agent_execution::AcceptanceError;
        let slots = self.concurrency();
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if earlier_message_waits(&tx, id, now)? {
            return Ok(MessageHandoff::Behind);
        }
        let slots = if recipient_is_awaited(&tx, id, now)? {
            usize::MAX
        } else {
            slots
        };
        let claimed = prepare_delivery_claim(&tx)
            .and_then(|mut update| {
                update.execute(rusqlite::named_params! {
                    ":id": id.to_string(), ":session": session.to_string(), ":now": now as i64,
                    ":claim": rusqlite::types::Null,
                })
            })
            .map_err(|error| error.to_string())?
            == 1;
        if !claimed {
            return Ok(MessageHandoff::Unavailable);
        }
        // Dropping the transaction returns a message that cannot become a run
        // yet to its queue.
        let accepted = match Self::submit_agent_in(&tx, origin, request, waits_for_slot, now, slots)
        {
            Ok(accepted) => accepted,
            Err(AcceptanceError::LimitReached(_)) => return Ok(MessageHandoff::NoSlot),
            Err(AcceptanceError::Invalid(error)) if error.starts_with(QUEUE_FULL) => {
                return Ok(MessageHandoff::QueueFull);
            }
            Err(error) => return Err(error.into()),
        };
        tx.commit().map_err(|error| error.to_string())?;
        Ok(MessageHandoff::Accepted(Box::new(accepted)))
    }

    /// Withdraws what cagents itself wrote to `recipient` that was not said:
    /// the messages count as read, and the runs still waiting to be sent that
    /// were made of them end, for the reason `why`. One already on its way
    /// comes back to no queue if it never arrives.
    pub(crate) fn withdraw_cagents_messages(
        &mut self,
        recipient: Lineage,
        why: &str,
        now: u64,
    ) -> Result<Withdrawn, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let recipient = recipient.0.to_string();
        let cagents = Party::cagents().title;
        let messages = tx
            .execute(
                "UPDATE messages SET state = 'read', delivery_claim = NULL,
                     settled_ms = coalesce(settled_ms, ?3)
                 WHERE recipient_lineage = ?1 AND state IN ('pending', 'delivered')
                   AND sender_lineage IS NULL AND sender_session IS NULL AND sender_title = ?2
                   AND sender_device IS NULL",
                params![recipient, cagents, now as i64],
            )
            .map_err(|error| error.to_string())?;
        // The prefix condition lets SQLite use the partial index, as in
        // `RETURNED`.
        let runs = tx
            .prepare_cached(
                "SELECT r.id FROM messages m JOIN agent_runs r
                     ON r.idempotency_key GLOB 'cagents-message:*'
                    AND r.idempotency_key = 'cagents-message:' || m.id
                 WHERE m.recipient_lineage = ?1 AND m.sender_lineage IS NULL
                   AND m.sender_session IS NULL AND m.sender_title = ?2
                   AND m.sender_device IS NULL AND r.state = 'accepted'",
            )
            .and_then(|mut statement| {
                statement
                    .query_map(params![recipient, cagents], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .map_err(|error| error.to_string())?;
        let mut ended = 0;
        for run in runs {
            let run = run
                .parse::<crate::model::RunId>()
                .map_err(|_| "A stored run ID is invalid")?;
            ended += usize::from(super::execution::withdraw_unsent_in(&tx, run, why, now)?);
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(Withdrawn {
            messages,
            runs: ended,
        })
    }

    /// Returns bodies without changing delivery state. A reply that cannot
    /// reach its client therefore leaves the messages available to retry.
    #[cfg(test)]
    pub(crate) fn peek_messages(
        &self,
        recipient: Option<Lineage>,
        query: &Inbox,
    ) -> Result<Vec<Message>, AcceptanceError> {
        self.peek_session_messages(recipient, None, query)
    }

    pub(crate) fn peek_session_messages(
        &self,
        recipient: Option<Lineage>,
        session: Option<TerminalId>,
        query: &Inbox,
    ) -> Result<Vec<Message>, AcceptanceError> {
        select_messages(&self.db, recipient, session, query)
    }

    /// Atomically validates the whole receipt against its recipient before
    /// marking its messages read, pending or handed to a conversation, as
    /// [`Self::read_messages`] does. Already read or pruned IDs are harmless.
    pub(crate) fn acknowledge_messages(
        &mut self,
        recipient: Option<Lineage>,
        session: Option<TerminalId>,
        receipt: &Receipt,
        now: u64,
    ) -> Result<(), AcceptanceError> {
        receipt.validate()?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(store_error)?;
        for id in &receipt.ids {
            let foreign: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM messages WHERE id = ?1 AND
                     (recipient_lineage IS NOT ?2 OR
                      (exact_recipient IS NOT NULL AND exact_recipient IS NOT ?3)))",
                    params![
                        id.to_string(),
                        Recipient(recipient),
                        session.map(|id| id.to_string())
                    ],
                    |row| row.get(0),
                )
                .map_err(store_error)?;
            if foreign {
                return Err("A mailbox receipt may acknowledge only the caller's messages".into());
            }
        }
        #[cfg(test)]
        super::pause(super::Pause::MailboxRead);
        for id in &receipt.ids {
            tx.execute(
                READ_UPDATE_IN_LINEAGE,
                params![
                    id.to_string(),
                    session.map(|id| id.to_string()),
                    now as i64,
                    Recipient(recipient)
                ],
            )
            .map_err(store_error)?;
        }
        tx.commit().map_err(store_error)
    }

    /// The messages `recipient` asks for, oldest first. Those it had not yet
    /// received are marked read, so the courier no longer delivers them, and
    /// so are those handed to its conversation, so that a hand-over refused
    /// afterwards does not give them again.
    pub(crate) fn read_messages(
        &mut self,
        recipient: Option<Lineage>,
        session: Option<TerminalId>,
        query: &Inbox,
        now: u64,
    ) -> Result<Vec<Message>, AcceptanceError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(store_error)?;
        let mut messages = select_messages(&tx, recipient, session, query)?;
        #[cfg(test)]
        super::pause(super::Pause::MailboxRead);
        for message in &mut messages {
            if !matches!(message.state, State::Pending | State::Delivered) {
                continue;
            }
            tx.execute(
                READ_UPDATE,
                params![
                    message.id.to_string(),
                    session.map(|id| id.to_string()),
                    now as i64
                ],
            )
            .map_err(store_error)?;
            if message.state == State::Pending {
                message.to.session = session;
            }
            message.state = State::Read;
        }
        tx.commit().map_err(store_error)?;
        Ok(messages)
    }

    /// Forgets messages sent before `before`, whatever became of them.
    pub(crate) fn prune_messages(&mut self, before: u64) -> Result<usize, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let removed = tx
            .execute(
                "DELETE FROM messages WHERE created_ms < ?1",
                [before as i64],
            )
            .map_err(|e| e.to_string())?;
        tx.execute_batch(
            "DELETE FROM mailbox_attention_heads WHERE NOT EXISTS(
                SELECT 1 FROM messages WHERE id=mailbox_attention_heads.message);",
        )
        .map_err(|e| e.to_string())?;
        super::device_relay::prune_peer_lineages_in(&tx, before)?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(removed)
    }

    pub(crate) fn message(&self, id: MessageId) -> Result<Option<Message>, String> {
        use rusqlite::OptionalExtension;
        self.db
            .query_row(
                &format!("SELECT {COLUMNS} FROM messages WHERE id = ?1"),
                [id.to_string()],
                message,
            )
            .optional()
            .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_feedback_stays_bound_to_its_session_through_claim_recovery_and_downgrade() {
        let (mut store, _directory) = registry();
        let exact = TerminalId::new();
        let successor = TerminalId::new();
        let lineage = Lineage(TerminalId::new());
        let feedback = message(Party::user(), party(lineage), 1);
        let ordinary = message(Party::user(), party(lineage), 2);
        store.post_exact_user_message(&feedback, exact).unwrap();
        assert!(!store.pending_message_lineages().unwrap().contains(&lineage));
        assert!(
            store
                .pending_message_lineages_including_exact()
                .unwrap()
                .contains(&lineage)
        );
        store.post_exact_user_message(&feedback, exact).unwrap();
        store.post_message(&ordinary).unwrap();
        let query = Inbox {
            all: false,
            replies_to: None,
        };
        let ids = |session| {
            store
                .peek_session_messages(Some(lineage), Some(session), &query)
                .unwrap()
                .into_iter()
                .map(|message| message.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(exact), [feedback.id, ordinary.id]);
        assert_eq!(ids(successor), [ordinary.id]);
        assert!(
            store
                .deliver_messages(&[feedback.id], successor, 3, uuid::Uuid::new_v4())
                .unwrap()
                .ids
                .is_empty()
        );
        assert!(store.exact_feedback_waits(lineage, exact).unwrap());
        assert!(!store.exact_feedback_waits(lineage, successor).unwrap());
        assert!(
            store
                .acknowledge_messages(
                    Some(lineage),
                    Some(successor),
                    &Receipt {
                        ids: vec![feedback.id]
                    },
                    3,
                )
                .is_err()
        );
        let mut claim = store
            .deliver_messages(&[feedback.id, ordinary.id], exact, 4, uuid::Uuid::new_v4())
            .unwrap();
        assert_eq!(claim.ids, [feedback.id, ordinary.id]);
        // PreDispatch (32B) recovers BOTH exact-recipient and ordinary rows so
        // an exact-recipient message is never lost on a crash before dispatch.
        assert_eq!(
            store
                .recover_conversation_claims(
                    uuid::Uuid::new_v4(),
                    &BTreeMap::new(),
                    &BTreeSet::new(),
                )
                .unwrap(),
            RecoveryResult::default()
        );
        assert_eq!(
            store.message(feedback.id).unwrap().unwrap().state,
            State::Pending
        );
        assert_eq!(
            store.message(ordinary.id).unwrap().unwrap().state,
            State::Pending
        );
        assert!(store.exact_feedback_waits(lineage, exact).unwrap());
        assert!(!store.exact_feedback_waits(lineage, successor).unwrap());

        // Re-claim and promote to DispatchedLocal (33B): recovery must keep
        // BOTH delivered and clear `delivery_claim` so local/Codex actors
        // never double-send on daemon restart.
        claim = store
            .deliver_messages(&[feedback.id, ordinary.id], exact, 5, uuid::Uuid::new_v4())
            .unwrap();
        assert_eq!(
            store
                .mark_claim_dispatched(&mut claim, DispatchTarget::Irrevocable)
                .unwrap(),
            [feedback.id, ordinary.id]
        );
        assert_eq!(claim.token.as_bytes().len(), 33);
        assert_eq!(
            store
                .recover_conversation_claims(
                    uuid::Uuid::new_v4(),
                    &BTreeMap::new(),
                    &BTreeSet::new(),
                )
                .unwrap(),
            RecoveryResult::default()
        );
        for id in [feedback.id, ordinary.id] {
            let delivered = store.message(id).unwrap().unwrap();
            assert_eq!(delivered.state, State::Delivered);
            assert_eq!(delivered.to.session, Some(exact));
        }
        store
            .settle_conversation_claim(&claim, ClaimOutcome::ReturnPending)
            .unwrap();
        assert_eq!(
            store.message(feedback.id).unwrap().unwrap().state,
            State::Delivered
        );
        let path = store.path().to_path_buf();
        drop(store);
        assert_eq!(
            Registry::downgrade_at(&path, 44).unwrap(),
            Some(super::super::SCHEMA_VERSION)
        );
        let store = Registry::at(&path).unwrap();
        assert!(store.message(feedback.id).unwrap().is_none());
        assert!(store.message(ordinary.id).unwrap().is_some());
    }

    #[test]
    fn a_hook_takes_each_message_once_and_no_recovery_gives_it_again() {
        let (mut store, _directory) = registry();
        let session = TerminalId::new();
        let lineage = Lineage(session);
        let first = message(Party::user(), party(lineage), 1);
        let second = message(Party::user(), party(lineage), 2);
        store.post_message(&first).unwrap();
        store.post_message(&second).unwrap();
        let ids = [first.id, second.id];
        let epoch = uuid::Uuid::new_v4();
        let HookClaim::Claimed(claim) = store
            .claim_messages_for_hook(&ids, session, 3, epoch, || true)
            .unwrap()
        else {
            panic!("hook claims waiting messages");
        };
        assert_eq!(claim.ids, ids);
        assert_eq!(claim.token.as_bytes().len(), 32);
        // A second hook, or the courier, finds nothing left to give.
        assert!(matches!(
            store
                .claim_messages_for_hook(&ids, session, 4, epoch, || true)
                .unwrap(),
            HookClaim::None
        ));
        assert!(store.deliverable_to(lineage, 4).unwrap().is_empty());
        // If the daemon crashes before the hook reply flushes, restart
        // recovery returns the unsettled 32-byte claim to pending.
        store
            .recover_conversation_claims(uuid::Uuid::new_v4(), &BTreeMap::new(), &BTreeSet::new())
            .unwrap();
        for id in ids {
            assert_eq!(store.message(id).unwrap().unwrap().state, State::Pending);
        }
        // A failed or disconnected flush returns the claim to pending immediately.
        let HookClaim::Claimed(claim) = store
            .claim_messages_for_hook(&ids, session, 5, epoch, || true)
            .unwrap()
        else {
            panic!("reclaimed after crash recovery");
        };
        store
            .settle_conversation_claim(&claim, ClaimOutcome::ReturnPending)
            .unwrap();
        for id in ids {
            assert_eq!(store.message(id).unwrap().unwrap().state, State::Pending);
        }
        // Once the hook reply flushes, KeepDelivered clears delivery_claim so
        // a later daemon restart leaves them delivered.
        let HookClaim::Claimed(claim) = store
            .claim_messages_for_hook(&ids, session, 6, epoch, || true)
            .unwrap()
        else {
            panic!("reclaimed after flush failure");
        };
        store
            .settle_conversation_claim(&claim, ClaimOutcome::KeepDelivered)
            .unwrap();
        store
            .recover_conversation_claims(uuid::Uuid::new_v4(), &BTreeMap::new(), &BTreeSet::new())
            .unwrap();
        for id in ids {
            let delivered = store.message(id).unwrap().unwrap();
            assert_eq!(delivered.state, State::Delivered);
            assert_eq!(delivered.to.session, Some(session));
        }
    }

    #[test]
    fn a_hook_that_stopped_listening_leaves_its_messages_waiting() {
        let (mut store, _directory) = registry();
        let session = TerminalId::new();
        let lineage = Lineage(session);
        let waiting = message(Party::user(), party(lineage), 1);
        store.post_message(&waiting).unwrap();
        let epoch = uuid::Uuid::new_v4();
        // It gave up while the write waited its turn, or during the commit.
        for answers in [0, 1] {
            let asked = std::cell::Cell::new(0);
            let given = store
                .claim_messages_for_hook(&[waiting.id], session, 3, epoch, || {
                    asked.set(asked.get() + 1);
                    asked.get() <= answers
                })
                .unwrap();
            assert!(matches!(given, HookClaim::None));
            assert_eq!(asked.get(), answers + 1);
            let left = store.message(waiting.id).unwrap().unwrap();
            assert_eq!(left.state, State::Pending);
            let deliverable = store.deliverable_to(lineage, 4).unwrap();
            assert_eq!(deliverable.len(), 1);
            assert_eq!(deliverable[0].id, waiting.id);
        }
        // If post-commit rollback fails (for example SQLITE_BUSY), the claim is
        // returned as `HookClaim::Abandoned` so the caller can queue retries
        // instead of stranding the message until daemon restart.
        store
            .db
            .execute_batch(&format!(
                "CREATE TEMP TRIGGER block_hook_rollback BEFORE UPDATE OF state ON messages
                 WHEN OLD.id = '{}' AND NEW.state = 'pending'
                 BEGIN SELECT RAISE(ABORT, 'simulated rollback failure'); END;",
                waiting.id
            ))
            .unwrap();
        let asked = std::cell::Cell::new(0);
        let abandoned = store
            .claim_messages_for_hook(&[waiting.id], session, 4, epoch, || {
                asked.set(asked.get() + 1);
                asked.get() <= 1
            })
            .unwrap();
        let HookClaim::Abandoned(abandoned_claim) = abandoned else {
            panic!("expected HookClaim::Abandoned when post-commit rollback fails");
        };
        assert_eq!(abandoned_claim.ids, [waiting.id]);
        store
            .db
            .execute_batch("DROP TRIGGER block_hook_rollback")
            .unwrap();
        store
            .settle_conversation_claim(&abandoned_claim, ClaimOutcome::ReturnPending)
            .unwrap();
        assert_eq!(
            store.message(waiting.id).unwrap().unwrap().state,
            State::Pending
        );

        let HookClaim::Claimed(claim) = store
            .claim_messages_for_hook(&[waiting.id], session, 5, epoch, || true)
            .unwrap()
        else {
            panic!("listening hook receives claim");
        };
        assert_eq!(claim.ids, [waiting.id]);
    }

    #[test]
    fn dispatched_retained_claims_defer_during_adoption_and_recover_only_for_live_instance() {
        let (mut store, _directory) = registry();
        let old_epoch = uuid::Uuid::new_v4();
        let new_epoch = uuid::Uuid::new_v4();

        let live_session = TerminalId::new();
        let live_lineage = Lineage(live_session);
        let live_instance = uuid::Uuid::new_v4();
        let live_ordinary = message(Party::user(), party(live_lineage), 1);
        let live_exact = message(Party::user(), party(live_lineage), 2);
        let live_read = message(Party::user(), party(live_lineage), 3);
        store.post_message(&live_ordinary).unwrap();
        store
            .post_exact_user_message(&live_exact, live_session)
            .unwrap();
        store.post_message(&live_read).unwrap();
        let mut live_claim = store
            .deliver_messages(
                &[live_ordinary.id, live_exact.id, live_read.id],
                live_session,
                10,
                old_epoch,
            )
            .unwrap();
        // A racing inbox read marks `live_read` read before mark_claim_dispatched;
        // promotion narrows `live_claim.ids` to the still-claimed subset.
        store
            .acknowledge_messages(
                Some(live_lineage),
                Some(live_session),
                &Receipt {
                    ids: vec![live_read.id],
                },
                11,
            )
            .unwrap();
        let promoted = store
            .mark_claim_dispatched(&mut live_claim, DispatchTarget::Retained(live_instance))
            .unwrap();
        assert_eq!(promoted, [live_ordinary.id, live_exact.id]);
        assert_eq!(live_claim.ids, [live_ordinary.id, live_exact.id]);
        assert_eq!(live_claim.token.as_bytes().len(), 49);

        let restarted_session = TerminalId::new();
        let restarted_lineage = Lineage(restarted_session);
        let dead_instance = uuid::Uuid::new_v4();
        let replacement_instance = uuid::Uuid::new_v4();
        let restarted_msg = message(Party::user(), party(restarted_lineage), 4);
        store.post_message(&restarted_msg).unwrap();
        let mut restarted_claim = store
            .deliver_messages(&[restarted_msg.id], restarted_session, 12, old_epoch)
            .unwrap();
        store
            .mark_claim_dispatched(
                &mut restarted_claim,
                DispatchTarget::Retained(dead_instance),
            )
            .unwrap();

        let adopting_session = TerminalId::new();
        let adopting_lineage = Lineage(adopting_session);
        let adopting_instance = uuid::Uuid::new_v4();
        let adopting_msg = message(Party::user(), party(adopting_lineage), 5);
        store.post_message(&adopting_msg).unwrap();
        let mut adopting_claim = store
            .deliver_messages(&[adopting_msg.id], adopting_session, 13, old_epoch)
            .unwrap();
        store
            .mark_claim_dispatched(
                &mut adopting_claim,
                DispatchTarget::Retained(adopting_instance),
            )
            .unwrap();

        // Phase 1: while `adopting_session` is still being adopted, recovery
        // defers it, keeps `restarted_session` (replaced instance) delivered
        // with cleared claim, and leaves `live_session` (matching instance)
        // untouched in `delivered` while returning it in `live_retained` so the
        // caller can query `already_taken` before deciding its fate.
        let mut live_actors = BTreeMap::from([
            (live_session, live_instance),
            (restarted_session, replacement_instance),
        ]);
        let still_taking_up = BTreeSet::from([adopting_session]);
        let first_pass = store
            .recover_conversation_claims(new_epoch, &live_actors, &still_taking_up)
            .unwrap();
        assert!(first_pass.deferred);
        assert_eq!(
            first_pass.live_retained,
            vec![
                LiveRetainedClaim {
                    id: live_ordinary.id,
                    claim: live_claim.token.as_bytes().to_vec(),
                    session: live_session,
                    actor_instance: live_instance,
                },
                LiveRetainedClaim {
                    id: live_exact.id,
                    claim: live_claim.token.as_bytes().to_vec(),
                    session: live_session,
                    actor_instance: live_instance,
                },
            ]
        );
        // Neither live candidate bounced to pending before `already_taken`.
        assert_eq!(
            store.message(live_ordinary.id).unwrap().unwrap().state,
            State::Delivered
        );
        assert_eq!(
            store.message(live_exact.id).unwrap().unwrap().state,
            State::Delivered
        );
        assert_eq!(
            store.message(live_read.id).unwrap().unwrap().state,
            State::Read
        );
        assert_eq!(
            store.message(restarted_msg.id).unwrap().unwrap().state,
            State::Delivered
        );
        let stored_claim = |store: &Registry, id: MessageId| -> Option<Vec<u8>> {
            store
                .db
                .query_row(
                    "SELECT delivery_claim FROM messages WHERE id = ?1",
                    [id.to_string()],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(stored_claim(&store, restarted_msg.id), None);
        assert_eq!(
            store.message(adopting_msg.id).unwrap().unwrap().state,
            State::Delivered
        );
        assert_eq!(
            stored_claim(&store, adopting_msg.id).as_deref(),
            Some(adopting_claim.token.as_bytes())
        );

        // Phase 2: `live_ordinary` was already taken by the helper (settles
        // directly to `delivered` with `delivery_claim = NULL`, NEVER passing
        // through `pending`), while `live_exact` was not taken (resets to
        // `pending` and stays bound to `live_session`).
        store
            .db
            .execute_batch(&format!(
                "CREATE TEMP TRIGGER forbid_taken_pending BEFORE UPDATE OF state ON messages
                 WHEN OLD.id = '{}' AND NEW.state = 'pending'
                 BEGIN SELECT RAISE(ABORT, 'taken row must never bounce to pending'); END;",
                live_ordinary.id
            ))
            .unwrap();
        let returned = store
            .settle_live_retained_claims(
                &first_pass.live_retained[..1],
                &first_pass.live_retained[1..],
            )
            .unwrap();
        assert!(returned);
        assert_eq!(
            store.message(live_ordinary.id).unwrap().unwrap().state,
            State::Delivered
        );
        assert_eq!(stored_claim(&store, live_ordinary.id), None);
        assert_eq!(
            store.message(live_exact.id).unwrap().unwrap().state,
            State::Pending
        );
        assert_eq!(stored_claim(&store, live_exact.id), None);
        assert!(
            store
                .exact_feedback_waits(live_lineage, live_session)
                .unwrap()
        );

        // Once adoption finishes with the exact surviving instance, phase 1
        // returns `adopting_msg` in `live_retained` with `deferred: false`, and
        // phase 2 resets it to pending when untaken.
        live_actors.insert(adopting_session, adopting_instance);
        let second_pass = store
            .recover_conversation_claims(new_epoch, &live_actors, &BTreeSet::new())
            .unwrap();
        assert!(!second_pass.deferred);
        assert_eq!(second_pass.live_retained.len(), 1);
        assert_eq!(second_pass.live_retained[0].id, adopting_msg.id);
        assert!(
            store
                .settle_live_retained_claims(&[], &second_pass.live_retained)
                .unwrap()
        );
        assert_eq!(
            store.message(adopting_msg.id).unwrap().unwrap().state,
            State::Pending
        );

        // Explicit refusal while alive still releases a 49-byte claim to pending.
        let mut active_claim = store
            .deliver_messages(&[adopting_msg.id], adopting_session, 20, new_epoch)
            .unwrap();
        store
            .mark_claim_dispatched(
                &mut active_claim,
                DispatchTarget::Retained(adopting_instance),
            )
            .unwrap();
        store
            .settle_conversation_claim(&active_claim, ClaimOutcome::ReturnPending)
            .unwrap();
        assert_eq!(
            store.message(adopting_msg.id).unwrap().unwrap().state,
            State::Pending
        );
    }

    #[test]
    fn exact_feedback_follows_only_a_live_session_of_its_lineage() {
        let (mut store, _directory) = registry();
        let exact = TerminalId::new();
        let resumed = TerminalId::new();
        let lineage = Lineage(TerminalId::new());
        let feedback = message(Party::user(), party(lineage), 1);
        store.post_exact_user_message(&feedback, exact).unwrap();
        let exact_for = |store: &Registry| -> Option<String> {
            store
                .db
                .query_row(
                    "SELECT exact_recipient FROM messages WHERE id = ?1",
                    [feedback.id.to_string()],
                    |row| row.get(0),
                )
                .unwrap()
        };
        // A live original keeps it, and another lineage's session never takes it.
        for live in [
            BTreeMap::from([(exact, lineage), (resumed, lineage)]),
            BTreeMap::from([(resumed, Lineage(resumed))]),
            BTreeMap::new(),
        ] {
            store.retarget_exact_messages(&live).unwrap();
            assert_eq!(exact_for(&store), Some(exact.to_string()));
        }
        store
            .retarget_exact_messages(&BTreeMap::from([(resumed, lineage)]))
            .unwrap();
        assert_eq!(exact_for(&store), Some(resumed.to_string()));
        assert!(store.exact_feedback_waits(lineage, resumed).unwrap());
        // The retry recognizes the moved message instead of posting a copy.
        assert!(store.has_user_message(&feedback).unwrap());
        store.post_exact_user_message(&feedback, exact).unwrap();
        assert_eq!(exact_for(&store), Some(resumed.to_string()));
        let claim = store
            .deliver_messages(&[feedback.id], resumed, 2, uuid::Uuid::new_v4())
            .unwrap();
        assert_eq!(claim.ids, [feedback.id]);
    }

    fn registry() -> (Registry, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        (registry, directory)
    }

    fn party(lineage: Lineage) -> Party {
        Party {
            lineage: Some(lineage),
            session: Some(lineage.0),
            title: None,
            device: None,
        }
    }

    fn message(from: Party, to: Party, created_ms: u64) -> Message {
        Message {
            id: MessageId::new(),
            from,
            to,
            reply_to: None,
            body: "Hold off on src/auth.rs".into(),
            wait_until_ms: None,
            state: State::Pending,
            created_ms,
        }
    }

    #[test]
    fn withdrawing_what_cagents_wrote_leaves_every_other_message() {
        let (mut store, _directory) = registry();
        let recipient = Lineage(TerminalId::new());
        let other = Lineage(TerminalId::new());
        let waiting = message(Party::cagents(), party(recipient), 1);
        let given = message(Party::cagents(), party(recipient), 2);
        let theirs = message(Party::user(), party(recipient), 3);
        let elsewhere = message(Party::cagents(), party(other), 4);
        // As kept from a device before its mail always named a session.
        let from_device = Party {
            device: Some("desktop".into()),
            ..Party::cagents()
        };
        let carried = message(from_device, party(recipient), 4);
        for message in [&waiting, &given, &theirs, &elsewhere, &carried] {
            store.keep_message_once(message).unwrap();
        }
        assert!(store.deliver_message(given.id, recipient.0, 5).unwrap());

        let withdrawn = store
            .withdraw_cagents_messages(recipient, "Stopped", 6)
            .unwrap();
        assert_eq!((withdrawn.messages, withdrawn.runs), (2, 0));
        let states = [&waiting, &given, &theirs, &elsewhere, &carried]
            .map(|message| store.message(message.id).unwrap().unwrap().state);
        assert_eq!(
            states,
            [
                State::Read,
                State::Read,
                State::Pending,
                State::Pending,
                State::Pending
            ]
        );
        let again = store
            .withdraw_cagents_messages(recipient, "Stopped", 7)
            .unwrap();
        assert_eq!((again.messages, again.runs), (0, 0));
    }

    #[test]
    fn returned_message_receipt_survives_schema_round_trip_and_uses_its_index() {
        let (mut registry, _directory) = registry();
        let path = registry.path.clone();
        let recipient = Lineage(TerminalId::new());
        let returned = message(Party::user(), party(recipient), 1);
        let ordinary = message(Party::user(), party(recipient), 2);
        registry.post_message(&returned).unwrap();
        registry.post_message(&ordinary).unwrap();
        let agent = crate::model::AgentId::new();
        registry
            .db
            .execute(
                "INSERT INTO agents(id,origin,record,session_id,closed) VALUES(?1,'new','{}',?2,0)",
                params![agent.to_string(), recipient.0.to_string()],
            )
            .unwrap();
        registry
            .db
            .execute(
                "INSERT INTO agent_runs(id,agent,origin,idempotency_key,request,state,revision,record)
                 VALUES(?1,?2,'old',?3,'{}','cancelled',1,'{}')",
                params![
                    crate::model::RunId::new().to_string(),
                    agent.to_string(),
                    format!("{MESSAGE_RUN_KEY}{}", returned.id),
                ],
            )
            .unwrap();
        drop(registry);
        assert_eq!(
            super::super::schema::downgrade(&path, 30).unwrap(),
            Some(super::super::SCHEMA_VERSION)
        );

        let registry = Registry::at(&path).unwrap();
        let plan: Vec<String> = registry
            .db
            .prepare(&format!(
                "EXPLAIN QUERY PLAN SELECT {RETURNED} FROM messages m WHERE m.id = ?1"
            ))
            .unwrap()
            .query_map([returned.id.to_string()], |row| row.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|line| line.contains("agent_runs_by_message (idempotency_key=?)")),
            "{plan:?}"
        );
        let (deliverable, next_release) = registry.deliverable_messages(3).unwrap();
        let ids: Vec<_> = deliverable.iter().map(|message| message.id).collect();
        assert_eq!(ids, [returned.id, ordinary.id]);
        assert_eq!(next_release, None);
        assert_eq!(
            registry
                .next_message_in_line(agent, 3)
                .unwrap()
                .map(|message| message.id),
            Some(ordinary.id)
        );
    }

    fn assert_inbox_fits_wire(messages: &[Message]) {
        use crate::{
            model::HostSessionProof,
            terminal::ipc::{ServerEnvelope, ServerMessage, ServerResponse},
        };
        let session = TerminalId::new();
        let projected: Vec<_> = messages
            .iter()
            .cloned()
            .map(|mut entry| {
                if entry.state == State::Pending {
                    entry.to.session = Some(session);
                }
                entry
            })
            .collect();
        let envelope = ServerEnvelope {
            version: crate::terminal::ipc::PROTOCOL_VERSION,
            request_id: Some(u64::MAX),
            proof: HostSessionProof {
                host_session_id: crate::model::HostSessionId::new(uuid::Uuid::new_v4().to_string()),
                boot_id: crate::model::BootId::new(uuid::Uuid::new_v4().to_string()),
                host_incarnation: crate::model::HostIncarnation::new(
                    uuid::Uuid::new_v4().to_string(),
                ),
            },
            message: ServerMessage::Response {
                response: ServerResponse::Agent(crate::agent_execution::Reply::Inbox(projected)),
            },
        };
        crate::terminal::ipc::write_frame(&mut Vec::new(), &envelope).unwrap();
    }

    // The rival commits after the actual read on a deferred transaction. An
    // immediate transaction must already own the writer reservation instead.
    fn mailbox_read_reserves_writer(operation: impl FnOnce(&mut Registry, &Message)) {
        use std::{cell::Cell, rc::Rc, time::Duration};
        let (mut registry, _directory) = registry();
        let entry = message(party(Lineage(TerminalId::new())), Party::user(), 1);
        registry.post_message(&entry).unwrap();
        let rival = Connection::open(&registry.path).unwrap();
        rival.busy_timeout(Duration::ZERO).unwrap();
        let committed = Rc::new(Cell::new(false));
        let observed = Rc::clone(&committed);
        super::super::pause_at(super::super::Pause::MailboxRead, move || {
            match rival.execute("UPDATE messages SET body = 'rival commit'", []) {
                Ok(1) => observed.set(true),
                Err(error) => assert_eq!(
                    error.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::DatabaseBusy)
                ),
                result => panic!("unexpected rival result: {result:?}"),
            }
        });
        operation(&mut registry, &entry);
        assert!(
            !committed.get(),
            "another writer committed after the mailbox read"
        );
    }

    #[test]
    fn sqlite_contention_uses_primary_codes_instead_of_diagnostic_text() {
        for code in [
            rusqlite::ffi::SQLITE_BUSY,
            rusqlite::ffi::SQLITE_BUSY_SNAPSHOT,
            rusqlite::ffi::SQLITE_LOCKED,
            rusqlite::ffi::SQLITE_LOCKED_SHAREDCACHE,
        ] {
            let error = rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                Some("opaque diagnostic".into()),
            );
            assert!(
                matches!(store_error(error), AcceptanceError::StoreBusy(message) if message == "opaque diagnostic")
            );
        }
        let error = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
            Some("database is locked".into()),
        );
        assert!(matches!(store_error(error), AcceptanceError::Invalid(_)));
    }

    #[test]
    fn post_message_reserves_writer_before_read() {
        mailbox_read_reserves_writer(|registry, entry| {
            let next = message(entry.from.clone(), Party::user(), 2);
            registry.post_message(&next).unwrap();
            assert_eq!(registry.message(next.id).unwrap().unwrap().body, next.body);
        });
    }

    #[test]
    fn acknowledge_messages_reserves_writer_before_read() {
        mailbox_read_reserves_writer(|registry, entry| {
            registry
                .acknowledge_messages(
                    None,
                    None,
                    &Receipt {
                        ids: vec![entry.id],
                    },
                    2,
                )
                .unwrap();
            assert_eq!(
                registry.message(entry.id).unwrap().unwrap().state,
                State::Read
            );
        });
    }

    #[test]
    fn read_messages_reserves_writer_before_read() {
        mailbox_read_reserves_writer(|registry, entry| {
            let messages = registry
                .read_messages(
                    None,
                    None,
                    &Inbox {
                        all: false,
                        replies_to: None,
                    },
                    2,
                )
                .unwrap();
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].id, entry.id);
            assert_eq!(messages[0].state, State::Read);
        });
    }

    #[test]
    fn mailbox_writes_wait_for_contending_writer_and_succeed() {
        use std::{sync::mpsc, time::Duration};
        for operation in ["post", "acknowledge", "read", "prune"] {
            let (mut registry, _directory) = registry();
            let entry = message(party(Lineage(TerminalId::new())), Party::user(), 1);
            registry.post_message(&entry).unwrap();
            let mut rival = Connection::open(&registry.path).unwrap();
            let tx = rival
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            tx.execute(
                "UPDATE messages SET body = 'committed before mailbox write'",
                [],
            )
            .unwrap();
            let (started_tx, started_rx) = mpsc::channel();
            let (done_tx, done_rx) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                started_tx.send(()).unwrap();
                let result = match operation {
                    "post" => registry
                        .post_message(&message(entry.from.clone(), Party::user(), 2))
                        .map_err(|e| e.to_string()),
                    "acknowledge" => registry
                        .acknowledge_messages(
                            None,
                            None,
                            &Receipt {
                                ids: vec![entry.id],
                            },
                            2,
                        )
                        .map_err(|e| e.to_string()),
                    "read" => registry
                        .read_messages(
                            None,
                            None,
                            &Inbox {
                                all: false,
                                replies_to: None,
                            },
                            2,
                        )
                        .map(|messages| {
                            assert_eq!(messages[0].body, "committed before mailbox write");
                            assert_eq!(messages[0].state, State::Read);
                        })
                        .map_err(|e| e.to_string()),
                    "prune" => registry
                        .prune_messages(2)
                        .map(|removed| assert_eq!(removed, 1)),
                    _ => unreachable!(),
                };
                done_tx.send(result).unwrap();
                registry
            });
            started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let premature = done_rx.recv_timeout(Duration::from_millis(100));
            // Always release and join, including when the regression fails.
            tx.commit().unwrap();
            let registry = worker.join().unwrap();
            assert!(
                matches!(premature, Err(mpsc::RecvTimeoutError::Timeout)),
                "{operation} failed instead of waiting: {premature:?}"
            );
            done_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap();
            match operation {
                "post" => assert_eq!(
                    registry
                        .peek_messages(
                            None,
                            &Inbox {
                                all: false,
                                replies_to: None
                            }
                        )
                        .unwrap()
                        .len(),
                    2
                ),
                "acknowledge" | "read" => assert_eq!(
                    registry.message(entry.id).unwrap().unwrap().state,
                    State::Read
                ),
                "prune" => assert!(registry.message(entry.id).unwrap().is_none()),
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn only_an_attention_advance_needs_the_writer() {
        let (mut registry, _directory) = registry();
        let recipient = Lineage(TerminalId::new());
        let retired = Lineage(TerminalId::new());
        let first = message(Party::user(), party(recipient), 1);
        let old = message(Party::user(), party(retired), 2);
        let mut ask = message(party(recipient), Party::user(), 3);
        ask.wait_until_ms = Some(100);
        let mut reply = message(Party::user(), party(recipient), 4);
        reply.reply_to = Some(ask.id);
        for entry in [&first, &old, &ask, &reply] {
            registry.post_message(entry).unwrap();
        }
        registry
            .acknowledge_messages(Some(retired), None, &Receipt { ids: vec![old.id] }, 5)
            .unwrap();

        registry.db.busy_timeout(std::time::Duration::ZERO).unwrap();
        let mut rival = Connection::open(&registry.path).unwrap();
        let writer = rival
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        assert_eq!(
            registry.reconcile_message_attention(99).unwrap(),
            BTreeMap::from([(recipient, first.id)])
        );
        assert!(registry.reconcile_message_attention(100).is_err());
        writer.commit().unwrap();
        assert_eq!(
            registry.reconcile_message_attention(100).unwrap(),
            BTreeMap::from([(recipient, reply.id)])
        );
    }

    #[test]
    fn pruning_an_eligible_head_cannot_promote_a_prematurely_read_held_reply() {
        let (mut registry, _directory) = registry();
        let recipient = Lineage(TerminalId::new());
        let other = Lineage(TerminalId::new());
        let retained = message(Party::user(), party(recipient), 1000);
        let expired_head = message(Party::user(), party(recipient), 1);
        registry.post_message(&retained).unwrap();
        registry.post_message(&expired_head).unwrap();
        let mut ask = message(party(recipient), party(other), 3);
        ask.wait_until_ms = Some(100);
        registry.post_message(&ask).unwrap();
        let mut held = message(party(other), party(recipient), 4);
        held.reply_to = Some(ask.id);
        registry.post_message(&held).unwrap();
        registry
            .acknowledge_messages(Some(recipient), None, &Receipt { ids: vec![held.id] }, 50)
            .unwrap();
        registry.prune_messages(2).unwrap();
        for now in [50, 100] {
            assert_eq!(
                registry.reconcile_message_attention(now).unwrap()[&recipient],
                retained.id
            );
        }
    }

    #[test]
    fn migration_keeps_eligible_head_instead_of_a_prematurely_read_held_reply() {
        let (mut registry, _directory) = registry();
        let recipient = Lineage(TerminalId::new());
        let other = Lineage(TerminalId::new());
        let older = message(Party::user(), party(recipient), 1);
        registry.post_message(&older).unwrap();
        let mut ask = message(party(recipient), party(other), 2);
        ask.wait_until_ms = Some(100);
        registry.post_message(&ask).unwrap();
        let mut held = message(party(other), party(recipient), 3);
        held.reply_to = Some(ask.id);
        registry.post_message(&held).unwrap();
        registry
            .acknowledge_messages(Some(recipient), None, &Receipt { ids: vec![held.id] }, 50)
            .unwrap();
        registry
            .db
            .execute_batch(
                "DROP TABLE automation_precheck_history_cleanup;
                 DROP TABLE automation_retired_manual_requests;
                 DROP INDEX automation_removed_history;
                 DROP INDEX automation_firing_successors;
                 ALTER TABLE automation_firings DROP COLUMN previous_firing;
                DROP TABLE mailbox_attention_heads; PRAGMA user_version=11;",
            )
            .unwrap();
        let tx = registry
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        migrate_attention(&tx).unwrap();
        tx.pragma_update(None, "user_version", 12).unwrap();
        tx.commit().unwrap();
        assert_eq!(
            registry.reconcile_message_attention(200).unwrap()[&recipient],
            older.id
        );
        // A legacy store may already have expired the original ask. Missing
        // eligibility proof cannot promote an already-settled reply.
        registry
            .db
            .execute("DELETE FROM messages WHERE id=?1", [ask.id.to_string()])
            .unwrap();
        registry
            .db
            .execute_batch("DROP TABLE mailbox_attention_heads; PRAGMA user_version=11;")
            .unwrap();
        let tx = registry
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        migrate_attention(&tx).unwrap();
        tx.pragma_update(None, "user_version", 12).unwrap();
        tx.commit().unwrap();
        assert_eq!(
            registry.reconcile_message_attention(200).unwrap()[&recipient],
            older.id
        );
    }

    #[test]
    fn read_arrival_head_cannot_make_a_remaining_held_reply_alert_eligible() {
        let (mut registry, _directory) = registry();
        let recipient = Lineage(TerminalId::new());
        let other = Lineage(TerminalId::new());
        let mut ask = message(party(recipient), party(other), 1);
        ask.wait_until_ms = Some(100);
        registry.post_message(&ask).unwrap();
        let mut held = message(party(other), party(recipient), 2);
        held.reply_to = Some(ask.id);
        registry.post_message(&held).unwrap();
        let ordinary = message(Party::user(), party(recipient), 3);
        registry.post_message(&ordinary).unwrap();
        assert_eq!(
            registry.reconcile_message_attention(50).unwrap()[&recipient],
            ordinary.id
        );
        registry
            .acknowledge_messages(
                Some(recipient),
                None,
                &Receipt {
                    ids: vec![ordinary.id],
                },
                50,
            )
            .unwrap();
        assert!(
            registry
                .pending_message_lineages()
                .unwrap()
                .contains(&recipient)
        );
        assert!(
            !registry
                .reconcile_message_attention(50)
                .unwrap()
                .contains_key(&recipient)
        );
        // Release preserves the durable arrival head rather than inventing
        // a new identity merely because a subset was read.
        assert_eq!(
            registry.reconcile_message_attention(100).unwrap()[&recipient],
            ordinary.id
        );
    }

    #[test]
    fn expired_mail_retires_attention_and_pruned_heads_remain_valid() {
        let (mut registry, _directory) = registry();
        let recipient = Lineage(TerminalId::new());
        let retained = message(Party::user(), party(recipient), 100);
        let expired_head = message(Party::user(), party(recipient), 1);
        registry.post_message(&retained).unwrap();
        registry.post_message(&expired_head).unwrap();
        assert_eq!(registry.prune_messages(50).unwrap(), 1);
        assert_eq!(
            registry.reconcile_message_attention(200).unwrap()[&recipient],
            retained.id
        );
        assert_eq!(registry.prune_messages(101).unwrap(), 1);
        assert!(registry.pending_message_lineages().unwrap().is_empty());
        assert!(
            registry
                .reconcile_message_attention(200)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn attention_arrivals_survive_partial_reads_restart_and_clock_reversal() {
        let (mut registry, directory) = registry();
        let recipient = Lineage(TerminalId::new());
        let first = message(Party::user(), party(recipient), 100);
        let second = message(Party::user(), party(recipient), 50);
        registry.post_message(&first).unwrap();
        registry.post_message(&second).unwrap();
        assert_eq!(
            registry.reconcile_message_attention(200).unwrap()[&recipient],
            second.id
        );
        registry
            .acknowledge_messages(
                Some(recipient),
                Some(recipient.0),
                &Receipt {
                    ids: vec![second.id],
                },
                200,
            )
            .unwrap();
        assert_eq!(
            registry.reconcile_message_attention(200).unwrap()[&recipient],
            second.id
        );
        assert_eq!(
            registry
                .peek_messages(
                    Some(recipient),
                    &Inbox {
                        all: false,
                        replies_to: None
                    }
                )
                .unwrap()
                .len(),
            1
        );
        drop(registry);
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        assert_eq!(
            registry.reconcile_message_attention(300).unwrap()[&recipient],
            second.id
        );
        registry
            .acknowledge_messages(
                Some(recipient),
                None,
                &Receipt {
                    ids: vec![first.id],
                },
                300,
            )
            .unwrap();
        assert!(registry.pending_message_lineages().unwrap().is_empty());
        assert!(
            registry
                .reconcile_message_attention(300)
                .unwrap()
                .is_empty()
        );
        let third = message(Party::user(), party(recipient), 10);
        registry.post_message(&third).unwrap();
        assert_eq!(
            registry.reconcile_message_attention(300).unwrap()[&recipient],
            third.id
        );
    }

    #[test]
    fn held_reply_keeps_pending_identity_without_hiding_older_available_mail() {
        let (mut registry, _directory) = registry();
        let recipient = Lineage(TerminalId::new());
        let other = Lineage(TerminalId::new());
        let older = message(Party::user(), party(recipient), 1);
        registry.post_message(&older).unwrap();
        let mut ask = message(party(recipient), party(other), 2);
        ask.wait_until_ms = Some(100);
        registry.post_message(&ask).unwrap();
        let mut reply = message(party(other), party(recipient), 3);
        reply.reply_to = Some(ask.id);
        registry.post_message(&reply).unwrap();
        assert_eq!(
            registry.reconcile_message_attention(50).unwrap()[&recipient],
            older.id
        );
        registry
            .acknowledge_messages(
                Some(recipient),
                None,
                &Receipt {
                    ids: vec![older.id],
                },
                50,
            )
            .unwrap();
        assert!(
            registry
                .pending_message_lineages()
                .unwrap()
                .contains(&recipient)
        );
        assert!(
            !registry
                .reconcile_message_attention(50)
                .unwrap()
                .contains_key(&recipient)
        );
        assert_eq!(
            registry.reconcile_message_attention(100).unwrap()[&recipient],
            reply.id
        );
    }

    #[test]
    fn attention_migration_uses_arrival_order_and_post_rollback_keeps_head() {
        let (mut registry, _directory) = registry();
        let recipient = Lineage(TerminalId::new());
        let first = message(Party::user(), party(recipient), 100);
        let last = message(Party::user(), party(recipient), 1);
        registry.post_message(&first).unwrap();
        registry.post_message(&last).unwrap();
        registry
            .db
            .execute_batch(
                "DROP TABLE automation_precheck_history_cleanup;
                 DROP TABLE automation_retired_manual_requests;
                 DROP INDEX automation_removed_history;
                 DROP INDEX automation_firing_successors;
                 ALTER TABLE automation_firings DROP COLUMN previous_firing;
                DROP TABLE mailbox_attention_heads; PRAGMA user_version=11;",
            )
            .unwrap();
        let tx = registry
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        migrate_attention(&tx).unwrap();
        tx.pragma_update(None, "user_version", 12).unwrap();
        tx.commit().unwrap();
        assert_eq!(
            registry.reconcile_message_attention(200).unwrap()[&recipient],
            last.id
        );
        registry.db.execute_batch("CREATE TRIGGER reject_head BEFORE UPDATE ON mailbox_attention_heads BEGIN SELECT RAISE(ABORT, 'injected failure'); END;").unwrap();
        let failed = message(Party::user(), party(recipient), 200);
        assert!(matches!(
            registry.post_message(&failed),
            Err(AcceptanceError::Invalid(_))
        ));
        assert!(registry.message(failed.id).unwrap().is_none());
        assert_eq!(
            registry.reconcile_message_attention(200).unwrap()[&recipient],
            last.id
        );
        assert_eq!(
            registry
                .peek_messages(
                    Some(recipient),
                    &Inbox {
                        all: false,
                        replies_to: None
                    }
                )
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn wire_bounded_user_inbox_batches_drain_every_body_in_oldest_order() {
        let (mut registry, _directory) = registry();
        let query = Inbox {
            all: false,
            replies_to: None,
        };
        let mut expected = Vec::new();
        for sender in 0..3 {
            let from = party(Lineage(TerminalId::new()));
            for index in 0..MAX_PENDING {
                let mut entry = message(
                    from.clone(),
                    Party::user(),
                    (sender * MAX_PENDING + index) as u64,
                );
                entry.body = format!("message {}: ", entry.id);
                entry.body.extend(std::iter::repeat_n(
                    'x',
                    crate::agent_execution::mailbox::MAX_MESSAGE_BYTES - entry.body.len(),
                ));
                registry.post_message(&entry).unwrap();
                expected.push(entry.id);
            }
        }
        let history = registry
            .peek_messages(
                None,
                &Inbox {
                    all: true,
                    replies_to: None,
                },
            )
            .unwrap();
        assert_eq!(
            history.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            expected[expected.len() - RECENT..]
        );
        assert_inbox_fits_wire(&history);
        let mut received = Vec::new();
        loop {
            let batch = registry.peek_messages(None, &query).unwrap();
            if batch.is_empty() {
                break;
            }
            assert!(batch.len() <= MAX_PENDING);
            assert_inbox_fits_wire(&batch);
            for entry in &batch {
                assert_eq!(entry.state, State::Pending);
                assert_eq!(
                    entry.body.len(),
                    crate::agent_execution::mailbox::MAX_MESSAGE_BYTES
                );
                let stored = registry.message(entry.id).unwrap().unwrap();
                assert_eq!(stored.state, State::Pending);
                assert_eq!(entry.body, stored.body);
                assert!(entry.body.starts_with(&format!("message {}: ", entry.id)));
            }
            if received.is_empty() {
                let mut later = message(party(Lineage(TerminalId::new())), Party::user(), 1000);
                later.body = format!("message {}: ", later.id);
                later.body.extend(std::iter::repeat_n(
                    'x',
                    crate::agent_execution::mailbox::MAX_MESSAGE_BYTES - later.body.len(),
                ));
                registry.post_message(&later).unwrap();
                expected.push(later.id);
            }
            let ids: Vec<_> = batch.iter().map(|entry| entry.id).collect();
            registry
                .acknowledge_messages(None, None, &Receipt { ids: ids.clone() }, 2000)
                .unwrap();
            received.extend(ids);
        }
        assert_eq!(received, expected);
        for id in received {
            assert_eq!(registry.message(id).unwrap().unwrap().state, State::Read);
        }
    }

    #[test]
    fn wire_bounded_inbox_counts_metadata_before_settling_legacy_reads() {
        let (mut registry, _directory) = registry();
        let mut from = party(Lineage(TerminalId::new()));
        from.title = Some("t".repeat(128 * 1024));
        let mut expected = Vec::new();
        for index in 0..MAX_PENDING {
            let mut entry = message(from.clone(), Party::user(), index as u64);
            entry.body = "x".repeat(crate::agent_execution::mailbox::MAX_MESSAGE_BYTES);
            registry.post_message(&entry).unwrap();
            expected.push(entry.id);
        }
        let query = Inbox {
            all: false,
            replies_to: None,
        };
        let first = registry.read_messages(None, None, &query, 1000).unwrap();
        assert!(
            !first.is_empty() && first.len() < MAX_PENDING,
            "a row cap alone cannot bound a reply with large metadata"
        );
        assert_inbox_fits_wire(&first);
        for entry in &first {
            assert_eq!(entry.state, State::Read);
            assert_eq!(entry.from.title.as_ref().unwrap().len(), 128 * 1024);
        }
        for id in &expected[first.len()..] {
            assert_eq!(
                registry.message(*id).unwrap().unwrap().state,
                State::Pending
            );
        }
        let second = registry.read_messages(None, None, &query, 1001).unwrap();
        assert_inbox_fits_wire(&second);
        assert_eq!(
            first
                .iter()
                .chain(&second)
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            expected
        );
        assert!(registry.peek_messages(None, &query).unwrap().is_empty());
    }

    #[test]
    fn wire_bounded_inbox_preserves_an_individually_oversized_record() {
        let (mut registry, _directory) = registry();
        let mut entry = message(Party::user(), Party::user(), 0);
        entry.from.title = Some("t".repeat(crate::terminal::ipc::MAX_FRAME_BYTES));
        registry.post_message(&entry).unwrap();
        let query = Inbox {
            all: false,
            replies_to: None,
        };
        assert!(
            registry
                .peek_messages(None, &query)
                .unwrap_err()
                .to_string()
                .contains("state is unchanged")
        );
        assert!(registry.read_messages(None, None, &query, 1).is_err());
        assert_eq!(
            registry.message(entry.id).unwrap().unwrap().state,
            State::Pending
        );
    }

    #[test]
    fn the_key_is_made_once_and_survives_reopening() {
        let (registry, directory) = registry();
        let key = registry.mailbox_key().unwrap();
        assert_ne!(key, [0; 32]);
        drop(registry);
        let reopened = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        assert_eq!(reopened.mailbox_key().unwrap(), key);
        let (other, _directory) = self::registry();
        assert_ne!(other.mailbox_key().unwrap(), key);
    }

    #[test]
    fn a_message_settles_once_whether_delivered_or_read() {
        let (mut registry, _directory) = registry();
        let (a, b, c) = (
            Lineage(TerminalId::new()),
            Lineage(TerminalId::new()),
            Lineage(TerminalId::new()),
        );
        let first = message(party(a), party(b), 1);
        let second = message(Party::user(), party(b), 2);
        let other = message(party(a), party(c), 3);
        registry.post_message(&first).unwrap();
        registry.post_message(&second).unwrap();
        registry.post_message(&other).unwrap();
        let ids = |registry: &Registry, at| {
            registry
                .deliverable_messages(at)
                .unwrap()
                .0
                .into_iter()
                .map(|m| m.id)
                .collect::<Vec<_>>()
        };
        // Each recipient's oldest first; the next waits for it to settle.
        assert_eq!(ids(&registry, 10), [first.id, other.id]);
        assert_eq!(registry.deliverable_messages(10).unwrap().1, None);

        let session = TerminalId::new();
        assert!(registry.deliver_message(first.id, session, 11).unwrap());
        assert!(!registry.deliver_message(first.id, session, 12).unwrap());
        assert_eq!(ids(&registry, 12), [second.id, other.id]);
        // Reading takes what was not delivered, and only once.
        let unread = registry
            .read_messages(
                Some(b),
                Some(session),
                &Inbox {
                    all: false,
                    replies_to: None,
                },
                13,
            )
            .unwrap();
        assert_eq!(unread.iter().map(|m| m.id).collect::<Vec<_>>(), [second.id]);
        assert_eq!(unread[0].state, State::Read);
        assert!(!registry.deliver_message(second.id, session, 14).unwrap());
        assert_eq!(ids(&registry, 15), [other.id]);
        // Reading everything marks one delivered earlier read as well, so a
        // courier that cannot tell whether it got there does not give it again,
        // and it keeps the session it was delivered to.
        let all = registry
            .read_messages(
                Some(b),
                None,
                &Inbox {
                    all: true,
                    replies_to: None,
                },
                16,
            )
            .unwrap();
        assert_eq!(
            all.iter().map(|m| (m.id, m.state)).collect::<Vec<_>>(),
            [(first.id, State::Read), (second.id, State::Read)]
        );
        assert_eq!(
            registry.message(first.id).unwrap().unwrap().to.session,
            Some(session)
        );
    }

    #[test]
    fn messages_handed_over_together_settle_each_once_and_return_together() {
        let (mut registry, _directory) = registry();
        let (a, b) = (Lineage(TerminalId::new()), Lineage(TerminalId::new()));
        // b asked a, waiting on the reply until 100.
        let mut asked = message(party(b), party(a), 0);
        asked.wait_until_ms = Some(100);
        let mut held = message(party(a), party(b), 1);
        held.reply_to = Some(asked.id);
        let first = message(party(a), party(b), 2);
        let second = message(Party::user(), party(b), 3);
        let third = message(party(a), party(b), 4);
        // Posted out of order: when each was written decides.
        for message in [&asked, &third, &first, &held, &second] {
            registry.post_message(message).unwrap();
        }
        let waiting = |registry: &Registry, at| {
            registry
                .deliverable_to(b, at)
                .unwrap()
                .into_iter()
                .map(|m| m.id)
                .collect::<Vec<_>>()
        };
        // A reply held for its asker stays out until released.
        assert_eq!(waiting(&registry, 10), [first.id, second.id, third.id]);
        assert_eq!(
            waiting(&registry, 100),
            [held.id, first.id, second.id, third.id]
        );

        // The recipient read one while the courier was handing them over.
        let session = TerminalId::new();
        assert!(registry.deliver_message(second.id, session, 11).unwrap());
        let ids = [first.id, second.id, third.id];
        let courier = uuid::Uuid::new_v4();
        let claim = registry
            .deliver_messages(&ids, session, 12, courier)
            .unwrap();
        assert_eq!(claim.ids, [first.id, third.id]);
        assert!(waiting(&registry, 13).is_empty());
        assert!(
            registry
                .deliver_messages(&ids, session, 14, courier)
                .unwrap()
                .ids
                .is_empty()
        );

        // Refused, only the messages this hand-over claimed wait again.
        registry
            .settle_conversation_claim(&claim, ClaimOutcome::ReturnPending)
            .unwrap();
        assert_eq!(waiting(&registry, 16), [first.id, third.id]);
        assert_eq!(
            registry.message(first.id).unwrap().unwrap().to.session,
            None
        );

        // A retried release may arrive after a newer hand-over to the same
        // session, even one with the same timestamp.
        let newer = registry
            .deliver_messages(&ids, session, 12, courier)
            .unwrap();
        assert_eq!(newer.ids, claim.ids);
        registry
            .settle_conversation_claim(&claim, ClaimOutcome::ReturnPending)
            .unwrap();
        assert!(waiting(&registry, 17).is_empty());
        registry
            .settle_conversation_claim(&claim, ClaimOutcome::KeepDelivered)
            .unwrap();
        registry
            .settle_conversation_claim(&newer, ClaimOutcome::ReturnPending)
            .unwrap();
        assert_eq!(waiting(&registry, 18), [first.id, third.id]);
    }

    #[test]
    fn a_failed_claim_row_does_not_hold_other_messages_in_the_same_prompt() {
        for (outcome, settled) in [
            (ClaimOutcome::KeepDelivered, State::Delivered),
            (ClaimOutcome::ReturnPending, State::Pending),
        ] {
            let (mut registry, _directory) = registry();
            let session = TerminalId::new();
            let recipient = party(Lineage(session));
            let blocked = message(Party::user(), recipient.clone(), 1);
            let sibling = message(Party::user(), recipient, 2);
            for entry in [&blocked, &sibling] {
                registry.post_message(entry).unwrap();
            }
            let courier = uuid::Uuid::new_v4();
            let claim = registry
                .deliver_messages(&[blocked.id, sibling.id], session, 3, courier)
                .unwrap();
            registry
                .db
                .execute_batch(&format!(
                    "CREATE TEMP TRIGGER fail_settlement BEFORE UPDATE OF delivery_claim ON messages
                     WHEN OLD.id = '{}' AND NEW.delivery_claim IS NULL
                     BEGIN SELECT RAISE(ABORT, 'fixture blocked settlement'); END;",
                    blocked.id,
                ))
                .unwrap();

            assert!(registry.settle_conversation_claim(&claim, outcome).is_err());
            let stored_claim = |registry: &Registry, id: MessageId| {
                registry
                    .db
                    .query_row(
                        "SELECT delivery_claim FROM messages WHERE id = ?1",
                        [id.to_string()],
                        |row| row.get::<_, Option<Vec<u8>>>(0),
                    )
                    .unwrap()
            };
            assert_eq!(
                stored_claim(&registry, blocked.id),
                Some(claim.token.as_bytes().to_vec())
            );
            assert_eq!(stored_claim(&registry, sibling.id), None);
            assert_eq!(
                registry.message(sibling.id).unwrap().unwrap().state,
                settled
            );

            registry
                .db
                .execute_batch("DROP TRIGGER fail_settlement")
                .unwrap();
            registry.settle_conversation_claim(&claim, outcome).unwrap();
            assert_eq!(stored_claim(&registry, blocked.id), None);
            assert_eq!(
                registry.message(blocked.id).unwrap().unwrap().state,
                settled
            );
        }
    }

    #[test]
    fn recovering_old_claims_isolates_a_failed_row_and_preserves_live_claims() {
        let (mut registry, _directory) = registry();
        let session = TerminalId::new();
        let recipient = party(Lineage(session));
        let blocked = message(Party::user(), recipient.clone(), 1);
        let recoverable = message(Party::user(), recipient.clone(), 2);
        let live = message(Party::user(), recipient, 3);
        for entry in [&blocked, &recoverable, &live] {
            registry.post_message(entry).unwrap();
        }
        registry
            .deliver_messages(
                &[blocked.id, recoverable.id],
                session,
                4,
                uuid::Uuid::new_v4(),
            )
            .unwrap();
        let courier = uuid::Uuid::new_v4();
        registry
            .deliver_messages(&[live.id], session, 4, courier)
            .unwrap();
        registry
            .db
            .execute_batch(&format!(
                "CREATE TEMP TRIGGER fail_recovery BEFORE UPDATE OF state ON messages
             WHEN OLD.id = '{}' AND NEW.state = 'pending'
             BEGIN SELECT RAISE(ABORT, 'fixture blocked recovery'); END;",
                blocked.id,
            ))
            .unwrap();

        assert!(
            registry
                .recover_conversation_claims(courier, &BTreeMap::new(), &BTreeSet::new())
                .is_err()
        );
        assert_eq!(
            registry.message(blocked.id).unwrap().unwrap().state,
            State::Delivered
        );
        assert_eq!(
            registry.message(recoverable.id).unwrap().unwrap().state,
            State::Pending
        );
        assert_eq!(
            registry.message(live.id).unwrap().unwrap().state,
            State::Delivered
        );

        registry
            .db
            .execute_batch("DROP TRIGGER fail_recovery")
            .unwrap();
        registry
            .recover_conversation_claims(courier, &BTreeMap::new(), &BTreeSet::new())
            .unwrap();
        assert_eq!(
            registry.message(blocked.id).unwrap().unwrap().state,
            State::Pending
        );
        assert_eq!(
            registry.message(live.id).unwrap().unwrap().state,
            State::Delivered
        );
    }

    #[test]
    fn orphaned_conversation_claims_groups_batches_and_captures_settled_siblings() {
        let (mut store, _directory) = registry();
        let session = TerminalId::new();
        let lineage = Lineage(session);
        let other_lineage = Lineage(TerminalId::new());
        let recipient = party(lineage);
        let first = message(Party::user(), recipient.clone(), 10);
        let second = message(Party::user(), recipient.clone(), 10);
        let other = message(Party::user(), party(other_lineage), 10);
        let third = message(Party::user(), recipient.clone(), 20);
        let exact = message(Party::user(), recipient.clone(), 30);
        let live = message(Party::user(), recipient.clone(), 40);
        let legacy = message(Party::user(), recipient, 50);
        for entry in [&first, &second, &other, &third, &live, &legacy] {
            store.post_message(entry).unwrap();
        }
        store.post_exact_user_message(&exact, session).unwrap();

        let old_epoch = uuid::Uuid::new_v4();
        let current_epoch = uuid::Uuid::new_v4();
        store
            .deliver_messages(&[first.id, second.id], session, 100, old_epoch)
            .unwrap();
        assert!(store.deliver_message(other.id, session, 100).unwrap());
        store
            .deliver_messages(&[third.id], session, 200, old_epoch)
            .unwrap();
        store
            .deliver_messages(&[exact.id], session, 300, old_epoch)
            .unwrap();
        store
            .deliver_messages(&[live.id], session, 400, current_epoch)
            .unwrap();
        assert!(store.deliver_message(legacy.id, session, 500).unwrap());
        store
            .db
            .execute(
                "UPDATE messages SET delivery_claim = randomblob(16) WHERE id = ?1",
                [legacy.id.to_string()],
            )
            .unwrap();
        // Reading one message of the first batch clears its claim while keeping
        // its original delivery timestamp and session.
        store
            .acknowledge_messages(
                Some(lineage),
                Some(session),
                &Receipt {
                    ids: vec![second.id],
                },
                150,
            )
            .unwrap();

        let mut orphaned = store.orphaned_conversation_claims(current_epoch).unwrap();
        orphaned.sort_by_key(|entry| entry.settled_ms);
        assert_eq!(orphaned.len(), 2);

        assert_eq!(orphaned[0].claim.session, session);
        assert_eq!(orphaned[0].claim.ids, [first.id]);
        assert_eq!(orphaned[0].settled_ms, 100);
        assert_eq!(
            orphaned[0]
                .messages
                .iter()
                .map(|msg| (msg.id, msg.state))
                .collect::<Vec<_>>(),
            [(first.id, State::Pending)]
        );
        assert_eq!(
            orphaned[0]
                .settled_batch
                .iter()
                .map(|msg| (msg.id, msg.state))
                .collect::<Vec<_>>(),
            [(first.id, State::Pending), (second.id, State::Pending)]
        );

        assert_eq!(orphaned[1].claim.session, session);
        assert_eq!(orphaned[1].claim.ids, [third.id]);
        assert_eq!(orphaned[1].settled_ms, 200);
        assert!(orphaned[1].settled_batch.is_empty());
    }

    #[test]
    fn disconnected_peeks_leave_messages_pending_until_an_exact_receipt() {
        let (mut registry, _directory) = registry();
        let recipient = Lineage(TerminalId::new());
        let mut first = message(Party::user(), party(recipient), 1);
        first.to.session = None;
        registry.post_message(&first).unwrap();
        let query = Inbox {
            all: false,
            replies_to: None,
        };
        let disconnected = registry.peek_messages(Some(recipient), &query).unwrap();
        assert_eq!(disconnected, vec![first.clone()]);
        assert_eq!(
            registry.peek_messages(Some(recipient), &query).unwrap(),
            disconnected
        );
        let mut second = message(Party::user(), party(recipient), 2);
        second.to.session = None;
        registry.post_message(&second).unwrap();
        let session = TerminalId::new();
        let receipt = Receipt {
            ids: vec![first.id],
        };
        registry
            .acknowledge_messages(Some(recipient), Some(session), &receipt, 3)
            .unwrap();
        registry
            .acknowledge_messages(Some(recipient), None, &receipt, 4)
            .unwrap();
        let settled = registry.message(first.id).unwrap().unwrap();
        assert_eq!(settled.state, State::Read);
        assert_eq!(settled.to.session, Some(session));
        assert_eq!(
            registry.peek_messages(Some(recipient), &query).unwrap(),
            vec![second]
        );
    }

    #[test]
    fn receipts_are_bounded_and_recipient_scoped_without_partial_settlement() {
        let (mut registry, _directory) = registry();
        let recipient = Lineage(TerminalId::new());
        let mine = message(Party::user(), party(recipient), 1);
        let foreign = message(party(recipient), Party::user(), 2);
        registry.post_message(&mine).unwrap();
        registry.post_message(&foreign).unwrap();
        for ids in [vec![mine.id, foreign.id], vec![mine.id; MAX_PENDING + 1]] {
            assert!(
                registry
                    .acknowledge_messages(Some(recipient), None, &Receipt { ids }, 3)
                    .is_err()
            );
            assert_eq!(
                registry.message(mine.id).unwrap().unwrap().state,
                State::Pending
            );
            assert_eq!(
                registry.message(foreign.id).unwrap().unwrap().state,
                State::Pending
            );
        }
        assert!(
            registry
                .acknowledge_messages(None, None, &Receipt { ids: vec![mine.id] }, 4)
                .is_err()
        );
        registry
            .acknowledge_messages(
                None,
                None,
                &Receipt {
                    ids: vec![foreign.id],
                },
                5,
            )
            .unwrap();
        assert_eq!(
            registry.message(foreign.id).unwrap().unwrap().state,
            State::Read
        );
    }

    #[test]
    fn a_reply_waits_for_its_asker_until_the_asker_stops_waiting() {
        let (mut registry, _directory) = registry();
        let (a, b) = (Lineage(TerminalId::new()), Lineage(TerminalId::new()));
        let mut question = message(party(a), party(b), 1);
        question.wait_until_ms = Some(100);
        registry.post_message(&question).unwrap();
        let mut reply = message(party(b), party(a), 2);
        reply.reply_to = Some(question.id);
        registry.post_message(&reply).unwrap();

        let (deliverable, released) = registry.deliverable_messages(50).unwrap();
        assert_eq!(
            deliverable.iter().map(|m| m.id).collect::<Vec<_>>(),
            [question.id]
        );
        assert_eq!(released, Some(100));
        // An immediate courier handover cannot claim a reply before its
        // asker has had a chance to read it.
        assert!(!registry.deliver_message(reply.id, a.0, 50).unwrap());
        // An unrelated read leaves the reply for its asker...
        let replies = Inbox {
            all: false,
            replies_to: Some(question.id),
        };
        assert!(
            registry
                .read_messages(Some(b), None, &replies, 51)
                .unwrap()
                .is_empty()
        );
        // ...which takes it.
        let read = registry.read_messages(Some(a), None, &replies, 52).unwrap();
        assert_eq!(read.iter().map(|m| m.id).collect::<Vec<_>>(), [reply.id]);

        // An asker that gave up has its reply delivered after all.
        let mut late = message(party(b), party(a), 3);
        late.reply_to = Some(question.id);
        registry.post_message(&late).unwrap();
        let ids = |at| {
            registry
                .deliverable_messages(at)
                .unwrap()
                .0
                .into_iter()
                .map(|m| m.id)
                .collect::<Vec<_>>()
        };
        assert!(!ids(99).contains(&late.id));
        assert!(ids(100).contains(&late.id));
        assert!(registry.deliver_message(late.id, a.0, 100).unwrap());
    }

    #[test]
    fn courier_selection_preserves_timestamp_ties_and_held_reply_payloads() {
        let (mut registry, _directory) = registry();
        let mut lineages = [
            Lineage(TerminalId::new()),
            Lineage(TerminalId::new()),
            Lineage(TerminalId::new()),
        ];
        lineages.sort_by_key(|lineage| lineage.to_string());
        let [a, b, c] = lineages;
        let mut question = message(party(a), Party::user(), 1);
        question.wait_until_ms = Some(500);
        registry.post_message(&question).unwrap();

        // Insert the higher lineage first, so rowid order differs from the
        // partition order for messages with identical creation timestamps.
        let mut b_first = message(party(c), party(b), 100);
        b_first.from.title = Some("Sender with metadata".into());
        b_first.body = "The complete body survives selection: é\nsecond line".into();
        registry.post_message(&b_first).unwrap();
        let mut held = message(party(b), party(a), 100);
        held.reply_to = Some(question.id);
        held.body = "A held reply".into();
        registry.post_message(&held).unwrap();
        let next = message(party(c), party(a), 100);
        registry.post_message(&next).unwrap();
        let earlier = message(Party::user(), party(c), 99);
        registry.post_message(&earlier).unwrap();

        // Pending recipients have not yet received an authenticated session.
        for item in [&mut b_first, &mut held] {
            item.to.session = None;
        }
        let pending_copy = |mut item: Message| {
            item.to.session = None;
            item
        };
        assert_eq!(
            registry.deliverable_messages(499).unwrap(),
            (
                vec![
                    pending_copy(earlier.clone()),
                    pending_copy(next),
                    b_first.clone()
                ],
                Some(500)
            )
        );
        // At release, the older rowid within a lineage wins the timestamp tie.
        assert_eq!(
            registry.deliverable_messages(500).unwrap(),
            (vec![pending_copy(earlier), held, b_first], None)
        );
    }

    #[test]
    fn replies_resolve_by_prefix_among_the_callers_own_messages() {
        let (mut registry, _directory) = registry();
        let (a, b) = (Lineage(TerminalId::new()), Lineage(TerminalId::new()));
        let mine = message(party(a), party(b), 1);
        registry.post_message(&mine).unwrap();
        let prefix = &mine.id.to_string()[..8];
        assert_eq!(
            registry.received_message(Some(b), prefix).unwrap().id,
            mine.id
        );
        assert_eq!(
            registry
                .received_message(Some(b), &prefix.to_ascii_uppercase())
                .unwrap()
                .id,
            mine.id
        );
        // Another lineage, the user, and a pattern are refused.
        assert!(registry.received_message(Some(a), prefix).is_err());
        assert!(registry.received_message(None, prefix).is_err());
        // So is too little of the ID to mean that message.
        for handle in ["%", "", &prefix[..1], &prefix[..3]] {
            assert!(registry.received_message(Some(b), handle).is_err());
        }
    }

    #[test]
    fn exact_receipts_reopen_only_consumed_full_queue_slots_and_retire_courier_candidates() {
        let (mut registry, _directory) = registry();
        let recipient = Lineage(TerminalId::new());
        let other = Lineage(TerminalId::new());
        let senders = [Lineage(TerminalId::new()), Lineage(TerminalId::new())];
        let query = Inbox {
            all: false,
            replies_to: None,
        };
        let mut original = Vec::new();
        let mut unrelated = Vec::new();
        for index in 0..MAX_PENDING {
            let entry = message(party(senders[index % 2]), party(recipient), index as u64);
            registry.post_message(&entry).unwrap();
            original.push(entry.id);
            let entry = message(party(senders[0]), party(other), index as u64);
            registry.post_message(&entry).unwrap();
            unrelated.push(entry.id);
        }
        let assert_full = |registry: &mut Registry, to| {
            let refused = message(party(senders[0]), party(to), 10_000);
            let pending = registry.peek_messages(Some(to), &query).unwrap();
            let heads = registry.reconcile_message_attention(10_000).unwrap();
            let refusal = registry.post_message(&refused).unwrap_err();
            let AcceptanceError::MailboxFull(diagnostic) = refusal else {
                panic!("a full recipient queue must retain its typed refusal");
            };
            assert!(diagnostic.contains(&refused.to.label()), "{diagnostic}");
            assert!(
                diagnostic.contains(&MAX_PENDING.to_string()),
                "{diagnostic}"
            );
            assert!(diagnostic.contains("once it has read them"), "{diagnostic}");
            assert!(registry.message(refused.id).unwrap().is_none());
            assert_eq!(registry.peek_messages(Some(to), &query).unwrap(), pending);
            assert_eq!(registry.reconcile_message_attention(10_000).unwrap(), heads);
        };
        assert_full(&mut registry, recipient);
        assert_full(&mut registry, other);

        let peeked = registry.peek_messages(Some(recipient), &query).unwrap();
        assert_eq!(
            peeked.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            original
        );
        assert!(peeked.iter().all(|entry| entry.state == State::Pending));
        assert_full(&mut registry, recipient);

        // A received batch can be partial. Noncontiguous exact IDs also make an
        // accidental count-only or range-based settlement observable below.
        let receipt = Receipt {
            ids: vec![
                original[0],
                original[MAX_PENDING / 2],
                original[MAX_PENDING - 1],
            ],
        };
        let session = TerminalId::new();
        registry
            .acknowledge_messages(Some(recipient), Some(session), &receipt, 100)
            .unwrap();
        for id in &receipt.ids {
            let settled = registry.message(*id).unwrap().unwrap();
            assert_eq!(settled.state, State::Read);
            assert_eq!(settled.to.session, Some(session));
        }
        let mut expected: Vec<_> = original
            .into_iter()
            .filter(|id| !receipt.ids.contains(id))
            .collect();
        assert_eq!(
            registry
                .peek_messages(Some(recipient), &query)
                .unwrap()
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            expected
        );
        for index in 0..receipt.ids.len() {
            let entry = message(party(senders[1]), party(recipient), 200 + index as u64);
            registry.post_message(&entry).unwrap();
            expected.push(entry.id);
        }
        assert_full(&mut registry, recipient);
        assert_full(&mut registry, other);

        // A repeated read receipt cannot buy more capacity or settle newer mail.
        registry
            .acknowledge_messages(Some(recipient), Some(session), &receipt, 300)
            .unwrap();
        assert_full(&mut registry, recipient);

        // Walk every courier candidate, since selection returns only the oldest
        // pending message per lineage. No provider or live mailbox is involved.
        let mut courier_ids = Vec::new();
        for _ in 0..MAX_PENDING {
            let next = registry
                .deliverable_messages(400)
                .unwrap()
                .0
                .into_iter()
                .find(|entry| entry.to.lineage == Some(recipient))
                .expect("every unconsumed message remains courier-eligible");
            assert!(!receipt.ids.contains(&next.id));
            assert!(registry.deliver_message(next.id, session, 400).unwrap());
            courier_ids.push(next.id);
        }
        assert_eq!(courier_ids, expected);
        assert!(
            registry
                .deliverable_messages(400)
                .unwrap()
                .0
                .iter()
                .all(|entry| entry.to.lineage != Some(recipient))
        );
        let other_pending = registry.peek_messages(Some(other), &query).unwrap();
        assert_eq!(
            other_pending
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            unrelated
        );
        assert!(
            other_pending
                .iter()
                .all(|entry| entry.state == State::Pending)
        );
        assert_full(&mut registry, other);
    }

    #[test]
    fn a_recipient_holds_a_bounded_queue_and_old_messages_are_pruned() {
        let (mut registry, _directory) = registry();
        let b = Lineage(TerminalId::new());
        for at in 0..MAX_PENDING as u64 {
            registry
                .post_message(&message(Party::user(), party(b), at))
                .unwrap();
        }
        let refused = registry
            .post_message(&message(Party::user(), party(b), 100))
            .unwrap_err();
        assert!(matches!(&refused, AcceptanceError::MailboxFull(_)));
        assert!(
            refused.to_string().contains("messages waiting"),
            "{refused}"
        );
        // The user's queue is separate, and each sender has its own share.
        let a = Lineage(TerminalId::new());
        for at in 0..MAX_PENDING as u64 {
            registry
                .post_message(&message(party(b), Party::user(), at))
                .unwrap();
        }
        let refused = registry
            .post_message(&message(party(b), Party::user(), 100))
            .unwrap_err();
        assert!(matches!(&refused, AcceptanceError::MailboxFull(_)));
        assert!(
            refused.to_string().contains("has not read your last"),
            "{refused}"
        );
        registry
            .post_message(&message(party(a), Party::user(), 100))
            .unwrap();
        assert_eq!(registry.prune_messages(10).unwrap(), 20);
        registry
            .post_message(&message(Party::user(), party(b), 101))
            .unwrap();
    }

    #[test]
    fn courier_claim_and_keep_delivered_relax_sync_while_dispatch_and_return_pending_stay_full() {
        let (mut registry, _directory) = registry();
        let recipient = Lineage(TerminalId::new());
        let session = TerminalId::new();
        let courier = uuid::Uuid::new_v4();
        let first = message(Party::user(), party(recipient), 10);
        let second = message(Party::user(), party(recipient), 20);
        registry.post_message(&first).unwrap();
        registry.post_message(&second).unwrap();

        let sync_level = |registry: &Registry| -> i64 {
            registry
                .db
                .pragma_query_value(None, "synchronous", |row| row.get(0))
                .unwrap()
        };
        assert_eq!(sync_level(&registry), 2, "registry rests at FULL");

        // 1. PreDispatch claim uses NORMAL (0 extra fsync) and restores FULL.
        let before = super::super::normal_sync_overrides();
        let mut claim = registry
            .deliver_messages(&[first.id], session, 11, courier)
            .unwrap();
        assert_eq!(claim.ids, [first.id]);
        assert_eq!(super::super::normal_sync_overrides(), before + 1);
        assert_eq!(sync_level(&registry), 2);

        // 2. Dispatch promotion stays FULL (the single point-of-no-return fsync).
        let before = super::super::normal_sync_overrides();
        let dispatched = registry
            .mark_claim_dispatched(&mut claim, DispatchTarget::Irrevocable)
            .unwrap();
        assert_eq!(dispatched, [first.id]);
        assert_eq!(super::super::normal_sync_overrides(), before);
        assert_eq!(sync_level(&registry), 2);

        // 3. KeepDelivered settlement uses NORMAL (row is already durably delivered).
        let before = super::super::normal_sync_overrides();
        registry
            .settle_conversation_claim(&claim, ClaimOutcome::KeepDelivered)
            .unwrap();
        assert_eq!(super::super::normal_sync_overrides(), before + 1);
        assert_eq!(sync_level(&registry), 2);

        // 4. ReturnPending settlement MUST stay FULL so a refused message returns
        //    durably to the queue across power loss.
        let mut refused = registry
            .deliver_messages(&[second.id], session, 21, courier)
            .unwrap();
        registry
            .mark_claim_dispatched(&mut refused, DispatchTarget::Irrevocable)
            .unwrap();
        let before = super::super::normal_sync_overrides();
        registry
            .settle_conversation_claim(&refused, ClaimOutcome::ReturnPending)
            .unwrap();
        assert_eq!(
            super::super::normal_sync_overrides(),
            before,
            "ReturnPending must commit under FULL synchronous"
        );
        assert_eq!(sync_level(&registry), 2);
        let pending = registry
            .peek_messages(
                Some(recipient),
                &Inbox {
                    all: false,
                    replies_to: None,
                },
            )
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, second.id);
        assert_eq!(pending[0].state, State::Pending);
    }
}
