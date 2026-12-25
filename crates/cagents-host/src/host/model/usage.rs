//! The conversations cagents ran, for the counts of what they used, and where
//! they may have run.
use super::Registry;
use crate::agent::Provider;
use rusqlite::Connection;
use std::{collections::BTreeSet, path::PathBuf};

/// A provider's conversation that a chat, open or closed, ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host) struct Ran {
    pub provider: Provider,
    pub session: String,
    pub title: Option<String>,
    /// Unix milliseconds. `None` for one known only by its pane.
    pub created_ms: Option<i64>,
}

pub(super) fn conversations_ran(db: &Connection) -> Result<Vec<Ran>, String> {
    let mut statement = db
        .prepare_cached(
            "SELECT '\"' || p.provider || '\"', p.provider_session,
                    coalesce(p.user_title, p.agent_title, p.title), NULL
             FROM panes p
             WHERE p.kind = 'chat' AND p.provider IS NOT NULL
                 AND p.provider_session IS NOT NULL
             UNION ALL
             SELECT record -> '$.session.Chat.launch.provider',
                    record ->> '$.session.Chat.launch.session_id',
                    record ->> '$.name', record ->> '$.created_ms'
             FROM agents
             WHERE record ->> '$.session.Chat.launch.session_id' IS NOT NULL",
        )
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get(3)?,
            ))
        })
        .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
        .map_err(|error| error.to_string())?;
    Ok(rows
        .into_iter()
        .filter_map(|(provider, session, title, created_ms)| {
            Some(Ran {
                // One a later version added has no figures here either.
                provider: serde_json::from_str(&provider).ok()?,
                session,
                title: title.filter(|title| !title.is_empty()),
                created_ms,
            })
        })
        .collect())
}

impl Registry {
    /// Every directory a Claude chat may have run in, a project's as its key.
    /// An agent's is kept with it. A chat the person started leaves nothing
    /// once it is closed, so all their projects and checkouts are among them.
    pub(in crate::host) fn claude_directories(&self) -> Result<BTreeSet<PathBuf>, String> {
        self.db
            .prepare(
                "SELECT repository FROM projects
                 UNION SELECT repository FROM closed_projects
                 UNION SELECT checkout FROM channels WHERE checkout IS NOT NULL
                 UNION SELECT worktree FROM view_scopes WHERE worktree IS NOT NULL
                 UNION SELECT descriptor ->> '$.launch.recipe.working_directory'
                     FROM panes WHERE kind = 'chat' AND provider = 'Claude'
                 UNION SELECT record ->> '$.spec.target.directory' FROM agents
                     WHERE record ->> '$.spec.provider' = 'Claude'
                 UNION SELECT record ->> '$.spec.target.repository' FROM agents
                     WHERE record ->> '$.spec.provider' = 'Claude'",
            )
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| row.get::<_, Option<String>>(0))?
                    .filter_map(|row| row.map(|path| path.map(PathBuf::from)).transpose())
                    .collect()
            })
            .map_err(|error| error.to_string())
    }

    #[cfg(test)]
    pub(in crate::host) fn conversations_ran(&self) -> Result<Vec<Ran>, String> {
        conversations_ran(&self.db)
    }
}
