//! Published storage for command definitions and approvals.

use rusqlite::Transaction;

#[cfg(test)]
pub(super) const TABLE_NAMES: [&str; 3] = ["commands", "command_revisions", "command_proposals"];

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<(), String> {
    // The deferred current-revision reference lets creation insert both rows
    // in one transaction. Removal keeps revisions addressable by run history.
    tx.execute_batch(
        "CREATE TABLE commands (
             id TEXT PRIMARY KEY,
             name_key TEXT COLLATE NOCASE NOT NULL CHECK(length(name_key) > 0),
             current_revision INTEGER NOT NULL CHECK(current_revision > 0),
             removed INTEGER NOT NULL DEFAULT 0 CHECK(removed IN (0, 1)),
             FOREIGN KEY(id, current_revision) REFERENCES command_revisions(command, revision)
                 DEFERRABLE INITIALLY DEFERRED
         ) STRICT;
         CREATE INDEX listed_commands ON commands(name_key, id) WHERE removed = 0;
         CREATE UNIQUE INDEX command_live_names ON commands(name_key COLLATE NOCASE)
             WHERE removed = 0;
         CREATE TABLE command_revisions (
             command TEXT NOT NULL REFERENCES commands(id),
             revision INTEGER NOT NULL CHECK(revision > 0),
             record TEXT NOT NULL,
             summary TEXT NOT NULL,
             PRIMARY KEY(command, revision)
         ) STRICT;
         CREATE TRIGGER command_revision_immutable BEFORE UPDATE ON command_revisions
         BEGIN SELECT RAISE(ABORT, 'Command revisions are immutable'); END;
         CREATE TABLE command_proposals (
             id TEXT PRIMARY KEY,
             owner TEXT NOT NULL,
             pending INTEGER NOT NULL CHECK(pending IN (0, 1)),
             record TEXT NOT NULL,
             summary TEXT NOT NULL
         ) STRICT;
         CREATE INDEX pending_command_proposals ON command_proposals(id) WHERE pending = 1;
         CREATE INDEX pending_command_proposals_by_owner ON command_proposals(owner, id)
             WHERE pending = 1;
         CREATE TRIGGER resolved_command_proposal_immutable BEFORE UPDATE ON command_proposals
         WHEN OLD.pending = 0
         BEGIN SELECT RAISE(ABORT, 'Resolved command proposals are immutable'); END;",
    )
    .map_err(|error| error.to_string())
}

pub(super) fn downgrade(tx: &Transaction<'_>) -> Result<(), String> {
    let retained: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM commands)
                 OR EXISTS(SELECT 1 FROM command_revisions)
                 OR EXISTS(SELECT 1 FROM command_proposals)",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if retained {
        return Err("Saved command records require a newer installation".into());
    }
    tx.execute_batch(
        "DROP TABLE command_proposals;
         DROP TABLE command_revisions;
         DROP TABLE commands;",
    )
    .map_err(|error| error.to_string())
}
