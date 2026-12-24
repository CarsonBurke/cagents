//! What was said in every conversation on this computer, in one SQLite file.
//!
//! It holds the text of the messages and nothing else a transcript records,
//! which is about a hundredth of it. It is a cache: every row can be read
//! again from the transcripts, and goes when its transcript does.
//!
//! The place in each transcript is saved in the same transaction as what was
//! said up to it, so a restart reads no message twice and leaves none out.
use super::Unread;
use crate::agent::Provider;
use crate::scan::{Scan, Stretch};
use crate::search::Query;
use crate::wire::{Heard, Passage};
use regex::Regex;
use rusqlite::{
    Connection, ErrorCode, OpenFlags, OptionalExtension as _, TransactionBehavior, params,
};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

/// Raised when a row or what is read from the transcripts changes meaning; a
/// file of any other version is made again.
const SCHEMA: i32 = 1;
/// Messages worth another thread to search.
const SHARE: i64 = 4_096;
/// The words of a query that are looked for, each a bit of
/// [`Heard::words`].
const MAX_WORDS: usize = 64;
/// Conversations a search answers with at most, and how many of the best with
/// what was said in them.
const MAX_HEARD: usize = 16_384;
const MAX_TOLD: usize = 1_000;
/// Lines told of one conversation at most.
const MAX_PASSAGES: usize = 4;
/// Bytes of a message around a match that its passage is cut from.
const AROUND: usize = 2_048;

pub(super) struct Store(Connection);

impl Store {
    /// Opens the file at `path`, creating it for this user alone. One of
    /// another version, or one that is damaged, is made again.
    pub(super) fn open(path: &Path) -> Result<Self, String> {
        match open(path)? {
            Some(store) => Ok(store),
            None => {
                discard(path)?;
                open(path)?.ok_or_else(|| failed("the file can't be made again"))
            }
        }
    }

    /// The version of every transcript when it was last read to its end, or
    /// `None` for one that was not yet.
    pub(super) fn stamps(&self) -> Result<HashMap<PathBuf, Option<Vec<u8>>>, String> {
        let mut statement = self
            .0
            .prepare("SELECT path, stamp FROM transcripts")
            .map_err(failed)?;
        let rows = statement
            .query_map([], |row| {
                let path: Vec<u8> = row.get(0)?;
                Ok((PathBuf::from(OsStr::from_bytes(&path)), row.get(1)?))
            })
            .map_err(failed)?;
        rows.collect::<Result<_, _>>().map_err(failed)
    }

    /// Where reading the transcript at `path` stopped.
    pub(super) fn place(&self, path: &Path) -> Result<Option<Scan>, String> {
        let place: Option<Vec<u8>> = self
            .0
            .prepare_cached("SELECT place FROM transcripts WHERE path = ?1")
            .and_then(|mut statement| {
                statement
                    .query_row([bytes(path)], |row| row.get(0))
                    .optional()
            })
            .map_err(failed)?;
        // One that can't be read starts over, in place of what is kept.
        Ok(place.and_then(|place| postcard::from_bytes(&place).ok()))
    }

    /// Keeps what the next stretch of a transcript says, and where it ends.
    pub(super) fn keep(&mut self, unread: &Unread, stretch: &Stretch) -> Result<(), String> {
        let place = postcard::to_stdvec(&stretch.place).map_err(failed)?;
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failed)?;
        let write = || -> rusqlite::Result<()> {
            let transcript: i64 = tx
                .prepare_cached(
                    "INSERT INTO transcripts(path, provider, conversation, modified, stamp, place)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(path) DO UPDATE SET
                         provider = excluded.provider, conversation = excluded.conversation,
                         modified = excluded.modified, stamp = excluded.stamp,
                         place = excluded.place
                     RETURNING id",
                )?
                .query_row(
                    params![
                        bytes(&unread.path),
                        unread.provider.executable(),
                        stretch.place.conversation(),
                        unread.modified_ms,
                        stretch.ended.then_some(&unread.stamp),
                        place,
                    ],
                    |row| row.get(0),
                )?;
            if stretch.anew {
                tx.prepare_cached("DELETE FROM messages WHERE transcript = ?1")?
                    .execute([transcript])?;
            }
            let mut add = tx.prepare_cached(
                "INSERT INTO messages(transcript, by_reader, text) VALUES(?1, ?2, ?3)",
            )?;
            for said in &stretch.said {
                add.execute(params![transcript, said.by_reader, said.text])?;
            }
            Ok(())
        };
        write().map_err(failed)?;
        tx.commit().map_err(failed)
    }

    /// Forgets what was said in the transcripts at `paths`.
    pub(super) fn forget(&mut self, paths: &[PathBuf]) -> Result<(), String> {
        if paths.is_empty() {
            return Ok(());
        }
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failed)?;
        for path in paths {
            tx.prepare_cached(
                "DELETE FROM messages
                 WHERE transcript = (SELECT id FROM transcripts WHERE path = ?1)",
            )
            .and_then(|mut statement| statement.execute([bytes(path)]))
            .map_err(failed)?;
            tx.prepare_cached("DELETE FROM transcripts WHERE path = ?1")
                .and_then(|mut statement| statement.execute([bytes(path)]))
                .map_err(failed)?;
        }
        tx.commit().map_err(failed)
    }
}

/// Opens the file at `path` to write, or answers `None` when it has to be
/// made again.
fn open(path: &Path) -> Result<Option<Store>, String> {
    drop(crate::secure_file::open_private_append_file(path).map_err(failed)?);
    let ready = || -> rusqlite::Result<Option<Store>> {
        let mut db = Connection::open(path)?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        // A power cut can only lose the last steps together with the places
        // they reached. What is deleted is wiped, since people delete
        // conversations to be rid of them.
        db.execute_batch(
            "PRAGMA page_size=16384; PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
             PRAGMA secure_delete=ON;",
        )?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        match version(&tx)? {
            0 => tx.execute_batch(&format!(
                "CREATE TABLE transcripts(
                     id INTEGER PRIMARY KEY, path BLOB NOT NULL UNIQUE, provider TEXT NOT NULL,
                     conversation TEXT, modified INTEGER NOT NULL, stamp BLOB, place BLOB NOT NULL
                 );
                 CREATE TABLE messages(
                     id INTEGER PRIMARY KEY, transcript INTEGER NOT NULL,
                     by_reader INTEGER NOT NULL, text TEXT NOT NULL
                 );
                 CREATE INDEX messages_transcript ON messages(transcript);
                 PRAGMA user_version={SCHEMA};"
            ))?,
            SCHEMA => {}
            _ => return Ok(None),
        }
        tx.commit()?;
        Ok(Some(Store(db)))
    };
    ready().or_else(|error| {
        let damaged = matches!(
            error.sqlite_error_code(),
            Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
        );
        damaged.then_some(None).ok_or_else(|| failed(error))
    })
}

/// Removes the file at `path`, and what SQLite keeps beside it.
fn discard(path: &Path) -> Result<(), String> {
    for suffix in ["", "-wal", "-shm"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        match std::fs::remove_file(name) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(failed(error));
            }
            _ => {}
        }
    }
    Ok(())
}

fn version(db: &Connection) -> rusqlite::Result<i32> {
    db.query_row("PRAGMA user_version", [], |row| row.get(0))
}

/// Opens the file for reading only, or `None` before anything was kept.
fn open_to_read(path: &Path) -> Result<Option<Connection>, String> {
    if !path.try_exists().map_err(failed)? {
        return Ok(None);
    }
    let ready = || -> rusqlite::Result<Option<Connection>> {
        let db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        db.busy_timeout(std::time::Duration::from_secs(1))?;
        Ok((version(&db)? == SCHEMA).then_some(db))
    };
    ready().map_err(failed)
}

/// A query as it is looked for in messages, whatever their case.
struct Terms<'a> {
    text: &'a [String],
    /// Any of the words, which most messages have none of.
    any: Regex,
    words: Vec<Regex>,
    whole: Regex,
}

impl<'a> Terms<'a> {
    /// `None` for a query of no words.
    fn new(query: &'a Query) -> Result<Option<Self>, String> {
        let text = &query.words()[..query.words().len().min(MAX_WORDS)];
        if text.is_empty() {
            return Ok(None);
        }
        let escaped: Vec<_> = text.iter().map(|word| regex::escape(word)).collect();
        let regex = |pattern: &str| Regex::new(&format!("(?i:{pattern})")).map_err(failed);
        Ok(Some(Self {
            text,
            any: regex(&escaped.join("|"))?,
            words: escaped
                .iter()
                .map(|word| regex(word))
                .collect::<Result<_, _>>()?,
            whole: regex(&escaped.join(r"\s+"))?,
        }))
    }

    /// Which of the words `text` has, and whether it has them as typed.
    fn within(&self, text: &str) -> Option<(u64, bool)> {
        if !self.any.is_match(text) {
            return None;
        }
        if self.words.len() == 1 {
            return Some((1, true));
        }
        let words = self
            .words
            .iter()
            .enumerate()
            .filter(|(_, word)| word.is_match(text))
            .fold(0, |words, (index, _)| words | (1 << index));
        Some((words, self.whole.is_match(text)))
    }

    /// What `text` says around the word at `index`, or around the query as
    /// typed for `None`.
    fn passage(&self, text: &str, index: Option<usize>) -> Option<String> {
        let (found, words) = match index {
            Some(index) => (&self.words[index], self.text[index].clone()),
            None => (&self.whole, self.text.join(" ")),
        };
        let starts_word = |at: &usize| {
            text[..*at]
                .chars()
                .next_back()
                .is_none_or(|before| !before.is_alphanumeric())
        };
        let at = found
            .find_iter(text)
            .map(|found| found.start())
            .find(starts_word)
            .or_else(|| Some(found.find(text)?.start()))?;
        // A message can be as long as a book.
        let start = text.floor_char_boundary(at.saturating_sub(AROUND));
        let end = text.floor_char_boundary(at.saturating_add(AROUND).min(text.len()));
        crate::search::around(&text[start..end], &words, crate::search::LEAD)
    }
}

/// How well one message has the query, best last: whether as typed, how many
/// of its words, and which message, the later the better.
type Best = (bool, u32, i64);

#[derive(Default)]
struct Match {
    /// The best message for each of the query's words, if any has it.
    best: Vec<Best>,
}

impl Match {
    /// Adds the message `id`, which has `words`, and the query as typed when
    /// `whole`.
    fn add(&mut self, words: u64, whole: bool, id: i64) {
        let new = (whole, words.count_ones(), id);
        let last = u64::BITS - words.leading_zeros();
        self.best
            .resize(self.best.len().max(last as usize), Best::default());
        for (index, best) in self.best.iter_mut().enumerate() {
            if (words >> index) & 1 == 1 {
                *best = new.max(*best);
            }
        }
    }

    fn merge(&mut self, other: &Self) {
        let length = self.best.len().max(other.best.len());
        self.best.resize(length, Best::default());
        for (best, other) in self.best.iter_mut().zip(&other.best) {
            *best = (*other).max(*best);
        }
    }

    fn words(&self) -> u64 {
        self.best
            .iter()
            .enumerate()
            .filter(|(_, best)| best.1 > 0)
            .fold(0, |words, (index, _)| words | (1 << index))
    }

    fn whole(&self) -> bool {
        self.best.iter().any(|best| best.0)
    }
}

/// The conversations with a message that has any word of `query`, the closest
/// first and the latest first among those alike.
pub(super) fn search(path: &Path, query: &Query) -> Result<Vec<Heard>, String> {
    let Some(terms) = Terms::new(query)? else {
        return Ok(Vec::new());
    };
    let Some(db) = open_to_read(path)? else {
        return Ok(Vec::new());
    };
    let span = db
        .query_row(
            "SELECT (SELECT min(id) FROM messages), (SELECT max(id) FROM messages)",
            [],
            |row| Ok(row.get::<_, Option<i64>>(0)?.zip(row.get(1)?)),
        )
        .map_err(failed)?;
    let Some((first, last)) = span else {
        return Ok(Vec::new());
    };
    let found = look_through(path, &terms, first, last)?;

    let mut conversations: HashMap<(String, String), (Match, i64)> = HashMap::new();
    let mut statement = db
        .prepare(
            "SELECT id, provider, conversation, modified FROM transcripts
             WHERE conversation IS NOT NULL",
        )
        .map_err(failed)?;
    let mut rows = statement.query([]).map_err(failed)?;
    while let Some(row) = rows.next().map_err(failed)? {
        let Some(found) = found.get(&row.get::<_, i64>(0).map_err(failed)?) else {
            continue;
        };
        let conversation = (row.get(1).map_err(failed)?, row.get(2).map_err(failed)?);
        // An account's copy of a conversation is the same one.
        let (merged, modified) = conversations.entry(conversation).or_default();
        merged.merge(found);
        *modified = (*modified).max(row.get(3).map_err(failed)?);
    }
    let mut ranked: Vec<_> = conversations.into_iter().collect();
    ranked.sort_by_cached_key(|((_, conversation), (found, modified))| {
        Reverse((
            found.whole(),
            found.words().count_ones(),
            *modified,
            conversation.clone(),
        ))
    });
    let mut heard = Vec::with_capacity(ranked.len().min(MAX_HEARD));
    for ((provider, conversation), (found, _)) in ranked.into_iter().take(MAX_HEARD) {
        let Some(provider) = Provider::ALL
            .into_iter()
            .find(|known| known.executable() == provider)
        else {
            continue;
        };
        let passages = if heard.len() < MAX_TOLD {
            passages(&db, &terms, &found).map_err(failed)?
        } else {
            Vec::new()
        };
        heard.push(Heard {
            provider,
            conversation,
            words: found.words(),
            whole: found.whole(),
            passages,
        });
    }
    Ok(heard)
}

/// What the best messages of a conversation say of the query as typed, or
/// else of its words, without repeating one that another's line has.
fn passages(db: &Connection, terms: &Terms<'_>, found: &Match) -> rusqlite::Result<Vec<Passage>> {
    let mut message = db.prepare_cached("SELECT by_reader, text FROM messages WHERE id = ?1")?;
    let mut line = |id: i64, index: Option<usize>| -> rusqlite::Result<Option<Passage>> {
        // It may have been forgotten since it was found.
        let said: Option<(bool, String)> = message
            .query_row([id], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        Ok(said.and_then(|(by_reader, text)| {
            let text = terms.passage(&text, index)?;
            Some(Passage { by_reader, text })
        }))
    };
    if let Some(best) = found.best.iter().filter(|best| best.0).max() {
        return Ok(line(best.2, None)?.into_iter().collect());
    }
    let mut passages: Vec<Passage> = Vec::new();
    for (index, best) in found.best.iter().enumerate() {
        if passages.len() == MAX_PASSAGES {
            break;
        }
        let told = |passage: &Passage| terms.words[index].is_match(&passage.text);
        if best.1 > 0 && !passages.iter().any(told) {
            passages.extend(line(best.2, Some(index))?);
        }
    }
    Ok(passages)
}

/// What each transcript's messages from `first` to `last` have of `terms`,
/// looked through side by side when there are many.
fn look_through(
    path: &Path,
    terms: &Terms<'_>,
    first: i64,
    last: i64,
) -> Result<HashMap<i64, Match>, String> {
    let messages = last - first + 1;
    // Half the processors at most: agents are at work on the others.
    let threads = std::thread::available_parallelism()
        .map_or(1, |all| i64::try_from(all.get() / 2).unwrap_or(1))
        .clamp(1, 4)
        .min(messages / SHARE + 1);
    let share = messages / threads + 1;
    std::thread::scope(|scope| {
        let looking: Vec<_> = (0..threads)
            .map(|thread| {
                let from = first + thread * share;
                scope.spawn(move || -> Result<HashMap<i64, Match>, String> {
                    match open_to_read(path)? {
                        Some(db) => look(&db, terms, from, from + share).map_err(failed),
                        None => Ok(HashMap::new()),
                    }
                })
            })
            .collect();
        let mut found: HashMap<i64, Match> = HashMap::new();
        for looked in looking {
            let looked = looked
                .join()
                .map_err(|_| failed("a search of them stopped"))??;
            for (transcript, new) in looked {
                found.entry(transcript).or_default().merge(&new);
            }
        }
        Ok(found)
    })
}

fn look(
    db: &Connection,
    terms: &Terms<'_>,
    from: i64,
    until: i64,
) -> rusqlite::Result<HashMap<i64, Match>> {
    let mut found: HashMap<i64, Match> = HashMap::new();
    let mut statement =
        db.prepare("SELECT id, transcript, text FROM messages WHERE id >= ?1 AND id < ?2")?;
    let mut rows = statement.query([from, until])?;
    while let Some(row) = rows.next()? {
        if let Some((words, whole)) = terms.within(row.get_ref(2)?.as_str()?) {
            let message = row.get(0)?;
            found
                .entry(row.get(1)?)
                .or_default()
                .add(words, whole, message);
        }
    }
    Ok(found)
}

fn bytes(path: &Path) -> &[u8] {
    path.as_os_str().as_bytes()
}

fn failed(error: impl std::fmt::Display) -> String {
    format!("What was said in chats: {error}")
}
