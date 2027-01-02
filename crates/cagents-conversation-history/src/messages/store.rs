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
use crate::scan::{Place, Scan, Stretch};
use crate::search::Query;
use crate::wire::{Heard, Passage};
use regex::{Regex, RegexSet};
use rusqlite::{
    Connection, ErrorCode, OpenFlags, OptionalExtension as _, TransactionBehavior, params,
};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::unix::{ffi::OsStrExt as _, fs::MetadataExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Raised when a row or what is read from the transcripts changes meaning; a
/// file of any other version is made again.
const SCHEMA: i32 = 3;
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
/// How long one use of the file waits for another.
const BUSY: Duration = Duration::from_secs(5);
/// Messages looked through between two looks at the clock.
const TICK: usize = 64;
/// How long after the index of words was last written anew it is again, in
/// times what that took, while there are transcripts left to read.
const REWRITE_PACE: u32 = 20;

/// Why the store can't be used.
#[derive(Debug)]
pub(super) enum Trouble {
    /// The file is damaged, which only making it again mends.
    Damaged(String),
    Other(String),
}

impl std::fmt::Display for Trouble {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Damaged(why) | Self::Other(why)) = self;
        formatter.write_str(why)
    }
}

impl From<rusqlite::Error> for Trouble {
    fn from(error: rusqlite::Error) -> Self {
        match error.sqlite_error_code() {
            Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => {
                Self::Damaged(error.to_string())
            }
            Some(_) => Self::Other(error.to_string()),
            None => match error {
                // A row that doesn't hold what is only ever written to one.
                rusqlite::Error::FromSqlConversionFailure(..)
                | rusqlite::Error::InvalidColumnType(..)
                | rusqlite::Error::IntegralValueOutOfRange(..)
                | rusqlite::Error::Utf8Error(..) => Self::Damaged(error.to_string()),
                _ => Self::Other(error.to_string()),
            },
        }
    }
}

impl From<std::io::Error> for Trouble {
    fn from(error: std::io::Error) -> Self {
        Self::Other(error.to_string())
    }
}

impl From<postcard::Error> for Trouble {
    fn from(error: postcard::Error) -> Self {
        Self::Other(error.to_string())
    }
}

impl From<regex::Error> for Trouble {
    fn from(error: regex::Error) -> Self {
        Self::Other(error.to_string())
    }
}

/// A transcript as it was last read.
pub(super) struct Known {
    /// The version read to its end, or `None` for one that was not yet.
    pub stamp: Option<Vec<u8>>,
    /// The file system it was on, and which file there it was.
    pub device: u64,
    pub inode: u64,
}

impl Known {
    /// Whether the transcript at `path` was deleted, rather than being out of
    /// reach: where it was is then still on its own file system, by the number
    /// that has now, which `devices` gives where it changed. The folder that
    /// an unmounted disk leaves is on another.
    pub(super) fn deleted(&self, path: &Path, devices: &HashMap<u64, u64>) -> bool {
        let gone = |path: &Path| {
            std::fs::symlink_metadata(path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        };
        let device = match devices.get(&self.device) {
            Some(now) => *now,
            // Another file system has that number now.
            None if devices.values().any(|now| *now == self.device) => return false,
            None => self.device,
        };
        gone(path)
            && path
                .ancestors()
                .skip(1)
                .find(|folder| !gone(folder))
                .and_then(|folder| std::fs::symlink_metadata(folder).ok())
                .is_some_and(|folder| folder.dev() == device)
    }
}

pub(super) struct Store {
    db: Connection,
    /// Whether deleted text may still have to be overwritten in the file.
    unwiped: bool,
    /// Whether FTS5 delete tombstones still need a full optimize pass before
    /// the batch finishes or the store closes.
    fts_unmerged: bool,
    /// When the index was last optimized for [`Self::wipe_read`], and how
    /// long that took.
    optimized: Option<(Instant, Duration)>,
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = self.wipe_rest();
    }
}

impl Store {
    /// Opens the file at `path`, creating it for this user alone. One of
    /// another version, or one that is damaged, is made again.
    pub(super) fn open(path: &Path) -> Result<Self, Trouble> {
        match open(path) {
            Ok(Some(store)) => return Ok(store),
            Ok(None) | Err(Trouble::Damaged(_)) => discard(path)?,
            Err(error) => return Err(error),
        }
        open(path)?.ok_or_else(|| Trouble::Other("the file can't be made again".into()))
    }

    /// Every transcript something was read of.
    pub(super) fn known(&self) -> Result<HashMap<PathBuf, Known>, Trouble> {
        let mut statement = self
            .db
            .prepare("SELECT path, stamp, device, inode FROM transcripts")?;
        let rows = statement.query_map([], |row| {
            let path: Vec<u8> = row.get(0)?;
            let known = Known {
                stamp: row.get(1)?,
                device: row.get::<_, i64>(2)?.cast_unsigned(),
                inode: row.get::<_, i64>(3)?.cast_unsigned(),
            };
            Ok((PathBuf::from(OsStr::from_bytes(&path)), known))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Where reading the transcript at `path` stopped.
    pub(super) fn place(&self, path: &Path) -> Result<Option<Place>, Trouble> {
        let place: Option<(Vec<u8>, i64, i64)> = self
            .db
            .prepare_cached("SELECT place, inode, modified FROM transcripts WHERE path = ?1")?
            .query_row([bytes(path)], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .optional()?;
        // One that can't be read starts over, in place of what is kept.
        Ok(place.and_then(|(scan, inode, modified_ms)| {
            Some(Place {
                scan: Scan::from_saved(scan)?,
                inode: inode.cast_unsigned(),
                modified_ms,
            })
        }))
    }

    /// Keeps what the next stretch of a transcript says, and where it ends.
    pub(super) fn keep(&mut self, unread: &Unread, stretch: &Stretch) -> Result<(), Trouble> {
        let place = postcard::to_stdvec(&stretch.place)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let write = || -> rusqlite::Result<bool> {
            let transcript: i64 = tx
                .prepare_cached(
                    "INSERT INTO transcripts(
                         path, provider, conversation, modified, stamp, device, inode, place)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(path) DO UPDATE SET
                         provider = excluded.provider, conversation = excluded.conversation,
                         modified = excluded.modified, stamp = excluded.stamp,
                         device = excluded.device, inode = excluded.inode, place = excluded.place
                     RETURNING id",
                )?
                .query_row(
                    params![
                        bytes(&unread.path),
                        unread.provider.executable(),
                        stretch.place.conversation(),
                        crate::catalog::modified_ms(&stretch.file).unwrap_or_default(),
                        stretch.ended.then(|| crate::catalog::stamp(&stretch.file)),
                        stretch.file.dev().cast_signed(),
                        stretch.file.ino().cast_signed(),
                        place,
                    ],
                    |row| row.get(0),
                )?;
            let replaced = if stretch.anew {
                tx.prepare_cached(
                    "INSERT INTO messages_fts(messages_fts, rowid, text)
                     SELECT 'delete', id, text FROM messages WHERE transcript = ?1",
                )?
                .execute([transcript])?;
                let deleted = tx
                    .prepare_cached("DELETE FROM messages WHERE transcript = ?1")?
                    .execute([transcript])?
                    > 0;
                if deleted {
                    // Merge a bounded slice of FTS5 tombstones inside the
                    // transaction instead of rebuilding the whole index per
                    // rewritten transcript, and mark `application_id = 1` so
                    // even a crash before `wipe_rest` completes full erasure
                    // on next open.
                    tx.execute(
                        "INSERT INTO messages_fts(messages_fts, rank) VALUES('merge', 200)",
                        [],
                    )?;
                    tx.execute_batch("PRAGMA application_id=1;")?;
                }
                deleted
            } else {
                false
            };
            let mut add = tx.prepare_cached(
                "INSERT INTO messages(transcript, by_reader, text) VALUES(?1, ?2, ?3)",
            )?;
            let mut add_fts =
                tx.prepare_cached("INSERT INTO messages_fts(rowid, text) VALUES(?1, ?2)")?;
            for said in &stretch.said {
                add.execute(params![transcript, said.by_reader, said.text])?;
                let rowid = tx.last_insert_rowid();
                add_fts.execute(params![rowid, said.text])?;
            }
            Ok(replaced)
        };
        let replaced = write()?;
        tx.commit()?;
        self.unwiped |= replaced;
        self.fts_unmerged |= replaced;
        if stretch.ended {
            self.wipe_read()?;
        }
        Ok(())
    }

    /// Has what a transcript no longer says overwritten once it was read to
    /// its end, since reading the ones after it can take minutes.
    ///
    /// The messages themselves are overwritten each time, which costs as
    /// little as they are long. Their trigrams in the index only go with the whole
    /// index written anew, so after a first time that is spread out: many
    /// transcripts can be rewritten at once, as when they are copied to
    /// another disk.
    fn wipe_read(&mut self) -> Result<(), Trouble> {
        if self
            .optimized
            .is_some_and(|(at, took)| at.elapsed() < took * REWRITE_PACE)
        {
            return self.truncate_wal();
        }
        self.wipe_rest()
    }

    /// Forgets what was said in the transcripts at `paths`.
    pub(super) fn forget(&mut self, paths: &[PathBuf]) -> Result<(), Trouble> {
        if paths.is_empty() {
            return Ok(());
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut deleted_messages = false;
        for path in paths {
            tx.prepare_cached(
                "INSERT INTO messages_fts(messages_fts, rowid, text)
                 SELECT 'delete', id, text FROM messages
                 WHERE transcript = (SELECT id FROM transcripts WHERE path = ?1)",
            )?
            .execute([bytes(path)])?;
            deleted_messages |= tx
                .prepare_cached(
                    "DELETE FROM messages
                     WHERE transcript = (SELECT id FROM transcripts WHERE path = ?1)",
                )?
                .execute([bytes(path)])?
                > 0;
            tx.prepare_cached("DELETE FROM transcripts WHERE path = ?1")?
                .execute([bytes(path)])?;
        }
        if deleted_messages {
            // `forget` runs once per sweep, so optimize the full FTS5 index
            // directly in the transaction and clear any pending crash marker.
            tx.execute(
                "INSERT INTO messages_fts(messages_fts) VALUES('optimize')",
                [],
            )?;
            tx.execute_batch("PRAGMA application_id=0;")?;
        }
        tx.commit()?;
        self.unwiped = true;
        if deleted_messages {
            self.fts_unmerged = false;
        }
        self.wipe_rest()
    }

    /// Keeps the number that the file system of each transcript has now, by
    /// which [`Known::deleted`] goes.
    pub(super) fn renumber(&mut self, transcripts: &[(PathBuf, u64)]) -> Result<(), Trouble> {
        if transcripts.is_empty() {
            return Ok(());
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (path, device) in transcripts {
            tx.prepare_cached("UPDATE transcripts SET device = ?2 WHERE path = ?1")?
                .execute(params![bytes(path), device.cast_signed()])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Has what was deleted overwritten in the file now, rather than when it
    /// is next tidied. While a search reads the file, that is left for the
    /// next call.
    pub(super) fn wipe_rest(&mut self) -> Result<(), Trouble> {
        if self.fts_unmerged {
            let began = Instant::now();
            let tx = self
                .db
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "INSERT INTO messages_fts(messages_fts) VALUES('optimize')",
                [],
            )?;
            tx.execute_batch("PRAGMA application_id=0;")?;
            tx.commit()?;
            self.fts_unmerged = false;
            self.unwiped = true;
            self.optimized = Some((Instant::now(), began.elapsed()));
        }
        self.truncate_wal()
    }

    fn truncate_wal(&mut self) -> Result<(), Trouble> {
        if self.unwiped {
            self.unwiped = self
                .db
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
        }
        Ok(())
    }

    /// Closes the SQLite handle without running [`Self::wipe_rest`], leaving
    /// the on-disk database and WAL in the state an abrupt crash would leave.
    #[cfg(test)]
    pub(super) fn simulate_crash(mut self) {
        self.fts_unmerged = false;
        self.unwiped = false;
    }
}

/// Opens the file at `path` to write, or answers `None` when it has to be
/// made again.
fn open(path: &Path) -> Result<Option<Store>, Trouble> {
    crate::secure_file::prepare_private_sqlite_file(path)?;
    let mut db = Connection::open(path)?;
    db.busy_timeout(BUSY)?;
    // A power cut can only lose the last steps together with the places
    // they reached. What is deleted is wiped, since people delete
    // conversations to be rid of them.
    db.execute_batch(
        "PRAGMA page_size=16384; PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
         PRAGMA secure_delete=ON; PRAGMA temp_store=MEMORY; PRAGMA cache_size=-16000;",
    )?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    match version(&tx)? {
        0 => tx.execute_batch(&format!(
            "CREATE TABLE transcripts(
                 id INTEGER PRIMARY KEY, path BLOB NOT NULL UNIQUE, provider TEXT NOT NULL,
                 conversation TEXT, modified INTEGER NOT NULL, stamp BLOB,
                 device INTEGER NOT NULL, inode INTEGER NOT NULL, place BLOB NOT NULL
             );
             CREATE TABLE messages(
                 id INTEGER PRIMARY KEY, transcript INTEGER NOT NULL,
                 by_reader INTEGER NOT NULL, text TEXT NOT NULL
             );
             CREATE INDEX messages_transcript ON messages(transcript);
             CREATE VIRTUAL TABLE messages_fts USING fts5(
                 text, content='messages', content_rowid='id', tokenize='trigram'
             );
             PRAGMA user_version={SCHEMA};"
        ))?,
        SCHEMA => {}
        _ => return Ok(None),
    }
    let fts_unmerged: bool =
        tx.query_row("PRAGMA application_id", [], |row| row.get::<_, i32>(0))? != 0;
    tx.commit()?;
    Ok(Some(Store {
        db,
        unwiped: true,
        fts_unmerged,
        optimized: None,
    }))
}

/// Removes the file at `path`, and what SQLite keeps beside it.
pub(super) fn discard(path: &Path) -> Result<(), Trouble> {
    for suffix in ["", "-wal", "-shm"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        match std::fs::remove_file(name) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
    }
    Ok(())
}

fn version(db: &Connection) -> rusqlite::Result<i32> {
    db.query_row("PRAGMA user_version", [], |row| row.get(0))
}

/// Opens the file for reading only, or `None` before anything was kept.
fn open_to_read(path: &Path) -> Result<Option<Connection>, Trouble> {
    if !path.try_exists()? {
        return Ok(None);
    }
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(BUSY)?;
    db.execute_batch("PRAGMA temp_store=MEMORY; PRAGMA cache_size=-16000;")?;
    Ok((version(&db)? == SCHEMA).then_some(db))
}

/// A query as it is looked for in messages, whatever their case.
struct Terms<'a> {
    text: &'a [String],
    /// Any of the words, which most messages have none of.
    any: Regex,
    /// Which of them, in one pass.
    which: RegexSet,
    words: Vec<Regex>,
    whole: Regex,
}

impl<'a> Terms<'a> {
    /// `None` for a query of no words.
    fn new(query: &'a Query) -> Result<Option<Self>, Trouble> {
        let text = query.words();
        if text.is_empty() {
            return Ok(None);
        }
        let escaped: Vec<_> = text.iter().map(|word| regex::escape(word)).collect();
        let pattern = |pattern: &str| format!("(?i:{pattern})");
        let words: Vec<_> = escaped
            .iter()
            .take(MAX_WORDS)
            .map(|word| pattern(word))
            .collect();
        Ok(Some(Self {
            text,
            any: Regex::new(&words.join("|"))?,
            which: RegexSet::new(&words)?,
            words: words
                .iter()
                .map(|word| Regex::new(word))
                .collect::<Result<_, _>>()?,
            whole: Regex::new(&pattern(&escaped.join(r"\s+")))?,
        }))
    }

    /// Which of the words `text` has, and whether it has them as typed.
    fn within(&self, text: &str) -> Option<(u64, bool)> {
        if !self.any.is_match(text) {
            return None;
        }
        if self.text.len() == 1 {
            return Some((1, true));
        }
        let which = self.which.matches(text);
        let words = which.iter().fold(0, |words, index| words | (1 << index));
        Some((words, which.matched_all() && self.whole.is_match(text)))
    }

    /// What `text` says around the word at `index`, or around the query as
    /// typed for `None`.
    fn passage(&self, text: &str, index: Option<usize>) -> Option<String> {
        let (found, words) = match index {
            Some(index) => (&self.words[index], self.text[index].clone()),
            None => (&self.whole, self.text.join(" ")),
        };
        let starts_word = |at: usize| {
            text[..at]
                .chars()
                .next_back()
                .is_none_or(|before| !before.is_alphanumeric())
        };
        let at = found
            .find_iter(text)
            .find(|found| starts_word(found.start()))
            .or_else(|| found.find(text))?;
        // A message can be as long as a book.
        let start = text.floor_char_boundary(at.start().saturating_sub(AROUND));
        let end = text.floor_char_boundary((at.end() + AROUND).min(text.len()));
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

    /// The most of the words that one message has.
    fn together(&self) -> u32 {
        self.best.iter().map(|best| best.1).max().unwrap_or(0)
    }
}

/// Builds an FTS5 trigram `MATCH` expression that is an exact superset of
/// `Terms::any` when every search word is ASCII and at least 3 bytes long.
/// Shorter words (below SQLite's 3-char trigram width) or non-ASCII words
/// (where Rust's `(?i:...)` folds Unicode case beyond SQLite's ASCII trigram
/// folding) return `None` and fall back to the parallel full-table scan.
fn fts_trigram_query(words: &[String]) -> Option<String> {
    if words.is_empty()
        || words.len() > MAX_WORDS
        || words
            .iter()
            .any(|word| word.len() < 3 || !word.is_ascii() || word.bytes().any(|byte| byte == 0))
    {
        return None;
    }
    let mut query = String::new();
    for (index, word) in words.iter().enumerate() {
        if index > 0 {
            query.push_str(" OR ");
        }
        query.push('"');
        for byte in word.bytes() {
            if byte == b'"' {
                query.push_str("\"\"");
            } else {
                query.push(byte as char);
            }
        }
        query.push('"');
    }
    Some(query)
}

/// The conversations with a message that has any word of `query`, the closest
/// first and the latest first among those alike, and whether every message was
/// looked through before `deadline`.
pub(super) fn search(
    path: &Path,
    query: &Query,
    deadline: Instant,
) -> Result<(Vec<Heard>, bool), Trouble> {
    search_inner(path, query, deadline, true)
}

#[cfg(test)]
pub(super) fn search_full_scan(
    path: &Path,
    query: &Query,
    deadline: Instant,
) -> Result<(Vec<Heard>, bool), Trouble> {
    search_inner(path, query, deadline, false)
}

fn search_inner(
    path: &Path,
    query: &Query,
    deadline: Instant,
    use_fts: bool,
) -> Result<(Vec<Heard>, bool), Trouble> {
    let Some(terms) = Terms::new(query)? else {
        return Ok((Vec::new(), true));
    };
    let Some(db) = open_to_read(path)? else {
        return Ok((Vec::new(), true));
    };
    let (found, whole) = if use_fts && let Some(fts_query) = fts_trigram_query(terms.text) {
        search_trigram(&db, &terms, &fts_query, deadline)?
    } else {
        let span = db.query_row(
            "SELECT (SELECT min(id) FROM messages), (SELECT max(id) FROM messages)",
            [],
            |row| Ok(row.get::<_, Option<i64>>(0)?.zip(row.get(1)?)),
        )?;
        let Some((first, last)) = span else {
            return Ok((Vec::new(), true));
        };
        look_through(path, &terms, (first, last), deadline)?
    };

    if found.is_empty() {
        return Ok((Vec::new(), whole));
    }

    let mut conversations: HashMap<(String, String), (Match, i64)> = HashMap::new();
    let transcript_ids: Vec<i64> = found.keys().copied().collect();
    for chunk in transcript_ids.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT id, provider, conversation, modified FROM transcripts
             WHERE conversation IS NOT NULL AND id IN ({placeholders})"
        );
        let mut statement = db.prepare(&sql)?;
        let mut rows = statement.query(rusqlite::params_from_iter(chunk.iter()))?;
        while let Some(row) = rows.next()? {
            let Some(found) = found.get(&row.get::<_, i64>(0)?) else {
                continue;
            };
            let conversation = (row.get(1)?, row.get(2)?);
            // An account's copy of a conversation is the same one.
            let (merged, modified) = conversations.entry(conversation).or_default();
            merged.merge(found);
            *modified = (*modified).max(row.get(3)?);
        }
    }
    let mut ranked: Vec<_> = conversations.into_iter().collect();
    let all = terms.words.len() as u32;
    ranked.sort_by_cached_key(|((_, conversation), (found, modified))| {
        Reverse((
            found.whole(),
            found.together() == all,
            found.words().count_ones(),
            *modified,
            conversation.clone(),
        ))
    });
    let resolved: Vec<_> = ranked
        .into_iter()
        .take(MAX_HEARD)
        .filter_map(|((provider, conversation), (found, _))| {
            let provider = Provider::ALL
                .into_iter()
                .find(|known| known.executable() == provider)?;
            Some((provider, conversation, found))
        })
        .collect();

    // Batch-load the message rows needed for the top MAX_TOLD conversations
    // instead of issuing up to MAX_TOLD * MAX_PASSAGES point queries.
    let mut needed_ids = Vec::new();
    if Instant::now() < deadline {
        let mut seen_ids = std::collections::HashSet::new();
        for (_, _, found) in resolved.iter().take(MAX_TOLD) {
            if let Some(best) = found.best.iter().filter(|best| best.0).max() {
                if seen_ids.insert(best.2) {
                    needed_ids.push(best.2);
                }
            } else {
                for best in &found.best {
                    if best.1 > 0 && seen_ids.insert(best.2) {
                        needed_ids.push(best.2);
                    }
                }
            }
        }
    }
    let mut loaded_messages: HashMap<i64, (bool, String)> =
        HashMap::with_capacity(needed_ids.len());
    for chunk in needed_ids.chunks(500) {
        if Instant::now() >= deadline {
            break;
        }
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!("SELECT id, by_reader, text FROM messages WHERE id IN ({placeholders})");
        let mut statement = db.prepare(&sql)?;
        let mut rows = statement.query(rusqlite::params_from_iter(chunk.iter()))?;
        while let Some(row) = rows.next()? {
            loaded_messages.insert(row.get(0)?, (row.get(1)?, row.get(2)?));
        }
    }

    let mut heard = Vec::with_capacity(resolved.len());
    for (provider, conversation, found) in resolved {
        let passages = if heard.len() < MAX_TOLD && Instant::now() < deadline {
            passages_from(&loaded_messages, &terms, &found)
        } else {
            Vec::new()
        };
        heard.push(Heard {
            provider,
            conversation,
            words: found.words(),
            whole: found.whole(),
            together: found.together() == all,
            passages,
        });
    }
    Ok((heard, whole))
}

/// What the best messages of a conversation say of the query as typed, or
/// else of its words, without repeating one that another's line has.
fn passages_from(
    messages: &HashMap<i64, (bool, String)>,
    terms: &Terms<'_>,
    found: &Match,
) -> Vec<Passage> {
    let line = |id: i64, index: Option<usize>| -> Option<Passage> {
        // It may have been forgotten since it was found.
        let (by_reader, text) = messages.get(&id)?;
        let text = terms.passage(text, index)?;
        Some(Passage {
            by_reader: *by_reader,
            text,
        })
    };
    if let Some(best) = found.best.iter().filter(|best| best.0).max() {
        return line(best.2, None).into_iter().collect();
    }
    let mut passages: Vec<Passage> = Vec::new();
    for (index, best) in found.best.iter().enumerate() {
        if passages.len() == MAX_PASSAGES {
            break;
        }
        let told = |passage: &Passage| terms.words[index].is_match(&passage.text);
        if best.1 > 0 && !passages.iter().any(told) {
            passages.extend(line(best.2, Some(index)));
        }
    }
    passages
}

/// What each transcript has of a query, and whether all there is to look
/// through was.
type Looked = Result<(HashMap<i64, Match>, bool), Trouble>;

/// What each transcript's messages from `first` to `last` have of `terms`,
/// looked through side by side when there are many, and whether that was all
/// of them.
fn look_through(
    path: &Path,
    terms: &Terms<'_>,
    (first, last): (i64, i64),
    deadline: Instant,
) -> Looked {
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
                scope.spawn(move || -> Looked {
                    match open_to_read(path)? {
                        Some(db) => look(&db, terms, (from, from + share), deadline),
                        None => Ok((HashMap::new(), true)),
                    }
                })
            })
            .collect();
        let mut found: HashMap<i64, Match> = HashMap::new();
        let mut whole = true;
        for looked in looking {
            let (looked, all) = looked
                .join()
                .map_err(|_| Trouble::Other("a search of them stopped".into()))??;
            whole &= all;
            for (transcript, new) in looked {
                found.entry(transcript).or_default().merge(&new);
            }
        }
        Ok((found, whole))
    })
}

/// Looks through only the messages whose FTS5 trigram index matches at least
/// one search word, then runs the exact `Terms::within` matcher on each
/// candidate row.
fn search_trigram(
    db: &Connection,
    terms: &Terms<'_>,
    fts_query: &str,
    deadline: Instant,
) -> Looked {
    if Instant::now() >= deadline {
        return Ok((HashMap::new(), false));
    }
    let mut found: HashMap<i64, Match> = HashMap::new();
    let mut statement = db.prepare(
        "SELECT m.id, m.transcript, m.text
         FROM messages_fts
         JOIN messages m ON m.id = messages_fts.rowid
         WHERE messages_fts MATCH ?1",
    )?;
    let mut rows = statement.query([fts_query])?;
    let mut looked = 0_usize;
    while let Some(row) = rows.next()? {
        if looked.is_multiple_of(TICK) && Instant::now() >= deadline {
            return Ok((found, false));
        }
        looked += 1;
        let text = row.get_ref(2)?.as_str().map_err(rusqlite::Error::from)?;
        if let Some((words, whole)) = terms.within(text) {
            let message = row.get(0)?;
            found
                .entry(row.get(1)?)
                .or_default()
                .add(words, whole, message);
        }
    }
    Ok((found, true))
}

fn look(
    db: &Connection,
    terms: &Terms<'_>,
    (from, until): (i64, i64),
    deadline: Instant,
) -> Looked {
    let mut found: HashMap<i64, Match> = HashMap::new();
    let mut statement =
        db.prepare("SELECT id, transcript, text FROM messages WHERE id >= ?1 AND id < ?2")?;
    let mut rows = statement.query([from, until])?;
    let mut looked = 0_usize;
    while let Some(row) = rows.next()? {
        if looked.is_multiple_of(TICK) && Instant::now() >= deadline {
            return Ok((found, false));
        }
        looked += 1;
        let text = row.get_ref(2)?.as_str().map_err(rusqlite::Error::from)?;
        if let Some((words, whole)) = terms.within(text) {
            let message = row.get(0)?;
            found
                .entry(row.get(1)?)
                .or_default()
                .add(words, whole, message);
        }
    }
    Ok((found, true))
}

fn bytes(path: &Path) -> &[u8] {
    path.as_os_str().as_bytes()
}
