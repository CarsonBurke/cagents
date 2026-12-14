//! What the relay of sessions' mail between linked computers keeps.
//!
//! A device keeps each peer lineage a linked computer's session proved, and
//! the lineage it has on that computer, so mail left for it here goes there.
//! The computer keeps which of its lineages proved themselves to which device,
//! so a device gives mail only to those, and which device each message it
//! carried here came from, where a reply to it goes.

use rusqlite::{OptionalExtension, params};

use super::{
    Registry,
    mailbox::{COLUMNS, message, store_error},
};
use crate::{
    agent_execution::{
        AcceptanceError, Lineage,
        mailbox::{MAX_PENDING, Message},
    },
    model::{MessageId, TerminalId},
};

/// Schema 58. `sender_device` names the linked computer a message's sender
/// is on, as this computer's link names it, and `carried_from` the device a
/// message was carried here from, where a reply to it goes.
pub(super) fn migrate(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "ALTER TABLE messages ADD COLUMN sender_device TEXT;
         ALTER TABLE messages ADD COLUMN carried_from TEXT;
         CREATE TABLE device_peer_lineages(
             lineage TEXT PRIMARY KEY,
             peer TEXT NOT NULL,
             remote TEXT NOT NULL
         ) STRICT;
         CREATE INDEX device_peer_lineages_by_peer ON device_peer_lineages(peer);
         CREATE TABLE device_lineages(
             device TEXT NOT NULL,
             lineage TEXT NOT NULL,
             PRIMARY KEY(device, lineage)
         ) STRICT, WITHOUT ROWID;",
    )
    .map_err(|error| error.to_string())
}

pub(super) const DROP: &str = "DROP TABLE device_lineages;
     DROP TABLE device_peer_lineages;
     ALTER TABLE messages DROP COLUMN carried_from;
     ALTER TABLE messages DROP COLUMN sender_device;";

/// A reply waits here, rather than going to the linked computer, while the
/// message it answers is one its sender waits on here: a session of this
/// computer, or a linked computer's session asking through a connection made
/// here, as `cagents --device` does. One a linked computer's session asked
/// with a relayed reply waits there, so it goes at once.
const HELD_HERE: &str = "EXISTS(SELECT 1 FROM messages asked WHERE asked.id = m.reply_to
     AND asked.wait_until_ms > :now AND asked.sender_device IS NULL)";

fn lineage(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Lineage> {
    row.get::<_, String>(index)?
        .parse::<TerminalId>()
        .map(Lineage)
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                index,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })
}

impl Registry {
    /// Records that `peer`'s session of lineage `remote` there proved itself
    /// here as `lineage`, its peer lineage.
    pub(crate) fn note_peer_lineage(
        &mut self,
        peer: uuid::Uuid,
        remote: Lineage,
        lineage: Lineage,
    ) -> Result<(), String> {
        self.db
            .execute(
                "INSERT INTO device_peer_lineages(lineage, peer, remote) VALUES (?1, ?2, ?3)
                 ON CONFLICT(lineage) DO NOTHING",
                params![lineage.to_string(), peer.to_string(), remote.to_string()],
            )
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// The linked computer whose session proved itself here as `lineage`.
    pub(crate) fn peer_of(&self, lineage: Lineage) -> Result<Option<uuid::Uuid>, String> {
        self.db
            .prepare_cached("SELECT peer FROM device_peer_lineages WHERE lineage = ?1")
            .and_then(|mut statement| {
                statement
                    .query_row([lineage.to_string()], |row| row.get::<_, String>(0))
                    .optional()
            })
            .map_err(|error| error.to_string())?
            .map(|peer| peer.parse().map_err(|error: uuid::Error| error.to_string()))
            .transpose()
    }

    /// Forgets the lineages of `peer`, once it is no longer linked.
    pub(crate) fn forget_peer_lineages(&mut self, peer: uuid::Uuid) -> Result<(), String> {
        self.db
            .execute(
                "DELETE FROM device_peer_lineages WHERE peer = ?1",
                [peer.to_string()],
            )
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// The mail waiting here for `peer`'s sessions, oldest first, each with
    /// the lineage its recipient has on that computer, leaving out those
    /// lineages `skip` names and replies held here; see [`HELD_HERE`].
    pub(crate) fn relayable(
        &self,
        peer: uuid::Uuid,
        skip: &[Lineage],
        now: u64,
    ) -> Result<Vec<(Lineage, Message)>, String> {
        let skip = serde_json::to_string(&skip.iter().map(ToString::to_string).collect::<Vec<_>>())
            .map_err(|error| error.to_string())?;
        let mut statement = self
            .db
            .prepare_cached(&format!(
                "SELECT {COLUMNS}, p.remote FROM device_peer_lineages p
                 JOIN messages m ON m.recipient_lineage = p.lineage
                 WHERE p.peer = :peer AND m.state = 'pending' AND m.exact_recipient IS NULL
                     AND p.remote NOT IN (SELECT value FROM json_each(:skip))
                     AND NOT {HELD_HERE}
                 ORDER BY m.created_ms, m.rowid LIMIT :limit"
            ))
            .map_err(|error| error.to_string())?;
        statement
            .query_map(
                rusqlite::named_params! {
                    ":peer": peer.to_string(),
                    ":skip": skip,
                    ":now": now as i64,
                    ":limit": MAX_PENDING as i64,
                },
                |row| Ok((lineage(row, 12)?, message(row)?)),
            )
            .and_then(Iterator::collect)
            .map_err(|error| error.to_string())
    }

    /// When the first reply to `peer`'s sessions now held here stops being
    /// held, as its asker stops waiting.
    pub(crate) fn relay_held_until(
        &self,
        peer: uuid::Uuid,
        now: u64,
    ) -> Result<Option<u64>, String> {
        self.db
            .query_row(
                "SELECT MIN(asked.wait_until_ms) FROM device_peer_lineages p
                 JOIN messages m ON m.recipient_lineage = p.lineage
                 JOIN messages asked ON asked.id = m.reply_to
                 WHERE p.peer = ?1 AND m.state = 'pending' AND m.exact_recipient IS NULL
                     AND asked.wait_until_ms > ?2 AND asked.sender_device IS NULL",
                params![peer.to_string(), now as i64],
                |row| row.get::<_, Option<i64>>(0),
            )
            .map(|until| until.map(|until| until as u64))
            .map_err(|error| error.to_string())
    }

    /// Records that this computer's session of `lineage` proved itself to
    /// `device`, which from then on gives it the mail it gets there; `true`
    /// when it had not before.
    pub(crate) fn note_device_lineage(
        &mut self,
        device: &str,
        lineage: Lineage,
    ) -> Result<bool, String> {
        self.db
            .execute(
                "INSERT INTO device_lineages(device, lineage) VALUES (?1, ?2)
                 ON CONFLICT DO NOTHING",
                params![device, lineage.to_string()],
            )
            .map(|inserted| inserted > 0)
            .map_err(|error| error.to_string())
    }

    /// Whether this computer's session of `lineage` proved itself to `device`.
    pub(crate) fn uses_device(&self, device: &str, lineage: Lineage) -> Result<bool, String> {
        self.db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM device_lineages WHERE device = ?1 AND lineage = ?2)",
                params![device, lineage.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
    }

    /// Forgets which sessions used each device not in `kept`.
    pub(crate) fn forget_devices_but(&mut self, kept: &[String]) -> Result<(), String> {
        let kept = serde_json::to_string(kept).map_err(|error| error.to_string())?;
        self.db
            .execute(
                "DELETE FROM device_lineages
                 WHERE device NOT IN (SELECT value FROM json_each(?1))",
                [kept],
            )
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// Whether `id` names a message here other than one `asker` sent
    /// `asked`, the only kind mail a device carries here from `asked` may
    /// claim to answer.
    pub(crate) fn asked_otherwise(
        &self,
        id: MessageId,
        asker: Lineage,
        asked: Option<Lineage>,
    ) -> Result<bool, String> {
        self.db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM messages WHERE id = ?1
                     AND (sender_lineage IS NOT ?2 OR recipient_lineage IS NOT ?3
                         OR ?3 IS NULL))",
                params![
                    id.to_string(),
                    asker.to_string(),
                    asked.map(|lineage| lineage.to_string())
                ],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
    }

    /// How many messages wait to be given to `lineage`.
    pub(crate) fn pending_for(&self, lineage: Lineage) -> Result<usize, String> {
        self.db
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE recipient_lineage = ?1 AND state = 'pending'",
                [lineage.to_string()],
                |row| row.get::<_, i64>(0),
            )
            .map(|count| count as usize)
            .map_err(|error| error.to_string())
    }

    /// The device message `id` was carried here from, where a reply to it
    /// goes, if it was.
    pub(crate) fn carried_from(&self, id: MessageId) -> Result<Option<String>, String> {
        self.db
            .query_row(
                "SELECT carried_from FROM messages WHERE id = ?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .or_else(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                error => Err(error),
            })
            .map_err(|error| error.to_string())
    }

    /// Records `reply`, which a session here sent to a linked device and
    /// waits on, as delivered, so the device's answer to it is held for the
    /// session while it waits, as an answer to a message between this
    /// computer's sessions is.
    pub(crate) fn record_relayed_reply(&mut self, reply: &Message) -> Result<(), AcceptanceError> {
        self.db
            .execute(
                "INSERT INTO messages(id, sender_lineage, sender_session, sender_title,
                     recipient_lineage, reply_to, body, wait_until_ms, state, created_ms,
                     settled_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'delivered', ?9, ?9)
                 ON CONFLICT(id) DO NOTHING",
                params![
                    reply.id.to_string(),
                    reply.from.lineage.map(|lineage| lineage.to_string()),
                    reply.from.session.map(|id| id.to_string()),
                    reply.from.title,
                    reply.to.lineage.map(|lineage| lineage.to_string()),
                    reply.reply_to.map(|id| id.to_string()),
                    reply.body,
                    reply.wait_until_ms.map(|ms| ms as i64),
                    reply.created_ms as i64,
                ],
            )
            .map(drop)
            .map_err(store_error)
    }
}
