//! Which session started each terminal an agent spawned, so the agent may go
//! on changing it after a reconnect, a relaunch or a daemon restart. Like
//! session lineages, rows are kept: a closed card can still be relaunched.

use super::Registry;
use crate::agent_execution::Lineage;
use rusqlite::{OptionalExtension, params};

pub(super) fn migrate(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    let current: u32 = tx
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|error| error.to_string())?;
    if current < 6 {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS terminal_owners(
                 lineage TEXT PRIMARY KEY,
                 owner TEXT NOT NULL
             ) STRICT;",
        )
        .map_err(|error| error.to_string())?;
    }
    Ok(())
}

impl Registry {
    /// Records that `owner` started the terminal of `lineage`.
    #[cfg(test)]
    pub(crate) fn own_terminal(&mut self, lineage: Lineage, owner: Lineage) -> Result<(), String> {
        own_terminal_in(&self.db, lineage, owner)
    }

    /// The session lineage that started the terminal of `lineage`, if an
    /// agent did.
    pub(crate) fn terminal_owner(&self, lineage: Lineage) -> Result<Option<Lineage>, String> {
        terminal_owner_in(&self.db, lineage)
    }
}

pub(super) fn terminal_owner_in(
    db: &rusqlite::Connection,
    lineage: Lineage,
) -> Result<Option<Lineage>, String> {
    db.query_row(
        "SELECT owner FROM terminal_owners WHERE lineage = ?1",
        [lineage.to_string()],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(|error| error.to_string())?
    .map(|owner| {
        owner
            .parse()
            .map(Lineage)
            .map_err(|_| format!("stored terminal owner `{owner}` is invalid"))
    })
    .transpose()
}

pub(super) fn own_terminal_in(
    db: &rusqlite::Connection,
    lineage: Lineage,
    owner: Lineage,
) -> Result<(), String> {
    db.execute(
        "INSERT INTO terminal_owners(lineage, owner) VALUES (?1, ?2)
         ON CONFLICT(lineage) DO UPDATE SET owner = excluded.owner",
        params![lineage.to_string(), owner.to_string()],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TerminalId;

    #[test]
    fn an_owner_survives_reopening_the_registry() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("model.sqlite3");
        let mut registry = Registry::at(&path).unwrap();
        let (terminal, owner, later) = (
            Lineage(TerminalId::new()),
            Lineage(TerminalId::new()),
            Lineage(TerminalId::new()),
        );
        assert_eq!(registry.terminal_owner(terminal).unwrap(), None);
        registry.own_terminal(terminal, owner).unwrap();
        drop(registry);
        let mut registry = Registry::at(&path).unwrap();
        assert_eq!(registry.terminal_owner(terminal).unwrap(), Some(owner));
        // A spawn that failed leaves its ID free for whoever starts it next.
        registry.own_terminal(terminal, later).unwrap();
        assert_eq!(registry.terminal_owner(terminal).unwrap(), Some(later));
    }
}
