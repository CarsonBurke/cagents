//! The v3 tables are a bounded projection for daemons that can globally
//! prune them. Current daemons operate on the durable tables.

use rusqlite::{Connection, params};

use super::{HAS_PREVIEW, KEYS_PER_SESSION, MAX_SESSIONS};

const NOTICE_COLUMNS: &str = "session, id, event, delivered, acknowledged, ordinal";

pub(super) fn has_durable_notices(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS (SELECT 1 FROM main.sqlite_schema WHERE name = 'attention_notices')",
        [],
        |row| row.get(0),
    )
}

/// Numbers what comes next after all that is there. A repaired journal may have
/// lost how far it had counted, and a number in use is refused.
pub(super) fn count_on(db: &Connection) -> rusqlite::Result<()> {
    if !has_durable_notices(db)? {
        // An earlier version numbered the rows of `seen` itself.
        return Ok(());
    }
    let last: i64 = db.query_row(
        "SELECT max(
            coalesce((SELECT max(seq) FROM sqlite_sequence WHERE name = 'seen'), 0),
            coalesce((SELECT max(ordinal) FROM attention_evidence), 0),
            coalesce((SELECT max(ordinal) FROM attention_notices), 0))",
        [],
        |row| row.get(0),
    )?;
    db.execute("DELETE FROM sqlite_sequence WHERE name = 'seen'", [])?;
    db.execute(
        "INSERT INTO sqlite_sequence (name, seq) VALUES ('seen', ?1)",
        [last],
    )
    .map(drop)
}

pub(super) fn install(db: &Connection) -> rusqlite::Result<()> {
    let migrate = !has_durable_notices(db)?;
    db.execute_batch(&format!(
        "CREATE INDEX IF NOT EXISTS notices_ordinal ON notices(ordinal);
         CREATE INDEX IF NOT EXISTS notices_id ON notices(id);
         CREATE TABLE IF NOT EXISTS attention_notices (
            session TEXT PRIMARY KEY, id TEXT NOT NULL, event TEXT NOT NULL,
            delivered INTEGER NOT NULL, acknowledged INTEGER NOT NULL, ordinal INTEGER NOT NULL,
            desktop_group TEXT
         );
         CREATE INDEX IF NOT EXISTS attention_notices_ordinal ON attention_notices(ordinal);
         CREATE INDEX IF NOT EXISTS attention_notices_id ON attention_notices(id);
         CREATE INDEX IF NOT EXISTS attention_notices_attention ON attention_notices(acknowledged, ordinal DESC);
         CREATE INDEX IF NOT EXISTS attention_notices_other ON attention_notices(ordinal) WHERE instr(session, ':') > 0;
         CREATE INDEX IF NOT EXISTS attention_notices_previews ON attention_notices(session) WHERE {HAS_PREVIEW};
         CREATE TABLE IF NOT EXISTS attention_evidence (
            session TEXT NOT NULL, evidence TEXT NOT NULL, ordinal INTEGER PRIMARY KEY,
            UNIQUE(session, evidence)
         );
         CREATE INDEX IF NOT EXISTS attention_evidence_recent ON attention_evidence(session, ordinal DESC);

         -- This flag is set and cleared within a modern projection write. It
         -- is never committed, even if the writer stops midway through a write.
         CREATE TABLE IF NOT EXISTS attention_projecting (active INTEGER PRIMARY KEY);
         CREATE TRIGGER IF NOT EXISTS attention_seen_duplicate BEFORE INSERT ON seen
            WHEN EXISTS (SELECT 1 FROM attention_evidence
                         WHERE session = NEW.session AND evidence = NEW.evidence)
         BEGIN
            SELECT RAISE(IGNORE);
         END;
         -- Both versions allocate ordinals through v3's AUTOINCREMENT table.
         -- Its INSERT RETURNING still yields the ordinal after this trigger
         -- moves the row to the durable ledger. Legacy pruning only sees v3.
         CREATE TRIGGER IF NOT EXISTS attention_seen_capture AFTER INSERT ON seen
         BEGIN
            INSERT INTO attention_evidence VALUES (NEW.session, NEW.evidence, NEW.ordinal);
            DELETE FROM attention_evidence WHERE session = NEW.session AND ordinal <
                (SELECT ordinal FROM attention_evidence WHERE session = NEW.session
                 ORDER BY ordinal DESC LIMIT 1 OFFSET {keys_offset});
            DELETE FROM seen WHERE ordinal = NEW.ordinal;
         END;

         -- A legacy settled admission uses ON CONFLICT DO NOTHING. An older
         -- notice outside its projection must still count as a conflict.
         CREATE TRIGGER IF NOT EXISTS attention_legacy_settled BEFORE INSERT ON notices
            WHEN NEW.acknowledged AND NOT EXISTS (SELECT 1 FROM attention_projecting)
                AND EXISTS (SELECT 1 FROM attention_notices WHERE session = NEW.session)
         BEGIN
            SELECT RAISE(IGNORE);
         END;
         -- v0.2.4 deletes global overflow one row at a time, oldest last.
         -- Its explicit retire only runs against an already bounded table.
         CREATE TRIGGER IF NOT EXISTS attention_legacy_delete BEFORE DELETE ON notices
            WHEN NOT EXISTS (SELECT 1 FROM attention_projecting)
                AND NOT (OLD.acknowledged = 0 AND instr(OLD.session, ':') = 0
                    AND OLD.ordinal < coalesce(
                        (SELECT ordinal FROM notices ORDER BY ordinal DESC LIMIT 1 OFFSET {projection_offset}),
                        OLD.ordinal))
         BEGIN
            DELETE FROM attention_notices WHERE session = OLD.session;
            DELETE FROM attention_evidence WHERE session = OLD.session;
         END;
         -- Once a row leaves v3, its preview is beyond the legacy privacy
         -- control. Keep the unread identity and retire the private text.
         CREATE TRIGGER IF NOT EXISTS attention_hide_notice AFTER DELETE ON notices
            WHEN EXISTS (SELECT 1 FROM attention_notices WHERE session = OLD.session AND id = OLD.id)
         BEGIN
            INSERT OR IGNORE INTO portal_group_withdrawals
                SELECT id FROM attention_notices WHERE session = OLD.session AND {HAS_PREVIEW};
            INSERT OR IGNORE INTO portal_group_withdrawals
                SELECT desktop_group FROM attention_notices
                WHERE session = OLD.session AND desktop_group IS NOT NULL AND {HAS_PREVIEW};
            UPDATE attention_notices SET event = json_remove(event, '$.content')
                WHERE session = OLD.session AND {HAS_PREVIEW};
            -- v0.2.4 deletes this key only on explicit retirement. The
            -- non-UUID actor cannot participate in a retained-turn fence.
            INSERT INTO retained_attention_turns
                SELECT OLD.session, '', -1, -1 WHERE instr(OLD.session, ':') = 0 AND NOT OLD.acknowledged
                ON CONFLICT(session) DO NOTHING;
         END;
         CREATE TRIGGER IF NOT EXISTS attention_retire_hidden AFTER DELETE ON retained_attention_turns
            WHEN NOT EXISTS (SELECT 1 FROM notices WHERE session = OLD.session)
                AND EXISTS (SELECT 1 FROM attention_notices WHERE session = OLD.session)
         BEGIN
            INSERT OR IGNORE INTO portal_group_withdrawals
                SELECT id FROM attention_notices WHERE session = OLD.session;
            INSERT OR IGNORE INTO portal_group_withdrawals
                SELECT desktop_group FROM attention_notices
                WHERE session = OLD.session AND desktop_group IS NOT NULL;
            DELETE FROM attention_notices WHERE session = OLD.session;
            DELETE FROM attention_evidence WHERE session = OLD.session;
         END;
         CREATE TRIGGER IF NOT EXISTS attention_remove_retire_marker AFTER DELETE ON attention_notices
         BEGIN
            DELETE FROM retained_attention_turns WHERE session = OLD.session AND actor = '';
         END;",
        keys_offset = KEYS_PER_SESSION - 1,
        projection_offset = MAX_SESSIONS - 1,
    ))?;

    for operation in ["INSERT", "UPDATE"] {
        db.execute_batch(&format!(
            "CREATE TRIGGER IF NOT EXISTS attention_legacy_{operation} AFTER {operation} ON notices
                WHEN NOT EXISTS (SELECT 1 FROM attention_projecting)
             BEGIN
                INSERT INTO attention_notices ({NOTICE_COLUMNS}) VALUES
                    (NEW.session, NEW.id, NEW.event, NEW.delivered, NEW.acknowledged, NEW.ordinal)
                ON CONFLICT(session) DO UPDATE SET id = excluded.id, event = excluded.event,
                    delivered = excluded.delivered, acknowledged = excluded.acknowledged,
                    ordinal = excluded.ordinal;
             END;"
        ))?;
    }

    if migrate {
        db.execute_batch(&format!(
            "INSERT INTO attention_notices ({NOTICE_COLUMNS}) SELECT {NOTICE_COLUMNS} FROM notices;
             INSERT INTO attention_evidence SELECT * FROM seen;
             DELETE FROM seen;",
        ))?;
    }
    populate_desktop_groups(db)?;
    refresh_projection(db)?;

    // Only the modern writer emits projection writes from the durable tables.
    // The older daemon owns its projection while running and writes through
    // the persistent triggers above. Rows carrying protocol-315+ variants
    // (`merged-worktree:%`) stay out of v3 `notices` so a rollback daemon
    // never fails to decode them.
    for operation in ["INSERT", "UPDATE"] {
        db.execute_batch(&format!(
            "CREATE TEMP TRIGGER attention_project_{operation} AFTER {operation} ON main.attention_notices
                WHEN NOT EXISTS (SELECT 1 FROM attention_projecting)
                AND NEW.session NOT LIKE 'merged-worktree:%'
                AND NEW.ordinal >= coalesce(
                    (SELECT ordinal FROM notices ORDER BY ordinal DESC LIMIT 1 OFFSET {projection_offset}),
                    NEW.ordinal)
             BEGIN
                INSERT INTO attention_projecting VALUES (1);
                INSERT INTO notices VALUES
                    (NEW.session, NEW.id, NEW.event, NEW.delivered, NEW.acknowledged, NEW.ordinal)
                ON CONFLICT(session) DO UPDATE SET id = excluded.id, event = excluded.event,
                    delivered = excluded.delivered, acknowledged = excluded.acknowledged,
                    ordinal = excluded.ordinal;
                DELETE FROM notices WHERE ordinal <
                    (SELECT ordinal FROM notices ORDER BY ordinal DESC LIMIT 1 OFFSET {projection_offset});
                DELETE FROM attention_projecting;
             END;",
            projection_offset = MAX_SESSIONS - 1,
        ))?;
    }
    db.execute_batch(&format!(
        "CREATE TEMP TRIGGER attention_project_delete AFTER DELETE ON main.attention_notices
            WHEN EXISTS (SELECT 1 FROM notices WHERE session = OLD.session)
         BEGIN
            INSERT INTO attention_projecting VALUES (1);
            DELETE FROM notices WHERE session = OLD.session;
            INSERT INTO notices
                SELECT {NOTICE_COLUMNS} FROM attention_notices n
                WHERE n.session NOT LIKE 'merged-worktree:%'
                  AND NOT EXISTS (SELECT 1 FROM notices WHERE session = n.session)
                ORDER BY n.ordinal DESC LIMIT 1;
            DELETE FROM attention_projecting;
         END;"
    ))
}

fn populate_desktop_groups(db: &Connection) -> rusqlite::Result<()> {
    // Existing v3 previews need a group before the first projection trim.
    // Notices written by v0.2.4 have no stored group until this daemon opens.
    let missing = {
        let mut statement = db.prepare(&format!(
            "SELECT session FROM attention_notices WHERE desktop_group IS NULL AND ({HAS_PREVIEW})"
        ))?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut update =
        db.prepare("UPDATE attention_notices SET desktop_group = ?1 WHERE session = ?2")?;
    for session in missing {
        let group = super::super::batching::desktop_id_for_key(&session);
        update.execute(params![group.to_string(), session])?;
    }
    Ok(())
}

fn refresh_projection(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(&format!(
        "INSERT INTO attention_projecting VALUES (1);
         DELETE FROM notices WHERE session LIKE 'merged-worktree:%';
         DELETE FROM notices WHERE ordinal <
            (SELECT ordinal FROM attention_notices
             WHERE session NOT LIKE 'merged-worktree:%'
             ORDER BY ordinal DESC LIMIT 1 OFFSET {offset});
         INSERT INTO notices
            SELECT {NOTICE_COLUMNS} FROM (
                SELECT {NOTICE_COLUMNS} FROM attention_notices
                WHERE session NOT LIKE 'merged-worktree:%'
                ORDER BY ordinal DESC LIMIT {MAX_SESSIONS}
            ) n
            WHERE NOT EXISTS (SELECT 1 FROM notices WHERE session = n.session);
         DELETE FROM attention_projecting;",
        offset = MAX_SESSIONS - 1,
    ))
}
