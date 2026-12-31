//! The tables a release keeps beside those its schema number stands for.
//!
//! A store's number is the oldest schema that may use it, not the newest that
//! did. From [`ADDITIONS_SCHEMA`] on, a release leaves tables it doesn't know as
//! they are. One that only adds tables therefore leaves the number alone, and it
//! and the release before it take turns on the store without converting it. What
//! an older release does in its turn decides how a table is added:
//!
//! - It refers to other tables only with `ON DELETE CASCADE` or `SET NULL`,
//!   since an older release deletes those rows without knowing what refers to
//!   them.
//! - A row that is missing means that something isn't known. An older release
//!   adds none.
//! - A row about something that an older release can change names the revision
//!   it is about, so that it doesn't pass for current afterwards.
//! - What an older release would get wrong without the table is marked in
//!   `holds`.
//! - Once on `main` it never changes. Another table takes its place.
//!
//! Raising the number takes the store from every release that knows only a
//! smaller one. A step does so in the transaction of its first change, and only
//! to change, drop or rewrite what those use.

use std::borrow::Cow;

use rusqlite::{OptionalExtension, Transaction};

use super::{Layout, Object, Sql, inspect, published_complete_layout, tokens};
use crate::host::{damaged::quoted, model::ADDITIONS_SCHEMA};

/// One table or index in each, in the order they are created.
const ADDITIONS: &[&str] = &[
    // What a run or an agent needs of the cagents that goes on with it.
    "CREATE TABLE IF NOT EXISTS holds(
         subject TEXT NOT NULL,
         feature TEXT NOT NULL,
         PRIMARY KEY(subject, feature)
     ) STRICT, WITHOUT ROWID",
    // The build that opened the store last.
    "CREATE TABLE IF NOT EXISTS last_opened(
         key INTEGER PRIMARY KEY CHECK(key = 0),
         build TEXT NOT NULL,
         opened_ms INTEGER NOT NULL
     ) STRICT",
    // What an agent was given by one that isn't its owner: the mode a plan was
    // approved into, or NULL for an answer that lasts.
    "CREATE TABLE IF NOT EXISTS agent_widenings(
         agent TEXT PRIMARY KEY REFERENCES agents(id) ON DELETE CASCADE,
         mode TEXT
     ) STRICT",
    // The prompts that wait for an automation or that one is deciding, and
    // whether the person wrote in the session since they were first seen.
    "CREATE TABLE IF NOT EXISTS automation_prompts_sent(
         session TEXT NOT NULL,
         request_id TEXT NOT NULL,
         at_ms INTEGER NOT NULL,
         written INTEGER NOT NULL,
         record TEXT NOT NULL,
         PRIMARY KEY(session, request_id)
     ) STRICT, WITHOUT ROWID",
    // A conversation taken over from a terminal keeps the window's
    // environment out of future launches. Never store that environment.
    "CREATE TABLE IF NOT EXISTS terminal_conversations(
         conversation BLOB PRIMARY KEY CHECK(length(conversation) = 32),
         settings TEXT NOT NULL
     ) STRICT, WITHOUT ROWID",
    // What a bot's trigger for new candidates knows of them, and which run was
    // given each. Without a row, it begins from when its bot last changed.
    "CREATE TABLE IF NOT EXISTS automation_candidate_watches(
         automation TEXT NOT NULL REFERENCES automations(id) ON DELETE CASCADE,
         starter INTEGER NOT NULL,
         record TEXT NOT NULL,
         PRIMARY KEY(automation, starter)
     ) STRICT, WITHOUT ROWID",
];

fn statements() -> impl Iterator<Item = &'static str> {
    #[cfg(test)]
    let next = NEXT.with(|next| next.get());
    #[cfg(not(test))]
    let next: &[&str] = &[];
    ADDITIONS.iter().chain(next).copied()
}

/// What each addition is in a store that has it.
pub(super) fn layout() -> Result<Layout, String> {
    statements().map(object).collect()
}

fn object(sql: &'static str) -> Result<Object, String> {
    let tokens = tokens(sql)?;
    let words: Vec<&str> = tokens.iter().take(6).map(String::as_str).collect();
    let (kind, name, table) = match words[..] {
        ["create", "table", name, ..] => ("table", name, name),
        ["create", "index", name, "on", table, ..]
        | ["create", "unique", "index", name, "on", table] => ("index", name, table),
        _ => return Err(format!("not a table or an index: {sql}")),
    };
    Ok((
        Cow::Borrowed(kind),
        Cow::Owned(name.to_owned()),
        Cow::Owned(table.to_owned()),
        Sql(Cow::Borrowed(sql)),
    ))
}

/// Adds those the store doesn't have. Writes nothing to one that has them all.
pub(super) fn add(tx: &Transaction<'_>) -> Result<(), String> {
    statements().try_for_each(|sql| tx.execute_batch(sql).map_err(|error| error.to_string()))
}

/// Notes that this build opens the store, and returns the one that did before,
/// where that was another: it may have changed what an addition is about.
pub(super) fn note_opening(tx: &Transaction<'_>) -> Result<Option<String>, String> {
    let build = crate::version();
    let last: Option<String> = tx
        .query_row("SELECT build FROM last_opened WHERE key = 0", [], |row| {
            row.get(0)
        })
        .optional()
        .map_err(|error| error.to_string())?;
    if last.as_deref() == Some(build) {
        return Ok(None);
    }
    tx.execute(
        "INSERT INTO last_opened(key, build, opened_ms) VALUES (0, ?1, ?2)
         ON CONFLICT(key) DO UPDATE SET build = excluded.build, opened_ms = excluded.opened_ms",
        (build, crate::chat::now_ms().unwrap_or(0)),
    )
    .map_err(|error| error.to_string())?;
    Ok(last)
}

/// Drops every table that schema 72 doesn't know, whichever release added it: a
/// daemon of that schema opens a store only with exactly its own.
pub(super) fn remove(tx: &Transaction<'_>) -> Result<(), String> {
    let published = published_complete_layout(ADDITIONS_SCHEMA - 1)?;
    let mut tables = Vec::new();
    for (kind, name, table, _) in inspect(tx)?.objects {
        if published.iter().any(|(_, _, known, _)| *known == table) {
            continue;
        }
        match kind.as_ref() {
            "table" => tables.push(name),
            // A view stops a column being dropped once a table it reads is gone.
            "view" => tx
                .execute_batch(&format!("DROP VIEW {}", quoted(&name)))
                .map_err(|error| error.to_string())?,
            // Goes with its table.
            _ => {}
        }
    }
    // A table that others refer to can only be dropped after them.
    while !tables.is_empty() {
        let left = tables.len();
        let mut refused = None;
        tables.retain(|name| {
            let dropped = tx.execute_batch(&format!("DROP TABLE IF EXISTS {}", quoted(name)));
            dropped.map_err(|error| refused = Some(error)).is_err()
        });
        if let Some(error) = refused
            && tables.len() == left
        {
            return Err(error.to_string());
        }
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// What a made-up next release adds, while a test runs as that one.
    static NEXT: std::cell::Cell<&'static [&'static str]> = const { std::cell::Cell::new(&[]) };
}

#[cfg(test)]
mod tests;
