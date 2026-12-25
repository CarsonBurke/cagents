//! What every conversation on this computer used, in one SQLite file.
//!
//! It holds counts, model names, directories, times and conversation IDs, and
//! nothing a person or an agent wrote. A row is what one conversation used
//! with one model, in one directory, on one account, within a quarter of an
//! hour, which is as fine as the days of any time zone need.
//!
//! The place in each transcript is saved in the same transaction as what was
//! read up to it, so a restart reads no byte twice and leaves none out.
use super::read::{Place, Used};
use crate::agent::Provider;
use crate::chat::pricing::{Context, Response, Speed};
use rusqlite::{Connection, OptionalExtension as _, Transaction, TransactionBehavior, params};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

/// The versions that can be gone back to refuse a higher number, and with it the
/// update: raise it only once all of them read what it stands for. Until then
/// what is new goes into tables of its own.
const SCHEMA: i32 = 1;
/// How long a row covers, in milliseconds.
pub const SLOT_MS: i64 = 15 * 60_000;

/// What one conversation used within a slot, alike in everything a report
/// tells apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub slot_ms: i64,
    pub conversation: i64,
    pub account: i64,
    pub directory: i64,
    pub model: i64,
    pub speed: Speed,
    pub context: Context,
    pub helper: bool,
    /// Whether the cost is in [`Row::cost`] or in a [`Reported`], rather than
    /// to be estimated.
    pub reported: bool,
    pub responses: u64,
    pub tokens: Response,
    /// Reported with the responses themselves, in microdollars.
    pub cost: u64,
}

/// A cost a provider reported for the turns between two moments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reported {
    pub conversation: i64,
    pub account: i64,
    pub until_ms: i64,
    pub microusd: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversation {
    pub provider: Provider,
    pub session: String,
    /// Whether cagents ran it, rather than something else on this computer.
    pub hosted: bool,
    /// Whether any figures were found for it, at any time.
    pub counted: bool,
    /// How many helpers it had whose transcripts were read.
    pub helpers: u64,
}

/// Everything recorded between two moments.
#[derive(Debug, Default)]
pub struct Recorded {
    pub rows: Vec<Row>,
    pub reported: Vec<Reported>,
    /// When the latest turn of a chat cagents ran ended, for each whose did
    /// between those moments.
    pub ended: HashMap<i64, i64>,
    pub conversations: HashMap<i64, Conversation>,
    pub accounts: HashMap<i64, String>,
    pub directories: HashMap<i64, PathBuf>,
    pub models: HashMap<i64, String>,
    /// What had been counted when this was read.
    pub progress: Progress,
}

/// How far the counting has got.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Progress {
    /// Everything used since this moment is counted. `None` once all that is
    /// on this computer is, or before the first look.
    pub since_ms: Option<i64>,
    /// Transcripts still to be read.
    pub left: u64,
    /// When the transcripts were last looked over.
    pub at_ms: Option<i64>,
}

/// The totals a live conversation last reported, to tell what is new.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Live {
    pub cost: Option<u64>,
    pub input: u64,
    pub output: u64,
    pub at_ms: i64,
}

pub struct Store(Connection);

impl Store {
    /// Opens the file at `path`, creating it for this user alone.
    pub fn open(path: &Path) -> Result<Self, String> {
        drop(crate::secure_file::open_private_append_file(path).map_err(failed)?);
        let mut db = Connection::open(path).map_err(failed)?;
        db.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(failed)?;
        // A power cut can only lose the last steps together with the places
        // they reached, so they are read again.
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")
            .map_err(failed)?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failed)?;
        match tx
            .query_row("PRAGMA user_version", [], |row| row.get::<_, i32>(0))
            .map_err(failed)?
        {
            0 => create(&tx).map_err(failed)?,
            SCHEMA => {}
            _ => return Err(failed("a newer version of cagents wrote it")),
        }
        tx.commit().map_err(failed)?;
        Ok(Self(db))
    }

    /// Opens the file for reading only, or `None` before anything was kept.
    pub fn open_to_read(path: &Path) -> Result<Option<Self>, String> {
        if !path.try_exists().map_err(failed)? {
            return Ok(None);
        }
        let db = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(failed)?;
        db.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(failed)?;
        match db
            .query_row("PRAGMA user_version", [], |row| row.get::<_, i32>(0))
            .map_err(failed)?
        {
            0 => Ok(None),
            SCHEMA => Ok(Some(Self(db))),
            _ => Err(failed("a newer version of cagents wrote it")),
        }
    }

    /// The place reached in every transcript read so far.
    pub fn places(&self) -> Result<HashMap<PathBuf, Place>, String> {
        let mut statement = self
            .0
            .prepare("SELECT path, place FROM transcripts")
            .map_err(failed)?;
        let rows = statement
            .query_map([], |row| Ok((path(row, 0)?, row.get::<_, Vec<u8>>(1)?)))
            .map_err(failed)?;
        rows.map(|row| {
            let (path, place) = row.map_err(failed)?;
            // One that can't be read starts over, which counts nothing twice.
            Ok((path, postcard::from_bytes(&place).unwrap_or_default()))
        })
        .collect()
    }

    /// Forgets the places in transcripts that are gone. What they said stays
    /// counted.
    pub fn forget<'a>(&mut self, gone: impl IntoIterator<Item = &'a Path>) -> Result<(), String> {
        let tx = self.0.transaction().map_err(failed)?;
        for path in gone {
            tx.prepare_cached("DELETE FROM transcripts WHERE path = ?1")
                .and_then(|mut statement| statement.execute([bytes(path)]))
                .map_err(failed)?;
        }
        tx.commit().map_err(failed)
    }

    /// Adds what a step of reading the transcript at `path` found, and where
    /// it stopped.
    pub fn advance(
        &mut self,
        provider: Provider,
        account: &str,
        path: &Path,
        used: &[Used],
        place: &Place,
    ) -> Result<(), String> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failed)?;
        let mut names = Names::default();
        let account = names.account(&tx, account).map_err(failed)?;
        // The conversation this is a helper of, once it used anything.
        let mut helps = tx
            .prepare_cached("SELECT helps FROM transcripts WHERE path = ?1")
            .and_then(|mut statement| {
                statement
                    .query_row([bytes(path)], |row| row.get::<_, Option<i64>>(0))
                    .optional()
            })
            .map_err(failed)?
            .flatten();
        let known = helps.is_some();
        for used in used {
            let conversation = names
                .conversation(&tx, provider, &used.conversation)
                .map_err(failed)?;
            // A copy says that they were found as well.
            found(&tx, conversation).map_err(failed)?;
            let Some(new) = unseen(&tx, used).map_err(failed)? else {
                continue;
            };
            if used.helper {
                helps = Some(conversation);
            }
            let reported = used.reported.is_some()
                || within_reported(&tx, conversation, used.at_ms).map_err(failed)?;
            add(
                &tx,
                &Row {
                    slot_ms: slot(used.at_ms),
                    conversation,
                    account,
                    directory: names.directory(&tx, &used.directory).map_err(failed)?,
                    model: names.model(&tx, &used.model).map_err(failed)?,
                    speed: used.speed,
                    context: used.context,
                    helper: used.helper,
                    reported,
                    responses: u64::from(new.first),
                    tokens: new.tokens,
                    cost: if new.first {
                        used.reported.unwrap_or(0)
                    } else {
                        0
                    },
                },
            )
            .map_err(failed)?;
            if place.hosted() {
                host(&tx, conversation).map_err(failed)?;
            }
        }
        if let Some(conversation) = helps
            && !known
        {
            tx.execute(
                "UPDATE conversations SET helpers = helpers + 1 WHERE id = ?1",
                [conversation],
            )
            .map_err(failed)?;
        }
        tx.prepare_cached(
            "INSERT INTO transcripts(path, place, helps) VALUES(?1, ?2, ?3)
             ON CONFLICT(path) DO UPDATE SET place = excluded.place, helps = excluded.helps",
        )
        .and_then(|mut statement| {
            let place = postcard::to_stdvec(place)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(error.into()))?;
            statement.execute(params![bytes(path), place, helps])
        })
        .map_err(failed)?;
        tx.commit().map_err(failed)
    }

    /// Marks conversations cagents ran.
    pub fn hosted<'a>(
        &mut self,
        sessions: impl IntoIterator<Item = (Provider, &'a str)>,
    ) -> Result<(), String> {
        let tx = self.0.transaction().map_err(failed)?;
        for (provider, session) in sessions {
            tx.prepare_cached(
                "UPDATE conversations SET hosted = 1
                 WHERE provider = ?1 AND session = ?2 AND hosted = 0",
            )
            .and_then(|mut statement| statement.execute(params![provider.executable(), session]))
            .map_err(failed)?;
        }
        tx.commit().map_err(failed)
    }

    /// Takes the totals a live conversation reports at the end of a turn.
    ///
    /// The part of its cost that is new since the last ones covers the
    /// responses made since then, which are not estimated. Where no
    /// transcript says what it used, `counted` is false and the new tokens
    /// are added from here.
    pub fn settle(&mut self, turn: &Turn<'_>) -> Result<(), String> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failed)?;
        let mut names = Names::default();
        let conversation = names
            .conversation(&tx, turn.provider, turn.session)
            .map_err(failed)?;
        host(&tx, conversation).map_err(failed)?;
        let account = names.account(&tx, turn.account).map_err(failed)?;
        let before = tx
            .query_row(
                "SELECT cost, input, output, at_ms FROM live WHERE conversation = ?1",
                [conversation],
                |row| {
                    Ok(Live {
                        cost: row.get::<_, Option<i64>>(0)?.map(unsigned),
                        input: unsigned(row.get(1)?),
                        output: unsigned(row.get(2)?),
                        at_ms: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(failed)?;
        let now = turn.now;
        // A turn recorded since the process was first seen is in its totals.
        let since = turn
            .since
            .filter(|since| before.is_none_or(|before| before.at_ms <= since.at_ms));
        if let Some(before) = since.or(before) {
            let new = |now: u64, before: u64| if now < before { now } else { now - before };
            let cost = now
                .cost
                .map(|cost| new(cost, before.cost.unwrap_or(0)))
                .filter(|cost| *cost > 0);
            if let Some(cost) = cost {
                tx.execute(
                    "INSERT INTO reported(conversation, until_ms, from_ms, account, microusd)
                     VALUES(?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(conversation, until_ms) DO UPDATE SET
                         microusd = microusd + excluded.microusd,
                         from_ms = min(from_ms, excluded.from_ms)",
                    params![conversation, now.at_ms, before.at_ms, account, signed(cost)],
                )
                .map_err(failed)?;
            }
            let tokens = Response {
                input: new(now.input, before.input),
                output: new(now.output, before.output),
                ..Response::default()
            };
            if !turn.counted && !tokens.is_empty() {
                found(&tx, conversation).map_err(failed)?;
                add(
                    &tx,
                    &Row {
                        slot_ms: slot(now.at_ms),
                        conversation,
                        account,
                        directory: names.directory(&tx, turn.directory).map_err(failed)?,
                        model: names.model(&tx, turn.model).map_err(failed)?,
                        speed: Speed::Standard,
                        context: Context::Short,
                        helper: false,
                        reported: cost.is_some(),
                        responses: 1,
                        tokens,
                        cost: 0,
                    },
                )
                .map_err(failed)?;
            }
        }
        tx.execute(
            "INSERT INTO live(conversation, cost, input, output, at_ms)
             VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(conversation) DO UPDATE SET cost = excluded.cost,
                 input = excluded.input, output = excluded.output, at_ms = excluded.at_ms",
            params![
                conversation,
                now.cost.map(signed),
                signed(now.input),
                signed(now.output),
                now.at_ms
            ],
        )
        .map_err(failed)?;
        tx.commit().map_err(failed)
    }

    /// Until when each live conversation whose cost is reported has settled
    /// its turns, by its session.
    pub fn settled(&self) -> Result<HashMap<String, i64>, String> {
        self.0
            .prepare(
                "SELECT session, at_ms FROM live JOIN conversations ON id = conversation
                 WHERE cost IS NOT NULL",
            )
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect()
            })
            .map_err(failed)
    }

    pub fn progress(&self) -> Result<Progress, String> {
        progress(&self.0).map_err(failed)
    }

    pub fn set_progress(&mut self, progress: Progress) -> Result<(), String> {
        self.0
            .execute(
                "INSERT INTO progress(id, since_ms, left, at_ms) VALUES(0, ?1, ?2, ?3)
                 ON CONFLICT(id) DO UPDATE SET since_ms = excluded.since_ms,
                     left = excluded.left, at_ms = excluded.at_ms",
                params![progress.since_ms, signed(progress.left), progress.at_ms],
            )
            .map(drop)
            .map_err(failed)
    }

    /// Everything recorded from `from_ms` until `until_ms`.
    pub fn read(&mut self, from_ms: i64, until_ms: i64) -> Result<Recorded, String> {
        // One transaction, so that a step committed meanwhile is in all of it
        // or none.
        let tx = self.0.transaction().map_err(failed)?;
        recorded(&tx, from_ms, until_ms).map_err(failed)
    }
}

/// Opens a copy of the file, and reads what counting and reports read.
pub fn try_out(path: &Path) -> Result<(), String> {
    let mut store = Store::open(path)?;
    store.places()?;
    store.settled()?;
    store.read(0, i64::MAX)?;
    Ok(())
}

/// Counts what two made-up conversations used in a copy of the file.
pub fn try_writing(path: &Path) -> Result<(), String> {
    let mut store = Store::open(path)?;
    let provider = Provider::Claude;
    let names = [(u64::MAX, "try-out/one"), (u64::MAX - 1, "try-out/two")];
    for (id, name) in names {
        let transcript = Path::new(name);
        for (at_ms, output) in [(1, 1), (2, 2)] {
            let used = Used {
                id,
                at_ms,
                conversation: name.into(),
                directory: name.into(),
                model: name.into(),
                speed: Speed::Standard,
                context: Context::Short,
                helper: true,
                tokens: Response {
                    output,
                    ..Response::default()
                },
                reported: None,
            };
            store.advance(provider, name, transcript, &[used], &Place::default())?;
            store.settle(&Turn {
                provider,
                session: name,
                account: name,
                directory: transcript,
                model: name,
                counted: false,
                since: None,
                now: Live {
                    cost: Some(output),
                    input: output,
                    output,
                    at_ms,
                },
            })?;
        }
        store.hosted([(provider, name)])?;
    }
    let progress = store.progress()?;
    for left in [progress.left + 1, progress.left] {
        store.set_progress(Progress { left, ..progress })?;
    }
    store.forget(names.map(|(_, name)| Path::new(name)))
}

/// A live conversation's totals at the end of a turn.
#[derive(Debug, Clone, Copy)]
pub struct Turn<'a> {
    pub provider: Provider,
    pub session: &'a str,
    pub account: &'a str,
    pub directory: &'a Path,
    pub model: &'a str,
    /// Whether a transcript says what it used.
    pub counted: bool,
    /// What its process had reported before this turn, where that is known:
    /// nothing, for the first one. Otherwise what was recorded last is taken,
    /// and where there is none, nothing up to this turn is claimed.
    pub since: Option<Live>,
    pub now: Live,
}

fn create(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "CREATE TABLE conversations(
             id INTEGER PRIMARY KEY,
             provider TEXT NOT NULL,
             session TEXT NOT NULL,
             hosted INTEGER NOT NULL DEFAULT 0,
             counted INTEGER NOT NULL DEFAULT 0,
             helpers INTEGER NOT NULL DEFAULT 0,
             UNIQUE(provider, session)
         ) STRICT;
         CREATE TABLE accounts(id INTEGER PRIMARY KEY, key TEXT NOT NULL UNIQUE) STRICT;
         CREATE TABLE directories(id INTEGER PRIMARY KEY, path BLOB NOT NULL UNIQUE) STRICT;
         CREATE TABLE models(id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE) STRICT;
         CREATE TABLE usage(
             slot INTEGER NOT NULL,
             conversation INTEGER NOT NULL REFERENCES conversations(id),
             account INTEGER NOT NULL REFERENCES accounts(id),
             directory INTEGER NOT NULL REFERENCES directories(id),
             model INTEGER NOT NULL REFERENCES models(id),
             speed INTEGER NOT NULL,
             context INTEGER NOT NULL,
             helper INTEGER NOT NULL,
             reported INTEGER NOT NULL,
             responses INTEGER NOT NULL,
             input INTEGER NOT NULL,
             cached INTEGER NOT NULL,
             written INTEGER NOT NULL,
             written_long INTEGER NOT NULL,
             output INTEGER NOT NULL,
             cost INTEGER NOT NULL,
             PRIMARY KEY(slot, conversation, account, directory, model, speed, context,
                         helper, reported)
         ) STRICT, WITHOUT ROWID;
         -- The largest output seen of every response counted.
         CREATE TABLE responses(id INTEGER PRIMARY KEY, output INTEGER NOT NULL) STRICT;
         CREATE TABLE reported(
             conversation INTEGER NOT NULL REFERENCES conversations(id),
             until_ms INTEGER NOT NULL,
             from_ms INTEGER NOT NULL,
             account INTEGER NOT NULL REFERENCES accounts(id),
             microusd INTEGER NOT NULL,
             PRIMARY KEY(conversation, until_ms)
         ) STRICT, WITHOUT ROWID;
         CREATE INDEX reported_by_time ON reported(until_ms);
         CREATE TABLE live(
             conversation INTEGER PRIMARY KEY REFERENCES conversations(id),
             cost INTEGER,
             input INTEGER NOT NULL,
             output INTEGER NOT NULL,
             at_ms INTEGER NOT NULL
         ) STRICT;
         CREATE TABLE transcripts(
             path BLOB PRIMARY KEY,
             place BLOB NOT NULL,
             helps INTEGER REFERENCES conversations(id)
         ) STRICT, WITHOUT ROWID;
         CREATE TABLE progress(
             id INTEGER PRIMARY KEY CHECK(id = 0),
             since_ms INTEGER,
             left INTEGER NOT NULL,
             at_ms INTEGER
         ) STRICT;",
    )?;
    tx.pragma_update(None, "user_version", SCHEMA)
}

/// What a response adds to what was counted.
struct New {
    /// Whether it is counted for the first time.
    first: bool,
    tokens: Response,
}

/// Records `used` as counted, and answers what it adds: all of it the first
/// time, what its output grew by when a later record corrects it, and `None`
/// for a copy.
fn unseen(tx: &Transaction<'_>, used: &Used) -> rusqlite::Result<Option<New>> {
    // SQLite's integers are signed; the bits are what matters.
    let id = used.id.cast_signed();
    let output = used.tokens.output;
    let before = tx
        .prepare_cached("SELECT output FROM responses WHERE id = ?1")?
        .query_row([id], |row| row.get(0))
        .optional()?
        .map(unsigned);
    let new = match before {
        None => New {
            first: true,
            tokens: used.tokens,
        },
        Some(before) if output > before => New {
            first: false,
            tokens: Response {
                output: output - before,
                ..Response::default()
            },
        },
        Some(_) => return Ok(None),
    };
    tx.prepare_cached(
        "INSERT INTO responses(id, output) VALUES(?1, ?2)
         ON CONFLICT(id) DO UPDATE SET output = excluded.output",
    )?
    .execute(params![id, signed(output)])?;
    Ok(Some(new))
}

/// Whether a turn whose cost was reported covers `at_ms`.
fn within_reported(tx: &Transaction<'_>, conversation: i64, at_ms: i64) -> rusqlite::Result<bool> {
    tx.prepare_cached(
        "SELECT from_ms < ?2 FROM reported WHERE conversation = ?1 AND until_ms >= ?2
         ORDER BY until_ms LIMIT 1",
    )?
    .query_row([conversation, at_ms], |row| row.get(0))
    .optional()
    .map(|covered| covered.unwrap_or(false))
}

fn host(tx: &Transaction<'_>, conversation: i64) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE conversations SET hosted = 1 WHERE id = ?1 AND hosted = 0")?
        .execute([conversation])
        .map(drop)
}

/// Marks a conversation that has figures.
fn found(tx: &Transaction<'_>, conversation: i64) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE conversations SET counted = 1 WHERE id = ?1 AND counted = 0")?
        .execute([conversation])
        .map(drop)
}

fn add(tx: &Transaction<'_>, row: &Row) -> rusqlite::Result<()> {
    let tokens = &row.tokens;
    tx.prepare_cached(
        "INSERT INTO usage VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                                  ?15, ?16)
         ON CONFLICT DO UPDATE SET
             responses = responses + excluded.responses,
             input = input + excluded.input,
             cached = cached + excluded.cached,
             written = written + excluded.written,
             written_long = written_long + excluded.written_long,
             output = output + excluded.output,
             cost = cost + excluded.cost",
    )?
    .execute(params![
        row.slot_ms / SLOT_MS,
        row.conversation,
        row.account,
        row.directory,
        row.model,
        row.speed.stored(),
        row.context.stored(),
        row.helper,
        row.reported,
        signed(row.responses),
        signed(tokens.input),
        signed(tokens.cached),
        signed(tokens.written),
        signed(tokens.written_long),
        signed(tokens.output),
        signed(row.cost),
    ])
    .map(drop)
}

fn recorded(tx: &Transaction<'_>, from_ms: i64, until_ms: i64) -> rusqlite::Result<Recorded> {
    let between = [
        from_ms.div_euclid(SLOT_MS),
        // The slot `until_ms` is in is part of it, unless it only begins then.
        (until_ms - 1).div_euclid(SLOT_MS),
    ];
    let rows = tx
        .prepare("SELECT * FROM usage WHERE slot BETWEEN ?1 AND ?2")?
        .query_map(between, |row| {
            Ok(Row {
                slot_ms: row.get::<_, i64>(0)? * SLOT_MS,
                conversation: row.get(1)?,
                account: row.get(2)?,
                directory: row.get(3)?,
                model: row.get(4)?,
                speed: Speed::from_stored(row.get(5)?),
                context: Context::from_stored(row.get(6)?),
                helper: row.get(7)?,
                reported: row.get(8)?,
                responses: unsigned(row.get(9)?),
                tokens: Response {
                    input: unsigned(row.get(10)?),
                    cached: unsigned(row.get(11)?),
                    written: unsigned(row.get(12)?),
                    written_long: unsigned(row.get(13)?),
                    output: unsigned(row.get(14)?),
                },
                cost: unsigned(row.get(15)?),
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let reported = tx
        .prepare(
            "SELECT conversation, account, until_ms, microusd FROM reported
             WHERE until_ms >= ?1 AND until_ms < ?2",
        )?
        .query_map([from_ms, until_ms], |row| {
            Ok(Reported {
                conversation: row.get(0)?,
                account: row.get(1)?,
                until_ms: row.get(2)?,
                microusd: unsigned(row.get(3)?),
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let ended = tx
        .prepare("SELECT conversation, at_ms FROM live WHERE at_ms >= ?1 AND at_ms < ?2")?
        .query_map([from_ms, until_ms], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let conversations = tx
        .prepare("SELECT id, provider, session, hosted, counted, helpers FROM conversations")?
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get::<_, String>(1)?,
                Conversation {
                    provider: Provider::Claude,
                    session: row.get(2)?,
                    hosted: row.get(3)?,
                    counted: row.get(4)?,
                    helpers: unsigned(row.get(5)?),
                },
            ))
        })?
        .filter_map(|row| match row {
            Ok((id, name, conversation)) => Provider::ALL
                .into_iter()
                .find(|provider| provider.executable() == name)
                .map(|provider| {
                    Ok((
                        id,
                        Conversation {
                            provider,
                            ..conversation
                        },
                    ))
                }),
            Err(error) => Some(Err(error)),
        })
        .collect::<rusqlite::Result<_>>()?;
    Ok(Recorded {
        rows,
        reported,
        ended,
        conversations,
        accounts: named(tx, "SELECT id, key FROM accounts", |row| row.get(1))?,
        directories: named(tx, "SELECT id, path FROM directories", |row| path(row, 1))?,
        models: named(tx, "SELECT id, name FROM models", |row| row.get(1))?,
        progress: progress(tx)?,
    })
}

fn progress(db: &Connection) -> rusqlite::Result<Progress> {
    db.query_row("SELECT since_ms, left, at_ms FROM progress", [], |row| {
        Ok(Progress {
            since_ms: row.get(0)?,
            left: unsigned(row.get(1)?),
            at_ms: row.get(2)?,
        })
    })
    .optional()
    .map(Option::unwrap_or_default)
}

fn named<T>(
    tx: &Transaction<'_>,
    query: &str,
    name: impl Fn(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<HashMap<i64, T>> {
    tx.prepare(query)?
        .query_map([], |row| Ok((row.get(0)?, name(row)?)))?
        .collect()
}

/// The numbers of names already looked up in this transaction.
#[derive(Default)]
struct Names {
    conversations: HashMap<String, i64>,
    directories: HashMap<PathBuf, i64>,
    models: HashMap<String, i64>,
}

impl Names {
    fn conversation(
        &mut self,
        tx: &Transaction<'_>,
        provider: Provider,
        session: &str,
    ) -> rusqlite::Result<i64> {
        if let Some(id) = self.conversations.get(session) {
            return Ok(*id);
        }
        let id = tx
            .prepare_cached(
                "INSERT INTO conversations(provider, session) VALUES(?1, ?2)
                 ON CONFLICT(provider, session) DO UPDATE SET session = excluded.session
                 RETURNING id",
            )?
            .query_row(params![provider.executable(), session], |row| row.get(0))?;
        self.conversations.insert(session.to_owned(), id);
        Ok(id)
    }

    fn account(&self, tx: &Transaction<'_>, key: &str) -> rusqlite::Result<i64> {
        tx.query_row(
            "INSERT INTO accounts(key) VALUES(?1)
             ON CONFLICT(key) DO UPDATE SET key = excluded.key RETURNING id",
            [key],
            |row| row.get(0),
        )
    }

    fn directory(&mut self, tx: &Transaction<'_>, path: &Path) -> rusqlite::Result<i64> {
        if let Some(id) = self.directories.get(path) {
            return Ok(*id);
        }
        let id = tx.query_row(
            "INSERT INTO directories(path) VALUES(?1)
             ON CONFLICT(path) DO UPDATE SET path = excluded.path RETURNING id",
            [bytes(path)],
            |row| row.get(0),
        )?;
        self.directories.insert(path.to_owned(), id);
        Ok(id)
    }

    fn model(&mut self, tx: &Transaction<'_>, name: &str) -> rusqlite::Result<i64> {
        if let Some(id) = self.models.get(name) {
            return Ok(*id);
        }
        let id = tx.query_row(
            "INSERT INTO models(name) VALUES(?1)
             ON CONFLICT(name) DO UPDATE SET name = excluded.name RETURNING id",
            [name],
            |row| row.get(0),
        )?;
        self.models.insert(name.to_owned(), id);
        Ok(id)
    }
}

fn slot(at_ms: i64) -> i64 {
    at_ms.div_euclid(SLOT_MS) * SLOT_MS
}

fn bytes(path: &Path) -> &[u8] {
    path.as_os_str().as_bytes()
}

fn path(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<PathBuf> {
    Ok(PathBuf::from(OsStr::from_bytes(
        &row.get::<_, Vec<u8>>(index)?,
    )))
}

fn signed(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn unsigned(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

fn failed(error: impl std::fmt::Display) -> String {
    format!("Usage records: {error}")
}

#[cfg(test)]
mod tests;
