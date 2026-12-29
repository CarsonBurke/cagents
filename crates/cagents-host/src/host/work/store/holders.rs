//! What each conversation did to pull requests and branches, and how far its
//! transcripts have been read. A lost write is read again from them.
use std::{collections::BTreeMap, path::PathBuf};

use rusqlite::{
    OptionalExtension, Row, Transaction, TransactionBehavior, params, params_from_iter,
};

use super::{Store, bytes, failed, millis, path, placeholders, stored};
use crate::{agent::Provider, agent_execution::Lineage, model::TerminalId, work::Relation};

pub(super) const TABLES: &str = "CREATE TABLE IF NOT EXISTS conversations (
         id INTEGER PRIMARY KEY, provider TEXT NOT NULL, conversation TEXT NOT NULL,
         session TEXT NOT NULL, lineage TEXT NOT NULL, title TEXT,
         written_at_unix_ms INTEGER NOT NULL,
         UNIQUE (provider, conversation));
     CREATE INDEX IF NOT EXISTS conversations_by_lineage ON conversations (lineage);
     CREATE TABLE IF NOT EXISTS conversation_files (
         conversation INTEGER NOT NULL, file TEXT NOT NULL, read_to INTEGER NOT NULL,
         before BLOB NOT NULL,
         PRIMARY KEY (conversation, file)) WITHOUT ROWID;
     CREATE TABLE IF NOT EXISTS conversation_sources (
         conversation INTEGER PRIMARY KEY, transcript BLOB NOT NULL, home BLOB NOT NULL,
         directory BLOB NOT NULL);
     CREATE TABLE IF NOT EXISTS conversation_work (
         id INTEGER PRIMARY KEY, conversation INTEGER NOT NULL, target TEXT NOT NULL,
         relation TEXT NOT NULL,
         first_at_unix_ms INTEGER NOT NULL, last_at_unix_ms INTEGER NOT NULL,
         by_subagent INTEGER NOT NULL,
         UNIQUE (conversation, target, relation));
     CREATE INDEX IF NOT EXISTS conversation_work_by_target ON conversation_work (target);
     CREATE TABLE IF NOT EXISTS conversation_work_times (
         work INTEGER NOT NULL, at_unix_ms INTEGER NOT NULL, by_subagent INTEGER NOT NULL,
         PRIMARY KEY (work, at_unix_ms)) WITHOUT ROWID;";

/// The values one statement binds of a longer list. SQLite takes at most
/// 32,766.
const BOUND: usize = 1_000;

/// The names of these tables.
pub(super) const NAMES: [&str; 5] = [
    "conversations",
    "conversation_files",
    "conversation_sources",
    "conversation_work",
    "conversation_work_times",
];

/// A provider's conversation and the session it is open in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host::work) struct Conversation {
    pub provider: Provider,
    /// The provider's ID for it.
    pub id: String,
    pub session: TerminalId,
    pub lineage: Lineage,
    pub title: Option<String>,
    pub written_at_unix_ms: u64,
}

/// How far a transcript file has been read. The hash of what stood just
/// before that point tells a file that grew from one that was replaced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::host::work) struct Position {
    pub read_to: u64,
    pub before: Vec<u8>,
}

/// Where a conversation's transcripts are, for when no session can say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host::work) struct Source {
    pub transcript: PathBuf,
    /// The provider's directory, which holds all its transcripts.
    pub home: PathBuf,
    /// Where its agent was started.
    pub directory: PathBuf,
}

/// A conversation as it was last kept, and how much of its own transcript has
/// been read: nothing of it while one of its subagents' is unread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host::work) struct Left {
    pub row: i64,
    pub conversation: Conversation,
    pub source: Source,
    pub read_to: u64,
}

/// Once that a conversation worked on a pull request or branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host::work) struct Touch {
    pub target: String,
    pub relation: Relation,
    pub at_unix_ms: u64,
    /// A subagent of the conversation did it.
    pub by_subagent: bool,
}

/// The first and last of the times something was done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::host::work) struct Span {
    pub first_at_unix_ms: u64,
    pub last_at_unix_ms: u64,
    /// Every time, it was a subagent of the conversation.
    pub by_subagent: bool,
}

/// One way a conversation worked on a pull request or branch, and whose it
/// is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host::work) struct Worked {
    /// Names this for [`Store::span_between`].
    pub id: i64,
    /// Orders conversations by when they were first seen.
    pub row: i64,
    /// The provider's ID for the conversation.
    pub conversation: String,
    pub session: TerminalId,
    pub lineage: Lineage,
    pub provider: Option<Provider>,
    pub title: Option<String>,
    /// The session has gone on to another conversation, as after `/clear`.
    pub left: bool,
    pub target: String,
    pub relation: Relation,
    pub span: Span,
}

/// Relations that make whoever last had one the holder.
fn holding() -> String {
    Relation::ALL
        .into_iter()
        .filter(|relation| relation.holds())
        .map(|relation| format!("'{}'", relation.as_str()))
        .collect::<Vec<_>>()
        .join(",")
}

fn parsed<T: std::str::FromStr>(row: &Row<'_>, index: usize) -> rusqlite::Result<T> {
    row.get_ref(index)?.as_str()?.parse().map_err(|_| {
        rusqlite::Error::InvalidColumnType(index, "text".into(), rusqlite::types::Type::Text)
    })
}

/// The relation in column `index`, or `None` for one this version does not
/// know.
fn relation(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<Relation>> {
    let name = row.get_ref(index)?.as_str()?;
    Ok(Relation::ALL
        .into_iter()
        .find(|known| known.as_str() == name))
}

/// The span in the three columns of `row` from `first`.
fn span(row: &Row<'_>, first: usize) -> rusqlite::Result<Span> {
    Ok(Span {
        first_at_unix_ms: millis(row.get(first)?),
        last_at_unix_ms: millis(row.get(first + 1)?),
        by_subagent: row.get(first + 2)?,
    })
}

/// A row of [`Store::work_on`], or `None` for a relation this version does
/// not know.
fn worked(row: &Row<'_>) -> rusqlite::Result<Option<Worked>> {
    let provider = row.get::<_, String>(4)?;
    let Some(relation) = relation(row, 8)? else {
        return Ok(None);
    };
    Ok(Some(Worked {
        id: row.get(12)?,
        row: row.get(0)?,
        conversation: row.get(1)?,
        session: parsed(row, 2)?,
        lineage: Lineage(parsed(row, 3)?),
        provider: Provider::ALL
            .into_iter()
            .find(|known| known.executable() == provider),
        title: row.get(5).unwrap_or_default(),
        left: row.get(6)?,
        target: row.get(7)?,
        relation,
        span: span(row, 9)?,
    }))
}

/// A row of [`Store::made_by`].
fn made(row: &Row<'_>) -> rusqlite::Result<Option<Touch>> {
    let Some(relation) = relation(row, 1)? else {
        return Ok(None);
    };
    Ok(Some(Touch {
        target: row.get(0)?,
        relation,
        at_unix_ms: millis(row.get(2)?),
        by_subagent: row.get(3)?,
    }))
}

/// A row of [`Store::conversations_left`], or `None` for a provider this
/// version does not know.
fn left(row: &Row<'_>) -> rusqlite::Result<Option<Left>> {
    let provider = row.get::<_, String>(1)?;
    let Some(provider) = Provider::ALL
        .into_iter()
        .find(|known| known.executable() == provider)
    else {
        return Ok(None);
    };
    Ok(Some(Left {
        row: row.get(0)?,
        conversation: Conversation {
            provider,
            id: row.get(2)?,
            session: parsed(row, 3)?,
            lineage: Lineage(parsed(row, 4)?),
            title: row.get(5).unwrap_or_default(),
            written_at_unix_ms: millis(row.get(6)?),
        },
        source: Source {
            transcript: path(row.get(7)?),
            home: path(row.get(8)?),
            directory: path(row.get(9)?),
        },
        read_to: millis(row.get::<_, Option<i64>>(10)?.unwrap_or_default()),
    }))
}

fn keep_conversation_in_tx(
    tx: &Transaction<'_>,
    conversation: &Conversation,
    running: bool,
) -> Result<(i64, bool), String> {
    let provider = conversation.provider.executable();
    let kept = tx
        .query_row(
            "SELECT id, session, lineage, title, written_at_unix_ms FROM conversations
             WHERE provider = ?1 AND conversation = ?2",
            params![provider, conversation.id],
            |row| {
                let kept = || -> rusqlite::Result<Conversation> {
                    Ok(Conversation {
                        provider: conversation.provider,
                        id: conversation.id.clone(),
                        session: parsed(row, 1)?,
                        lineage: Lineage(parsed(row, 2)?),
                        title: row.get(3)?,
                        written_at_unix_ms: millis(row.get(4)?),
                    })
                };
                Ok((row.get(0)?, kept().ok()))
            },
        )
        .optional()
        .map_err(failed)?;
    let conversation = Conversation {
        title: conversation
            .title
            .clone()
            .or_else(|| kept.as_ref()?.1.as_ref()?.title.clone()),
        ..conversation.clone()
    };
    let taken_over = match &kept {
        Some((id, Some(kept)))
            if *kept == conversation || (!running && kept.session != conversation.session) =>
        {
            return Ok((*id, false));
        }
        Some((_, Some(kept))) => kept.session != conversation.session,
        // Its work was nobody's.
        Some((_, None)) => true,
        None => false,
    };
    let id = tx
        .query_row(
            "INSERT INTO conversations
                 (provider, conversation, session, lineage, title, written_at_unix_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (provider, conversation) DO UPDATE SET
                 session = excluded.session,
                 lineage = excluded.lineage,
                 title = excluded.title,
                 written_at_unix_ms = excluded.written_at_unix_ms
             RETURNING id",
            params![
                provider,
                conversation.id,
                conversation.session.to_string(),
                conversation.lineage.to_string(),
                conversation.title,
                stored(conversation.written_at_unix_ms),
            ],
            |row| row.get(0),
        )
        .map_err(failed)?;
    Ok((id, taken_over))
}

fn keep_source_in_tx(
    tx: &Transaction<'_>,
    conversation: i64,
    source: &Source,
) -> Result<(), String> {
    tx.prepare_cached(
        "INSERT INTO conversation_sources (conversation, transcript, home, directory)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (conversation) DO UPDATE SET
             transcript = excluded.transcript,
             home = excluded.home,
             directory = excluded.directory
         WHERE (transcript, home, directory)
             != (excluded.transcript, excluded.home, excluded.directory)",
    )
    .map_err(failed)?
    .execute(params![
        conversation,
        bytes(&source.transcript),
        bytes(&source.home),
        bytes(&source.directory),
    ])
    .map_err(failed)?;
    Ok(())
}

fn save_work_in_tx(
    tx: &Transaction<'_>,
    conversation: i64,
    positions: &BTreeMap<String, Position>,
    work: &[Touch],
) -> Result<bool, String> {
    let mut moved = false;
    let mut place = tx
        .prepare_cached(
            "INSERT INTO conversation_files (conversation, file, read_to, before)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (conversation, file) DO UPDATE SET
                 read_to = excluded.read_to, before = excluded.before",
        )
        .map_err(failed)?;
    for (file, position) in positions {
        place
            .execute(params![
                conversation,
                file,
                stored(position.read_to),
                position.before
            ])
            .map_err(failed)?;
    }
    let mut worked = tx
        .prepare_cached(
            "INSERT INTO conversation_work (conversation, target, relation,
                 first_at_unix_ms, last_at_unix_ms, by_subagent)
             VALUES (?1, ?2, ?3, ?4, ?4, ?5)
             ON CONFLICT (conversation, target, relation) DO UPDATE SET
                 first_at_unix_ms = min(first_at_unix_ms, excluded.first_at_unix_ms),
                 last_at_unix_ms = max(last_at_unix_ms, excluded.last_at_unix_ms),
                 by_subagent = by_subagent AND excluded.by_subagent
             RETURNING id",
        )
        .map_err(failed)?;
    let mut time = tx
        .prepare_cached(
            "INSERT INTO conversation_work_times (work, at_unix_ms, by_subagent)
             VALUES (?1, ?2, ?3)
             ON CONFLICT (work, at_unix_ms) DO UPDATE SET
                 by_subagent = by_subagent AND excluded.by_subagent",
        )
        .map_err(failed)?;
    let mut holder = tx
        .prepare_cached(&format!(
            "SELECT conversation FROM conversation_work
             WHERE target = ?1 AND relation IN ({})
             ORDER BY last_at_unix_ms DESC, conversation LIMIT 1",
            holding()
        ))
        .map_err(failed)?;
    let mut holder = |target: &str| {
        holder
            .query_row([target], |row| row.get::<_, i64>(0))
            .optional()
            .map_err(failed)
    };
    let mut held = BTreeMap::new();
    for one in work {
        if !held.contains_key(one.target.as_str()) {
            held.insert(one.target.as_str(), holder(&one.target)?);
        }
    }
    for one in work {
        let at = stored(one.at_unix_ms);
        let id = worked
            .query_row(
                params![
                    conversation,
                    one.target,
                    one.relation.as_str(),
                    at,
                    one.by_subagent,
                ],
                |row| row.get::<_, i64>(0),
            )
            .map_err(failed)?;
        time.execute(params![id, at, one.by_subagent])
            .map_err(failed)?;
    }
    for (target, before) in held {
        moved |= holder(target)? != before;
    }
    Ok(moved)
}

impl Store {
    /// The row that keeps `conversation`, whose work now belongs to its
    /// session, and whether another session had it: one that isn't `running`
    /// can't take it from another. Nothing is written when it is kept
    /// already, as most are when the daemon starts. A damaged row says
    /// nothing of whose it was, and is written anew.
    #[cfg(test)]
    pub(in crate::host::work) fn keep_conversation(
        &mut self,
        conversation: &Conversation,
        running: bool,
    ) -> Result<(i64, bool), String> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failed)?;
        let kept = keep_conversation_in_tx(&tx, conversation, running)?;
        tx.commit().map_err(failed)?;
        Ok(kept)
    }

    /// Keeps `conversation` and where its transcripts are in one transaction.
    /// Nothing is written when both are kept already.
    pub(in crate::host::work) fn keep_conversation_with_source(
        &mut self,
        conversation: &Conversation,
        running: bool,
        source: &Source,
    ) -> Result<(i64, bool), String> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failed)?;
        let kept = keep_conversation_in_tx(&tx, conversation, running)?;
        keep_source_in_tx(&tx, kept.0, source)?;
        tx.commit().map_err(failed)?;
        Ok(kept)
    }

    /// Keeps `conversation` and saves what a read found in one transaction.
    /// Returns whether anything gained a new holder or another session took
    /// over the conversation.
    pub(in crate::host::work) fn keep_conversation_with_work(
        &mut self,
        conversation: &Conversation,
        running: bool,
        positions: &BTreeMap<String, Position>,
        work: &[Touch],
    ) -> Result<bool, String> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failed)?;
        let (row, taken_over) = keep_conversation_in_tx(&tx, conversation, running)?;
        let moved = save_work_in_tx(&tx, row, positions, work)?;
        tx.commit().map_err(failed)?;
        Ok(moved || taken_over)
    }

    /// Every conversation whose transcripts it is known where to find. A
    /// damaged row is left out.
    pub(in crate::host::work) fn conversations_left(&mut self) -> Result<Vec<Left>, String> {
        let mut statement = self
            .0
            .prepare(
                "SELECT conversations.id, provider, conversations.conversation, session, lineage,
                     title, written_at_unix_ms, transcript, home, directory,
                     (SELECT CASE WHEN min(read_to) = 0 THEN 0
                             ELSE max(CASE WHEN file = conversations.conversation
                                      THEN read_to ELSE 0 END) END
                         FROM conversation_files
                         WHERE conversation_files.conversation = conversations.id)
                 FROM conversations
                 JOIN conversation_sources ON conversation_sources.conversation = conversations.id",
            )
            .map_err(failed)?;
        let rows = statement
            .query_map([], |row| Ok(left(row).ok().flatten()))
            .map_err(failed)?;
        rows.filter_map(Result::transpose)
            .collect::<rusqlite::Result<_>>()
            .map_err(failed)
    }

    /// How far each of a conversation's transcript files has been read.
    pub(in crate::host::work) fn read_positions(
        &mut self,
        conversation: i64,
    ) -> Result<BTreeMap<String, Position>, String> {
        let mut statement = self
            .0
            .prepare_cached(
                "SELECT file, read_to, before FROM conversation_files WHERE conversation = ?1",
            )
            .map_err(failed)?;
        let rows = statement
            .query_map([conversation], |row| {
                Ok((
                    row.get(0)?,
                    Position {
                        read_to: millis(row.get(1)?),
                        before: row.get(2)?,
                    },
                ))
            })
            .map_err(failed)?;
        rows.collect::<rusqlite::Result<_>>().map_err(failed)
    }

    /// Saves what a read found together with how far it got, so that neither
    /// is kept without the other. Returns whether it gave anything a new
    /// holder.
    pub(in crate::host::work) fn save_work(
        &mut self,
        conversation: i64,
        positions: &BTreeMap<String, Position>,
        work: &[Touch],
    ) -> Result<bool, String> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failed)?;
        let moved = save_work_in_tx(&tx, conversation, positions, work)?;
        tx.commit().map_err(failed)?;
        Ok(moved)
    }

    /// Everything conversations did to any of `targets`.
    pub(in crate::host::work) fn work_on(
        &mut self,
        targets: &[String],
    ) -> Result<Vec<Worked>, String> {
        let mut found = Vec::new();
        for targets in targets.chunks(BOUND) {
            let mut statement = self
                .0
                .prepare(&format!(
                    "SELECT conversations.id, conversations.conversation, session, lineage,
                         provider, title,
                         EXISTS (SELECT 1 FROM conversations AS later
                             WHERE later.lineage = conversations.lineage
                             AND later.written_at_unix_ms > conversations.written_at_unix_ms),
                         target, relation, first_at_unix_ms, last_at_unix_ms, by_subagent,
                         conversation_work.id
                     FROM conversation_work
                     JOIN conversations ON conversations.id = conversation_work.conversation
                     WHERE target IN ({})",
                    placeholders(targets.len())
                ))
                .map_err(failed)?;
            let rows = statement
                .query_map(params_from_iter(targets), |row| {
                    // A relation a newer version added means nothing here,
                    // and one damaged row must not hide the others.
                    Ok(worked(row).ok().flatten())
                })
                .map_err(failed)?;
            for row in rows {
                found.extend(row.map_err(failed)?);
            }
        }
        Ok(found)
    }

    /// The part of the work `id` done after `since` and no later than
    /// `until`, if any of it was.
    pub(in crate::host::work) fn span_between(
        &mut self,
        id: i64,
        since_unix_ms: u64,
        until_unix_ms: u64,
    ) -> Result<Option<Span>, String> {
        self.0
            .prepare_cached(
                "SELECT min(at_unix_ms), max(at_unix_ms), min(by_subagent)
                 FROM conversation_work_times
                 WHERE work = ?1 AND at_unix_ms > ?2 AND at_unix_ms <= ?3
                 HAVING count(*) > 0",
            )
            .map_err(failed)?
            .query_row(
                params![id, stored(since_unix_ms), stored(until_unix_ms)],
                // A damaged time is none.
                |row| Ok(span(row, 0).ok()),
            )
            .optional()
            .map_err(failed)
            .map(Option::flatten)
    }

    /// Each time `provider`'s conversation `id` edited files on a branch whose
    /// target starts with `prefix`.
    pub(in crate::host::work) fn edits_on(
        &mut self,
        provider: Provider,
        id: &str,
        prefix: &str,
    ) -> Result<Vec<Touch>, String> {
        let mut statement = self
            .0
            .prepare_cached(
                "SELECT work.target, times.at_unix_ms, times.by_subagent
                 FROM conversations
                 JOIN conversation_work AS work ON work.conversation = conversations.id
                 JOIN conversation_work_times AS times ON times.work = work.id
                 WHERE conversations.provider = ?1 AND conversations.conversation = ?2
                 AND work.relation = ?3 AND substr(work.target, 1, length(?4)) = ?4",
            )
            .map_err(failed)?;
        let rows = statement
            .query_map(
                params![provider.executable(), id, Relation::Edited.as_str(), prefix],
                |row| {
                    let touch = || -> rusqlite::Result<Touch> {
                        Ok(Touch {
                            target: row.get(0)?,
                            relation: Relation::Edited,
                            at_unix_ms: millis(row.get(1)?),
                            by_subagent: row.get(2)?,
                        })
                    };
                    // A damaged time is none.
                    Ok(touch().ok())
                },
            )
            .map_err(failed)?;
        rows.filter_map(Result::transpose)
            .collect::<rusqlite::Result<_>>()
            .map_err(failed)
    }

    /// Each time a conversation of one of `lineages` created, pushed or edited
    /// something.
    pub(in crate::host::work) fn made_by(
        &mut self,
        lineages: &[Lineage],
    ) -> Result<Vec<Touch>, String> {
        let mut found = Vec::new();
        for lineages in lineages.chunks(BOUND) {
            let mut statement = self
                .0
                .prepare(&format!(
                    "SELECT work.target, work.relation, times.at_unix_ms, times.by_subagent
                     FROM conversations
                     JOIN conversation_work AS work ON work.conversation = conversations.id
                     JOIN conversation_work_times AS times ON times.work = work.id
                     WHERE conversations.lineage IN ({}) AND work.relation IN ({})",
                    placeholders(lineages.len()),
                    holding()
                ))
                .map_err(failed)?;
            let rows = statement
                .query_map(
                    params_from_iter(lineages.iter().map(ToString::to_string)),
                    // A damaged row hides no other.
                    |row| Ok(made(row).ok().flatten()),
                )
                .map_err(failed)?;
            for row in rows {
                found.extend(row.map_err(failed)?);
            }
        }
        Ok(found)
    }

    /// Forgets the conversations last written before `before_unix_ms`.
    pub(in crate::host::work) fn forget_conversations(
        &mut self,
        before_unix_ms: u64,
    ) -> Result<(), String> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failed)?;
        let before = stored(before_unix_ms);
        tx.execute(
            "DELETE FROM conversation_work_times WHERE work IN
                 (SELECT id FROM conversation_work WHERE conversation IN
                     (SELECT id FROM conversations WHERE written_at_unix_ms < ?1))",
            [before],
        )
        .map_err(failed)?;
        for table in [
            "conversation_files",
            "conversation_sources",
            "conversation_work",
        ] {
            tx.execute(
                &format!(
                    "DELETE FROM {table} WHERE conversation IN
                         (SELECT id FROM conversations WHERE written_at_unix_ms < ?1)"
                ),
                [before],
            )
            .map_err(failed)?;
        }
        tx.execute(
            "DELETE FROM conversations WHERE written_at_unix_ms < ?1",
            [before],
        )
        .map_err(failed)?;
        tx.commit().map_err(failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conversation(id: &str, session: TerminalId, written_at_unix_ms: u64) -> Conversation {
        Conversation {
            provider: Provider::Claude,
            id: id.to_owned(),
            session,
            lineage: Lineage(session),
            title: None,
            written_at_unix_ms,
        }
    }

    fn touch(relation: Relation, at_unix_ms: u64) -> Touch {
        Touch {
            target: "github.com/me/repo#7".to_owned(),
            relation,
            at_unix_ms,
            by_subagent: true,
        }
    }

    fn span(first_at_unix_ms: u64, last_at_unix_ms: u64, by_subagent: bool) -> Span {
        Span {
            first_at_unix_ms,
            last_at_unix_ms,
            by_subagent,
        }
    }

    #[test]
    fn a_conversation_kept_already_is_not_written_again() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("work.sqlite3");
        let mut store = Store::open(&file).unwrap();
        let other = rusqlite::Connection::open(&file).unwrap();
        let writes = || {
            other
                .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
                .unwrap()
        };
        let named = Conversation {
            title: Some("Fix the login page".to_owned()),
            ..conversation("a", TerminalId::new(), 1)
        };
        let (row, taken_over) = store.keep_conversation(&named, true).unwrap();
        assert!(!taken_over);
        let before = writes();
        assert_eq!(store.keep_conversation(&named, true).unwrap(), (row, false));
        let unnamed = Conversation {
            title: None,
            ..named.clone()
        };
        assert_eq!(
            store.keep_conversation(&unnamed, true).unwrap(),
            (row, false)
        );
        let exited = conversation("a", TerminalId::new(), 2);
        assert_eq!(
            store.keep_conversation(&exited, false).unwrap(),
            (row, false)
        );
        assert_eq!(writes(), before);

        let resumed = conversation("a", TerminalId::new(), 2);
        assert_eq!(
            store.keep_conversation(&resumed, true).unwrap(),
            (row, true)
        );
        store
            .save_work(row, &BTreeMap::new(), &[touch(Relation::Pushed, 1)])
            .unwrap();
        let work = store.work_on(&["github.com/me/repo#7".to_owned()]).unwrap();
        assert_eq!(
            work.iter()
                .map(|work| (work.session, work.title.as_deref()))
                .collect::<Vec<_>>(),
            [(resumed.session, Some("Fix the login page"))]
        );
    }

    #[test]
    fn a_damaged_conversation_is_written_anew_and_keeps_its_work() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(&directory.path().join("work.sqlite3")).unwrap();
        let kept = conversation("a", TerminalId::new(), 1);
        let (row, _) = store.keep_conversation(&kept, true).unwrap();
        store
            .save_work(row, &BTreeMap::new(), &[touch(Relation::Pushed, 1)])
            .unwrap();
        let whose = |store: &mut Store| {
            let work = store.work_on(&["github.com/me/repo#7".to_owned()]).unwrap();
            work.iter().map(|work| work.session).collect::<Vec<_>>()
        };
        for damage in [
            "session = 'nobody'",
            "lineage = ''",
            "session = x'00'",
            "title = x'00'",
            "written_at_unix_ms = 'long ago'",
        ] {
            store
                .0
                .execute(&format!("UPDATE conversations SET {damage}"), [])
                .unwrap();
            if damage.starts_with("title") {
                assert_eq!(whose(&mut store), [kept.session], "{damage}");
            }
            // Even when its session has exited, as nobody else is known.
            assert_eq!(
                store.keep_conversation(&kept, false).unwrap(),
                (row, true),
                "{damage}"
            );
            assert_eq!(whose(&mut store), [kept.session], "{damage}");
            assert_eq!(
                store.keep_conversation(&kept, false).unwrap(),
                (row, false),
                "{damage}"
            );
        }
    }

    #[test]
    fn a_damaged_row_hides_no_other_work() {
        for damage in [
            "first_at_unix_ms = 'long ago'",
            "last_at_unix_ms = x'00'",
            "by_subagent = 'nobody'",
            "relation = x'00'",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let mut store = Store::open(&directory.path().join("work.sqlite3")).unwrap();
            let mut kept = |id, relation| {
                let conversation = conversation(id, TerminalId::new(), 1);
                let (row, _) = store.keep_conversation(&conversation, true).unwrap();
                store
                    .save_work(row, &BTreeMap::new(), &[touch(relation, 1)])
                    .unwrap();
                row
            };
            kept("a", Relation::Pushed);
            let damaged = kept("b", Relation::Edited);
            store
                .0
                .execute(
                    &format!("UPDATE conversation_work SET {damage} WHERE conversation = ?1"),
                    [damaged],
                )
                .unwrap();
            let work = store.work_on(&["github.com/me/repo#7".to_owned()]).unwrap();
            assert_eq!(
                work.iter().map(|work| work.relation).collect::<Vec<_>>(),
                [Relation::Pushed],
                "{damage}"
            );
        }
    }

    #[test]
    fn what_lineages_made_is_each_time_they_did_and_nothing_they_only_looked_at() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(&directory.path().join("work.sqlite3")).unwrap();
        let (ours, theirs) = (TerminalId::new(), TerminalId::new());
        let resumed = Conversation {
            lineage: Lineage(ours),
            ..conversation("b", TerminalId::new(), 2)
        };
        let mut save = |conversation: &Conversation, work: &[Touch]| {
            let (row, _) = store.keep_conversation(conversation, true).unwrap();
            store.save_work(row, &BTreeMap::new(), work).unwrap();
        };
        save(
            &conversation("a", ours, 1),
            &[
                touch(Relation::Created, 1),
                touch(Relation::Pushed, 2),
                touch(Relation::Pushed, 5),
                touch(Relation::Reviewed, 6),
                touch(Relation::CheckedOut, 7),
            ],
        );
        save(&resumed, &[touch(Relation::Edited, 9)]);
        save(&conversation("c", theirs, 3), &[touch(Relation::Pushed, 8)]);
        let mut made = |lineages: &[TerminalId]| {
            let lineages = lineages.iter().copied().map(Lineage).collect::<Vec<_>>();
            let mut made = store.made_by(&lineages).unwrap();
            made.sort_by_key(|touch| touch.at_unix_ms);
            made
        };
        let ours_made = [
            touch(Relation::Created, 1),
            touch(Relation::Pushed, 2),
            touch(Relation::Pushed, 5),
            touch(Relation::Edited, 9),
        ];
        assert_eq!(made(&[ours]), ours_made);
        assert_eq!(made(&[ours, theirs]).len(), 5);
        assert_eq!(made(&[TerminalId::new()]), []);
        assert_eq!(made(&[]), []);
        store
            .0
            .execute(
                "UPDATE conversation_work_times SET at_unix_ms = 'long ago' WHERE at_unix_ms = 5",
                [],
            )
            .unwrap();
        assert_eq!(
            store.made_by(&[Lineage(ours)]).unwrap().len(),
            ours_made.len() - 1,
            "a damaged time hides no other"
        );
    }

    #[test]
    fn work_adds_up_and_says_when_it_moves_the_holder() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(&directory.path().join("work.sqlite3")).unwrap();
        let mut kept = |id, written_at| {
            let conversation = conversation(id, TerminalId::new(), written_at);
            store.keep_conversation(&conversation, true).unwrap().0
        };
        let (first, second, old) = (kept("a", 10), kept("b", 11), kept("c", 1));
        let position = Position {
            read_to: 90,
            before: vec![1, 2, 3],
        };
        let positions = BTreeMap::from([("a".to_owned(), position)]);
        let mut save = |row, touch: Touch| store.save_work(row, &positions, &[touch]).unwrap();
        assert!(save(old, touch(Relation::Pushed, 1)));
        assert!(!save(first, touch(Relation::Reviewed, 5)));
        assert!(save(first, touch(Relation::Pushed, 6)));
        assert!(!save(first, touch(Relation::Pushed, 4)));
        assert!(!save(
            first,
            Touch {
                by_subagent: false,
                ..touch(Relation::Pushed, 3)
            }
        ));
        assert!(!save(second, touch(Relation::Edited, 2)));
        assert!(save(second, touch(Relation::Edited, 7)));
        assert_eq!(store.read_positions(first).unwrap(), positions);

        // Written by a version that knows more ways of working.
        store
            .0
            .execute(
                "INSERT INTO conversation_work
                     (conversation, target, relation, first_at_unix_ms, last_at_unix_ms, by_subagent)
                 VALUES (?1, 'github.com/me/repo#7', 'sung', 9, 9, 0)",
                [second],
            )
            .unwrap();
        store.forget_conversations(2).unwrap();
        let mut work = store.work_on(&["github.com/me/repo#7".to_owned()]).unwrap();
        work.sort_by_key(|work| (work.row, work.relation));
        assert_eq!(
            work.iter()
                .map(|work| (work.row, work.relation, work.span))
                .collect::<Vec<_>>(),
            [
                (first, Relation::Pushed, span(3, 6, false)),
                (first, Relation::Reviewed, span(5, 5, true)),
                (second, Relation::Edited, span(2, 7, true)),
            ]
        );
        let pushed = work[0].id;
        for (since, until, expected) in [
            (0, u64::MAX, Some(span(3, 6, false))),
            (3, 5, Some(span(4, 4, true))),
            (4, 5, None),
        ] {
            assert_eq!(store.span_between(pushed, since, until).unwrap(), expected);
        }
        let times = store
            .0
            .query_row("SELECT count(*) FROM conversation_work_times", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        assert_eq!(times, 6, "those of a forgotten conversation are too");
        assert!(store.read_positions(old).unwrap().is_empty());
    }

    #[test]
    fn store_opens_with_full_synchronous_durability() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(&directory.path().join("work.sqlite3")).unwrap();
        let synchronous: i64 = store
            .0
            .query_row("PRAGMA synchronous", [], |row| row.get(0))
            .unwrap();
        assert_eq!(synchronous, 2);
    }

    #[test]
    fn keeping_a_conversation_with_its_source_or_work_is_atomic() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("work.sqlite3");
        let mut store = Store::open(&file).unwrap();
        let source = Source {
            transcript: PathBuf::from("/transcripts/a.jsonl"),
            home: PathBuf::from("/home"),
            directory: PathBuf::from("/repo"),
        };
        let first = conversation("a", TerminalId::new(), 1);
        store
            .0
            .execute_batch(
                "CREATE TEMP TRIGGER reject_source BEFORE INSERT ON conversation_sources
                 BEGIN SELECT RAISE(ABORT, 'source write failed'); END;",
            )
            .unwrap();
        assert!(
            store
                .keep_conversation_with_source(&first, true, &source)
                .is_err()
        );
        let rows: i64 = store
            .0
            .query_row("SELECT count(*) FROM conversations", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 0);
        assert!(store.conversations_left().unwrap().is_empty());

        store
            .0
            .execute_batch("DROP TRIGGER temp.reject_source;")
            .unwrap();
        let (row, taken_over) = store
            .keep_conversation_with_source(&first, true, &source)
            .unwrap();
        assert!(!taken_over);
        let left = store.conversations_left().unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!((left[0].row, &left[0].source), (row, &source));

        let other = rusqlite::Connection::open(&file).unwrap();
        let writes = || {
            other
                .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
                .unwrap()
        };
        let before = writes();
        assert_eq!(
            store
                .keep_conversation_with_source(&first, true, &source)
                .unwrap(),
            (row, false)
        );
        assert_eq!(writes(), before);

        let second = conversation("b", TerminalId::new(), 2);
        store
            .0
            .execute_batch(
                "CREATE TEMP TRIGGER reject_work BEFORE INSERT ON conversation_work
                 BEGIN SELECT RAISE(ABORT, 'work write failed'); END;",
            )
            .unwrap();
        assert!(
            store
                .keep_conversation_with_work(
                    &second,
                    true,
                    &BTreeMap::new(),
                    &[touch(Relation::Pushed, 10)],
                )
                .is_err()
        );
        let rows: i64 = store
            .0
            .query_row(
                "SELECT count(*) FROM conversations WHERE conversation = 'b'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0);

        store
            .0
            .execute_batch("DROP TRIGGER temp.reject_work;")
            .unwrap();
        assert!(
            store
                .keep_conversation_with_work(
                    &second,
                    true,
                    &BTreeMap::new(),
                    &[touch(Relation::Pushed, 10)],
                )
                .unwrap()
        );
        let work = store.work_on(&["github.com/me/repo#7".to_owned()]).unwrap();
        assert_eq!(work.len(), 1);
        assert_eq!(work[0].session, second.session);
    }
}
