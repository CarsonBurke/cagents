//! `chats.sqlite3`: what is remembered per chat across the daemon's own end.
use std::{collections::BTreeMap, path::Path};

use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};

use super::{Entry, Left, State};
use crate::model::TerminalId;

const SCHEMA_VERSION: i32 = 1;
/// How long a chat nobody settled or went back to keeps its fact.
const KEPT_MS: u64 = 30 * 24 * 60 * 60 * 1000;

pub(super) struct Store(Connection);

fn failed(error: impl std::fmt::Display) -> String {
    format!("Chat record: {error}")
}

fn stored(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

const UNDERWAY: &str = "underway";

impl Left {
    fn name(self) -> &'static str {
        match self {
            Self::CutOff => crate::chat::unfinished::CUT_OFF,
            Self::Crashed => crate::chat::unfinished::CRASHED,
        }
    }
}

impl Store {
    pub(super) fn open(path: &Path) -> Result<Self, String> {
        drop(crate::secure_file::open_private_append_file(path).map_err(failed)?);
        // A URI keeps non-UTF-8 names intact and quotes SQLite's URI syntax.
        let absolute = std::path::absolute(path).map_err(failed)?;
        let uri = url::Url::from_file_path(absolute)
            .map_err(|()| failed("the path cannot be represented as a file URI"))?;
        let mut connection = Connection::open_with_flags(
            uri.as_str(),
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_URI,
        )
        .map_err(failed)?;
        // A chat that settled just before a power cut must not come back as
        // cut off, so each change is on disk before the next is taken.
        connection
            .execute_batch(
                "PRAGMA busy_timeout=1000;
                 PRAGMA journal_mode=WAL;
                 PRAGMA synchronous=FULL;",
            )
            .map_err(failed)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failed)?;
        let version: i32 = tx
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(failed)?;
        if version > SCHEMA_VERSION {
            return Err(failed("it was created by a newer cagents version"));
        }
        if version < SCHEMA_VERSION {
            tx.execute_batch(&format!(
                "CREATE TABLE unfinished (
                     session TEXT PRIMARY KEY NOT NULL,
                     provider TEXT NOT NULL,
                     conversation TEXT,
                     state TEXT NOT NULL,
                     commands TEXT NOT NULL,
                     changed_at_unix_ms INTEGER NOT NULL
                 ) WITHOUT ROWID;
                 PRAGMA user_version={SCHEMA_VERSION};"
            ))
            .map_err(failed)?;
        }
        tx.commit().map_err(failed)?;
        Ok(Self(connection))
    }

    /// Every chat remembered, without those stopped too long ago to matter
    /// and any this version cannot read.
    pub(super) fn load(&mut self, now: u64) -> Result<BTreeMap<TerminalId, Entry>, String> {
        self.0
            .execute(
                "DELETE FROM unfinished WHERE changed_at_unix_ms < ?1",
                params![stored(now.saturating_sub(KEPT_MS))],
            )
            .map_err(failed)?;
        let mut statement = self
            .0
            .prepare(
                "SELECT session, provider, conversation, state, commands, changed_at_unix_ms
                 FROM unfinished",
            )
            .map_err(failed)?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            })
            .map_err(failed)?;
        let mut entries = BTreeMap::new();
        for row in rows {
            let (session, provider, conversation, state, commands, at) = row.map_err(failed)?;
            let failed = state == crate::chat::unfinished::FAILED;
            let state = match state.as_str() {
                // Whichever it was doing, it was not finished.
                UNDERWAY => State::Underway {
                    working: true,
                    stopping: false,
                },
                // Its turn was over. Commands it left running are listed.
                crate::chat::unfinished::FAILED => State::Underway {
                    working: false,
                    stopping: false,
                },
                crate::chat::unfinished::CUT_OFF => State::Left(Left::CutOff),
                crate::chat::unfinished::CRASHED => State::Left(Left::Crashed),
                _ => continue,
            };
            let (Ok(session), Ok(provider), Ok(commands)) = (
                session.parse(),
                serde_json::from_str(&provider),
                serde_json::from_str(&commands),
            ) else {
                continue;
            };
            entries.insert(
                session,
                Entry {
                    provider,
                    conversation,
                    state,
                    failed,
                    commands,
                    changed_at: u64::try_from(at).unwrap_or_default(),
                },
            );
        }
        Ok(entries)
    }

    /// Remembers each chat as given, or forgets it.
    pub(super) fn write(&mut self, changes: &[(TerminalId, Option<Entry>)]) -> Result<(), String> {
        let tx = self.0.transaction().map_err(failed)?;
        for (session, entry) in changes {
            let Some(entry) = entry else {
                tx.prepare_cached("DELETE FROM unfinished WHERE session = ?1")
                    .and_then(|mut delete| delete.execute(params![session.to_string()]))
                    .map_err(failed)?;
                continue;
            };
            let state = match entry.state {
                State::Underway { .. } if entry.failed => crate::chat::unfinished::FAILED,
                State::Underway { .. } => UNDERWAY,
                State::Left(left) => left.name(),
            };
            tx.prepare_cached(
                "INSERT OR REPLACE INTO unfinished
                     (session, provider, conversation, state, commands, changed_at_unix_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .and_then(|mut insert| {
                insert.execute(params![
                    session.to_string(),
                    serde_json::to_string(&entry.provider).unwrap_or_default(),
                    entry.conversation,
                    state,
                    serde_json::to_string(&entry.commands).unwrap_or_default(),
                    stored(entry.changed_at),
                ])
            })
            .map_err(failed)?;
        }
        tx.commit().map_err(failed)
    }
}
