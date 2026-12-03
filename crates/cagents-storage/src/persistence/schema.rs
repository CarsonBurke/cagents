//! SQLite schema admission, migrations and shared connection policy.

use super::*;

pub(super) fn configure_connection(connection: &Connection, busy_timeout: Duration) -> Result<()> {
    connection.busy_timeout(busy_timeout)?;
    // `NORMAL` is the documented companion to WAL, and deliberately not `FULL`.
    // Under WAL a commit is durable across an application crash either way: the
    // committed frames are already in the WAL file and the next open replays
    // them. `FULL` only additionally survives a kernel panic or power loss, and
    // it buys that by forcing an fsync on every single commit — which this
    // application performs as often as every 250 ms while the user is simply
    // interacting with the UI. Losing the last quarter second of window layout
    // to a power cut is the right trade; do not "fix" this back to FULL.
    //
    // The two pragmas are coupled: `NORMAL` is only this safe *because* the
    // journal is WAL, so both are verified below rather than assumed.
    connection.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;",
    )?;

    verify_connection_profile(connection)
}

// Read-only verification: never repair a connection while admitting a writer.
fn verify_connection_profile(connection: &Connection) -> Result<()> {
    let foreign_keys: i64 =
        connection.pragma_query_value(None, "foreign_keys", |row| row.get(0))?;
    if foreign_keys != 1 {
        return Err(invalid_state!(
            "SQLite foreign key enforcement could not be enabled"
        ));
    }
    let journal_mode: String =
        connection.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    if !journal_mode.eq_ignore_ascii_case("wal") {
        return Err(invalid_state!(
            "SQLite journal mode is `{journal_mode}`, but write-ahead logging is required"
        ));
    }
    // 0 = OFF, 1 = NORMAL, 2 = FULL, 3 = EXTRA.
    let synchronous: i64 = connection.pragma_query_value(None, "synchronous", |row| row.get(0))?;
    if synchronous != 1 {
        return Err(invalid_state!(
            "SQLite synchronous mode is {synchronous}, but NORMAL (1) is required"
        ));
    }
    Ok(())
}

// Descriptor CAS is a separate UI StateStore writer, not a Host Registry
// transaction. Its already-open connection may have waited behind a newer
// application. Read admission from THIS database under its actual writer
// reservation, before even the idempotent descriptor-return path. Never
// migrate, stamp or repair here. Other StateStore writers are not covered by
// this helper until they explicitly adopt it.
pub(super) fn require_current_descriptor_write(transaction: &Transaction<'_>) -> Result<()> {
    if transaction.transaction_state(Some("main"))? != rusqlite::TransactionState::Write {
        return Err(invalid_state!(
            "Descriptor replacement requires the main StateStore writer reservation"
        ));
    }
    let found: u32 = transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if found > CURRENT_SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchema {
            found,
            supported: CURRENT_SCHEMA_VERSION,
        });
    }
    if found != CURRENT_SCHEMA_VERSION {
        return Err(invalid_state!(
            "Descriptor replacement requires current StateStore schema {CURRENT_SCHEMA_VERSION}, found {found}"
        ));
    }
    verify_connection_profile(transaction)
}

pub(super) fn migrate(connection: &mut Connection) -> Result<()> {
    let current: u32 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if current > CURRENT_SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchema {
            found: current,
            supported: CURRENT_SCHEMA_VERSION,
        });
    }
    if current == CURRENT_SCHEMA_VERSION {
        return Ok(());
    }

    // SQLite cannot alter a CHECK constraint. Rebuild its parent table with
    // foreign keys temporarily disabled outside the transaction, preserving
    // every child row and checking the complete graph before commit.
    connection.pragma_update(None, "foreign_keys", false)?;
    let result = (|| -> Result<()> {
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if current < 1 {
            migrate_to_v1(&transaction)?;
        }
        if current < 2 {
            migrate_to_v2(&transaction)?;
        }
        if current < 3 {
            migrate_to_v3(&transaction)?;
        }
        if current < 4 {
            migrate_to_v4(&transaction)?;
        }
        if current < 5 {
            transaction
                .execute_batch("ALTER TABLE terminal_recipes ADD COLUMN recovery_origin TEXT;")?;
        }
        if current < 6 {
            migrate_to_v6(&transaction)?;
        }
        if current < 7 {
            transaction.execute_batch(
                "ALTER TABLE projects ADD COLUMN kind_json TEXT NOT NULL DEFAULT '\"Git\"';",
            )?;
        }
        if current < 8 {
            transaction.execute_batch(
                "ALTER TABLE terminal_recipes ADD COLUMN owned_codex_listener TEXT;",
            )?;
        }
        if current < 9 {
            transaction.execute_batch(
                "CREATE TABLE review_cache (
                    repository TEXT NOT NULL,
                    number INTEGER NOT NULL CHECK(number > 0),
                    head TEXT NOT NULL,
                    viewer TEXT NOT NULL,
                    record TEXT NOT NULL,
                    saved_ms INTEGER NOT NULL,
                    byte_size INTEGER NOT NULL CHECK(byte_size >= 0),
                    write_epoch TEXT NOT NULL,
                    write_order INTEGER NOT NULL,
                    PRIMARY KEY(repository, number)
                 ) STRICT;
                 CREATE TABLE review_cache_files (
                    repository TEXT NOT NULL,
                    number INTEGER NOT NULL,
                    head TEXT NOT NULL,
                    path TEXT NOT NULL,
                    position INTEGER NOT NULL,
                    entry TEXT NOT NULL,
                    viewed INTEGER NOT NULL CHECK(viewed IN (0, 1)),
                    unverified INTEGER NOT NULL CHECK(unverified IN (0, 1)),
                    PRIMARY KEY(repository, number, head, path),
                    FOREIGN KEY(repository, number) REFERENCES review_cache(repository, number) ON DELETE CASCADE
                 ) STRICT;",
            )?;
        }
        if current < 10 {
            transaction.execute_batch(
                "CREATE TABLE cards_v10 (
                    card_id TEXT PRIMARY KEY NOT NULL,
                    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id),
                    ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
                    generation INTEGER NOT NULL CHECK (generation >= 0),
                    title TEXT NOT NULL,
                    width_fraction REAL NOT NULL CHECK (width_fraction > 0.0),
                    existence_json TEXT NOT NULL,
                    kind_tag TEXT NOT NULL CHECK (kind_tag IN (
                        'terminal', 'chat', 'browser', 'pull_requests', 'repository',
                        'settings', 'accounts', 'automations')),
                    content_json TEXT,
                    updated_at_unix_ms INTEGER NOT NULL,
                    content_hash INTEGER
                 ) STRICT;
                 INSERT INTO cards_v10 SELECT * FROM cards;
                 DROP TABLE cards;
                 ALTER TABLE cards_v10 RENAME TO cards;
                 CREATE INDEX cards_workspace_order_idx ON cards(workspace_id, ordinal);",
            )?;
        }
        if current < 11 {
            transaction
                .execute_batch("ALTER TABLE terminal_recipes ADD COLUMN predecessor TEXT;")?;
        }
        // Version 12 is a reader-admission boundary for payloads in existing
        // columns. The v11 layout needs no additional DDL or data rewrite.
        if current < 13 {
            transaction.execute_batch(
                "CREATE TABLE cards_v13 (
                    card_id TEXT PRIMARY KEY NOT NULL,
                    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id),
                    ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
                    generation INTEGER NOT NULL CHECK (generation >= 0),
                    title TEXT NOT NULL,
                    width_fraction REAL NOT NULL CHECK (width_fraction > 0.0),
                    existence_json TEXT NOT NULL,
                    kind_tag TEXT NOT NULL CHECK (kind_tag IN (
                        'terminal', 'chat', 'browser', 'pull_requests', 'repository',
                        'settings', 'accounts', 'automations', 'work')),
                    content_json TEXT,
                    updated_at_unix_ms INTEGER NOT NULL,
                    content_hash INTEGER
                 ) STRICT;
                 INSERT INTO cards_v13 SELECT * FROM cards;
                 DROP TABLE cards;
                 ALTER TABLE cards_v13 RENAME TO cards;
                 CREATE INDEX cards_workspace_order_idx ON cards(workspace_id, ordinal);",
            )?;
        }
        if current < 14 {
            transaction.execute_batch(
                "CREATE TABLE returned_chat_queues (
                    origin_card_id TEXT NOT NULL REFERENCES cards(card_id) ON DELETE CASCADE,
                    source_terminal_id TEXT NOT NULL,
                    queue_fingerprint BLOB NOT NULL CHECK(length(queue_fingerprint) = 32),
                    PRIMARY KEY(origin_card_id, source_terminal_id, queue_fingerprint)
                 ) STRICT;",
            )?;
        }
        let violation = transaction
            .prepare("PRAGMA foreign_key_check")?
            .query([])?
            .next()?
            .is_some();
        if violation {
            return Err(invalid_state!("migration violates foreign keys"));
        }
        transaction.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)?;
        transaction.commit()?;
        Ok(())
    })();
    connection.pragma_update(None, "foreign_keys", true)?;
    result?;
    Ok(())
}

pub(super) fn migrate_to_v1(transaction: &Transaction<'_>) -> Result<()> {
    transaction.execute_batch(
        "CREATE TABLE metadata (
            key TEXT PRIMARY KEY NOT NULL,
            value TEXT NOT NULL
         ) STRICT;

         CREATE TABLE projects (
            project_id TEXT PRIMARY KEY NOT NULL,
            generation INTEGER NOT NULL CHECK (generation >= 0),
            name TEXT NOT NULL,
            repository_json TEXT NOT NULL,
            existence_json TEXT NOT NULL,
            updated_at_unix_ms INTEGER NOT NULL
         ) STRICT;

         CREATE TABLE worktrees (
            worktree_id TEXT PRIMARY KEY NOT NULL,
            project_id TEXT NOT NULL REFERENCES projects(project_id),
            generation INTEGER NOT NULL CHECK (generation >= 0),
            path_json TEXT NOT NULL,
            branch TEXT,
            existence_json TEXT NOT NULL,
            updated_at_unix_ms INTEGER NOT NULL
         ) STRICT;

         CREATE TABLE workspaces (
            workspace_id TEXT PRIMARY KEY NOT NULL,
            generation INTEGER NOT NULL CHECK (generation >= 0),
            schema_version INTEGER NOT NULL CHECK (schema_version >= 0),
            existence_json TEXT NOT NULL,
            focused_card_id TEXT,
            updated_at_unix_ms INTEGER NOT NULL
         ) STRICT;

         CREATE TABLE cards (
            card_id TEXT PRIMARY KEY NOT NULL,
            workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id),
            ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
            generation INTEGER NOT NULL CHECK (generation >= 0),
            title TEXT NOT NULL,
            width_fraction REAL NOT NULL CHECK (width_fraction > 0.0),
            existence_json TEXT NOT NULL,
            kind_tag TEXT NOT NULL CHECK (
                kind_tag IN ('terminal', 'browser', 'pull_requests', 'repository')
            ),
            content_json TEXT,
            updated_at_unix_ms INTEGER NOT NULL
         ) STRICT;

         CREATE TABLE terminal_recipes (
            terminal_id TEXT PRIMARY KEY NOT NULL,
            card_id TEXT UNIQUE NOT NULL REFERENCES cards(card_id),
            generation INTEGER NOT NULL CHECK (generation >= 0),
            recipe_json TEXT NOT NULL,
            continuity_json TEXT NOT NULL,
            resume_hint TEXT,
            updated_at_unix_ms INTEGER NOT NULL
         ) STRICT;

         CREATE TABLE transcript_metadata (
            terminal_id TEXT PRIMARY KEY NOT NULL REFERENCES terminal_recipes(terminal_id),
            generation INTEGER NOT NULL CHECK (generation >= 0),
            path_json TEXT NOT NULL,
            byte_len INTEGER NOT NULL CHECK (byte_len >= 0),
            durable_offset INTEGER NOT NULL CHECK (durable_offset >= 0),
            updated_at_unix_ms INTEGER NOT NULL
         ) STRICT;

         CREATE TABLE browser_restore (
            browser_id TEXT PRIMARY KEY NOT NULL,
            card_id TEXT UNIQUE NOT NULL REFERENCES cards(card_id),
            generation INTEGER NOT NULL CHECK (generation >= 0),
            current_url TEXT NOT NULL,
            history_json TEXT NOT NULL,
            history_index INTEGER NOT NULL CHECK (history_index >= 0),
            scroll_x REAL NOT NULL,
            scroll_y REAL NOT NULL,
            fidelity TEXT NOT NULL CHECK (fidelity IN ('history_and_scroll', 'url_only')),
            updated_at_unix_ms INTEGER NOT NULL
         ) STRICT;

         CREATE TABLE pending_operations (
            operation_id TEXT PRIMARY KEY NOT NULL,
            entity_kind TEXT NOT NULL,
            entity_id TEXT NOT NULL,
            action TEXT NOT NULL,
            base_generation INTEGER NOT NULL CHECK (base_generation >= 0),
            payload_json TEXT NOT NULL,
            status TEXT NOT NULL CHECK (
                status IN ('pending', 'needs_reconciliation', 'applied', 'rolled_back')
            ),
            created_at_unix_ms INTEGER NOT NULL,
            updated_at_unix_ms INTEGER NOT NULL
         ) STRICT;",
    )?;
    Ok(())
}

pub(super) fn migrate_to_v2(transaction: &Transaction<'_>) -> Result<()> {
    transaction.execute_batch(
        "CREATE INDEX worktrees_project_idx ON worktrees(project_id);
         CREATE INDEX cards_workspace_order_idx ON cards(workspace_id, ordinal);
         CREATE INDEX pending_operations_status_idx
            ON pending_operations(status, created_at_unix_ms);
         CREATE INDEX terminal_recipes_card_idx ON terminal_recipes(card_id);
         CREATE INDEX browser_restore_card_idx ON browser_restore(card_id);",
    )?;
    Ok(())
}

pub(super) fn migrate_to_v3(transaction: &Transaction<'_>) -> Result<()> {
    // `content_hash` fingerprints everything a card write puts in the database
    // (see `card_content_hash`), which is what lets a flush leave an unchanged
    // card's rows alone instead of rewriting them four times a second. Rows
    // written before this migration hash as NULL, which never matches a
    // computed fingerprint, so an upgraded database simply rewrites each card
    // once and is then in the fast path.
    transaction.execute_batch("ALTER TABLE cards ADD COLUMN content_hash INTEGER;")?;
    Ok(())
}

pub(super) fn migrate_to_v4(transaction: &Transaction<'_>) -> Result<()> {
    transaction.execute_batch(
        "CREATE TABLE cards_v4 (
            card_id TEXT PRIMARY KEY NOT NULL,
            workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id),
            ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
            generation INTEGER NOT NULL CHECK (generation >= 0),
            title TEXT NOT NULL,
            width_fraction REAL NOT NULL CHECK (width_fraction > 0.0),
            existence_json TEXT NOT NULL,
            kind_tag TEXT NOT NULL CHECK (
                kind_tag IN ('terminal', 'chat', 'browser', 'pull_requests', 'repository')
            ),
            content_json TEXT,
            updated_at_unix_ms INTEGER NOT NULL,
            content_hash INTEGER
         ) STRICT;
         INSERT INTO cards_v4 SELECT * FROM cards;
         DROP TABLE cards;
         ALTER TABLE cards_v4 RENAME TO cards;
         CREATE INDEX cards_workspace_order_idx ON cards(workspace_id, ordinal);",
    )?;
    Ok(())
}

/// Admits the payload-free utility panes: `settings` and `accounts`. Both are
/// admitted by one rebuild so the accounts pane needs no second migration, and
/// a build that knows the kind can always read a database that holds one.
fn migrate_to_v6(transaction: &Transaction<'_>) -> Result<()> {
    transaction.execute_batch(
        "CREATE TABLE cards_v6 (
            card_id TEXT PRIMARY KEY NOT NULL,
            workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id),
            ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
            generation INTEGER NOT NULL CHECK (generation >= 0),
            title TEXT NOT NULL,
            width_fraction REAL NOT NULL CHECK (width_fraction > 0.0),
            existence_json TEXT NOT NULL,
            kind_tag TEXT NOT NULL CHECK (
                kind_tag IN (
                    'terminal', 'chat', 'browser', 'pull_requests', 'repository',
                    'settings', 'accounts'
                )
            ),
            content_json TEXT,
            updated_at_unix_ms INTEGER NOT NULL,
            content_hash INTEGER
         ) STRICT;
         INSERT INTO cards_v6 SELECT * FROM cards;
         DROP TABLE cards;
         ALTER TABLE cards_v6 RENAME TO cards;
         CREATE INDEX cards_workspace_order_idx ON cards(workspace_id, ordinal);",
    )?;
    Ok(())
}
