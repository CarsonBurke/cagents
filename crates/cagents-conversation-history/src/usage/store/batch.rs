//! Steps of reading transcripts, held in memory to be saved together.
//!
//! A response is known by a hash, so each one counted changes a page of
//! `responses` of its own, and a changed page is written twice: to the log,
//! then to the file. The first count takes tens of thousands of steps, each
//! with too few responses to share a page. Saved together, in the order of
//! their keys, many change the same one, which is then written once.
use super::super::read::{Place, Used};
use super::{Row, bytes, signed, slot, unsigned};
use crate::agent::Provider;
use crate::chat::pricing::Response;
use rusqlite::{Connection, OptionalExtension as _, Transaction, params};
use std::borrow::Borrow;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::hash::Hash;
use std::path::{Path, PathBuf};

/// What was read since the last save. Whether a response is new, and whether
/// a reported cost covers it, is settled as it is read, so when it is saved
/// changes no count.
#[derive(Debug, Default)]
pub(super) struct Batch {
    /// The largest output seen of each response that adds to the counts.
    responses: HashMap<i64, u64>,
    /// What they add. The rows name conversations, accounts, directories and
    /// models by their numbers here.
    rows: HashMap<Key, Row>,
    conversations: Numbered<(Provider, String)>,
    /// What was found out about each of `conversations`.
    noted: Vec<Noted>,
    accounts: Numbered<String>,
    directories: Numbered<PathBuf>,
    models: Numbered<String>,
    transcripts: HashMap<PathBuf, Reached>,
}

/// The primary key of `usage`.
type Key = [i64; 9];

#[derive(Debug, Default)]
struct Noted {
    hosted: bool,
    /// How many more helpers it has.
    helpers: i64,
}

#[derive(Debug)]
struct Reached {
    place: Place,
    helps: Option<Helps>,
}

/// The conversation a transcript is a helper's of.
#[derive(Debug, Clone, Copy)]
enum Helps {
    /// By its ID in the file.
    Saved(i64),
    /// By its number in the batch.
    Read(i64),
}

/// What is known of a response before the step that read it is taken.
struct Known {
    /// Its output, if it was counted.
    output: Option<u64>,
    /// Whether its cost is known.
    reported: bool,
}

/// What a response adds to what was counted.
struct New {
    /// Whether it is counted for the first time.
    first: bool,
    tokens: Response,
}

impl Batch {
    /// How many responses wait to be saved.
    pub fn len(&self) -> usize {
        self.responses.len()
    }

    /// Whether nothing waits to be saved, not even a place.
    pub fn is_empty(&self) -> bool {
        self.transcripts.is_empty()
    }

    /// Takes what a step of reading the transcript at `path` found, and where
    /// it stopped. It takes all of it, or nothing when `db` can't be read.
    pub fn add(
        &mut self,
        db: &Connection,
        provider: Provider,
        account: &str,
        path: &Path,
        used: &[Used],
        place: &Place,
    ) -> rusqlite::Result<()> {
        let known = used
            .iter()
            .map(|used| self.known(db, provider, used))
            .collect::<rusqlite::Result<Vec<_>>>()?;
        // The conversation this is a helper of, once it used anything.
        let helped = match self.transcripts.get(path) {
            Some(reached) => reached.helps,
            None => db
                .prepare_cached("SELECT helps FROM transcripts WHERE path = ?1")?
                .query_row([bytes(path)], |row| row.get::<_, Option<i64>>(0))
                .optional()?
                .flatten()
                .map(Helps::Saved),
        };

        let account = self.accounts.number(account);
        let mut helps = None;
        for (used, known) in used.iter().zip(known) {
            // A copy says that they were found as well.
            let conversation = self.conversation(provider, &used.conversation);
            let id = used.id.cast_signed();
            // The same step can have read it already.
            let output = self.responses.get(&id).copied().or(known.output);
            let Some(new) = unseen(used, output) else {
                continue;
            };
            self.responses.insert(id, used.tokens.output);
            if used.helper {
                helps = Some(conversation);
            }
            let row = Row {
                slot_ms: slot(used.at_ms),
                conversation,
                account,
                directory: self.directories.number(used.directory.as_path()),
                model: self.models.number(used.model.as_str()),
                speed: used.speed,
                context: used.context,
                helper: used.helper,
                reported: known.reported,
                responses: u64::from(new.first),
                tokens: new.tokens,
                cost: if new.first {
                    used.reported.unwrap_or(0)
                } else {
                    0
                },
            };
            self.sum(row);
            if place.hosted() {
                self.noted(conversation).hosted = true;
            }
        }
        if let Some(conversation) = helps
            && helped.is_none()
        {
            self.noted(conversation).helpers += 1;
        }
        let reached = Reached {
            place: place.clone(),
            helps: helps.map(Helps::Read).or(helped),
        };
        self.transcripts.insert(path.to_owned(), reached);
        Ok(())
    }

    fn known(&self, db: &Connection, provider: Provider, used: &Used) -> rusqlite::Result<Known> {
        // SQLite's integers are signed; the bits are what matters.
        let id = used.id.cast_signed();
        let output = match self.responses.get(&id) {
            Some(output) => Some(*output),
            None => db
                .prepare_cached("SELECT output FROM responses WHERE id = ?1")?
                .query_row([id], |row| row.get(0))
                .optional()?
                .map(unsigned),
        };
        let reported = used.reported.is_some()
            || unseen(used, output).is_some()
                && within_reported(db, provider, &used.conversation, used.at_ms)?;
        Ok(Known { output, reported })
    }

    fn conversation(&mut self, provider: Provider, session: &str) -> i64 {
        let number = self.conversations.number(&(provider, session.to_owned()));
        if self.noted.len() < self.conversations.0.len() {
            self.noted.push(Noted::default());
        }
        number
    }

    fn noted(&mut self, conversation: i64) -> &mut Noted {
        &mut self.noted[index(conversation)]
    }

    fn sum(&mut self, new: Row) {
        match self.rows.entry(key(&new)) {
            Entry::Vacant(entry) => {
                entry.insert(new);
            }
            Entry::Occupied(mut entry) => {
                let row = entry.get_mut();
                for (sum, new) in [
                    (&mut row.responses, new.responses),
                    (&mut row.tokens.input, new.tokens.input),
                    (&mut row.tokens.cached, new.tokens.cached),
                    (&mut row.tokens.written, new.tokens.written),
                    (&mut row.tokens.written_long, new.tokens.written_long),
                    (&mut row.tokens.output, new.tokens.output),
                    (&mut row.cost, new.cost),
                ] {
                    *sum = sum.saturating_add(new);
                }
            }
        }
    }

    /// Writes all of it, each table in the order of its keys.
    pub fn write(&self, tx: &Transaction<'_>) -> rusqlite::Result<()> {
        let conversations = self
            .conversations
            .ids(|(provider, session)| super::conversation(tx, *provider, session))?;
        for (id, noted) in conversations.iter().zip(&self.noted) {
            super::found(tx, *id)?;
            if noted.hosted {
                super::host(tx, *id)?;
            }
            if noted.helpers > 0 {
                tx.prepare_cached("UPDATE conversations SET helpers = helpers + ?2 WHERE id = ?1")?
                    .execute([*id, noted.helpers])?;
            }
        }
        let accounts = self.accounts.ids(|key| super::account(tx, key))?;
        let directories = self.directories.ids(|path| super::directory(tx, path))?;
        let models = self.models.ids(|name| super::model(tx, name))?;

        let mut responses: Vec<_> = self.responses.iter().collect();
        responses.sort_unstable();
        let mut statement = tx.prepare_cached(
            "INSERT INTO responses(id, output) VALUES(?1, ?2)
             ON CONFLICT(id) DO UPDATE SET output = excluded.output",
        )?;
        for (id, output) in responses {
            statement.execute(params![id, signed(*output)])?;
        }

        let mut rows: Vec<_> = self
            .rows
            .values()
            .map(|row| Row {
                conversation: conversations[index(row.conversation)],
                account: accounts[index(row.account)],
                directory: directories[index(row.directory)],
                model: models[index(row.model)],
                ..row.clone()
            })
            .collect();
        rows.sort_unstable_by_key(key);
        for row in &rows {
            super::add(tx, row)?;
        }

        let mut transcripts: Vec<_> = self.transcripts.iter().collect();
        transcripts.sort_unstable_by(|(a, _), (b, _)| bytes(a).cmp(bytes(b)));
        let mut statement = tx.prepare_cached(
            "INSERT INTO transcripts(path, place, helps) VALUES(?1, ?2, ?3)
             ON CONFLICT(path) DO UPDATE SET place = excluded.place, helps = excluded.helps",
        )?;
        for (path, reached) in transcripts {
            let place = postcard::to_stdvec(&reached.place)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(error.into()))?;
            let helps = reached.helps.map(|helps| match helps {
                Helps::Saved(id) => id,
                Helps::Read(conversation) => conversations[index(conversation)],
            });
            statement.execute(params![bytes(path), place, helps])?;
        }
        Ok(())
    }
}

/// Names by the order they were first seen in, which is also the order they
/// are given IDs in.
#[derive(Debug)]
struct Numbered<T>(HashMap<T, i64>);

impl<T> Default for Numbered<T> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<T: Eq + Hash> Numbered<T> {
    fn number<Q>(&mut self, name: &Q) -> i64
    where
        T: Borrow<Q>,
        Q: Eq + Hash + ToOwned<Owned = T> + ?Sized,
    {
        if let Some(number) = self.0.get(name) {
            return *number;
        }
        let number = self.0.len() as i64;
        self.0.insert(name.to_owned(), number);
        number
    }

    /// The ID `id` answers for each name, by its number.
    fn ids(&self, id: impl FnMut(&T) -> rusqlite::Result<i64>) -> rusqlite::Result<Vec<i64>> {
        let mut names: Vec<_> = self.0.iter().collect();
        names.sort_unstable_by_key(|(_, number)| **number);
        names.into_iter().map(|(name, _)| name).map(id).collect()
    }
}

fn index(number: i64) -> usize {
    number as usize
}

fn key(row: &Row) -> Key {
    [
        row.slot_ms,
        row.conversation,
        row.account,
        row.directory,
        row.model,
        row.speed.stored().into(),
        row.context.stored().into(),
        row.helper.into(),
        row.reported.into(),
    ]
}

/// What `used` adds where `counted` of its output was counted before: all of
/// it the first time, what its output grew by when a later record corrects
/// it, and `None` for a copy.
fn unseen(used: &Used, counted: Option<u64>) -> Option<New> {
    let output = used.tokens.output;
    match counted {
        None => Some(New {
            first: true,
            tokens: used.tokens,
        }),
        Some(before) if output > before => Some(New {
            first: false,
            tokens: Response {
                output: output - before,
                ..Response::default()
            },
        }),
        Some(_) => None,
    }
}

/// Whether a turn whose cost was reported covers `at_ms`.
fn within_reported(
    db: &Connection,
    provider: Provider,
    session: &str,
    at_ms: i64,
) -> rusqlite::Result<bool> {
    db.prepare_cached(
        "SELECT from_ms < ?3 FROM reported
         WHERE conversation = (SELECT id FROM conversations WHERE provider = ?1 AND session = ?2)
             AND until_ms >= ?3
         ORDER BY until_ms LIMIT 1",
    )?
    .query_row(params![provider.executable(), session, at_ms], |row| {
        row.get(0)
    })
    .optional()
    .map(|covered| covered.unwrap_or(false))
}
