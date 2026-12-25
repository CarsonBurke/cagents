//! What the relay of sessions' mail between linked computers keeps.
//!
//! A device keeps each peer lineage a linked computer's session proved, and
//! the lineage it has on that computer, so mail left for it here goes there.
//! The computer keeps which of its lineages proved themselves to which device,
//! so a device gives mail only to those, and which device each message it
//! carried here came from, where a reply to it goes.

use std::collections::BTreeMap;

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

/// Schema 62. Records when each peer lineage last proved itself so lineages
/// that no longer have mail or live agents can be pruned after retention.
pub(super) fn migrate_seen(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "ALTER TABLE device_peer_lineages ADD COLUMN seen_ms INTEGER NOT NULL DEFAULT 0;",
    )
    .map_err(|error| error.to_string())?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    tx.execute(
        "UPDATE device_peer_lineages SET seen_ms = COALESCE(
             (SELECT MAX(created_ms) FROM messages
              WHERE recipient_lineage = device_peer_lineages.lineage
                 OR sender_lineage = device_peer_lineages.lineage),
             ?1
         )",
        [now],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

pub(super) const DROP_SEEN: &str = "ALTER TABLE device_peer_lineages DROP COLUMN seen_ms;";

/// Drops peer lineages last seen before `before` that no longer have any
/// messages in the mailbox or any live agent they started on this device.
pub(super) fn prune_peer_lineages_in(
    tx: &rusqlite::Transaction<'_>,
    before: u64,
) -> Result<usize, String> {
    tx.execute(
        "DELETE FROM device_peer_lineages
         WHERE seen_ms < ?1
           AND NOT EXISTS(
               SELECT 1 FROM messages
               WHERE recipient_lineage = device_peer_lineages.lineage
                  OR sender_lineage = device_peer_lineages.lineage
           )
           AND NOT EXISTS(
               SELECT 1 FROM live_agents
               WHERE CASE WHEN json_valid(origin) THEN json_extract(origin, '$.Child.parent') END
                   = device_peer_lineages.lineage
           )",
        [before as i64],
    )
    .map_err(|error| error.to_string())
}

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
    /// here as `lineage`, its peer lineage, at `seen_ms`.
    pub(crate) fn note_peer_lineage(
        &mut self,
        peer: uuid::Uuid,
        remote: Lineage,
        lineage: Lineage,
        seen_ms: u64,
    ) -> Result<(), String> {
        self.db
            .execute(
                "INSERT INTO device_peer_lineages(lineage, peer, remote, seen_ms)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(lineage) DO UPDATE SET seen_ms = MAX(seen_ms, excluded.seen_ms)",
                params![
                    lineage.to_string(),
                    peer.to_string(),
                    remote.to_string(),
                    seen_ms as i64
                ],
            )
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// `peer`'s sessions that proved themselves here: the lineage each has
    /// here, with the one it has on that computer.
    pub(crate) fn lineages_of_peer(
        &self,
        peer: uuid::Uuid,
    ) -> Result<BTreeMap<Lineage, Lineage>, String> {
        self.db
            .prepare_cached("SELECT lineage, remote FROM device_peer_lineages WHERE peer = ?1")
            .and_then(|mut statement| {
                statement
                    .query_map([peer.to_string()], |row| {
                        Ok((lineage(row, 0)?, lineage(row, 1)?))
                    })?
                    .collect()
            })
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

    /// Forgets which sessions used each device not in `kept`, and clears any
    /// durable cross-device removal replies queued for those devices.
    pub(crate) fn forget_devices_but(&mut self, kept: &[String]) -> Result<(), String> {
        let kept = serde_json::to_string(kept).map_err(|error| error.to_string())?;
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        tx.execute(
            "DELETE FROM device_lineages
             WHERE device NOT IN (SELECT value FROM json_each(?1))",
            [&kept],
        )
        .map_err(|error| error.to_string())?;
        tx.execute(
            "UPDATE messages SET delivery_claim = NULL
             WHERE state = 'read' AND carried_from IS NOT NULL
               AND delivery_claim IS NOT NULL
               AND carried_from NOT IN (SELECT value FROM json_each(?1))",
            [&kept],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_execution::{
        Origin,
        mailbox::{Party, State},
    };

    fn test_message(from: Lineage, to: Lineage, created_ms: u64) -> Message {
        Message {
            id: MessageId::new(),
            from: Party {
                lineage: Some(from),
                session: None,
                title: None,
                device: None,
            },
            to: Party {
                lineage: Some(to),
                session: None,
                title: None,
                device: None,
            },
            reply_to: None,
            body: "hello".into(),
            wait_until_ms: None,
            state: State::Pending,
            created_ms,
        }
    }

    #[test]
    fn prune_messages_drops_old_peer_lineages_without_messages_or_live_agents() {
        let dir = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&dir.path().join("registry.sqlite3")).unwrap();
        let peer = uuid::Uuid::new_v4();
        let old_unused = Lineage(TerminalId::new());
        let old_with_msg = Lineage(TerminalId::new());
        let old_with_live_agent = Lineage(TerminalId::new());
        let recent_unused = Lineage(TerminalId::new());
        let refreshed = Lineage(TerminalId::new());

        registry
            .note_peer_lineage(peer, Lineage(TerminalId::new()), old_unused, 100)
            .unwrap();
        registry
            .note_peer_lineage(peer, Lineage(TerminalId::new()), old_with_msg, 100)
            .unwrap();
        registry
            .note_peer_lineage(peer, Lineage(TerminalId::new()), old_with_live_agent, 100)
            .unwrap();
        registry
            .note_peer_lineage(peer, Lineage(TerminalId::new()), recent_unused, 900)
            .unwrap();
        registry
            .note_peer_lineage(peer, Lineage(TerminalId::new()), refreshed, 100)
            .unwrap();
        // Re-proving refreshes seen_ms so it survives pruning.
        registry
            .note_peer_lineage(peer, Lineage(TerminalId::new()), refreshed, 800)
            .unwrap();

        // Keep one recent message on `old_with_msg` and one live agent owned by `old_with_live_agent`.
        let msg = test_message(Lineage(TerminalId::new()), old_with_msg, 600);
        registry.post_message(&msg).unwrap();
        let live_origin = serde_json::to_string(&Origin::Child {
            parent: old_with_live_agent,
        })
        .unwrap();
        registry
            .db
            .execute(
                "INSERT INTO agents(id, origin, record, session_id, closed)
                 VALUES (?1, ?2, '{}', ?3, 0)",
                params![
                    TerminalId::new().to_string(),
                    live_origin,
                    TerminalId::new().to_string(),
                ],
            )
            .unwrap();

        // Prune before t=500: only `old_unused` is dropped.
        registry.prune_messages(500).unwrap();
        assert_eq!(registry.peer_of(old_unused).unwrap(), None);
        assert_eq!(registry.peer_of(old_with_msg).unwrap(), Some(peer));
        assert_eq!(registry.peer_of(old_with_live_agent).unwrap(), Some(peer));
        assert_eq!(registry.peer_of(recent_unused).unwrap(), Some(peer));
        assert_eq!(registry.peer_of(refreshed).unwrap(), Some(peer));

        // Once `old_with_msg`'s message is pruned (before t=700), `old_with_msg`
        // is also dropped in the same transaction.
        registry.prune_messages(700).unwrap();
        assert_eq!(registry.peer_of(old_with_msg).unwrap(), None);
        assert_eq!(registry.peer_of(old_with_live_agent).unwrap(), Some(peer));
        assert_eq!(registry.peer_of(recent_unused).unwrap(), Some(peer));
        assert_eq!(registry.peer_of(refreshed).unwrap(), Some(peer));

        // Once the live agent is closed, `old_with_live_agent` is dropped too.
        registry
            .db
            .execute("UPDATE agents SET closed = 1", [])
            .unwrap();
        registry.prune_messages(700).unwrap();
        assert_eq!(registry.peer_of(old_with_live_agent).unwrap(), None);
    }

    #[test]
    fn forget_devices_but_clears_orphaned_device_removal_replies() {
        use super::super::mailbox::{
            PendingDeviceRemovalReply, REMOVED_DEVICE_REPLY_PREFIX, removal_reply_id,
        };

        let dir = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&dir.path().join("registry.sqlite3")).unwrap();
        let recipient = Lineage(TerminalId::new());
        let kept_msg = test_message(Lineage(TerminalId::new()), recipient, 10);
        let forgotten_msg = test_message(Lineage(TerminalId::new()), recipient, 20);
        let forgotten_delivered = test_message(Lineage(TerminalId::new()), recipient, 30);

        registry.note_device_lineage("kept", recipient).unwrap();
        registry
            .note_device_lineage("forgotten", recipient)
            .unwrap();
        registry.keep_carried_message(&kept_msg, "kept").unwrap();
        registry
            .keep_carried_message(&forgotten_msg, "forgotten")
            .unwrap();
        registry
            .keep_carried_message(&forgotten_delivered, "forgotten")
            .unwrap();

        let make_blob = |orig: &Message| {
            let reply = PendingDeviceRemovalReply {
                reply_id: removal_reply_id(orig.id),
                original_id: orig.id,
                lineage: recipient,
                session: None,
                title: Some("Worker".into()),
                body: "removed".into(),
                claim_blob: Vec::new(),
            };
            let mut blob = Vec::from(REMOVED_DEVICE_REPLY_PREFIX);
            serde_json::to_writer(&mut blob, &reply).unwrap();
            blob
        };
        for msg in [&kept_msg, &forgotten_msg] {
            registry
                .db
                .execute(
                    "UPDATE messages SET state = 'read', delivery_claim = ?2 WHERE id = ?1",
                    params![msg.id.to_string(), make_blob(msg)],
                )
                .unwrap();
        }
        let delivered_claim = registry
            .deliver_messages(
                &[forgotten_delivered.id],
                recipient.0,
                40,
                uuid::Uuid::new_v4(),
            )
            .unwrap();
        assert_eq!(delivered_claim.ids, [forgotten_delivered.id]);
        assert_eq!(
            registry
                .pending_device_removal_replies("kept")
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            registry
                .pending_device_removal_replies("forgotten")
                .unwrap()
                .len(),
            1
        );

        registry.forget_devices_but(&["kept".into()]).unwrap();
        assert!(registry.uses_device("kept", recipient).unwrap());
        assert!(!registry.uses_device("forgotten", recipient).unwrap());
        assert_eq!(
            registry
                .pending_device_removal_replies("kept")
                .unwrap()
                .len(),
            1
        );
        assert!(
            registry
                .pending_device_removal_replies("forgotten")
                .unwrap()
                .is_empty()
        );
        // Active `state = 'delivered'` claims must not be touched by `forget_devices_but`.
        let still_claimed: Option<Vec<u8>> = registry
            .db
            .query_row(
                "SELECT delivery_claim FROM messages WHERE id = ?1",
                [forgotten_delivered.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(still_claimed.is_some());
    }
}
