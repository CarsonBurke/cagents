//! What each conversation did to pull requests and branches, and how far its
//! transcripts have been read. A lost write is read again from them.
use std::collections::BTreeMap;

use rusqlite::{OptionalExtension, Row, params, params_from_iter};

use super::{Store, failed, millis, placeholders, stored};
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
     CREATE TABLE IF NOT EXISTS conversation_work (
         conversation INTEGER NOT NULL, target TEXT NOT NULL, relation TEXT NOT NULL,
         first_at_unix_ms INTEGER NOT NULL, last_at_unix_ms INTEGER NOT NULL,
         by_subagent INTEGER NOT NULL,
         PRIMARY KEY (conversation, target, relation)) WITHOUT ROWID;
     CREATE INDEX IF NOT EXISTS conversation_work_by_target ON conversation_work (target);";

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

/// One way a conversation worked on a pull request or branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host::work) struct Touch {
    pub target: String,
    pub relation: Relation,
    pub first_at_unix_ms: u64,
    pub last_at_unix_ms: u64,
    /// Every time, it was a subagent of the conversation.
    pub by_subagent: bool,
}

/// A [`Touch`] and whose it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host::work) struct Worked {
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
    pub touch: Touch,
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

impl Store {
    /// The row that keeps `conversation`, whose work now belongs to its
    /// session, and whether another session had it: one that isn't `running`
    /// can't take it from another. Nothing is written when it is kept
    /// already, as most are when the daemon starts.
    pub(in crate::host::work) fn keep_conversation(
        &mut self,
        conversation: &Conversation,
        running: bool,
    ) -> Result<(i64, bool), String> {
        let provider = conversation.provider.executable();
        let tx = self.0.transaction().map_err(failed)?;
        let kept = tx
            .query_row(
                "SELECT id, session, lineage, title, written_at_unix_ms FROM conversations
                 WHERE provider = ?1 AND conversation = ?2",
                params![provider, conversation.id],
                |row| {
                    let kept = Conversation {
                        provider: conversation.provider,
                        id: conversation.id.clone(),
                        session: parsed(row, 1)?,
                        lineage: Lineage(parsed(row, 2)?),
                        title: row.get(3)?,
                        written_at_unix_ms: millis(row.get(4)?),
                    };
                    Ok((row.get(0)?, kept))
                },
            )
            .optional()
            .map_err(failed)?;
        let conversation = Conversation {
            title: conversation
                .title
                .clone()
                .or_else(|| kept.as_ref()?.1.title.clone()),
            ..conversation.clone()
        };
        let taken_over = match &kept {
            Some((id, kept))
                if *kept == conversation || (!running && kept.session != conversation.session) =>
            {
                return Ok((*id, false));
            }
            Some((_, kept)) => kept.session != conversation.session,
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
        tx.commit().map_err(failed)?;
        Ok((id, taken_over))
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
        let tx = self.0.transaction().map_err(failed)?;
        let mut moved = false;
        {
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
            let mut touch = tx
                .prepare_cached(
                    "INSERT INTO conversation_work (conversation, target, relation,
                         first_at_unix_ms, last_at_unix_ms, by_subagent)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT (conversation, target, relation) DO UPDATE SET
                         first_at_unix_ms = min(first_at_unix_ms, excluded.first_at_unix_ms),
                         last_at_unix_ms = max(last_at_unix_ms, excluded.last_at_unix_ms),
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
            for one in work {
                let before = holder(&one.target)?;
                touch
                    .execute(params![
                        conversation,
                        one.target,
                        one.relation.as_str(),
                        stored(one.first_at_unix_ms),
                        stored(one.last_at_unix_ms),
                        one.by_subagent,
                    ])
                    .map_err(failed)?;
                moved |= holder(&one.target)? != before;
            }
        }
        tx.commit().map_err(failed)?;
        Ok(moved)
    }

    /// Everything conversations did to any of `targets`.
    pub(in crate::host::work) fn work_on(
        &mut self,
        targets: &[String],
    ) -> Result<Vec<Worked>, String> {
        // SQLite binds at most 32,766 values in one statement.
        const BOUND: usize = 1_000;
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
                         target, relation, first_at_unix_ms, last_at_unix_ms, by_subagent
                     FROM conversation_work
                     JOIN conversations ON conversations.id = conversation_work.conversation
                     WHERE target IN ({})",
                    placeholders(targets.len())
                ))
                .map_err(failed)?;
            let rows = statement
                .query_map(params_from_iter(targets), |row| {
                    let provider = row.get::<_, String>(4)?;
                    let relation = row.get::<_, String>(8)?;
                    // A relation a newer version added means nothing here.
                    let Some(relation) = Relation::ALL
                        .into_iter()
                        .find(|known| known.as_str() == relation)
                    else {
                        return Ok(None);
                    };
                    Ok(Some(Worked {
                        row: row.get(0)?,
                        conversation: row.get(1)?,
                        session: parsed(row, 2)?,
                        lineage: Lineage(parsed(row, 3)?),
                        provider: Provider::ALL
                            .into_iter()
                            .find(|known| known.executable() == provider),
                        title: row.get(5)?,
                        left: row.get(6)?,
                        touch: Touch {
                            target: row.get(7)?,
                            relation,
                            first_at_unix_ms: millis(row.get(9)?),
                            last_at_unix_ms: millis(row.get(10)?),
                            by_subagent: row.get(11)?,
                        },
                    }))
                })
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
        let tx = self.0.transaction().map_err(failed)?;
        let before = stored(before_unix_ms);
        for table in ["conversation_files", "conversation_work"] {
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

    fn touch(relation: Relation, first: u64, last: u64) -> Touch {
        Touch {
            target: "github.com/me/repo#7".to_owned(),
            relation,
            first_at_unix_ms: first,
            last_at_unix_ms: last,
            by_subagent: true,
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
            .save_work(row, &BTreeMap::new(), &[touch(Relation::Pushed, 1, 1)])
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
        assert!(save(old, touch(Relation::Pushed, 1, 1)));
        assert!(!save(first, touch(Relation::Reviewed, 5, 5)));
        assert!(save(first, touch(Relation::Pushed, 4, 6)));
        assert!(!save(
            first,
            Touch {
                by_subagent: false,
                ..touch(Relation::Pushed, 3, 5)
            }
        ));
        assert!(!save(second, touch(Relation::Edited, 2, 2)));
        assert!(save(second, touch(Relation::Edited, 7, 7)));
        assert_eq!(store.read_positions(first).unwrap(), positions);

        // Written by a version that knows more ways of working.
        store
            .0
            .execute(
                "INSERT INTO conversation_work VALUES (?1, 'github.com/me/repo#7', 'sung', 9, 9, 0)",
                [second],
            )
            .unwrap();
        store.forget_conversations(2).unwrap();
        let mut work = store.work_on(&["github.com/me/repo#7".to_owned()]).unwrap();
        work.sort_by_key(|work| (work.row, work.touch.relation));
        assert_eq!(
            work.into_iter()
                .map(|work| (work.row, work.touch))
                .collect::<Vec<_>>(),
            [
                (
                    first,
                    Touch {
                        by_subagent: false,
                        ..touch(Relation::Pushed, 3, 6)
                    }
                ),
                (first, touch(Relation::Reviewed, 5, 5)),
                (second, touch(Relation::Edited, 2, 7)),
            ]
        );
        assert!(store.read_positions(old).unwrap().is_empty());
    }
}
