//! The daemon keeps recent delivery keys across actor replacement and restart.
//! Record each key before admitting work, then save the acknowledgement before
//! returning it to the sender. A crash can leave a reservation without an
//! acknowledgement. That key can never prove that its work was refused.
//! Daemons over the same data share the file. If it is unavailable, the daemon
//! can still remember keys in memory until it can open the file again.
//!
//! The file forgets old keys to stay small. The daemon that settled a key
//! remembers it for as long as it runs, so a message that is late, or asked
//! after, is never mistaken for a new one.

use super::Rejection;
use crate::{
    chat::{
        DeliveryKey,
        failure::delivery::{
            DELIVERY_HISTORY_UNAVAILABLE, DELIVERY_NOT_SENT, LOST_DELIVERY_OUTCOME,
        },
        sent::Became,
    },
    instance::OwnedLock,
    model::TerminalId,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use std::{
    collections::{HashMap, hash_map::Entry},
    io,
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

type Outcome = Result<(), Rejection>;
type Connect = fn(&Path) -> Result<Connection, String>;
/// Opens the database at a path as given, once one that is damaged was replaced
/// by what can still be read of it.
type OpenOrRepair = fn(&Path, Connect) -> Result<Connection, String>;
pub(crate) type Reply = crossbeam_channel::Receiver<Outcome>;

const KEPT_PER_CHAT: i64 = 64;
const KEPT_TOTAL: i64 = 16_384;
const MAX_REFUSED_PER_CHAT: i64 = 16;
const MAX_REFUSED_TOTAL: i64 = 4_096;
const MAX_ERROR_BYTES: usize = 1024;
const SCHEMA_VERSION: u32 = 1;
const STATE_PENDING: i64 = 0;
const STATE_SETTLED: i64 = 1;
const STATE_REFUSED: i64 = 2;
const CROWDED: &str = "Too many messages are awaiting confirmation, so this was not sent.";

#[derive(Clone, Copy)]
struct Key(TerminalId, DeliveryKey);

impl Key {
    fn sql(self) -> (String, String) {
        (self.0.to_string(), self.1.to_string())
    }
}

enum Pending {
    Sending,
    Waiting(Reply, fn() -> Rejection),
    Saving,
    Settled(Outcome),
}

struct PendingEntry {
    chat: TerminalId,
    state: Pending,
}

/// What this daemon knows of a key it is no longer working on.
enum Known {
    /// Taken, or possibly taken. A refusal is not kept: its key may be sent
    /// again.
    Settled(Outcome),
    /// Its sender was told that it was not sent, so it never may be.
    Closed,
}

#[derive(Default)]
struct Claims {
    /// By the key alone, which names one message whichever chat it was for:
    /// a chat can join another's lineage while a send is in flight or before
    /// the question arrives.
    pending: HashMap<DeliveryKey, PendingEntry>,
    known: HashMap<DeliveryKey, Known>,
}

struct Ledger {
    db: Connection,
    _lock: Option<OwnedLock>,
    persistent: bool,
}

pub struct Deliveries {
    ledger: Mutex<Ledger>,
    claims: Mutex<Claims>,
}

/// What became of a message given under its key.
pub enum Delivery {
    Settled(Result<(), Rejection>),
    /// The provider was given it, and has yet to answer.
    Unanswered(Unanswered),
}

impl Delivery {
    /// Waits for the provider's answer where it has yet to give one.
    pub fn settle(self) -> Result<(), Rejection> {
        match self {
            Self::Settled(outcome) => outcome,
            Self::Unanswered(unanswered) => unanswered.settle(),
        }
    }
}

/// A message the provider was given and has yet to answer. Its key stays
/// claimed meanwhile, so that sending it again reads as not confirmed and
/// gives it nothing twice. Dropped unsettled, it leaves the answer to the
/// next request that asks for the key.
pub struct Unanswered {
    deliveries: Arc<Deliveries>,
    key: Key,
    answer: Option<(Reply, Option<Settled>)>,
    unknown: fn() -> Rejection,
    until: Instant,
}

/// Told whether a submission may have been taken.
type Settled = Box<dyn FnOnce(bool) + Send>;

impl Unanswered {
    /// Waits for the provider's answer, as long as one is waited for, and
    /// saves it.
    pub fn settle(mut self) -> Result<(), Rejection> {
        let Some((reply, settled)) = self.answer.take() else {
            unreachable!("an answer is taken only as it settles");
        };
        let result = match reply.recv_deadline(self.until) {
            Ok(result) => result,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => Err((self.unknown)()),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                self.answer = Some((reply, settled));
                return Err((self.unknown)());
            }
        };
        if let Some(settled) = settled {
            settled(!matches!(result, Err(Rejection::Refused(_))));
        }
        self.deliveries.finish(self.key, result)
    }
}

impl Drop for Unanswered {
    fn drop(&mut self) {
        let Some((reply, settled)) = self.answer.take() else {
            return;
        };
        if let Some(settled) = settled {
            settled(true);
        }
        self.deliveries.claims().pending.insert(
            self.key.1,
            PendingEntry {
                chat: self.key.0,
                state: Pending::Waiting(reply, self.unknown),
            },
        );
    }
}

impl Deliveries {
    pub const FILE_NAME: &str = "chat-deliveries.sqlite3";

    /// Opens the ledger at `path`, by `open_or_repair` where no other daemon
    /// uses it.
    pub fn open(path: &Path, open_or_repair: OpenOrRepair) -> Result<Self, String> {
        Ledger::at(path, open_or_repair).map(Self::new)
    }

    pub fn in_memory() -> Result<Self, String> {
        let db = Connection::open_in_memory().map_err(|error| error.to_string())?;
        initialize(&db).map_err(|error| error.to_string())?;
        Ok(Self::new(Ledger {
            db,
            _lock: None,
            persistent: false,
        }))
    }

    fn new(ledger: Ledger) -> Self {
        Self {
            ledger: Mutex::new(ledger),
            claims: Mutex::default(),
        }
    }

    /// Goes on in the ledger at `path`, opened as by [`Self::open`], with what
    /// was only in memory until now.
    pub fn restore_persistence(
        &self,
        path: &Path,
        open_or_repair: OpenOrRepair,
    ) -> Result<(), String> {
        // Opening a file that is still unavailable must leave the fallback
        // free to serve sends. Only the final copy and switch need its guard.
        let mut disk = Ledger::at(path, open_or_repair)?;
        let mut current = self.ledger.lock().unwrap_or_else(|p| p.into_inner());
        disk.import(&current).map_err(|error| error.to_string())?;
        *current = disk;
        Ok(())
    }

    /// Reuse a pending or settled delivery for this chat. Only a refusal
    /// proves the original attempt could safely be admitted again.
    #[cfg(test)]
    fn deliver(
        self: &Arc<Self>,
        chat: TerminalId,
        key: DeliveryKey,
        wait: Duration,
        unknown: fn() -> Rejection,
        admit: impl FnOnce() -> Result<Reply, Rejection>,
    ) -> Outcome {
        self.begin(chat, key, wait, unknown, false, || (admit(), |_| {}))
            .settle()
    }

    /// Gives a message under `key`, and returns once the provider has been
    /// given it, not once it answers. `settled` hears whether this call's
    /// fresh submission may have been taken, before saving its outcome can
    /// replace the actor's reply with a ledger error.
    ///
    /// An earlier sending that is still unanswered comes first: its refusal
    /// lets this one be admitted. With `aside`, for a caller that must not
    /// wait here, its answer is returned as this sending's instead.
    pub(crate) fn begin<F: FnOnce(bool) + Send + 'static>(
        self: &Arc<Self>,
        chat: TerminalId,
        key: DeliveryKey,
        wait: Duration,
        unknown: fn() -> Rejection,
        aside: bool,
        admit: impl FnOnce() -> (Result<Reply, Rejection>, F),
    ) -> Delivery {
        let key = Key(chat, key);
        self.collect_replies();
        let earlier = {
            let mut claims = self.claims();
            let Claims { pending, known } = &mut *claims;
            match pending.entry(key.1) {
                Entry::Occupied(mut entry) => match &entry.get().state {
                    Pending::Sending => return Delivery::Settled(Err(unknown())),
                    Pending::Saving | Pending::Settled(_) => {
                        return Delivery::Settled(Err(history_unavailable()));
                    }
                    Pending::Waiting(reply, _) => {
                        let reply = reply.clone();
                        entry.insert(PendingEntry {
                            chat: key.0,
                            state: Pending::Sending,
                        });
                        Some(reply)
                    }
                },
                Entry::Vacant(entry) => {
                    match known.get(&key.1) {
                        Some(Known::Settled(outcome)) => {
                            return Delivery::Settled(outcome.clone());
                        }
                        Some(Known::Closed) => {
                            return Delivery::Settled(Err(Rejection::Refused(
                                DELIVERY_NOT_SENT.into(),
                            )));
                        }
                        None => {}
                    }
                    entry.insert(PendingEntry {
                        chat: key.0,
                        state: Pending::Sending,
                    });
                    None
                }
            }
        };
        let unanswered = |reply, settled| Unanswered {
            deliveries: Arc::clone(self),
            key,
            answer: Some((reply, settled)),
            unknown,
            until: Instant::now() + wait,
        };

        let retry = earlier.is_some();
        if let Some(reply) = earlier {
            let patience = if aside { Duration::ZERO } else { wait };
            let earlier = match reply.recv_timeout(patience) {
                Ok(result) => result,
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => Err(unknown()),
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    let earlier = unanswered(reply, None);
                    if aside {
                        return Delivery::Unanswered(earlier);
                    }
                    // Dropped, it leaves the key to the next request.
                    return Delivery::Settled(Err(unknown()));
                }
            };
            if !matches!(earlier, Err(Rejection::Refused(_))) {
                return Delivery::Settled(self.finish(key, earlier));
            }
        }
        // A refusal lets us reuse an unsettled reservation. A disk
        // ledger restored since then might already know this key.
        if let Some(result) = self.reserve(key, retry) {
            return Delivery::Settled(result);
        }
        let (reply, settled) = admit();
        match reply {
            Ok(reply) => Delivery::Unanswered(unanswered(reply, Some(Box::new(settled)))),
            Err(rejection) => {
                settled(!matches!(rejection, Rejection::Refused(_)));
                Delivery::Settled(self.finish(key, Err(rejection)))
            }
        }
    }

    /// What became of the message sent under `key`. `sent_here` says that it
    /// was sent to this daemon, whose memory reaches back to its start: a key
    /// it doesn't know then never arrived. It is closed before that is
    /// answered, so the message can't still arrive afterwards.
    pub fn became(&self, key: DeliveryKey, sent_here: bool) -> Became {
        self.collect_replies();
        // The ledger is only ever locked inside the claims here, so a send
        // under this key either is seen or finds it closed.
        let mut claims = self.claims();
        let pending = claims.pending.get(&key).map(|entry| &entry.state);
        match pending {
            Some(Pending::Settled(Ok(()))) => return Became::Taken,
            Some(Pending::Settled(Err(Rejection::Unacknowledged(_)))) => return Became::Unknown,
            // Refused, but its record could not be written.
            Some(Pending::Settled(Err(Rejection::Refused(_)))) if !sent_here => {
                return Became::Unknown;
            }
            Some(Pending::Settled(Err(Rejection::Refused(_)))) | None => {}
            Some(Pending::Sending | Pending::Waiting(..) | Pending::Saving) => {
                return Became::Pending;
            }
        }
        let refused = pending.is_some();
        match claims.known.get(&key) {
            Some(Known::Closed) => return Became::NotSent,
            Some(Known::Settled(Ok(()))) => return Became::Taken,
            Some(Known::Settled(Err(_))) => return Became::Unknown,
            None => {}
        }
        if !refused {
            let (persistent, recorded) = {
                let ledger = self.ledger.lock().unwrap_or_else(|p| p.into_inner());
                (ledger.is_persistent(), ledger.recorded(key))
            };
            match recorded {
                Ok(Some(Ok(()))) => return Became::Taken,
                Ok(Some(Err(Rejection::Refused(_)))) if sent_here || persistent => {}
                Ok(None) if sent_here => {}
                Ok(_) => return Became::Unknown,
                Err(error) => {
                    tracing::error!(%error, "cannot read what became of a message");
                    return Became::Unknown;
                }
            }
        }
        claims.known.insert(key, Known::Closed);
        Became::NotSent
    }

    fn claims(&self) -> MutexGuard<'_, Claims> {
        self.claims.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn reserve(&self, key: Key, retry: bool) -> Option<Outcome> {
        let reservation = self
            .ledger
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reserve(key, retry);
        let (result, retry_settlement) = match reservation {
            Ok(Reservation::New) => return None,
            Ok(Reservation::Known(result)) => (result, false),
            Ok(Reservation::Full) => (Err(Rejection::Refused(CROWDED.into())), false),
            Err(error) => {
                tracing::error!(chat = %key.0, %error, "cannot reserve a message delivery key");
                (Err(Rejection::Refused(DELIVERY_NOT_SENT.into())), retry)
            }
        };
        let mut claims = self.claims();
        // The file may forget it before this daemon is asked after it.
        if !matches!(result, Err(Rejection::Refused(_))) {
            claims.known.insert(key.1, Known::Settled(result.clone()));
        }
        let pending = &mut claims.pending;
        if retry_settlement {
            // The old attempt was refused. Record STATE_REFUSED for its
            // existing reservation once the ledger can be written again.
            pending.insert(
                key.1,
                PendingEntry {
                    chat: key.0,
                    state: Pending::Settled(result.clone()),
                },
            );
        } else {
            pending.remove(&key.1);
        }
        Some(result)
    }

    /// Keep each ready key claimed while saving it outside the pending lock.
    fn collect_replies(&self) {
        let ready: Vec<_> = self
            .claims()
            .pending
            .iter_mut()
            .filter_map(|(&delivery, entry)| {
                let chat = entry.chat;
                let pending = &mut entry.state;
                let result = match pending {
                    Pending::Waiting(reply, unknown) => match reply.try_recv() {
                        Ok(result) => result,
                        Err(crossbeam_channel::TryRecvError::Disconnected) => Err(unknown()),
                        Err(crossbeam_channel::TryRecvError::Empty) => return None,
                    },
                    Pending::Settled(_) => {
                        let Pending::Settled(result) = std::mem::replace(pending, Pending::Saving)
                        else {
                            unreachable!()
                        };
                        result
                    }
                    Pending::Sending | Pending::Saving => return None,
                };
                *pending = Pending::Saving;
                Some((Key(chat, delivery), result))
            })
            .collect();
        for (key, result) in ready {
            let _ = self.finish(key, result);
        }
    }

    fn finish(&self, key: Key, result: Outcome) -> Outcome {
        let saved = self
            .ledger
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .save_outcome(key.1, &result);
        let mut claims = self.claims();
        match saved {
            Ok(prior) => {
                claims.pending.remove(&key.1);
                let outcome = prior.unwrap_or(result);
                if !matches!(outcome, Err(Rejection::Refused(_))) {
                    claims.known.insert(key.1, Known::Settled(outcome.clone()));
                }
                outcome
            }
            Err(error) => {
                // Retry on the next request. The reservation prevents replay.
                claims.pending.insert(
                    key.1,
                    PendingEntry {
                        chat: key.0,
                        state: Pending::Settled(result),
                    },
                );
                drop(claims);
                tracing::error!(chat = %key.0, %error, "cannot save a message acknowledgement");
                Err(history_unavailable())
            }
        }
    }
}

fn unrepaired(path: &Path, connect: Connect) -> Result<Connection, String> {
    connect(path)
}

/// Opens the copy of a ledger at `path` as a start does, but repairs nothing.
pub fn try_out(path: &Path) -> Result<(), String> {
    Ledger::at(path, unrepaired).map(drop)
}

/// Writes to the copy of a ledger at `path` as sending does. It deletes only
/// what was refused.
pub fn try_writing(path: &Path) -> Result<(), String> {
    let failed = |error: rusqlite::Error| error.to_string();
    let mut ledger = Ledger::at(path, unrepaired)?;
    let (chat, other) = (TerminalId::new(), TerminalId::new());
    let (first, second) = (DeliveryKey::new_v4(), DeliveryKey::new_v4());
    let keys = [Key(chat, first), Key(chat, second), Key(other, first)];
    let refused = Rejection::Refused(DELIVERY_NOT_SENT.into());
    for outcome in [Err(refused), Ok(())] {
        for key in keys {
            if !matches!(
                ledger.reserve(key, false).map_err(failed)?,
                Reservation::New
            ) {
                return Err("a message isn't recorded".into());
            }
        }
        for key in keys {
            ledger.save_outcome(key, &outcome).map_err(failed)?;
        }
    }
    for key in keys {
        if !matches!(ledger.recorded(key.1).map_err(failed)?, Some(Ok(()))) {
            return Err("what became of a message isn't recorded".into());
        }
    }
    Ok(())
}

fn initialize(db: &Connection) -> rusqlite::Result<()> {
    let tx = db.unchecked_transaction()?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS chat_deliveries (
             ordinal INTEGER PRIMARY KEY,
             chat TEXT NOT NULL,
             key TEXT NOT NULL,
             settled INTEGER NOT NULL,
             error TEXT,
             UNIQUE(chat, key)
         );
         CREATE INDEX IF NOT EXISTS chat_deliveries_by_chat ON chat_deliveries(chat, ordinal);",
    )?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()
}

fn history_unavailable() -> Rejection {
    Rejection::Unacknowledged(DELIVERY_HISTORY_UNAVAILABLE.into())
}

fn stored_outcome(error: Option<String>) -> Outcome {
    error.map_or(Ok(()), |error| Err(Rejection::Unacknowledged(error)))
}

fn state_rank(settled: i64, error: Option<&str>) -> u8 {
    match settled {
        STATE_SETTLED if error.is_none() => 0,
        STATE_PENDING => 2,
        STATE_REFUSED => 3,
        _ => 1,
    }
}

fn prune_refused(db: &Connection, keep: Option<&str>) -> rusqlite::Result<()> {
    db.execute(
        "DELETE FROM chat_deliveries WHERE ordinal IN (
            SELECT ordinal FROM (
                SELECT ordinal, row_number() OVER (
                    PARTITION BY chat
                    ORDER BY CASE WHEN key=?3 THEN 0 ELSE 1 END, ordinal DESC
                ) AS position FROM chat_deliveries WHERE settled=?1
            ) WHERE position > ?2
         )",
        params![STATE_REFUSED, MAX_REFUSED_PER_CHAT, keep],
    )?;
    db.execute(
        "DELETE FROM chat_deliveries WHERE ordinal IN (
            SELECT ordinal FROM chat_deliveries
            WHERE settled=?1
            ORDER BY CASE WHEN key=?3 THEN 0 ELSE 1 END, ordinal DESC
            LIMIT -1 OFFSET ?2
         )",
        params![STATE_REFUSED, MAX_REFUSED_TOTAL, keep],
    )?;
    Ok(())
}

fn settled_outcome(db: &Connection, delivery: &str) -> rusqlite::Result<Option<Outcome>> {
    db.query_row(
        "SELECT error FROM chat_deliveries WHERE key=?1 AND settled=?2
         ORDER BY (error IS NOT NULL), ordinal DESC
         LIMIT 1",
        params![delivery, STATE_SETTLED],
        |row| row.get(0),
    )
    .optional()
    .map(|error| error.map(stored_outcome))
}

/// Opens the ledger, which another daemon may have open.
fn connect(path: &Path) -> Result<Connection, String> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        crate::secure_file::migrate_existing_private_file(Path::new(&sidecar))
            .map_err(|error| error.to_string())?;
    }
    drop(crate::secure_file::open_private_append_file(path).map_err(|error| error.to_string())?);
    let db = Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| error.to_string())?;
    // Only another daemon's write is waited for, which syncs nothing.
    db.busy_timeout(Duration::from_secs(1))
        .map_err(|error| error.to_string())?;
    let version: u32 = db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|error| error.to_string())?;
    if version > SCHEMA_VERSION {
        return Err(format!(
            "unsupported message delivery ledger schema {version}"
        ));
    }
    let mode: String = db
        .pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))
        .map_err(|error| error.to_string())?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(format!(
            "message delivery ledger requires WAL, found {mode}"
        ));
    }
    // WAL with NORMAL survives a daemon crash without forcing a disk sync for
    // every send. A power cut can take the last keys, and a key an earlier
    // daemon was given and nothing here knows is answered as unknown.
    db.pragma_update(None, "synchronous", "NORMAL")
        .map_err(|error| error.to_string())?;
    if version < SCHEMA_VERSION {
        initialize(&db).map_err(|error| error.to_string())?;
    }
    Ok(db)
}

/// Opens the ledger, and settles the reservations the previous daemon left:
/// none of them received a durable final acknowledgement. That reads every
/// row, so damage shows here.
fn connect_as_owner(path: &Path) -> Result<Connection, String> {
    let db = connect(path)?;
    db.execute(
        "UPDATE chat_deliveries SET settled=?1, error=?2 WHERE settled=?3",
        params![STATE_SETTLED, LOST_DELIVERY_OUTCOME, STATE_PENDING],
    )
    .map_err(|error| error.to_string())?;
    Ok(db)
}

enum Reservation {
    New,
    Known(Outcome),
    Full,
}

impl Ledger {
    fn is_persistent(&self) -> bool {
        self.persistent
    }

    fn at(path: &Path, open_or_repair: OpenOrRepair) -> Result<Self, String> {
        crate::secure_file::prepare_private_directory(path.parent().expect("ledger directory"))
            .map_err(|error| error.to_string())?;
        // Daemons with distinct runtime directories can share this data
        // directory, and then the file. Only the lock owner may replace it, or
        // settle what it finds unsettled, which may be another's.
        let lock = match crate::instance::owned_lock(
            &path.with_extension("lock"),
            libc::LOCK_EX | libc::LOCK_NB,
        ) {
            Ok(lock) => Some(lock),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                tracing::info!("another daemon uses this message delivery ledger too");
                None
            }
            Err(error) => return Err(error.to_string()),
        };
        let db = if lock.is_some() {
            open_or_repair(path, connect_as_owner)?
        } else {
            connect(path)?
        };
        Ok(Self {
            db,
            _lock: lock,
            persistent: true,
        })
    }

    fn import(&mut self, fallback: &Self) -> rusqlite::Result<()> {
        let mut read = fallback
            .db
            .prepare("SELECT chat, key, settled, error FROM chat_deliveries ORDER BY ordinal")?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut existing = tx.prepare(
                "SELECT settled, error FROM chat_deliveries
                 WHERE key=?1
                 ORDER BY CASE
                     WHEN settled = 1 AND error IS NULL THEN 0
                     WHEN settled = 1 THEN 1
                     WHEN settled = 0 THEN 2
                     WHEN settled = 2 THEN 3
                     ELSE 1
                 END, ordinal DESC
                 LIMIT 1",
            )?;
            let mut remove = tx.prepare("DELETE FROM chat_deliveries WHERE key=?1")?;
            let mut insert = tx.prepare(
                "INSERT INTO chat_deliveries(chat, key, settled, error) VALUES (?1, ?2, ?3, ?4)",
            )?;
            // A key used during the outage may already have a disk outcome.
            // A later uncertain send or refusal cannot erase that history.
            let mut rows = read.query([])?;
            while let Some(row) = rows.next()? {
                let chat: String = row.get(0)?;
                let delivery: String = row.get(1)?;
                let settled: i64 = row.get(2)?;
                let error: Option<String> = row.get(3)?;
                let error = if settled == STATE_REFUSED && error.is_none() {
                    Some(DELIVERY_NOT_SENT.to_string())
                } else {
                    error
                };
                if let Some((disk_settled, disk_error)) = existing
                    .query_row([&delivery], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
                    })
                    .optional()?
                {
                    if disk_settled == STATE_PENDING && settled == STATE_PENDING {
                        // Two live daemons hold separate in-flight sends for
                        // this key. Mark it settled-unacknowledged so neither
                        // daemon's refusal can write STATE_REFUSED or allow a
                        // third attempt, while a later Ok(()) can still upgrade
                        // the receipt.
                        remove.execute([&delivery])?;
                        insert.execute(params![
                            chat,
                            delivery,
                            STATE_SETTLED,
                            LOST_DELIVERY_OUTCOME
                        ])?;
                        continue;
                    }
                    if state_rank(settled, error.as_deref())
                        >= state_rank(disk_settled, disk_error.as_deref())
                    {
                        continue;
                    }
                    remove.execute([&delivery])?;
                }
                insert.execute(params![chat, delivery, settled, error])?;
            }
        }
        // Cap retained refusals so rolling back to an older daemon that only
        // evicts settled=1 rows cannot fill a chat or the global table.
        prune_refused(&tx, None)?;
        // Apply the normal bounds to the combined history, keeping every
        // outstanding reservation ahead of settled rows and evicting refusals
        // before settled outcomes when pruning.
        tx.execute(
            "DELETE FROM chat_deliveries
             WHERE settled IN (?2, ?3)
               AND ordinal IN (
                   SELECT ordinal FROM (
                       SELECT ordinal, row_number() OVER (
                           PARTITION BY chat ORDER BY settled ASC, ordinal DESC
                       ) AS position FROM chat_deliveries
                   ) WHERE position > ?1
               )",
            params![KEPT_PER_CHAT, STATE_SETTLED, STATE_REFUSED],
        )?;
        tx.execute(
            "DELETE FROM chat_deliveries
             WHERE settled IN (?2, ?3)
               AND ordinal IN (
                   SELECT ordinal FROM chat_deliveries
                   ORDER BY settled ASC, ordinal DESC LIMIT -1 OFFSET ?1
               )",
            params![KEPT_TOTAL, STATE_SETTLED, STATE_REFUSED],
        )?;
        tx.commit()
    }

    fn reserve(&mut self, key: Key, retry: bool) -> rusqlite::Result<Reservation> {
        enum Existing {
            Known(Reservation),
            Refused,
        }

        let (chat, delivery) = key.sql();
        let lookup = |db: &Connection| -> rusqlite::Result<Option<Existing>> {
            let Some((settled, error)) = db
                .query_row(
                    "SELECT settled, error FROM chat_deliveries
                     WHERE key=?1
                     ORDER BY CASE
                         WHEN settled = 1 AND error IS NULL THEN 0
                         WHEN settled = 1 THEN 1
                         WHEN settled = 0 THEN 2
                         WHEN settled = 2 THEN 3
                         ELSE 1
                     END, ordinal DESC
                     LIMIT 1",
                    [&delivery],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
                )
                .optional()?
            else {
                return Ok(None);
            };
            let reservation = match settled {
                STATE_SETTLED => Reservation::Known(stored_outcome(error)),
                STATE_PENDING if retry => Reservation::New,
                // A reservation outlives a failed attempt to write its outcome.
                STATE_PENDING => {
                    Reservation::Known(Err(Rejection::Unacknowledged(LOST_DELIVERY_OUTCOME.into())))
                }
                // A prior refusal proves the earlier attempt was not taken, so
                // retrying the same key may reserve it afresh.
                STATE_REFUSED => return Ok(Some(Existing::Refused)),
                _ => Reservation::Known(Err(Rejection::Unacknowledged(
                    error.unwrap_or_else(|| LOST_DELIVERY_OUTCOME.into()),
                ))),
            };
            Ok(Some(Existing::Known(reservation)))
        };
        // A known key is answered even while the file can't be written.
        if let Some(Existing::Known(known)) = lookup(&self.db)? {
            return Ok(known);
        }

        // Reads what it goes by after any write of another daemon, which may
        // have been given this very key meanwhile.
        let transaction = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        match lookup(&transaction)? {
            Some(Existing::Known(known)) => return Ok(known),
            Some(Existing::Refused) => {
                transaction.execute(
                    "DELETE FROM chat_deliveries WHERE key=?1 AND settled=?2",
                    params![delivery, STATE_REFUSED],
                )?;
            }
            None => {}
        }
        let in_chat: i64 = transaction.query_row(
            "SELECT count(*) FROM chat_deliveries WHERE chat=?1",
            [&chat],
            |row| row.get(0),
        )?;
        if in_chat >= KEPT_PER_CHAT
            && transaction.execute(
                "DELETE FROM chat_deliveries WHERE ordinal=(
                    SELECT ordinal FROM chat_deliveries
                    WHERE chat=?1 AND settled IN (?2, ?3)
                    ORDER BY settled DESC, ordinal ASC LIMIT 1
                 )",
                params![chat, STATE_SETTLED, STATE_REFUSED],
            )? == 0
        {
            return Ok(Reservation::Full);
        }
        let total: i64 =
            transaction.query_row("SELECT count(*) FROM chat_deliveries", [], |row| row.get(0))?;
        if total >= KEPT_TOTAL
            && transaction.execute(
                "DELETE FROM chat_deliveries WHERE ordinal=(
                    SELECT ordinal FROM chat_deliveries
                    WHERE settled IN (?1, ?2)
                    ORDER BY settled DESC, ordinal ASC LIMIT 1
                 )",
                params![STATE_SETTLED, STATE_REFUSED],
            )? == 0
        {
            return Ok(Reservation::Full);
        }
        transaction.execute(
            "INSERT INTO chat_deliveries(chat, key, settled) VALUES (?1, ?2, ?3)",
            params![chat, delivery, STATE_PENDING],
        )?;
        transaction.commit()?;
        Ok(Reservation::New)
    }

    /// What is recorded of `key`, whichever chat it was for. A reservation
    /// without an outcome may have been taken.
    fn recorded(&self, key: DeliveryKey) -> rusqlite::Result<Option<Outcome>> {
        self.db
            .query_row(
                "SELECT settled, error FROM chat_deliveries
                 WHERE key=?1
                 ORDER BY CASE
                     WHEN settled = 1 AND error IS NULL THEN 0
                     WHEN settled = 1 THEN 1
                     WHEN settled = 0 THEN 2
                     WHEN settled = 2 THEN 3
                     ELSE 1
                 END, ordinal DESC
                 LIMIT 1",
                [key.to_string()],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .optional()
            .map(|row| {
                row.map(|(settled, error)| match settled {
                    STATE_SETTLED => stored_outcome(error),
                    STATE_REFUSED => Err(Rejection::Refused(
                        error.unwrap_or_else(|| DELIVERY_NOT_SENT.into()),
                    )),
                    STATE_PENDING => Err(Rejection::Unacknowledged(LOST_DELIVERY_OUTCOME.into())),
                    _ => Err(Rejection::Unacknowledged(
                        error.unwrap_or_else(|| LOST_DELIVERY_OUTCOME.into()),
                    )),
                })
            })
    }

    fn save_outcome(
        &mut self,
        key: DeliveryKey,
        result: &Outcome,
    ) -> rusqlite::Result<Option<Outcome>> {
        let delivery = key.to_string();
        let updated = match result {
            Ok(()) => self.db.execute(
                "UPDATE chat_deliveries SET settled=?2, error=NULL WHERE key=?1
                   AND (settled IN (?3, ?4) OR (settled=?2 AND error IS NOT NULL))",
                params![delivery, STATE_SETTLED, STATE_PENDING, STATE_REFUSED],
            )?,
            Err(Rejection::Unacknowledged(error)) => {
                let bounded = &error[..error.floor_char_boundary(MAX_ERROR_BYTES)];
                self.db.execute(
                    "UPDATE chat_deliveries SET settled=?2, error=?3 WHERE key=?1
                       AND settled IN (?4, ?5)
                       AND NOT EXISTS (
                           SELECT 1 FROM chat_deliveries
                           WHERE key=?1 AND settled=?2 AND error IS NULL
                       )",
                    params![
                        delivery,
                        STATE_SETTLED,
                        bounded,
                        STATE_PENDING,
                        STATE_REFUSED
                    ],
                )?
            }
            Err(Rejection::Refused(error)) => {
                let bounded = if error.is_empty() {
                    DELIVERY_NOT_SENT
                } else {
                    &error[..error.floor_char_boundary(MAX_ERROR_BYTES)]
                };
                let tx = self
                    .db
                    .transaction_with_behavior(TransactionBehavior::Immediate)?;
                let updated = tx.execute(
                    "UPDATE chat_deliveries SET settled=?2, error=?3 WHERE key=?1
                       AND settled=?4
                       AND NOT EXISTS (
                           SELECT 1 FROM chat_deliveries
                           WHERE key=?1 AND settled=?5
                       )",
                    params![
                        delivery,
                        STATE_REFUSED,
                        bounded,
                        STATE_PENDING,
                        STATE_SETTLED
                    ],
                )?;
                if updated > 0 {
                    prune_refused(&tx, Some(&delivery))?;
                    tx.commit()?;
                    return Ok(None);
                }
                return settled_outcome(&tx, &delivery);
            }
        };
        // A settled row from disk outranks a fallback refusal or uncertainty.
        if updated > 0 {
            return Ok(None);
        }
        settled_outcome(&self.db, &delivery)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const WAIT: Duration = Duration::from_millis(20);

    fn as_is(path: &Path, connect: Connect) -> Result<Connection, String> {
        connect(path)
    }

    fn open(path: &Path) -> Result<Deliveries, String> {
        Deliveries::open(path, as_is)
    }

    fn unknown() -> Rejection {
        Rejection::Unacknowledged("not confirmed".into())
    }

    /// A send that is admitted, and the sender of its acknowledgement.
    fn admitted() -> (
        crossbeam_channel::Sender<Result<(), Rejection>>,
        impl FnOnce() -> Result<Reply, Rejection>,
    ) {
        let (sender, reply) = crossbeam_channel::bounded(1);
        (sender, move || Ok(reply))
    }

    #[test]
    fn a_send_asked_for_again_waits_on_the_first_instead_of_sending_twice() {
        let deliveries = Arc::new(Deliveries::in_memory().unwrap());
        let chat = TerminalId::new();
        let key = DeliveryKey::new_v4();
        let (acknowledge, admit) = admitted();
        assert_eq!(
            deliveries.deliver(chat, key, WAIT, unknown, admit),
            Err(unknown())
        );
        let sent = Cell::new(0);
        let again = || {
            sent.set(sent.get() + 1);
            Err(Rejection::Refused("sent twice".into()))
        };
        // Still unacknowledged: asking again reports it unknown again.
        assert_eq!(
            deliveries.deliver(chat, key, WAIT, unknown, again),
            Err(unknown())
        );
        acknowledge.send(Ok(())).unwrap();
        let again = || {
            sent.set(sent.get() + 1);
            Err(Rejection::Refused("sent twice".into()))
        };
        assert_eq!(deliveries.deliver(chat, key, WAIT, unknown, again), Ok(()));
        let again = || {
            sent.set(sent.get() + 1);
            Err(Rejection::Refused("sent twice".into()))
        };
        assert_eq!(deliveries.deliver(chat, key, WAIT, unknown, again), Ok(()));
        assert_eq!(sent.get(), 0);
    }

    #[test]
    fn a_message_given_aside_holds_its_key_until_the_provider_answers() {
        const LONG: Duration = Duration::from_secs(60);
        let deliveries = Arc::new(Deliveries::in_memory().unwrap());
        let chat = TerminalId::new();
        let begin = |key, admit: Box<dyn FnOnce() -> Result<Reply, Rejection>>| {
            let (hear, heard) = crossbeam_channel::bounded(1);
            let delivery = deliveries.begin(chat, key, LONG, unknown, true, || {
                (admit(), move |taken: bool| hear.send(taken).unwrap())
            });
            (delivery, heard)
        };
        let twice = || -> Result<Reply, Rejection> { panic!("sent twice") };

        for answer in [Ok(()), Err(Rejection::Refused("the turn ended".into()))] {
            let key = DeliveryKey::new_v4();
            let (acknowledge, admit) = admitted();
            let (delivery, heard) = begin(key, Box::new(admit));
            let Delivery::Unanswered(unanswered) = delivery else {
                panic!("it returned before the provider answered");
            };
            // Sent again meanwhile, it is not confirmed, and is given once.
            let (again, _) = begin(key, Box::new(twice));
            assert!(matches!(again, Delivery::Settled(Err(error)) if error == unknown()));
            assert!(heard.is_empty(), "the work is still under way");
            acknowledge.send(answer.clone()).unwrap();
            assert_eq!(unanswered.settle(), answer);
            assert_eq!(heard.try_recv(), Ok(answer.is_ok()));
            assert!(deliveries.claims().pending.is_empty());
        }

        // Nobody waits for this answer: the next to ask has it, without
        // being kept waiting for it either.
        let key = DeliveryKey::new_v4();
        let (acknowledge, admit) = admitted();
        let (delivery, heard) = begin(key, Box::new(admit));
        drop(delivery);
        assert_eq!(heard.try_recv(), Ok(true), "it may have been taken");
        let (again, _) = begin(key, Box::new(twice));
        assert!(matches!(again, Delivery::Unanswered(_)));
        acknowledge.send(Ok(())).unwrap();
        assert_eq!(again.settle(), Ok(()));
        let (again, _) = begin(key, Box::new(twice));
        assert!(matches!(again, Delivery::Settled(Ok(()))));
    }

    #[test]
    fn a_refused_send_is_sent_again_when_asked_for_again() {
        let deliveries = Arc::new(Deliveries::in_memory().unwrap());
        let chat = TerminalId::new();
        let key = DeliveryKey::new_v4();
        let (acknowledge, admit) = admitted();
        assert_eq!(
            deliveries.deliver(chat, key, WAIT, unknown, admit),
            Err(unknown())
        );
        acknowledge
            .send(Err(Rejection::Refused("not sent".into())))
            .unwrap();
        let (acknowledge, admit) = admitted();
        acknowledge.send(Ok(())).unwrap();
        assert_eq!(deliveries.deliver(chat, key, WAIT, unknown, admit), Ok(()));

        let key = DeliveryKey::new_v4();
        let refuse = || Err(Rejection::Refused("busy".into()));
        assert_eq!(
            deliveries.deliver(chat, key, WAIT, unknown, refuse),
            Err(Rejection::Refused("busy".into()))
        );
        let (acknowledge, admit) = admitted();
        acknowledge.send(Ok(())).unwrap();
        assert_eq!(deliveries.deliver(chat, key, WAIT, unknown, admit), Ok(()));
    }

    #[test]
    fn an_outcome_that_can_no_longer_be_learned_is_never_sent_again() {
        let deliveries = Arc::new(Deliveries::in_memory().unwrap());
        let chat = TerminalId::new();
        let key = DeliveryKey::new_v4();
        let (acknowledge, admit) = admitted();
        drop(acknowledge);
        assert_eq!(
            deliveries.deliver(chat, key, WAIT, unknown, admit),
            Err(unknown())
        );
        let resend = || -> Result<Reply, Rejection> { panic!("sent twice") };
        assert_eq!(
            deliveries.deliver(chat, key, WAIT, unknown, resend),
            Err(unknown())
        );

        let key = DeliveryKey::new_v4();
        let (acknowledge, admit) = admitted();
        let stopped = Rejection::Unacknowledged("stopped".into());
        acknowledge.send(Err(stopped.clone())).unwrap();
        assert_eq!(
            deliveries.deliver(chat, key, WAIT, unknown, admit),
            Err(stopped.clone())
        );
        let resend = || -> Result<Reply, Rejection> { panic!("sent twice") };
        assert_eq!(
            deliveries.deliver(chat, key, WAIT, unknown, resend),
            Err(stopped)
        );
    }

    #[test]
    fn only_recent_keys_are_remembered() {
        let deliveries = Arc::new(Deliveries::in_memory().unwrap());
        let chat = TerminalId::new();
        let first = DeliveryKey::new_v4();
        let (acknowledge, admit) = admitted();
        acknowledge.send(Ok(())).unwrap();
        assert_eq!(
            deliveries.deliver(chat, first, WAIT, unknown, admit),
            Ok(())
        );
        for _ in 0..KEPT_PER_CHAT {
            let (acknowledge, admit) = admitted();
            acknowledge.send(Ok(())).unwrap();
            assert_eq!(
                deliveries.deliver(chat, DeliveryKey::new_v4(), WAIT, unknown, admit),
                Ok(())
            );
        }
        assert_eq!(
            deliveries
                .ledger
                .lock()
                .unwrap()
                .db
                .query_row("SELECT count(*) FROM chat_deliveries", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            KEPT_PER_CHAT,
        );
        // The file forgot the first, but the daemon that took it has not.
        let twice = || -> Result<Reply, Rejection> { panic!("sent twice") };
        assert_eq!(
            deliveries.deliver(chat, first, WAIT, unknown, twice),
            Ok(())
        );
        assert_eq!(deliveries.became(first, true), Became::Taken);
    }

    #[test]
    fn a_message_said_not_to_be_sent_can_no_longer_arrive() {
        let deliveries = Arc::new(Deliveries::in_memory().unwrap());
        let chat = TerminalId::new();
        let late = || -> Result<Reply, Rejection> { panic!("it arrived after all") };

        // Another daemon may have been given it.
        let key = DeliveryKey::new_v4();
        assert_eq!(deliveries.became(key, false), Became::Unknown);
        assert_eq!(deliveries.became(key, true), Became::NotSent);
        assert_eq!(
            deliveries.deliver(chat, key, WAIT, unknown, late),
            Err(Rejection::Refused(DELIVERY_NOT_SENT.into())),
        );
        assert_eq!(deliveries.became(key, false), Became::NotSent);

        // So can one the provider refused, whose key was free to send again.
        let key = DeliveryKey::new_v4();
        let refuse = || Err(Rejection::Refused("busy".into()));
        assert!(
            deliveries
                .deliver(chat, key, WAIT, unknown, refuse)
                .is_err()
        );
        assert_eq!(deliveries.became(key, true), Became::NotSent);
        assert!(deliveries.deliver(chat, key, WAIT, unknown, late).is_err());
    }

    #[test]
    fn a_message_asked_after_follows_the_providers_answer() {
        let deliveries = Arc::new(Deliveries::in_memory().unwrap());
        let chat = TerminalId::new();
        for (answer, became) in [
            (Some(Ok(())), Became::Taken),
            (Some(Err(unknown())), Became::Unknown),
            (
                Some(Err(Rejection::Refused("the turn ended".into()))),
                Became::NotSent,
            ),
            (None, Became::Unknown),
        ] {
            let key = DeliveryKey::new_v4();
            let (acknowledge, admit) = admitted();
            assert_eq!(
                deliveries.deliver(chat, key, Duration::ZERO, unknown, admit),
                Err(unknown())
            );
            assert_eq!(deliveries.became(key, true), Became::Pending);
            match answer {
                Some(answer) => acknowledge.send(answer).unwrap(),
                None => drop(acknowledge),
            }
            assert_eq!(deliveries.became(key, true), became);
            assert_eq!(deliveries.became(key, true), became, "asked again");
        }
    }

    #[test]
    fn a_later_daemon_says_only_what_the_file_does() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("deliveries.sqlite3");
        let chat = TerminalId::new();
        let taken = DeliveryKey::new_v4();
        let unanswered = DeliveryKey::new_v4();
        {
            let deliveries = Arc::new(open(&path).unwrap());
            let (acknowledge, admit) = admitted();
            acknowledge.send(Ok(())).unwrap();
            assert_eq!(
                deliveries.deliver(chat, taken, WAIT, unknown, admit),
                Ok(())
            );
            let (_acknowledge, admit) = admitted();
            assert!(
                deliveries
                    .deliver(chat, unanswered, Duration::ZERO, unknown, admit)
                    .is_err()
            );
        }
        let deliveries = open(&path).unwrap();
        assert_eq!(deliveries.became(taken, false), Became::Taken);
        assert_eq!(deliveries.became(unanswered, false), Became::Unknown);
        assert_eq!(
            deliveries.became(DeliveryKey::new_v4(), false),
            Became::Unknown,
            "the file may have forgotten it",
        );
    }

    #[test]
    fn a_full_ledger_preserves_unsettled_sends_and_collects_late_replies() {
        let deliveries = Arc::new(Deliveries::in_memory().unwrap());
        let chat = TerminalId::new();
        let mut acknowledgements = Vec::new();
        for _ in 0..KEPT_PER_CHAT {
            let (acknowledge, admit) = admitted();
            assert_eq!(
                deliveries.deliver(chat, DeliveryKey::new_v4(), Duration::ZERO, unknown, admit),
                Err(unknown()),
            );
            acknowledgements.push(acknowledge);
        }
        let not_admitted = || panic!("a new send cannot displace an unsettled one");
        let result = deliveries.deliver(chat, DeliveryKey::new_v4(), WAIT, unknown, not_admitted);
        assert!(matches!(result, Err(Rejection::Refused(_))));
        acknowledgements[0].send(Ok(())).unwrap();
        let (acknowledge, admit) = admitted();
        acknowledge.send(Ok(())).unwrap();
        assert_eq!(
            deliveries.deliver(chat, DeliveryKey::new_v4(), WAIT, unknown, admit),
            Ok(()),
        );
    }

    #[test]
    fn a_write_failure_keeps_the_acknowledgement_for_the_next_request() {
        let deliveries = Arc::new(Deliveries::in_memory().unwrap());
        let chat = TerminalId::new();
        let key = DeliveryKey::new_v4();
        deliveries
            .ledger
            .lock()
            .unwrap()
            .db
            .execute_batch(
                "CREATE TRIGGER fail_settlement BEFORE UPDATE ON chat_deliveries
             BEGIN SELECT RAISE(FAIL, 'fixture write failure'); END;",
            )
            .unwrap();

        let (acknowledge, admit) = admitted();
        acknowledge.send(Ok(())).unwrap();
        assert_eq!(
            deliveries.deliver(chat, key, WAIT, unknown, admit),
            Err(history_unavailable()),
        );
        let do_not_send = || panic!("the stored reservation prevents replay");
        assert_eq!(
            deliveries.deliver(chat, key, WAIT, unknown, do_not_send),
            Err(history_unavailable()),
        );
        deliveries
            .ledger
            .lock()
            .unwrap()
            .db
            .execute_batch("DROP TRIGGER fail_settlement")
            .unwrap();
        assert_eq!(
            deliveries.deliver(chat, key, WAIT, unknown, do_not_send),
            Ok(())
        );
    }

    #[test]
    fn a_failed_reservation_refuses_work_and_leaves_the_key_retryable() {
        let deliveries = Arc::new(Deliveries::in_memory().unwrap());
        let chat = TerminalId::new();
        let key = DeliveryKey::new_v4();
        deliveries
            .ledger
            .lock()
            .unwrap()
            .db
            .execute_batch(
                "CREATE TRIGGER fail_reservation BEFORE INSERT ON chat_deliveries
                 BEGIN SELECT RAISE(FAIL, 'fixture write failure'); END;",
            )
            .unwrap();

        assert_eq!(
            deliveries.deliver(chat, key, WAIT, unknown, || panic!("reservation failed")),
            Err(Rejection::Refused(DELIVERY_NOT_SENT.into())),
        );
        deliveries
            .ledger
            .lock()
            .unwrap()
            .db
            .execute_batch("DROP TRIGGER fail_reservation")
            .unwrap();
        let (acknowledge, admit) = admitted();
        acknowledge.send(Ok(())).unwrap();
        assert_eq!(deliveries.deliver(chat, key, WAIT, unknown, admit), Ok(()));
    }

    #[test]
    fn restoration_preserves_disk_history_and_deliveries_made_in_memory() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("deliveries.sqlite3");
        let disk = Arc::new(open(&path).unwrap());
        let chat = TerminalId::new();
        let on_disk = DeliveryKey::new_v4();
        let in_memory = DeliveryKey::new_v4();
        let in_flight = DeliveryKey::new_v4();
        let (acknowledge, admit) = admitted();
        acknowledge.send(Ok(())).unwrap();
        assert_eq!(disk.deliver(chat, on_disk, WAIT, unknown, admit), Ok(()));

        let fallback = Arc::new(Deliveries::in_memory().unwrap());
        let unusable = directory.path().join("unusable");
        std::fs::create_dir(&unusable).unwrap();
        assert!(
            fallback.restore_persistence(&unusable, as_is).is_err(),
            "a directory is no ledger"
        );
        let (acknowledge, admit) = admitted();
        acknowledge.send(Ok(())).unwrap();
        assert_eq!(
            fallback.deliver(chat, in_memory, WAIT, unknown, admit),
            Ok(())
        );
        let (late, admit) = admitted();
        assert_eq!(
            fallback.deliver(chat, in_flight, Duration::ZERO, unknown, admit),
            Err(unknown()),
        );
        drop(disk);
        fallback.restore_persistence(&path, as_is).unwrap();
        let do_not_send = || panic!("the delivery already reached the provider");
        assert_eq!(
            fallback.deliver(chat, in_flight, Duration::ZERO, unknown, do_not_send),
            Err(unknown()),
        );
        late.send(Ok(())).unwrap();
        assert_eq!(
            fallback.deliver(chat, in_flight, WAIT, unknown, do_not_send),
            Ok(())
        );
        drop(fallback);

        let reopened = Arc::new(open(&path).unwrap());
        for key in [on_disk, in_memory, in_flight] {
            assert_eq!(
                reopened.deliver(chat, key, WAIT, unknown, do_not_send),
                Ok(())
            );
        }
    }

    #[test]
    fn a_late_fallback_refusal_cannot_erase_an_earlier_disk_receipt() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("deliveries.sqlite3");
        let disk = Arc::new(open(&path).unwrap());
        let chat = TerminalId::new();
        let key = DeliveryKey::new_v4();
        let (acknowledge, admit) = admitted();
        acknowledge.send(Ok(())).unwrap();
        assert_eq!(disk.deliver(chat, key, WAIT, unknown, admit), Ok(()));
        drop(disk);

        let fallback = Arc::new(Deliveries::in_memory().unwrap());
        let (late, admit) = admitted();
        assert_eq!(
            fallback.deliver(chat, key, Duration::ZERO, unknown, admit),
            Err(unknown()),
        );
        fallback.restore_persistence(&path, as_is).unwrap();
        late.send(Err(Rejection::Refused("busy".into()))).unwrap();
        assert_eq!(
            fallback.deliver(chat, key, WAIT, unknown, || panic!("disk receipt was lost")),
            Ok(()),
        );
    }

    #[test]
    fn disk_ledger_uses_versioned_schema_and_wal_with_normal_sync() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("deliveries.sqlite3");
        let deliveries = Arc::new(open(&path).unwrap());
        {
            let ledger = deliveries.ledger.lock().unwrap();
            let db = &ledger.db;
            let mode: String = db
                .pragma_query_value(None, "journal_mode", |row| row.get(0))
                .unwrap();
            let sync: i64 = db
                .pragma_query_value(None, "synchronous", |row| row.get(0))
                .unwrap();
            let version: u32 = db
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .unwrap();
            assert_eq!((mode.as_str(), sync, version), ("wal", 1, SCHEMA_VERSION));
            db.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
                .unwrap();
        }
        drop(deliveries);
        assert!(open(&path).is_err());
        let db = Connection::open(&path).unwrap();
        let version: u32 = db
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION + 1);
    }

    /// A second daemon over the same data, as while the one before it is still
    /// going, knows what was sent and saves what it sends.
    #[test]
    fn daemons_over_the_same_data_share_the_ledger() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("deliveries.sqlite3");
        let chat = TerminalId::new();
        let [taken, sending, later] = std::array::from_fn(|_| DeliveryKey::new_v4());
        let do_not_send = || panic!("the other daemon sent it");
        let accepted = || {
            let (acknowledge, admit) = admitted();
            acknowledge.send(Ok(())).unwrap();
            admit
        };
        let first = Arc::new(open(&path).unwrap());
        assert_eq!(
            first.deliver(chat, taken, WAIT, unknown, accepted()),
            Ok(())
        );
        let (refuse, admit) = admitted();
        assert_eq!(
            first.deliver(chat, sending, WAIT, unknown, admit),
            Err(unknown())
        );

        fn repair(_: &Path, _: Connect) -> Result<Connection, String> {
            panic!("another daemon has the file open")
        }
        let second = Arc::new(Deliveries::open(&path, repair).unwrap());
        assert_eq!(
            second.deliver(chat, taken, WAIT, unknown, do_not_send),
            Ok(())
        );
        assert_eq!(
            second.deliver(chat, sending, WAIT, unknown, do_not_send),
            Err(Rejection::Unacknowledged(LOST_DELIVERY_OUTCOME.into()))
        );
        assert_eq!(
            second.deliver(chat, later, WAIT, unknown, accepted()),
            Ok(())
        );

        // It settled nothing of the first one's, so what was refused there can
        // be sent again.
        refuse.send(Err(Rejection::Refused("busy".into()))).unwrap();
        assert_eq!(
            first.deliver(chat, sending, WAIT, unknown, accepted()),
            Ok(())
        );
        drop((first, second));
        let next = Arc::new(open(&path).unwrap());
        for key in [taken, sending, later] {
            assert_eq!(next.deliver(chat, key, WAIT, unknown, do_not_send), Ok(()));
        }
    }

    /// Told that it wasn't sent, a window would send it a second time.
    #[test]
    fn a_key_another_daemon_reserves_meanwhile_is_not_called_unsent() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("deliveries.sqlite3");
        let (chat, key) = (TerminalId::new(), DeliveryKey::new_v4());
        let deliveries = Arc::new(open(&path).unwrap());
        let other = connect(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        other
            .execute(
                "INSERT INTO chat_deliveries(chat, key, settled) VALUES (?1, ?2, 0)",
                params![chat.to_string(), key.to_string()],
            )
            .unwrap();
        // It isn't there yet when this daemon first looks.
        let committed = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            other.execute_batch("COMMIT").unwrap();
        });
        assert_eq!(
            deliveries.deliver(chat, key, WAIT, unknown, || panic!("the other sent it")),
            Err(Rejection::Unacknowledged(LOST_DELIVERY_OUTCOME.into()))
        );
        committed.join().unwrap();
    }

    #[test]
    fn a_reopened_ledger_remembers_outcomes_and_reservations() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("deliveries.sqlite3");
        let chat = TerminalId::new();
        let accepted = DeliveryKey::new_v4();
        let pending = DeliveryKey::new_v4();
        let refused = DeliveryKey::new_v4();
        {
            let deliveries = Arc::new(open(&path).unwrap());
            let (acknowledge, admit) = admitted();
            acknowledge.send(Ok(())).unwrap();
            assert_eq!(
                deliveries.deliver(chat, accepted, WAIT, unknown, admit),
                Ok(())
            );
            let (_acknowledge, admit) = admitted();
            assert_eq!(
                deliveries.deliver(chat, pending, WAIT, unknown, admit),
                Err(unknown())
            );
            let refuse = || Err(Rejection::Refused("busy".into()));
            assert_eq!(
                deliveries.deliver(chat, refused, WAIT, unknown, refuse),
                Err(Rejection::Refused("busy".into()))
            );
        }
        let deliveries = Arc::new(open(&path).unwrap());
        let do_not_send = || panic!("an earlier send may have reached the provider");
        assert_eq!(
            deliveries.deliver(chat, accepted, WAIT, unknown, do_not_send),
            Ok(())
        );
        assert_eq!(
            deliveries.deliver(chat, pending, WAIT, unknown, do_not_send),
            Err(Rejection::Unacknowledged(LOST_DELIVERY_OUTCOME.into())),
        );
        let (acknowledge, admit) = admitted();
        acknowledge.send(Ok(())).unwrap();
        assert_eq!(
            deliveries.deliver(chat, refused, WAIT, unknown, admit),
            Ok(())
        );
        // A delivery key still names the same message under another lineage.
        assert_eq!(
            deliveries.deliver(TerminalId::new(), accepted, WAIT, unknown, do_not_send),
            Ok(())
        );
    }

    #[test]
    fn a_delivery_key_survives_a_lineage_change_across_daemon_restart() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("deliveries.sqlite3");
        let chat_a = TerminalId::new();
        let chat_b = TerminalId::new();
        let in_flight = DeliveryKey::new_v4();
        let accepted = DeliveryKey::new_v4();
        let unanswered = DeliveryKey::new_v4();
        {
            let deliveries = Arc::new(open(&path).unwrap());

            // While pending, retrying under a joined lineage reuses the
            // original send instead of admitting a duplicate.
            let (acknowledge, admit) = admitted();
            assert_eq!(
                deliveries.deliver(chat_a, in_flight, Duration::ZERO, unknown, admit),
                Err(unknown()),
            );
            let do_not_replay = || -> Result<Reply, Rejection> {
                panic!("replayed pending send under another lineage")
            };
            assert_eq!(
                deliveries.deliver(chat_b, in_flight, Duration::ZERO, unknown, do_not_replay),
                Err(unknown()),
            );
            acknowledge.send(Ok(())).unwrap();
            assert_eq!(
                deliveries.deliver(chat_b, in_flight, WAIT, unknown, do_not_replay),
                Ok(()),
            );

            // Settle one key and leave another reserved when the daemon stops.
            let (acknowledge, admit) = admitted();
            acknowledge.send(Ok(())).unwrap();
            assert_eq!(
                deliveries.deliver(chat_a, accepted, WAIT, unknown, admit),
                Ok(()),
            );
            let (_acknowledge, admit) = admitted();
            assert_eq!(
                deliveries.deliver(chat_a, unanswered, Duration::ZERO, unknown, admit),
                Err(unknown()),
            );
        }

        let deliveries = Arc::new(open(&path).unwrap());
        let do_not_send = || -> Result<Reply, Rejection> {
            panic!("replayed across lineage change after restart")
        };
        assert_eq!(
            deliveries.deliver(chat_b, accepted, WAIT, unknown, do_not_send),
            Ok(()),
        );
        assert_eq!(
            deliveries.deliver(chat_b, unanswered, WAIT, unknown, do_not_send),
            Err(Rejection::Unacknowledged(LOST_DELIVERY_OUTCOME.into())),
        );
        assert_eq!(
            deliveries.deliver(chat_b, in_flight, WAIT, unknown, do_not_send),
            Ok(()),
        );
    }

    #[test]
    fn a_refused_delivery_reports_not_sent_after_daemon_restart() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("deliveries.sqlite3");
        let chat = TerminalId::new();
        let asked = DeliveryKey::new_v4();
        let empty_reason = DeliveryKey::new_v4();
        let retried = DeliveryKey::new_v4();
        {
            let deliveries = Arc::new(open(&path).unwrap());
            assert_eq!(
                deliveries.deliver(chat, asked, WAIT, unknown, || {
                    Err(Rejection::Refused("busy".into()))
                }),
                Err(Rejection::Refused("busy".into())),
            );
            assert_eq!(
                deliveries.deliver(chat, empty_reason, WAIT, unknown, || {
                    Err(Rejection::Refused(String::new()))
                }),
                Err(Rejection::Refused(String::new())),
            );
            assert_eq!(
                deliveries.deliver(chat, retried, WAIT, unknown, || {
                    Err(Rejection::Refused("busy".into()))
                }),
                Err(Rejection::Refused("busy".into())),
            );

            // On disk, a refusal uses STATE_REFUSED with a non-null error so
            // an older reader treating settled != 0 as settled never sees Ok(()).
            let ledger = deliveries.ledger.lock().unwrap();
            for (key, expected_error) in [(asked, "busy"), (empty_reason, DELIVERY_NOT_SENT)] {
                let (state, as_bool, error): (i64, bool, Option<String>) = ledger
                    .db
                    .query_row(
                        "SELECT settled, settled, error FROM chat_deliveries WHERE key=?1",
                        [key.to_string()],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .unwrap();
                assert_eq!(state, STATE_REFUSED);
                assert!(as_bool);
                assert_eq!(error.as_deref(), Some(expected_error));
                assert!(stored_outcome(error).is_err());
            }
        }

        let deliveries = Arc::new(open(&path).unwrap());
        assert_eq!(deliveries.became(asked, false), Became::NotSent);
        assert_eq!(deliveries.became(empty_reason, false), Became::NotSent);
        let late = || -> Result<Reply, Rejection> { panic!("closed key must not be admitted") };
        assert_eq!(
            deliveries.deliver(chat, asked, WAIT, unknown, late),
            Err(Rejection::Refused(DELIVERY_NOT_SENT.into())),
        );

        // Before became() closes the key, retrying after a refusal still admits
        // a fresh attempt, even across restart and lineage change.
        let (acknowledge, admit) = admitted();
        acknowledge.send(Ok(())).unwrap();
        assert_eq!(
            deliveries.deliver(TerminalId::new(), retried, WAIT, unknown, admit),
            Ok(()),
        );
        assert_eq!(deliveries.became(retried, false), Became::Taken);
    }

    #[test]
    fn refused_deliveries_evict_before_settled_deliveries() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("deliveries.sqlite3");
        let chat = TerminalId::new();
        let first_settled = DeliveryKey::new_v4();
        let refused = DeliveryKey::new_v4();
        {
            let deliveries = Arc::new(open(&path).unwrap());
            let (acknowledge, admit) = admitted();
            acknowledge.send(Ok(())).unwrap();
            assert_eq!(
                deliveries.deliver(chat, first_settled, WAIT, unknown, admit),
                Ok(()),
            );
            assert_eq!(
                deliveries.deliver(chat, refused, WAIT, unknown, || {
                    Err(Rejection::Refused("busy".into()))
                }),
                Err(Rejection::Refused("busy".into())),
            );
            for _ in 0..KEPT_PER_CHAT - 2 {
                let (acknowledge, admit) = admitted();
                acknowledge.send(Ok(())).unwrap();
                assert_eq!(
                    deliveries.deliver(chat, DeliveryKey::new_v4(), WAIT, unknown, admit),
                    Ok(()),
                );
            }
            // One more send fills past KEPT_PER_CHAT and must evict the refusal
            // ahead of the older settled receipt.
            let (acknowledge, admit) = admitted();
            acknowledge.send(Ok(())).unwrap();
            assert_eq!(
                deliveries.deliver(chat, DeliveryKey::new_v4(), WAIT, unknown, admit),
                Ok(()),
            );
        }

        let deliveries = open(&path).unwrap();
        assert_eq!(deliveries.became(first_settled, false), Became::Taken);
        assert_eq!(deliveries.became(refused, false), Became::Unknown);
    }

    #[test]
    fn fallback_refusal_does_not_override_disk_receipt_or_poison_known() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("deliveries.sqlite3");
        let chat_a = TerminalId::new();
        let chat_b = TerminalId::new();
        let key = DeliveryKey::new_v4();
        {
            let disk = Arc::new(open(&path).unwrap());
            let (acknowledge, admit) = admitted();
            acknowledge.send(Ok(())).unwrap();
            assert_eq!(disk.deliver(chat_a, key, WAIT, unknown, admit), Ok(()));
        }

        let fallback = Arc::new(Deliveries::in_memory().unwrap());
        assert_eq!(
            fallback.deliver(chat_b, key, WAIT, unknown, || {
                Err(Rejection::Refused("busy".into()))
            }),
            Err(Rejection::Refused("busy".into())),
        );
        // Before disk history is restored, an in-memory refusal cannot speak
        // for a key sent to an earlier daemon or poison claims.known.
        assert_eq!(fallback.became(key, false), Became::Unknown);

        fallback.restore_persistence(&path, as_is).unwrap();
        assert_eq!(fallback.became(key, false), Became::Taken);
        let do_not_send = || -> Result<Reply, Rejection> { panic!("disk receipt was lost") };
        assert_eq!(
            fallback.deliver(chat_b, key, WAIT, unknown, do_not_send),
            Ok(()),
        );

        // A refusal sent to this fallback daemon itself still answers NotSent
        // when sent_here is true.
        let local_fallback = Arc::new(Deliveries::in_memory().unwrap());
        let local_key = DeliveryKey::new_v4();
        assert_eq!(
            local_fallback.deliver(chat_a, local_key, WAIT, unknown, || {
                Err(Rejection::Refused("busy".into()))
            }),
            Err(Rejection::Refused("busy".into())),
        );
        assert_eq!(local_fallback.became(local_key, false), Became::Unknown);
        assert_eq!(local_fallback.became(local_key, true), Became::NotSent);
    }

    #[test]
    fn a_crashed_retry_of_a_refused_delivery_is_unacknowledged_after_restart() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("deliveries.sqlite3");
        let chat = TerminalId::new();
        let key = DeliveryKey::new_v4();
        {
            let deliveries = Arc::new(open(&path).unwrap());
            assert_eq!(
                deliveries.deliver(chat, key, WAIT, unknown, || {
                    Err(Rejection::Refused("busy".into()))
                }),
                Err(Rejection::Refused("busy".into())),
            );
            // Retrying replaces STATE_REFUSED with STATE_PENDING; dropping the
            // daemon before the retry settles simulates a crash in flight.
            let (_acknowledge, admit) = admitted();
            assert_eq!(
                deliveries.deliver(chat, key, Duration::ZERO, unknown, admit),
                Err(unknown()),
            );
        }

        let deliveries = Arc::new(open(&path).unwrap());
        assert_eq!(deliveries.became(key, false), Became::Unknown);
        let do_not_send = || -> Result<Reply, Rejection> {
            panic!("crashed retry may have reached the provider")
        };
        assert_eq!(
            deliveries.deliver(chat, key, WAIT, unknown, do_not_send),
            Err(Rejection::Unacknowledged(LOST_DELIVERY_OUTCOME.into())),
        );
    }

    #[test]
    fn import_merges_cross_lineage_states_and_prunes_refusals_first() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("deliveries.sqlite3");
        let chat_a = TerminalId::new();
        let chat_b = TerminalId::new();
        let pruned_chat = TerminalId::new();
        let upgraded_taken = DeliveryKey::new_v4();
        let upgraded_pending = DeliveryKey::new_v4();
        let preserved_taken = DeliveryKey::new_v4();
        let oldest_disk_settled = DeliveryKey::new_v4();
        let disk_refused = [
            DeliveryKey::new_v4(),
            DeliveryKey::new_v4(),
            DeliveryKey::new_v4(),
        ];
        {
            let disk = Arc::new(open(&path).unwrap());
            for key in [upgraded_taken, upgraded_pending] {
                assert_eq!(
                    disk.deliver(chat_a, key, WAIT, unknown, || {
                        Err(Rejection::Refused("busy".into()))
                    }),
                    Err(Rejection::Refused("busy".into())),
                );
            }
            let (acknowledge, admit) = admitted();
            acknowledge.send(Ok(())).unwrap();
            assert_eq!(
                disk.deliver(chat_a, preserved_taken, WAIT, unknown, admit),
                Ok(()),
            );

            // Fill pruned_chat on disk to KEPT_PER_CHAT: 61 settled + 3 refused.
            let (acknowledge, admit) = admitted();
            acknowledge.send(Ok(())).unwrap();
            assert_eq!(
                disk.deliver(pruned_chat, oldest_disk_settled, WAIT, unknown, admit),
                Ok(()),
            );
            for _ in 0..KEPT_PER_CHAT - 4 {
                let (acknowledge, admit) = admitted();
                acknowledge.send(Ok(())).unwrap();
                assert_eq!(
                    disk.deliver(pruned_chat, DeliveryKey::new_v4(), WAIT, unknown, admit),
                    Ok(()),
                );
            }
            for key in disk_refused {
                assert_eq!(
                    disk.deliver(pruned_chat, key, WAIT, unknown, || {
                        Err(Rejection::Refused("busy".into()))
                    }),
                    Err(Rejection::Refused("busy".into())),
                );
            }
        }

        let fallback = Arc::new(Deliveries::in_memory().unwrap());
        let (acknowledge, admit) = admitted();
        acknowledge.send(Ok(())).unwrap();
        assert_eq!(
            fallback.deliver(chat_b, upgraded_taken, WAIT, unknown, admit),
            Ok(()),
        );
        let (ack_pending, admit) = admitted();
        assert_eq!(
            fallback.deliver(chat_b, upgraded_pending, Duration::ZERO, unknown, admit),
            Err(unknown()),
        );
        assert_eq!(
            fallback.deliver(chat_b, preserved_taken, WAIT, unknown, || {
                Err(Rejection::Refused("busy".into()))
            }),
            Err(Rejection::Refused("busy".into())),
        );

        // Add 1 pending + 2 settled + 2 refused for pruned_chat so combined
        // non-refused rows equal KEPT_PER_CHAT and all 5 refusals must evict.
        let fb_pending = DeliveryKey::new_v4();
        let (ack_fb_pending, admit) = admitted();
        assert_eq!(
            fallback.deliver(pruned_chat, fb_pending, Duration::ZERO, unknown, admit),
            Err(unknown()),
        );
        for _ in 0..2 {
            let (acknowledge, admit) = admitted();
            acknowledge.send(Ok(())).unwrap();
            assert_eq!(
                fallback.deliver(pruned_chat, DeliveryKey::new_v4(), WAIT, unknown, admit),
                Ok(()),
            );
        }
        let fb_refused = [DeliveryKey::new_v4(), DeliveryKey::new_v4()];
        for key in fb_refused {
            assert_eq!(
                fallback.deliver(pruned_chat, key, WAIT, unknown, || {
                    Err(Rejection::Refused("busy".into()))
                }),
                Err(Rejection::Refused("busy".into())),
            );
        }

        fallback.restore_persistence(&path, as_is).unwrap();
        let do_not_send = || -> Result<Reply, Rejection> { panic!("should not replay") };
        assert_eq!(fallback.became(upgraded_taken, false), Became::Taken);
        assert_eq!(fallback.became(preserved_taken, false), Became::Taken);
        assert_eq!(
            fallback.deliver(chat_b, preserved_taken, WAIT, unknown, do_not_send),
            Ok(()),
        );
        assert_eq!(fallback.became(upgraded_pending, false), Became::Pending);
        ack_pending.send(Ok(())).unwrap();
        assert_eq!(
            fallback.deliver(chat_b, upgraded_pending, WAIT, unknown, do_not_send),
            Ok(()),
        );
        assert_eq!(fallback.became(fb_pending, false), Became::Pending);
        ack_fb_pending.send(Ok(())).unwrap();
        assert_eq!(
            fallback.deliver(pruned_chat, fb_pending, WAIT, unknown, do_not_send),
            Ok(()),
        );

        {
            let ledger = fallback.ledger.lock().unwrap();
            for key in [upgraded_taken, upgraded_pending, preserved_taken] {
                let count: i64 = ledger
                    .db
                    .query_row(
                        "SELECT count(*) FROM chat_deliveries WHERE key=?1",
                        [key.to_string()],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(count, 1);
            }
        }
        drop(fallback);

        let reopened = open(&path).unwrap();
        assert_eq!(reopened.became(upgraded_taken, false), Became::Taken);
        assert_eq!(reopened.became(upgraded_pending, false), Became::Taken);
        assert_eq!(reopened.became(preserved_taken, false), Became::Taken);
        assert_eq!(reopened.became(fb_pending, false), Became::Taken);
        assert_eq!(reopened.became(oldest_disk_settled, false), Became::Taken);
        for key in disk_refused.into_iter().chain(fb_refused) {
            assert_eq!(reopened.became(key, false), Became::Unknown);
        }
    }

    #[test]
    fn concurrent_deliveries_across_lineages_never_admit_twice() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let deliveries = Arc::new(Deliveries::in_memory().unwrap());
        let chat_a = TerminalId::new();
        let chat_b = TerminalId::new();
        let key = DeliveryKey::new_v4();
        let admitted_count = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(1);

        let worker_deliveries = Arc::clone(&deliveries);
        let worker_count = Arc::clone(&admitted_count);
        let worker = std::thread::spawn(move || {
            worker_deliveries
                .begin(chat_a, key, Duration::from_secs(5), unknown, false, || {
                    worker_count.fetch_add(1, Ordering::SeqCst);
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    let (acknowledge, reply) = crossbeam_channel::bounded(1);
                    acknowledge.send(Ok(())).unwrap();
                    (Ok(reply), |_| {})
                })
                .settle()
        });

        entered_rx.recv().unwrap();
        let second = deliveries.begin(chat_b, key, WAIT, unknown, false, || {
            admitted_count.fetch_add(1, Ordering::SeqCst);
            (Err(Rejection::Refused("sent twice".into())), |_| {})
        });
        assert!(matches!(second, Delivery::Settled(Err(error)) if error == unknown()));

        release_tx.send(()).unwrap();
        assert_eq!(worker.join().unwrap(), Ok(()));
        assert_eq!(admitted_count.load(Ordering::SeqCst), 1);
        let do_not_send = || -> Result<Reply, Rejection> { panic!("sent twice") };
        assert_eq!(
            deliveries.deliver(chat_b, key, WAIT, unknown, do_not_send),
            Ok(()),
        );
    }

    #[test]
    fn cross_chat_retry_rollback_on_full_and_refused_cap() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("deliveries.sqlite3");
        let chat_a = TerminalId::new();
        let chat_b = TerminalId::new();
        let chat_c = TerminalId::new();
        let chat_d = TerminalId::new();
        let refused = DeliveryKey::new_v4();
        let mut capped_keys = Vec::new();
        let slow_refused = DeliveryKey::new_v4();
        {
            let deliveries = Arc::new(open(&path).unwrap());
            assert_eq!(
                deliveries.deliver(chat_a, refused, WAIT, unknown, || {
                    Err(Rejection::Refused("busy".into()))
                }),
                Err(Rejection::Refused("busy".into())),
            );
            let mut pending_acks = Vec::new();
            for _ in 0..KEPT_PER_CHAT {
                let (acknowledge, admit) = admitted();
                assert_eq!(
                    deliveries.deliver(
                        chat_b,
                        DeliveryKey::new_v4(),
                        Duration::ZERO,
                        unknown,
                        admit,
                    ),
                    Err(unknown()),
                );
                pending_acks.push(acknowledge);
            }
            // Retrying refused under a full chat must roll back the deletion
            // of chat_a's STATE_REFUSED row.
            let do_not_admit =
                || -> Result<Reply, Rejection> { panic!("full chat must not admit retry") };
            assert_eq!(
                deliveries.deliver(chat_b, refused, WAIT, unknown, do_not_admit),
                Err(Rejection::Refused(CROWDED.into())),
            );

            // Refusals per chat are capped at MAX_REFUSED_PER_CHAT so an older
            // daemon that only evicts settled=1 rows never wedges at CROWDED.
            for _ in 0..MAX_REFUSED_PER_CHAT + 5 {
                let key = DeliveryKey::new_v4();
                assert_eq!(
                    deliveries.deliver(chat_c, key, WAIT, unknown, || {
                        Err(Rejection::Refused("busy".into()))
                    }),
                    Err(Rejection::Refused("busy".into())),
                );
                capped_keys.push(key);
            }

            // An older pending reservation that refuses later must not be
            // pruned by its own save_outcome even when MAX_REFUSED_PER_CHAT
            // newer refusals already exist.
            let (ack_slow, admit) = admitted();
            assert_eq!(
                deliveries.deliver(chat_d, slow_refused, Duration::ZERO, unknown, admit),
                Err(unknown()),
            );
            for _ in 0..MAX_REFUSED_PER_CHAT {
                assert_eq!(
                    deliveries.deliver(chat_d, DeliveryKey::new_v4(), WAIT, unknown, || {
                        Err(Rejection::Refused("busy".into()))
                    }),
                    Err(Rejection::Refused("busy".into())),
                );
            }
            ack_slow
                .send(Err(Rejection::Refused("late busy".into())))
                .unwrap();
            deliveries.collect_replies();

            {
                let ledger = deliveries.ledger.lock().unwrap();
                for chat in [chat_c, chat_d] {
                    let count: i64 = ledger
                        .db
                        .query_row(
                            "SELECT count(*) FROM chat_deliveries WHERE chat=?1 AND settled=?2",
                            params![chat.to_string(), STATE_REFUSED],
                            |row| row.get(0),
                        )
                        .unwrap();
                    assert_eq!(count, MAX_REFUSED_PER_CHAT);
                }
            }
            drop(pending_acks);
        }

        let deliveries = open(&path).unwrap();
        assert_eq!(deliveries.became(refused, false), Became::NotSent);
        assert_eq!(deliveries.became(slow_refused, false), Became::NotSent);
        for key in &capped_keys[..5] {
            assert_eq!(deliveries.became(*key, false), Became::Unknown);
        }
        for key in &capped_keys[5..] {
            assert_eq!(deliveries.became(*key, false), Became::NotSent);
        }
    }

    /// A shared non-owner daemon still has a persistent ledger, so it reports
    /// refusals written by the owner as not sent and deduplicates across lineages.
    #[test]
    fn a_shared_non_owner_daemon_reports_refusals_and_deduplicates_across_lineages() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("deliveries.sqlite3");
        let chat_a = TerminalId::new();
        let chat_b = TerminalId::new();
        let [taken, pending, refused, retried] = std::array::from_fn(|_| DeliveryKey::new_v4());
        let do_not_send = || -> Result<Reply, Rejection> { panic!("the owner already sent it") };

        let owner = Arc::new(open(&path).unwrap());
        let (acknowledge, admit) = admitted();
        acknowledge.send(Ok(())).unwrap();
        assert_eq!(owner.deliver(chat_a, taken, WAIT, unknown, admit), Ok(()));
        let (_pending_ack, admit) = admitted();
        assert_eq!(
            owner.deliver(chat_a, pending, Duration::ZERO, unknown, admit),
            Err(unknown()),
        );
        for key in [refused, retried] {
            assert_eq!(
                owner.deliver(chat_a, key, WAIT, unknown, || {
                    Err(Rejection::Refused("busy".into()))
                }),
                Err(Rejection::Refused("busy".into())),
            );
        }

        fn repair(_: &Path, _: Connect) -> Result<Connection, String> {
            panic!("another daemon holds the lock")
        }
        let shared = Arc::new(Deliveries::open(&path, repair).unwrap());
        {
            let ledger = shared.ledger.lock().unwrap();
            assert!(ledger._lock.is_none());
            assert!(ledger.is_persistent());
        }

        // The shared daemon sees the owner's refusal as persistent, not an
        // in-memory fallback, so it reports NotSent and closes the key.
        assert_eq!(shared.became(refused, false), Became::NotSent);
        assert_eq!(
            shared.deliver(chat_b, refused, WAIT, unknown, do_not_send),
            Err(Rejection::Refused(DELIVERY_NOT_SENT.into())),
        );

        // Cross-lineage retries on the shared daemon reuse the owner's
        // delivery receipts and reservations instead of admitting twice.
        assert_eq!(
            shared.deliver(chat_b, taken, WAIT, unknown, do_not_send),
            Ok(()),
        );
        assert_eq!(
            shared.deliver(chat_b, pending, WAIT, unknown, do_not_send),
            Err(Rejection::Unacknowledged(LOST_DELIVERY_OUTCOME.into())),
        );
        assert_eq!(shared.became(taken, false), Became::Taken);
        assert_eq!(shared.became(pending, false), Became::Unknown);

        // Before became() closes a refused key, the shared daemon can retry it
        // under another lineage and the owner sees the resulting receipt.
        let (acknowledge, admit) = admitted();
        acknowledge.send(Ok(())).unwrap();
        assert_eq!(
            shared.deliver(chat_b, retried, WAIT, unknown, admit),
            Ok(()),
        );
        assert_eq!(owner.became(retried, false), Became::Taken);
    }

    /// A concurrent retry of a refused key by another daemon must not let this
    /// daemon admit a duplicate or misreport the key as refused.
    #[test]
    fn concurrent_cross_daemon_retry_of_a_refused_key_is_unacknowledged() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("deliveries.sqlite3");
        let chat_a = TerminalId::new();
        let chat_b = TerminalId::new();
        let deliveries = Arc::new(open(&path).unwrap());

        for retry_chat in [chat_a, chat_b] {
            let key = DeliveryKey::new_v4();
            assert_eq!(
                deliveries.deliver(chat_a, key, WAIT, unknown, || {
                    Err(Rejection::Refused("busy".into()))
                }),
                Err(Rejection::Refused("busy".into())),
            );

            let other = connect(&path).unwrap();
            other.execute_batch("BEGIN IMMEDIATE").unwrap();
            other
                .execute(
                    "DELETE FROM chat_deliveries WHERE key=?1 AND settled=?2",
                    params![key.to_string(), STATE_REFUSED],
                )
                .unwrap();
            other
                .execute(
                    "INSERT INTO chat_deliveries(chat, key, settled) VALUES (?1, ?2, ?3)",
                    params![chat_a.to_string(), key.to_string(), STATE_PENDING],
                )
                .unwrap();
            // The refusal is still what this daemon sees before the write lock.
            let committed = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                other.execute_batch("COMMIT").unwrap();
            });
            assert_eq!(
                deliveries.deliver(retry_chat, key, WAIT, unknown, || {
                    panic!("the other daemon already reserved the retry")
                }),
                Err(Rejection::Unacknowledged(LOST_DELIVERY_OUTCOME.into())),
            );
            committed.join().unwrap();
        }
    }

    /// When an owner daemon and an in-memory fallback both have an in-flight
    /// send for the same key, restoring persistence must not let the fallback's
    /// refusal turn the key into STATE_REFUSED or erase the owner's receipt.
    #[test]
    fn colliding_pending_import_prevents_fallback_refusal_from_losing_owner_receipt() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("deliveries.sqlite3");
        let chat_a = TerminalId::new();
        let chat_b = TerminalId::new();
        let key = DeliveryKey::new_v4();
        let do_not_send = || -> Result<Reply, Rejection> { panic!("must not replay") };

        let owner = Arc::new(open(&path).unwrap());
        let (owner_ack, owner_admit) = admitted();
        assert_eq!(
            owner.deliver(chat_a, key, Duration::ZERO, unknown, owner_admit),
            Err(unknown()),
        );

        let fallback = Arc::new(Deliveries::in_memory().unwrap());
        let (fallback_ack, fallback_admit) = admitted();
        assert_eq!(
            fallback.deliver(chat_b, key, Duration::ZERO, unknown, fallback_admit),
            Err(unknown()),
        );

        fallback.restore_persistence(&path, as_is).unwrap();

        // The colliding pending reservation was promoted to settled-unacknowledged,
        // so the fallback's refusal cannot overwrite it with STATE_REFUSED,
        // report NotSent, or permit a replay.
        fallback_ack
            .send(Err(Rejection::Refused("busy".into())))
            .unwrap();
        assert_eq!(fallback.became(key, false), Became::Unknown);
        assert_eq!(
            fallback.deliver(chat_b, key, WAIT, unknown, do_not_send),
            Err(Rejection::Unacknowledged(LOST_DELIVERY_OUTCOME.into())),
        );
        {
            let ledger = fallback.ledger.lock().unwrap();
            let (state, error): (i64, Option<String>) = ledger
                .db
                .query_row(
                    "SELECT settled, error FROM chat_deliveries WHERE key=?1",
                    [key.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(state, STATE_SETTLED);
            assert_eq!(error.as_deref(), Some(LOST_DELIVERY_OUTCOME));
        }

        // The owner's later acknowledgement still upgrades the receipt to
        // Taken and survives restart.
        owner_ack.send(Ok(())).unwrap();
        assert_eq!(
            owner.deliver(chat_a, key, WAIT, unknown, do_not_send),
            Ok(()),
        );
        drop((owner, fallback));

        let reopened = Arc::new(open(&path).unwrap());
        assert_eq!(reopened.became(key, false), Became::Taken);
        assert_eq!(
            reopened.deliver(chat_b, key, WAIT, unknown, do_not_send),
            Ok(()),
        );
    }
}
