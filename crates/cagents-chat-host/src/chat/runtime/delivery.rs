//! The daemon keeps recent delivery keys across actor replacement and restart.
//! Record each key before admitting work, then save the acknowledgement before
//! returning it to the sender. A crash can leave a reservation without an
//! acknowledgement. That key can never prove that its work was refused.
//! If the file is unavailable, the daemon can still remember keys in memory
//! until it can open the file again.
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
use rusqlite::{
    Connection, ErrorCode, OpenFlags, OptionalExtension, TransactionBehavior, params,
    types::ValueRef,
};
use std::{
    collections::{HashMap, hash_map::Entry},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

type Outcome = Result<(), Rejection>;
pub(crate) type Reply = crossbeam_channel::Receiver<Outcome>;

const KEPT_PER_CHAT: i64 = 64;
const KEPT_TOTAL: i64 = 16_384;
const MAX_ERROR_BYTES: usize = 1024;
const SCHEMA_VERSION: u32 = 1;
const CROWDED: &str = "Too many messages are awaiting confirmation, so this was not sent.";

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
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
    pending: HashMap<Key, Pending>,
    /// By the key alone, which names one message whichever chat it was for:
    /// a chat can join another's lineage between a send and the question.
    known: HashMap<DeliveryKey, Known>,
}

struct Ledger {
    db: Connection,
    path: Option<PathBuf>,
    _lock: Option<OwnedLock>,
}

impl Ledger {
    fn note_if_damaged(&self, error: &rusqlite::Error) {
        if let Some(path) = &self.path
            && crate::damaged_database::is_damage(error)
        {
            crate::damaged_database::note(path);
        }
    }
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
        self.deliveries
            .claims()
            .pending
            .insert(self.key, Pending::Waiting(reply, self.unknown));
    }
}

impl Deliveries {
    pub const FILE_NAME: &str = "chat-deliveries.sqlite3";

    pub fn open() -> Result<Self, String> {
        Self::at(&ledger_path()?)
    }

    fn at(path: &Path) -> Result<Self, String> {
        Ledger::at(path).map(Self::new)
    }

    pub fn in_memory() -> Result<Self, String> {
        let db = Connection::open_in_memory().map_err(|error| error.to_string())?;
        initialize(&db).map_err(|error| error.to_string())?;
        Ok(Self::new(Ledger {
            db,
            path: None,
            _lock: None,
        }))
    }

    fn new(ledger: Ledger) -> Self {
        Self {
            ledger: Mutex::new(ledger),
            claims: Mutex::default(),
        }
    }

    pub fn restore_persistence(&self) -> Result<(), String> {
        self.restore_at(&ledger_path()?)
    }

    fn restore_at(&self, path: &Path) -> Result<(), String> {
        // Opening a file that is still unavailable must leave the fallback
        // free to serve sends. Only the final copy and switch need its guard.
        let mut disk = Ledger::at(path)?;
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
            match pending.entry(key) {
                Entry::Occupied(mut entry) => match entry.get() {
                    Pending::Sending => return Delivery::Settled(Err(unknown())),
                    Pending::Saving | Pending::Settled(_) => {
                        return Delivery::Settled(Err(history_unavailable()));
                    }
                    Pending::Waiting(reply, _) => {
                        let reply = reply.clone();
                        entry.insert(Pending::Sending);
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
                    entry.insert(Pending::Sending);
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
        // Under two chats, the one still under way speaks for both.
        let pending = claims
            .pending
            .iter()
            .filter_map(|(pending, state)| (pending.1 == key).then_some(state))
            .min_by_key(|state| match state {
                Pending::Sending | Pending::Waiting(..) | Pending::Saving => 0,
                Pending::Settled(Err(Rejection::Unacknowledged(_))) => 1,
                Pending::Settled(Ok(())) => 2,
                Pending::Settled(Err(Rejection::Refused(_))) => 3,
            });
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
            let recorded = {
                let ledger = self.ledger.lock().unwrap_or_else(|p| p.into_inner());
                let recorded = ledger.recorded(key);
                if let Err(error) = &recorded {
                    ledger.note_if_damaged(error);
                }
                recorded
            };
            match recorded {
                Ok(None) if sent_here => {}
                Ok(Some(Ok(()))) => return Became::Taken,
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
        let reservation = {
            let mut ledger = self.ledger.lock().unwrap_or_else(|p| p.into_inner());
            let reservation = ledger.reserve(key, retry);
            if let Err(error) = &reservation {
                ledger.note_if_damaged(error);
            }
            reservation
        };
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
            // The old attempt was refused. Release its existing reservation
            // once the ledger can be written again.
            pending.insert(key, Pending::Settled(result.clone()));
        } else {
            pending.remove(&key);
        }
        Some(result)
    }

    /// Keep each ready key claimed while saving it outside the pending lock.
    fn collect_replies(&self) {
        let ready: Vec<_> = self
            .claims()
            .pending
            .iter_mut()
            .filter_map(|(&key, pending)| {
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
                Some((key, result))
            })
            .collect();
        for (key, result) in ready {
            let _ = self.finish(key, result);
        }
    }

    fn finish(&self, key: Key, result: Outcome) -> Outcome {
        let saved = {
            let ledger = self.ledger.lock().unwrap_or_else(|p| p.into_inner());
            let saved = ledger.save_outcome(key, &result);
            if let Err(error) = &saved {
                ledger.note_if_damaged(error);
            }
            saved
        };
        let mut claims = self.claims();
        match saved {
            Ok(prior) => {
                claims.pending.remove(&key);
                let outcome = prior.unwrap_or(result);
                if !matches!(outcome, Err(Rejection::Refused(_))) {
                    claims.known.insert(key.1, Known::Settled(outcome.clone()));
                }
                outcome
            }
            Err(error) => {
                // Retry on the next request. The reservation prevents replay.
                claims.pending.insert(key, Pending::Settled(result));
                drop(claims);
                tracing::error!(chat = %key.0, %error, "cannot save a message acknowledgement");
                Err(history_unavailable())
            }
        }
    }
}

fn ledger_path() -> Result<PathBuf, String> {
    let dirs = crate::instance::project_dirs().ok_or("the data directory is unavailable")?;
    Ok(dirs.data_dir().join(Deliveries::FILE_NAME))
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

enum Reservation {
    New,
    Known(Outcome),
    Full,
}

fn open_ledger_db(path: &Path) -> Result<Connection, String> {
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
    db.busy_timeout(Duration::ZERO)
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
    // WAL with FULL ensures every reserved delivery key and final
    // acknowledgement survives sudden power loss as well as a daemon crash.
    db.pragma_update(None, "synchronous", "FULL")
        .map_err(|error| error.to_string())?;
    if version < SCHEMA_VERSION {
        initialize(&db).map_err(|error| error.to_string())?;
    }
    // Reservations left by the previous daemon did not receive a
    // durable final acknowledgement.
    db.execute(
        "UPDATE chat_deliveries SET settled=1, error=?1 WHERE settled=0",
        [LOST_DELIVERY_OUTCOME],
    )
    .map_err(|error| error.to_string())?;
    Ok(db)
}

fn repair_ledger(path: &Path) -> Result<bool, String> {
    let Some(damage) = crate::damaged_database::find(path).map_err(|error| error.to_string())?
    else {
        return Ok(false);
    };
    tracing::error!(
        %damage,
        database = %path.display(),
        "the message delivery ledger is damaged; copying what can be read of it"
    );
    let replacement = crate::damaged_database::replacement(path);
    let create = || -> Result<(), String> {
        crate::damaged_database::remove(&replacement)
            .and_then(|()| crate::secure_file::prepare_private_sqlite_file(&replacement))
            .map_err(|error| error.to_string())
    };
    create()?;
    match salvage_ledger(path, &replacement) {
        Ok(()) => {}
        Err(error) if crate::damaged_database::is_damage(&error) => {
            tracing::error!(
                %error,
                database = %path.display(),
                "nothing of the message delivery ledger can be read; starting empty"
            );
            create()?;
            let db = Connection::open_with_flags(
                crate::secure_file::sqlite_path(&replacement),
                OpenFlags::SQLITE_OPEN_READ_WRITE
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX
                    | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )
            .map_err(|error| error.to_string())?;
            initialize(&db).map_err(|error| error.to_string())?;
            db.close().map_err(|(_, error)| error.to_string())?;
        }
        Err(error) => return Err(error.to_string()),
    }
    let kept = crate::damaged_database::replace(path, None).map_err(|error| error.to_string())?;
    tracing::warn!(kept = %kept.display(), "replaced a damaged message delivery ledger");
    Ok(true)
}

fn salvage_ledger(from: &Path, into: &Path) -> rusqlite::Result<()> {
    let from = crate::damaged_database::open_read_only(from)?;
    let has_table = from
        .prepare("SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'chat_deliveries'")?
        .exists([])?;
    let mut into = Connection::open_with_flags(
        crate::secure_file::sqlite_path(into),
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    initialize(&into)?;
    if !has_table {
        return into.close().map_err(|(_, error)| error);
    }
    let tx = into.transaction_with_behavior(TransactionBehavior::Immediate)?;
    {
        let mut insert = tx.prepare(
            "INSERT OR IGNORE INTO chat_deliveries(ordinal, chat, key, settled, error)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for direction in ["ASC", "DESC"] {
            let sql = format!(
                "SELECT ordinal, chat, key, settled, error
                 FROM chat_deliveries NOT INDEXED ORDER BY ordinal {direction}"
            );
            let mut select = match from.prepare(&sql) {
                Ok(select) => select,
                Err(error) if crate::damaged_database::is_damage(&error) => break,
                Err(error) => return Err(error),
            };
            let mut rows = select.query([])?;
            let completed = loop {
                let row = match rows.next() {
                    Ok(Some(row)) => row,
                    Ok(None) => break true,
                    Err(error) if crate::damaged_database::is_damage(&error) => break false,
                    Err(error) => return Err(error),
                };
                let Some((ordinal, chat, key, settled, error)) = readable_delivery_row(row)? else {
                    continue;
                };
                match insert.execute(params![ordinal, chat, key, settled, error]) {
                    Ok(_) => {}
                    Err(error)
                        if error.sqlite_error_code() == Some(ErrorCode::ConstraintViolation) => {}
                    Err(error) => return Err(error),
                }
            };
            if completed {
                break;
            }
        }
    }
    tx.commit()?;
    into.close().map_err(|(_, error)| error)
}

fn readable_text(value: ValueRef<'_>) -> Option<String> {
    match value {
        ValueRef::Text(bytes) if !bytes.contains(&0) => {
            std::str::from_utf8(bytes).ok().map(str::to_owned)
        }
        _ => None,
    }
}

fn readable_delivery_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Option<(i64, String, String, i64, Option<String>)>> {
    let ValueRef::Integer(ordinal) = row.get_ref(0)? else {
        return Ok(None);
    };
    let Some(chat) = readable_text(row.get_ref(1)?) else {
        return Ok(None);
    };
    let Some(key) = readable_text(row.get_ref(2)?) else {
        return Ok(None);
    };
    let ValueRef::Integer(settled @ (0 | 1)) = row.get_ref(3)? else {
        return Ok(None);
    };
    let error = match row.get_ref(4)? {
        ValueRef::Null => None,
        value => match readable_text(value) {
            Some(text) => Some(text),
            None => return Ok(None),
        },
    };
    Ok(Some((ordinal, chat, key, settled, error)))
}

impl Ledger {
    fn at(path: &Path) -> Result<Self, String> {
        crate::secure_file::prepare_private_directory(path.parent().expect("ledger directory"))
            .map_err(|error| error.to_string())?;
        // Daemons with distinct runtime directories can share this data
        // directory. Only the lock owner may touch the database or its WAL.
        let lock = crate::instance::owned_lock(
            &path.with_extension("lock"),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .map_err(|error| error.to_string())?;
        crate::damaged_database::finish(path).map_err(|error| error.to_string())?;
        if crate::damaged_database::noted(path).is_some()
            && let Err(error) = repair_ledger(path)
        {
            tracing::error!(
                %error,
                database = %path.display(),
                "a damaged message delivery ledger could not be replaced"
            );
            crate::damaged_database::finish(path).map_err(|error| error.to_string())?;
        }
        let db = open_ledger_db(path).or_else(|error| {
            let repaired = path.exists()
                && repair_ledger(path).unwrap_or_else(|repair| {
                    tracing::error!(
                        error = %repair,
                        database = %path.display(),
                        "a message delivery ledger that cannot be opened could not be checked or replaced"
                    );
                    false
                });
            if repaired {
                open_ledger_db(path)
            } else {
                Err(error)
            }
        })?;
        Ok(Self {
            db,
            path: Some(path.to_owned()),
            _lock: Some(lock),
        })
    }

    fn import(&mut self, fallback: &Self) -> rusqlite::Result<()> {
        let mut read = fallback
            .db
            .prepare("SELECT chat, key, settled, error FROM chat_deliveries ORDER BY ordinal")?;
        let tx = self.db.transaction()?;
        {
            let mut write = tx.prepare(
                "INSERT INTO chat_deliveries(chat, key, settled, error) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(chat, key) DO UPDATE SET ordinal=excluded.ordinal, error=CASE
                     WHEN excluded.settled=1 AND excluded.error IS NULL THEN NULL
                     ELSE chat_deliveries.error END",
            )?;
            // A key used during the outage may already have a disk outcome.
            // A later uncertain send cannot erase that history.
            let mut rows = read.query([])?;
            while let Some(row) = rows.next()? {
                write.execute(params![
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ])?;
            }
        }
        // Apply the normal bounds to the combined history, keeping every
        // outstanding reservation ahead of settled rows when pruning.
        tx.execute(
            "DELETE FROM chat_deliveries WHERE ordinal IN (
                SELECT ordinal FROM (
                    SELECT ordinal, row_number() OVER (
                        PARTITION BY chat ORDER BY settled, ordinal DESC
                    ) AS position FROM chat_deliveries
                ) WHERE position > ?1
             )",
            [KEPT_PER_CHAT],
        )?;
        tx.execute(
            "DELETE FROM chat_deliveries WHERE ordinal IN (
                SELECT ordinal FROM chat_deliveries
                ORDER BY settled, ordinal DESC LIMIT -1 OFFSET ?1
             )",
            [KEPT_TOTAL],
        )?;
        tx.commit()
    }

    fn reserve(&mut self, key: Key, retry: bool) -> rusqlite::Result<Reservation> {
        let (chat, delivery) = key.sql();
        if let Some((settled, error)) = self
            .db
            .query_row(
                "SELECT settled, error FROM chat_deliveries WHERE chat=?1 AND key=?2",
                params![chat, delivery],
                |row| Ok((row.get::<_, bool>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .optional()?
        {
            let result = match (settled, error) {
                (true, error) => stored_outcome(error),
                (false, _) if retry => return Ok(Reservation::New),
                // A reservation outlives a failed attempt to write its outcome.
                (false, _) => Err(Rejection::Unacknowledged(LOST_DELIVERY_OUTCOME.into())),
            };
            return Ok(Reservation::Known(result));
        }

        let transaction = self.db.transaction()?;
        let in_chat: i64 = transaction.query_row(
            "SELECT count(*) FROM chat_deliveries WHERE chat=?1",
            [&chat],
            |row| row.get(0),
        )?;
        if in_chat >= KEPT_PER_CHAT
            && transaction.execute(
                "DELETE FROM chat_deliveries WHERE ordinal=(
                    SELECT ordinal FROM chat_deliveries WHERE chat=?1 AND settled=1
                    ORDER BY ordinal LIMIT 1
                 )",
                [&chat],
            )? == 0
        {
            return Ok(Reservation::Full);
        }
        let total: i64 =
            transaction.query_row("SELECT count(*) FROM chat_deliveries", [], |row| row.get(0))?;
        if total >= KEPT_TOTAL
            && transaction.execute(
                "DELETE FROM chat_deliveries WHERE ordinal=(
                    SELECT ordinal FROM chat_deliveries WHERE settled=1 ORDER BY ordinal LIMIT 1
                 )",
                [],
            )? == 0
        {
            return Ok(Reservation::Full);
        }
        transaction.execute(
            "INSERT INTO chat_deliveries(chat, key, settled) VALUES (?1, ?2, 0)",
            params![chat, delivery],
        )?;
        transaction.commit()?;
        Ok(Reservation::New)
    }

    /// What is recorded of `key`, whichever chat it was for. A reservation
    /// without an outcome may have been taken.
    fn recorded(&self, key: DeliveryKey) -> rusqlite::Result<Option<Outcome>> {
        self.db
            .query_row(
                "SELECT settled, error FROM chat_deliveries WHERE key=?1",
                [key.to_string()],
                |row| Ok((row.get::<_, bool>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .optional()
            .map(|row| {
                row.map(|(settled, error)| {
                    if settled {
                        stored_outcome(error)
                    } else {
                        Err(Rejection::Unacknowledged(LOST_DELIVERY_OUTCOME.into()))
                    }
                })
            })
    }

    fn save_outcome(&self, key: Key, result: &Outcome) -> rusqlite::Result<Option<Outcome>> {
        let (chat, delivery) = key.sql();
        let error = match result {
            Ok(()) => None,
            Err(Rejection::Unacknowledged(error)) => {
                Some(&error[..error.floor_char_boundary(MAX_ERROR_BYTES)])
            }
            Err(Rejection::Refused(_)) => None,
        };
        let updated = if matches!(result, Err(Rejection::Refused(_))) {
            self.db.execute(
                "DELETE FROM chat_deliveries WHERE chat=?1 AND key=?2 AND settled=0",
                params![chat, delivery],
            )?
        } else {
            self.db.execute(
                "UPDATE chat_deliveries SET settled=1, error=?3 WHERE chat=?1 AND key=?2
                   AND (settled=0 OR (error IS NOT NULL AND ?3 IS NULL))",
                params![chat, delivery, error],
            )?
        };
        // A settled row from disk outranks a fallback refusal or uncertainty.
        if updated > 0 {
            return Ok(None);
        }
        self.db
            .query_row(
                "SELECT error FROM chat_deliveries WHERE chat=?1 AND key=?2 AND settled=1",
                params![chat, delivery],
                |row| row.get(0),
            )
            .optional()
            .map(|error| error.map(stored_outcome))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const WAIT: Duration = Duration::from_millis(20);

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
            let deliveries = Arc::new(Deliveries::at(&path).unwrap());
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
        let deliveries = Deliveries::at(&path).unwrap();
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
        let disk = Arc::new(Deliveries::at(&path).unwrap());
        let chat = TerminalId::new();
        let on_disk = DeliveryKey::new_v4();
        let in_memory = DeliveryKey::new_v4();
        let in_flight = DeliveryKey::new_v4();
        let (acknowledge, admit) = admitted();
        acknowledge.send(Ok(())).unwrap();
        assert_eq!(disk.deliver(chat, on_disk, WAIT, unknown, admit), Ok(()));

        let fallback = Arc::new(Deliveries::in_memory().unwrap());
        assert!(
            fallback.restore_at(&path).is_err(),
            "the disk ledger is busy"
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
        fallback.restore_at(&path).unwrap();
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

        let reopened = Arc::new(Deliveries::at(&path).unwrap());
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
        let disk = Arc::new(Deliveries::at(&path).unwrap());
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
        fallback.restore_at(&path).unwrap();
        late.send(Err(Rejection::Refused("busy".into()))).unwrap();
        assert_eq!(
            fallback.deliver(chat, key, WAIT, unknown, || panic!("disk receipt was lost")),
            Ok(()),
        );
    }

    #[test]
    fn disk_ledger_uses_versioned_schema_and_wal_with_full_sync() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("deliveries.sqlite3");
        let deliveries = Arc::new(Deliveries::at(&path).unwrap());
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
            assert_eq!((mode.as_str(), sync, version), ("wal", 2, SCHEMA_VERSION));
            db.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
                .unwrap();
        }
        drop(deliveries);
        assert!(Deliveries::at(&path).is_err());
        let db = Connection::open(&path).unwrap();
        let version: u32 = db
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION + 1);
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
            let deliveries = Arc::new(Deliveries::at(&path).unwrap());
            assert!(
                Deliveries::at(&path).is_err(),
                "only the owner may settle reservations"
            );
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
        let deliveries = Arc::new(Deliveries::at(&path).unwrap());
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
        // Each conversation has its own delivery keys.
        let (acknowledge, admit) = admitted();
        acknowledge.send(Ok(())).unwrap();
        assert_eq!(
            deliveries.deliver(TerminalId::new(), accepted, WAIT, unknown, admit),
            Ok(())
        );
    }

    #[test]
    fn corrupt_header_is_repaired_keeps_damaged_copy_and_persists_new_keys() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(Deliveries::FILE_NAME);
        let corrupt = b"not a sqlite database header at all";
        std::fs::write(&path, corrupt).unwrap();

        let deliveries = Arc::new(Deliveries::at(&path).unwrap());
        let mut kept = path.as_os_str().to_os_string();
        kept.push(".damaged");
        assert_eq!(std::fs::read(&kept).unwrap(), corrupt);
        assert_eq!(crate::damaged_database::find(&path).unwrap(), None);

        let chat = TerminalId::new();
        let key = DeliveryKey::new_v4();
        let (acknowledge, admit) = admitted();
        acknowledge.send(Ok(())).unwrap();
        assert_eq!(deliveries.deliver(chat, key, WAIT, unknown, admit), Ok(()));
        drop(deliveries);

        let reopened = Deliveries::at(&path).unwrap();
        assert_eq!(reopened.became(key, false), Became::Taken);
    }

    #[test]
    fn corrupt_mid_table_and_noted_damage_salvage_surviving_rows() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(Deliveries::FILE_NAME);
        let first_key = DeliveryKey::new_v4();
        let unsettled_key = DeliveryKey::new_v4();
        let last_key = DeliveryKey::new_v4();
        let first_chat = TerminalId::new();
        let last_chat = TerminalId::new();
        let marker = "middle-damaged-row-marker-0123456789";

        {
            let deliveries = Arc::new(Deliveries::at(&path).unwrap());
            let (acknowledge, admit) = admitted();
            acknowledge.send(Ok(())).unwrap();
            assert_eq!(
                deliveries.deliver(first_chat, first_key, WAIT, unknown, admit),
                Ok(())
            );
            let (_unanswered, admit) = admitted();
            assert_eq!(
                deliveries.deliver(first_chat, unsettled_key, Duration::ZERO, unknown, admit),
                Err(unknown())
            );
            // Write enough multi-hundred-byte rows across chats to span multiple
            // 4 KiB SQLite pages so corrupting a middle page leaves head and tail intact.
            for index in 0..80 {
                let chat = TerminalId::new();
                let key = DeliveryKey::new_v4();
                let error = if index == 40 {
                    format!("{marker}-{}", "x".repeat(400))
                } else {
                    format!("row-{index:03}-{}", "y".repeat(400))
                };
                let (acknowledge, admit) = admitted();
                acknowledge
                    .send(Err(Rejection::Unacknowledged(error.clone())))
                    .unwrap();
                assert_eq!(
                    deliveries.deliver(chat, key, WAIT, unknown, admit),
                    Err(Rejection::Unacknowledged(error))
                );
            }
            let (acknowledge, admit) = admitted();
            acknowledge.send(Ok(())).unwrap();
            assert_eq!(
                deliveries.deliver(last_chat, last_key, WAIT, unknown, admit),
                Ok(())
            );
            deliveries
                .ledger
                .lock()
                .unwrap()
                .db
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
                .unwrap();
        }

        let mut bytes = std::fs::read(&path).unwrap();
        let page_size = usize::from(u16::from_be_bytes([bytes[16], bytes[17]]));
        let offset = bytes
            .windows(marker.len())
            .position(|window| window == marker.as_bytes())
            .expect("marker row should reside in the main database file");
        let page = (offset / page_size) * page_size;
        bytes[page..page + 512].fill(0xff);
        std::fs::write(&path, &bytes).unwrap();
        crate::damaged_database::note(&path);

        let repaired = Arc::new(Deliveries::at(&path).unwrap());
        assert_eq!(crate::damaged_database::find(&path).unwrap(), None);
        let mut kept = path.as_os_str().to_os_string();
        kept.push(".damaged");
        assert_eq!(std::fs::read(&kept).unwrap(), bytes);

        assert_eq!(repaired.became(first_key, false), Became::Taken);
        assert_eq!(repaired.became(last_key, false), Became::Taken);
        let do_not_send = || panic!("unsettled salvaged reservation must not replay");
        assert_eq!(
            repaired.deliver(first_chat, unsettled_key, WAIT, unknown, do_not_send),
            Err(Rejection::Unacknowledged(LOST_DELIVERY_OUTCOME.into()))
        );
    }

    #[test]
    fn restore_persistence_repairs_corrupt_disk_file_and_imports_memory_keys() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(Deliveries::FILE_NAME);
        let corrupt = b"corrupt delivery ledger on disk";
        std::fs::write(&path, corrupt).unwrap();

        let fallback = Arc::new(Deliveries::in_memory().unwrap());
        let chat = TerminalId::new();
        let settled_key = DeliveryKey::new_v4();
        let in_flight_key = DeliveryKey::new_v4();
        let (acknowledge, admit) = admitted();
        acknowledge.send(Ok(())).unwrap();
        assert_eq!(
            fallback.deliver(chat, settled_key, WAIT, unknown, admit),
            Ok(())
        );
        let (_pending, admit) = admitted();
        assert_eq!(
            fallback.deliver(chat, in_flight_key, Duration::ZERO, unknown, admit),
            Err(unknown())
        );

        fallback.restore_at(&path).unwrap();
        let mut kept = path.as_os_str().to_os_string();
        kept.push(".damaged");
        assert_eq!(std::fs::read(&kept).unwrap(), corrupt);
        drop(fallback);

        let reopened = Arc::new(Deliveries::at(&path).unwrap());
        assert_eq!(reopened.became(settled_key, false), Became::Taken);
        let do_not_send = || panic!("imported in-flight key must not replay");
        assert_eq!(
            reopened.deliver(chat, in_flight_key, WAIT, unknown, do_not_send),
            Err(Rejection::Unacknowledged(LOST_DELIVERY_OUTCOME.into()))
        );
    }
}
