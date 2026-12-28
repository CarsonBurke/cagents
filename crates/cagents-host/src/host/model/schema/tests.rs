use super::super::{ReadonlyRegistry, Registry};
use super::*;
use crate::{
    model::{ChannelId, ChannelTitleSource, ProjectKind},
    workspace_model::ModelEdit,
};
use rusqlite::OptionalExtension;
use std::{cell::Cell, rc::Rc, time::Duration};

fn fixture_dir() -> tempfile::TempDir {
    // Normalize only the ambient parent. Paths created inside the fixture
    // remain unchanged so admission still checks their actual spelling.
    let parent = tempfile::env::temp_dir()
        .canonicalize()
        .expect("canonical schema fixture parent");
    tempfile::tempdir_in(parent).expect("schema fixture directory")
}

fn legacy(path: &Path, version: u32) -> (String, ChannelId) {
    let mut db = Connection::open(path).unwrap();
    let tx = db.transaction().unwrap();
    super::super::migrate_through(&tx, 0, version).unwrap();
    let identity = uuid::Uuid::new_v4().to_string();
    let channel = ChannelId::new();
    tx.execute("UPDATE metadata SET identity=?1,sequence=7,next_project_ordinal=11,next_channel_ordinal=12", [&identity]).unwrap();
    tx.execute("INSERT INTO projects(repository,name,ordinal,kind) VALUES('/kept','My project',4,'folder')", []).unwrap();
    if version >= 3 {
        tx.execute("INSERT INTO channels(id,repository,title,ordinal,title_source) VALUES(?1,'/kept','My channel',5,1)", [channel.to_string()]).unwrap();
    } else {
        tx.execute(
            "INSERT INTO channels(id,repository,title,ordinal) VALUES(?1,'/kept','My channel',5)",
            [channel.to_string()],
        )
        .unwrap();
    }
    if (17..27).contains(&version) {
        // As that schema's channel creation did; its opener also repairs a missing home.
        tx.execute("INSERT INTO channel_work_homes(channel,incarnation,repository,title,lifecycle,revision) VALUES(?1,5,'/kept','My channel','active','0')", [channel.to_string()]).unwrap();
    }
    tx.pragma_update(None, "user_version", version).unwrap();
    tx.commit().unwrap();
    (identity, channel)
}
fn bytes(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap()
}
fn wal(path: &Path) -> std::path::PathBuf {
    path.with_file_name(format!(
        "{}-wal",
        path.file_name().unwrap().to_str().unwrap()
    ))
}
fn hook(f: impl FnMut(&str) -> Result<(), String> + 'static) {
    HOOK.with(|h| *h.borrow_mut() = Some(Box::new(f)));
}
struct Clear;
impl Drop for Clear {
    fn drop(&mut self) {
        HOOK.with(|h| *h.borrow_mut() = None);
        FAIL_STEP.with(|s| s.set(None));
    }
}

fn require_layout_of(db: &Connection, version: u32) {
    let actual = inspect(db).unwrap();
    assert_eq!(actual.version, version);
    require_open_layout(&actual).unwrap();
}

/// The store's schema objects with their definitions' tokens, to take apart.
fn token_layout(db: &Connection) -> Vec<(String, String, String, Vec<String>)> {
    inspect(db)
        .unwrap()
        .objects
        .into_iter()
        .map(|(kind, name, table, sql)| {
            (
                kind.into_owned(),
                name.into_owned(),
                table.into_owned(),
                tokens(&sql.0).unwrap(),
            )
        })
        .collect()
}

fn refuse_damaged_twelve(damage: &str, object: &str) {
    let _clear = Clear;
    let dir = fixture_dir();
    let path = dir.path().join("damaged12.sqlite3");
    legacy(&path, 12);
    let db = Connection::open(&path).unwrap();
    db.execute_batch(damage).unwrap();
    drop(db);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    let before = bytes(&path);
    let reached = Rc::new(Cell::new(false));
    let observed = Rc::clone(&reached);
    hook(move |_| {
        observed.set(true);
        Ok(())
    });
    let error = Registry::at(&path)
        .err()
        .expect("published12 damage must refuse");
    assert!(error.contains("published schema 12"), "{error}");
    assert!(
        !reached.get(),
        "refusal must precede the pre-writer inspected checkpoint"
    );
    assert_eq!(
        bytes(&path),
        before,
        "must not recreate objects or mint an identity"
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert!(
        !wal(&path).exists(),
        "refusal must precede persistent WAL conversion"
    );
    let db = connect(&path, true).unwrap();
    assert_eq!(
        db.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))
            .unwrap(),
        12
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name=?1",
            [object],
            |r| r.get::<_, usize>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name='shared_view_terminal_sources'",
            [],
            |r| r.get::<_, usize>(0)
        )
        .unwrap(),
        0
    );
}

#[test]
fn published_twelve_missing_table_refuses_before_writable_admission() {
    refuse_damaged_twelve("DROP TABLE navigation_orders;", "navigation_orders");
}

#[test]
fn published_twelve_missing_index_refuses_before_writable_admission() {
    refuse_damaged_twelve(
        "DROP INDEX channels_by_repository;",
        "channels_by_repository",
    );
}

#[test]
fn published_twelve_missing_metadata_table_cannot_mint_a_new_identity() {
    refuse_damaged_twelve("DROP TABLE metadata;", "metadata");
}

#[test]
fn published_twelve_wal_damage_preserves_primary_wal_and_permissions() {
    let _clear = Clear;
    let dir = fixture_dir();
    let path = dir.path().join("damaged12-wal.sqlite3");
    legacy(&path, 12);
    let writer = connect(&path, false).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=WAL; DROP TABLE navigation_orders;")
        .unwrap();
    drop(writer);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    let before = (bytes(&path), bytes(&wal(&path)));
    assert!(!before.1.is_empty());
    let error = Registry::at(&path)
        .err()
        .expect("published12 WAL damage must refuse");
    assert!(error.contains("published schema 12"), "{error}");
    assert_eq!((bytes(&path), bytes(&wal(&path))), before);
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o640
    );
}

#[test]
fn published_twelve_migrates_to_current_without_historical_terminal_proof() {
    use crate::model::{
        CardId, CardKind, LaunchRecipe, TerminalContinuity, TerminalExit, TerminalId,
        TerminalSession,
    };
    use crate::workspace_model::views::{Pane, Scope};
    let dir = fixture_dir();
    let path = dir.path().join("nonempty12.sqlite3");
    let (identity, channel) = legacy(&path, 12);
    let scope = Scope::Channel(channel);
    let scope_key = serde_json::to_string(&scope).unwrap();
    let recipe = LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: Vec::new(),
        working_directory: "/kept".into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let pane = Pane {
        id: CardId::new(),
        title: "Historical ended terminal".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 1.0,
        scope: Some("/kept".into()),
        kind: CardKind::Terminal(TerminalSession {
            id: TerminalId::new(),
            launch: recipe,
            transcript_path: None,
            resume_hint: None,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            continuity: TerminalContinuity::Exited {
                last_exit: TerminalExit {
                    code: Some(0),
                    signal: None,
                    occurred_at_unix_ms: 1,
                },
            },
        }),
    };
    let panes = serde_json::to_string(&vec![pane.clone()]).unwrap();
    let db = Connection::open(&path).unwrap();
    db.execute(
        "INSERT INTO shared_view_scopes(scope,channel) VALUES(?1,?2)",
        rusqlite::params![scope_key, channel.to_string()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO shared_views VALUES(?1,9,?2,'[]')",
        rusqlite::params![scope_key, panes],
    )
    .unwrap();
    db.execute(
        "INSERT INTO shared_view_panes VALUES(?1,?2)",
        rusqlite::params![pane.id.to_string(), scope_key],
    )
    .unwrap();
    drop(db);
    let registry = Registry::at(&path).unwrap();
    require_current(&registry.db).unwrap();
    let model = registry.model().unwrap();
    assert_eq!(model.identity.to_string(), identity);
    // New source bindings advance the watermark once, fencing old gestures.
    assert_eq!(model.sequence, 8);
    assert_eq!(model.channels[0].id, channel);
    let view = model.views.iter().find(|view| view.scope == scope).unwrap();
    assert_eq!(view.revision, 9);
    assert_eq!(view.panes, vec![pane]);
    assert_eq!(
        registry
            .db
            .query_row(
                "SELECT count(*) FROM shared_view_terminal_sources",
                [],
                |r| r.get::<_, usize>(0)
            )
            .unwrap(),
        0,
        "old ended descriptors cannot invent source provenance"
    );
    assert_eq!(
        registry
            .db
            .pragma_query_value(None, "foreign_keys", |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        registry
            .db
            .pragma_query_value(None, "synchronous", |r| r.get::<_, i64>(0))
            .unwrap(),
        2
    );
    drop(registry);
    assert_eq!(Registry::at(&path).unwrap().model().unwrap(), model);
}

#[test]
fn published_thirteen_missing_provenance_is_not_recreated() {
    let dir = fixture_dir();
    let path = dir.path().join("damaged13.sqlite3");
    legacy(&path, 13);
    let db = Connection::open(&path).unwrap();
    db.execute_batch("DROP TABLE shared_view_terminal_sources;")
        .unwrap();
    drop(db);
    let before = bytes(&path);
    assert!(
        Registry::at(&path)
            .err()
            .unwrap()
            .contains("published schema 13")
    );
    assert_eq!(bytes(&path), before);
    assert!(!wal(&path).exists());
}

#[test]
fn published_native_actor_layout_damage_refuses_before_writable_admission() {
    let _clear = Clear;
    for (version, damage) in [
        (14, "DROP TABLE native_actor_cursors;"),
        (
            14,
            "ALTER TABLE native_actor_cursors RENAME COLUMN digest TO changed_digest;",
        ),
        (15, "DROP TABLE native_actor_retirements;"),
        (16, "DROP TABLE automation_lifecycle;"),
        (16, "DROP INDEX automation_lifecycle_scoped;"),
        (22, "DROP TABLE automation_precheck_history_cleanup;"),
        (24, "DROP TABLE console_relaunches;"),
        (25, "DROP TABLE session_channels;"),
        (26, "DROP TABLE terminal_pane_bindings;"),
        (28, "DROP TABLE pane_chat_starts;"),
        (28, "DROP TABLE pane_chat_allocations;"),
        (29, "DROP TABLE deleted_channels;"),
        (30, "ALTER TABLE channels DROP COLUMN checkout;"),
        (22, "DROP TABLE automation_retired_manual_requests;"),
        (22, "DROP INDEX automation_removed_history;"),
        (22, "DROP INDEX automation_firing_successors;"),
        (
            22,
            "DROP INDEX automation_firing_successors; ALTER TABLE automation_firings DROP COLUMN previous_firing;",
        ),
        (17, "DROP TABLE channel_work_operations;"),
        (17, "DROP TABLE channel_work_entries;"),
        (17, "DROP TABLE channel_work_homes;"),
        (18, "DROP TABLE channel_work_placement_epochs;"),
        (18, "DROP TABLE channel_work_placement_clock;"),
        (19, "DROP TABLE automation_notifications;"),
        (
            19,
            "ALTER TABLE automation_notifications RENAME COLUMN sequence TO changed_sequence;",
        ),
        (
            19,
            "ALTER TABLE automation_notifications ADD COLUMN unknown_payload TEXT;",
        ),
        (
            18,
            "ALTER TABLE channel_work_placement_clock RENAME COLUMN last_epoch TO changed_epoch;",
        ),
        (
            18,
            "ALTER TABLE channel_work_placement_epochs RENAME COLUMN epoch TO changed_epoch;",
        ),
        (17, "DROP INDEX channel_work_entries_order;"),
        (
            17,
            "ALTER TABLE channel_work_entries RENAME COLUMN bucket TO wrong_bucket;",
        ),
        (21, "DROP TABLE automation_run_attention;"),
        (
            21,
            "ALTER TABLE automation_run_attention ADD COLUMN unexpected_payload TEXT;",
        ),
        (
            21,
            "DROP TABLE automation_run_attention;
                  CREATE TABLE automation_run_attention(ordinal INTEGER PRIMARY KEY AUTOINCREMENT,
                      run TEXT NOT NULL,revision TEXT NOT NULL,event TEXT NOT NULL) STRICT;",
        ),
        (
            21,
            "ALTER TABLE automation_run_attention RENAME COLUMN revision TO changed_revision;",
        ),
        (
            15,
            "ALTER TABLE native_actor_ownerships ADD COLUMN foreign_payload TEXT;",
        ),
    ] {
        let dir = fixture_dir();
        let path = dir.path().join("damaged-native-actor.sqlite3");
        legacy(&path, version);
        Connection::open(&path)
            .unwrap()
            .execute_batch(damage)
            .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let before = bytes(&path);
        let reached = Rc::new(Cell::new(false));
        let observed = Rc::clone(&reached);
        hook(move |_| {
            observed.set(true);
            Ok(())
        });
        let error = Registry::at(&path)
            .err()
            .expect("damaged published layout must refuse");
        HOOK.with(|h| *h.borrow_mut() = None);
        assert!(
            error.contains(&format!("published schema {version}")),
            "{error}"
        );
        assert!(!reached.get(), "damage reached writable admission");
        assert_eq!(bytes(&path), before);
        assert!(!wal(&path).exists());
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }
}

#[test]
fn native_actor_schema_generations_preserve_existing_receipts_on_upgrade_and_reopen() {
    for version in [13, 14, 15, 16, 17, 18] {
        let dir = fixture_dir();
        let path = dir.path().join("native-actor-generations.sqlite3");
        legacy(&path, version);
        let db = Connection::open(&path).unwrap();
        let tables = inspect(&db).unwrap().objects;
        assert_eq!(
            tables
                .iter()
                .any(|object| object.1 == "native_actor_cursors"),
            version >= 14
        );
        assert_eq!(
            tables
                .iter()
                .any(|object| object.1 == "native_actor_ownerships"),
            version >= 15
        );
        assert_eq!(
            tables
                .iter()
                .any(|object| object.1 == "native_actor_retirements"),
            version >= 15
        );
        if version >= 14 {
            db.execute(
                "INSERT INTO native_actor_cursors VALUES('actor','original owner',9,x'0001ff')",
                [],
            )
            .unwrap();
        }
        if version >= 15 {
            db.execute(
                "INSERT INTO native_actor_ownerships VALUES('actor','original ownership')",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT INTO native_actor_retirements VALUES('actor','original retirement')",
                [],
            )
            .unwrap();
        }
        drop(db);
        for _ in 0..2 {
            let registry = Registry::at(&path).unwrap();
            require_current(&registry.db).unwrap();
            if version >= 14 {
                let receipt: (String, u64, Vec<u8>) = registry.db.query_row("SELECT owner,sequence,digest FROM native_actor_cursors WHERE actor='actor'", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
                assert_eq!(receipt, ("original owner".into(), 9, vec![0, 1, 255]));
            }
            if version >= 15 {
                let receipts: (String, String) = registry.db.query_row("SELECT ownership,receipt FROM native_actor_ownerships JOIN native_actor_retirements USING(actor) WHERE actor='actor'", [], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
                assert_eq!(
                    receipts,
                    ("original ownership".into(), "original retirement".into())
                );
            }
        }
    }
}

#[test]
fn every_published_version_preserves_nonempty_model_identity_and_ordinals() {
    for version in 0..=SCHEMA_VERSION {
        let dir = fixture_dir();
        let path = dir.path().join("registry.sqlite3");
        let (identity, channel) = legacy(&path, version);
        let registry = Registry::at(&path).unwrap_or_else(|e| panic!("version {version}: {e}"));
        let model = registry.model().unwrap();
        assert_eq!(model.identity.to_string(), identity);
        assert_eq!(model.sequence, 7);
        assert_eq!(model.projects[0].name, "My project");
        assert_eq!(model.projects[0].kind, ProjectKind::Folder);
        assert_eq!(model.projects[0].ordinal, 4);
        assert_eq!(model.channels[0].id, channel);
        assert_eq!(model.channels[0].title, "My channel");
        assert_eq!(model.channels[0].ordinal, 5);
        let ordinals: (i64, i64) = registry
            .db
            .query_row(
                "SELECT next_project_ordinal,next_channel_ordinal FROM metadata",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(ordinals, (11, 12));
        require_current(&registry.db).unwrap();
        drop(registry);
        assert_eq!(Registry::at(&path).unwrap().model().unwrap(), model);
    }
}

/// Identical text is admitted without being tokenized, so a published
/// definition that has no tokens would no longer be refused.
#[test]
fn every_published_definition_has_tokens() {
    for version in OLDEST_PUBLISHED..=SCHEMA_VERSION {
        let complete = published_complete_layout(version).unwrap();
        let legacy_kind = published_legacy_kind_layout(version).unwrap();
        for layout in [complete, legacy_kind] {
            require_tokens(layout).unwrap_or_else(|e| panic!("version {version}: {e}"));
        }
    }
}

/// A new store skips the published steps, so it has to be what they make of an
/// empty one, down to the rows they start it with.
#[test]
fn a_new_store_is_what_every_migration_makes_of_an_empty_one() {
    /// Every table's rows, but for the identity and the key each store draws.
    fn contents(tx: &Transaction<'_>) -> Vec<(String, Vec<Vec<rusqlite::types::Value>>)> {
        tx.execute_batch(
            "UPDATE metadata SET identity=''; UPDATE mailbox_key SET secret=zeroblob(32);",
        )
        .unwrap();
        let mut tables = tx
            .prepare("SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name")
            .unwrap();
        let tables = tables.query_map([], |row| row.get(0)).unwrap();
        tables
            .map(|table: rusqlite::Result<String>| {
                let table = table.unwrap();
                let mut rows = tx.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
                let columns = rows.column_count();
                let rows = rows
                    .query_map([], |row| {
                        (0..columns).map(|column| row.get(column)).collect()
                    })
                    .unwrap()
                    .map(Result::unwrap)
                    .collect();
                (table, rows)
            })
            .collect()
    }
    let mut created = Connection::open_in_memory().unwrap();
    let created = created.transaction().unwrap();
    super::super::create(&created).unwrap();
    let mut migrated = Connection::open_in_memory().unwrap();
    let migrated = migrated.transaction().unwrap();
    reference_migration(&migrated, SCHEMA_VERSION).unwrap();

    let text = |tx: &Transaction<'_>| -> Vec<_> {
        let objects = inspect(tx).unwrap().objects.into_iter();
        objects
            .map(|(kind, name, table, sql)| (kind, name, table, sql.0))
            .collect()
    };
    assert_eq!(text(&created), text(&migrated));
    let (created, migrated) = (contents(&created), contents(&migrated));
    assert!(migrated.iter().any(|(_, rows)| !rows.is_empty()));
    assert_eq!(created, migrated);
}

#[test]
fn static_current_layout_matches_reference_migration() {
    for version in [ADDITIONS_SCHEMA - 1, SCHEMA_VERSION] {
        let mut reference = Connection::open_in_memory().unwrap();
        let tx = reference.transaction().unwrap();
        reference_migration(&tx, version).unwrap();
        let expected = inspect(&tx).unwrap().objects;
        let actual = published_complete_layout(version).unwrap();
        assert!(
            actual.iter().all(|(kind, name, table, sql)| {
                matches!(kind, Cow::Borrowed(_))
                    && matches!(name, Cow::Borrowed(_))
                    && matches!(table, Cow::Borrowed(_))
                    && matches!(sql.0, Cow::Borrowed(_))
            }),
            "version {version} must use the static compiled layout"
        );
        assert_eq!(actual.len(), expected.len(), "version {version}");
        for (static_object, reference_object) in actual.iter().zip(&expected) {
            assert_eq!(
                (
                    static_object.0.as_ref(),
                    static_object.1.as_ref(),
                    static_object.2.as_ref(),
                    static_object.3.0.as_ref(),
                ),
                (
                    reference_object.0.as_ref(),
                    reference_object.1.as_ref(),
                    reference_object.2.as_ref(),
                    reference_object.3.0.as_ref(),
                ),
                "version {version}: {} {}",
                reference_object.0,
                reference_object.1
            );
        }
    }
}

#[test]
fn console_schema24_preserves_published23_and_round_trips_through22() {
    let directory = fixture_dir();
    let path = directory.path().join("console-schema24.sqlite3");
    let (identity, channel) = legacy(&path, 23);
    let retired = crate::model::CardId::new();
    let operation = uuid::Uuid::new_v4();
    let db = Connection::open(&path).unwrap();
    db.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
    require_layout_of(&db, 23);
    assert!(
        !inspect(&db)
            .unwrap()
            .objects
            .iter()
            .any(|o| o.1 == "console_relaunches")
    );
    assert!(inspect(&db).unwrap().objects.iter().any(|o| o.1 == "panes"));
    db.execute(
        "INSERT INTO view_scopes(channel,revision) VALUES(?1,19)",
        [channel.to_string()],
    )
    .unwrap();
    let scope = db.last_insert_rowid();
    db.execute("UPDATE view_revision_clock SET last=19 WHERE id=1", [])
        .unwrap();
    db.execute(
        "INSERT INTO retired_panes(scope,pane,ordinal,retired_at_unix_ms) VALUES(?1,?2,0,123)",
        rusqlite::params![scope, retired.to_string()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO view_operations(operation,scope,applied_at_unix_ms) VALUES(?1,?2,124)",
        rusqlite::params![operation.to_string(), scope],
    )
    .unwrap();
    let expected = super::super::views::read(&db, &channel.into()).unwrap();
    drop(db);

    let registry = Registry::at(&path).unwrap();
    require_current(&registry.db).unwrap();
    assert_eq!(inspect(&registry.db).unwrap().version, SCHEMA_VERSION);
    assert_eq!(registry.model().unwrap().identity.to_string(), identity);
    assert_eq!(
        super::super::views::read(&registry.db, &channel.into()).unwrap(),
        expected
    );
    assert_eq!(
        registry
            .db
            .query_row("SELECT count(*) FROM console_relaunches", [], |row| row
                .get::<_, u64>(0))
            .unwrap(),
        0
    );
    drop(registry);

    assert_eq!(downgrade(&path, 23).unwrap(), Some(SCHEMA_VERSION));
    let db = Connection::open(&path).unwrap();
    require_layout_of(&db, 23);
    assert_eq!(inspect(&db).unwrap().version, 23);
    assert_eq!(
        super::super::views::read(&db, &channel.into()).unwrap(),
        expected
    );
    assert!(
        !inspect(&db)
            .unwrap()
            .objects
            .iter()
            .any(|o| o.1 == "console_relaunches")
    );
    drop(db);

    assert_eq!(downgrade(&path, 22).unwrap(), Some(23));
    let db = Connection::open(&path).unwrap();
    require_layout_of(&db, 22);
    assert_eq!(
        db.query_row(
            "SELECT operation FROM shared_view_edits WHERE operation=?1",
            [operation.to_string()],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        operation.to_string()
    );
    drop(db);
    let registry = Registry::at(&path).unwrap();
    require_current(&registry.db).unwrap();
    assert_eq!(registry.model().unwrap().identity.to_string(), identity);
    assert_eq!(
        super::super::views::read(&registry.db, &channel.into()).unwrap(),
        expected
    );
}

#[test]
fn console_recovery_records_refuse_downgrade_without_changing_evidence() {
    for target in [22, 23] {
        let directory = fixture_dir();
        let path = directory.path().join("retained-console.sqlite3");
        legacy(&path, 24);
        let db = Connection::open(&path).unwrap();
        // Even opaque recovery evidence must be retained, not decoded or
        // discarded by a schema conversion. Keep its actual FK parents.
        db.execute_batch("PRAGMA foreign_keys=ON;
                INSERT INTO native_actor_ownerships(actor,ownership) VALUES('actor','original ownership');
                INSERT INTO agents(id,origin,record,closed) VALUES('agent','local','{}',0);
                INSERT INTO console_relaunches(actor,agent,record) VALUES('actor','agent','original console recovery');").unwrap();
        let before = inspect(&db).unwrap();
        drop(db);
        let original = bytes(&path);
        assert!(
            downgrade(&path, target)
                .unwrap_err()
                .contains("Console recovery records remain")
        );
        assert_eq!(bytes(&path), original);
        let db = Connection::open(&path).unwrap();
        assert_eq!(inspect(&db).unwrap(), before);
        assert_eq!(
            db.query_row(
                "SELECT record FROM console_relaunches WHERE actor='actor'",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "original console recovery"
        );
        assert_eq!(
            db.query_row("PRAGMA foreign_key_check", [], |_| Ok(()))
                .optional()
                .unwrap(),
            None
        );
    }
}

#[test]
fn published_eighteen_adds_only_empty_attention_outbox_and_preserves_audit() {
    use crate::{
        agent::Provider,
        agent_execution::{Spec, Surface, Target},
        automations::{
            Definition, DirectoryIdentity, LifecycleCause, Schedule, SchedulePattern, SessionMode,
        },
    };
    let directory = fixture_dir();
    let path = directory.path().join("attention18.sqlite3");
    let (identity, channel) = legacy(&path, 18);
    let mut db = Connection::open(&path).unwrap();
    // Use the published predecessor's transaction writers. No outbox DDL,
    // schema-admission bypass or live scheduler/provider is needed.
    let tx = db.transaction().unwrap();
    let automation = super::super::automations::create_automation_in(
        &tx,
        Definition {
            name: "Preserved private name".into(),
            prompt: "Preserved private prompt".into(),
            agent: Spec {
                provider: Provider::Codex,
                account: None,
                target: Target {
                    repository: "/kept".into(),
                    directory: "/kept".into(),
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            },
            when: crate::automations::When::Schedule(Schedule {
                pattern: SchedulePattern::Daily { hour: 9, minute: 0 },
                timezone: "UTC".into(),
            }),
            builtin: None,
            bot: Default::default(),
            visibility: None,
            session_mode: SessionMode::Reuse,
            reuse_minutes: None,
            account_chosen: false,
            command: None,
            precheck: None,
        },
        100,
        DirectoryIdentity {
            device: 1,
            inode: 1,
        },
        None,
    )
    .unwrap();
    // A historical actionable cause is retained audit, not fresh attention.
    super::super::automation_audit::record(&tx, &automation, LifecycleCause::ProjectClosed, None)
        .unwrap();
    tx.commit().unwrap();
    // Schema 23 replaces the view tables and repoints the terminal sources
    // at `panes`; `require_current` already holds those objects to the
    // published 23 layout. Schema 24 adds the empty console recovery ledger;
    // this comparison covers every other predecessor object.
    let replaced_views = [
        "shared_view_scopes",
        "shared_views",
        "shared_view_panes",
        "shared_view_edits",
        "shared_view_terminal_sources",
    ];
    let normalized_views = [
        "view_scopes",
        "view_revision_clock",
        "panes",
        "retired_panes",
        "view_operations",
        "shared_view_terminal_sources",
    ];
    let mut old_layout = token_layout(&db);
    old_layout.retain(|object| {
        !replaced_views.contains(&object.2.as_str()) && !object.2.starts_with("channel_work_")
    });
    let audit_rows = |db: &Connection| {
        db.prepare("SELECT sequence,automation,repository,record FROM automation_lifecycle ORDER BY sequence")
            .unwrap()
            .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    let historical = audit_rows(&db);
    assert_eq!(historical.len(), 2);
    assert!(
        !old_layout
            .iter()
            .any(|object| object.1 == "automation_notifications")
    );
    drop(db);
    for _ in 0..2 {
        let registry = Registry::at(&path).unwrap();
        require_current(&registry.db).unwrap();
        assert_eq!(inspect(&registry.db).unwrap().version, SCHEMA_VERSION);
        let mut inventory = token_layout(&registry.db);
        inventory.retain(|object| !normalized_views.contains(&object.2.as_str()));
        let additions = additions::layout().unwrap();
        inventory.retain(|object| additions.iter().all(|addition| addition.2 != object.2));
        let outbox = inventory
            .iter()
            .position(|object| object.1 == "automation_notifications")
            .unwrap();
        assert_eq!(
            inventory.remove(outbox),
            (
                "table".into(),
                "automation_notifications".into(),
                "automation_notifications".into(),
                tokens(super::super::automation_notifications::SCHEMA_SQL).unwrap(),
            )
        );
        // This current opener also applies retention20, run-attention21,
        // history22, the empty console recovery ledger24, session
        // channel history25 and source bindings26, schema 27 drops
        // channel work, schema 28 adds private pane chat ownership,
        // schema 29 retains explicitly deleted channel identities, and
        // schema 30 records each channel's checkout, and schema 31 adds
        // indexes for mailbox run receipts and unfinished runs. Schema 32
        // keeps automation attention resolution outside the bounded audit.
        // Schema 35 records later chat replacements in a separate table.
        // Schema 38 indexes consoles by provider session ID, schema 39
        // records agent browser panes, schema 40 records the agent
        // runs an update stops or carries, and schema 41 those that
        // carry on a turn an update stopped. Schema 42 remembers which
        // local draft each first send consumed. Schema 47 records prepared
        // and refused resumes separately from first-send candidates.
        // Schema 48 indexes the allocations a pane has held.
        // Schema 49 records the sequence of each active project close.
        // Schema 50 indexes the retained actor census by allocation and
        // boot. Schema 51 marks a channel internal. Schema 52 records
        // the allocations a new local draft replaced. Schemas 53 and 54
        // keep pane and operation identities after scope deletion.
        // Schemas 55 and 56 track automatic panes and chat takeover.
        // Schema 57 adds the live-agent view and ends browser ownership
        // when a run archives. Schema 58 records which linked computer's
        // session each peer lineage is, so its mail is carried there.
        // Schema 59 keeps agents' names for panes and channels.
        // Schema 60 records what an automation's event gave its firing,
        // which built-in default an automation is, and what automations
        // answering permission prompts decided. Schema 61 changes only
        // names.
        // Admit only those known objects here; every predecessor object
        // and the exact lifecycle outbox assertion stay intact.
        let retention_names = [
            "terminal_retention_pins",
            "shared_terminal_retention_pins",
            "shared_terminal_retention_by_terminal",
            "automation_run_attention",
            "automation_precheck_history_cleanup",
            "automation_retired_manual_requests",
            "automation_removed_history",
            "automation_firing_successors",
            "console_relaunches",
            "session_channels",
            "terminal_pane_bindings",
            "pane_chat_starts",
            "pane_chat_allocations",
            "pane_chat_allocations_by_pane",
            "project_close_sequences",
            "local_pane_chat_drafts",
            "pane_chat_prepared_resumes",
            "local_pane_chat_replacements",
            "scope_retired_panes",
            "detached_view_operations",
            "deleted_channels",
            "agent_runs_by_message",
            "agent_runs_unfinished_by_agent",
            "agent_consoles_by_provider_id",
            "agent_run_continuations",
            "agent_run_update_suspensions",
            "agent_run_update_suspension_ends",
            "agent_run_update_resumptions",
            "agent_run_update_resumption_ends",
            "agent_run_update_forgone",
            "agent_run_update_forgone_ends",
            "agent_run_limits",
            "chat_limit_waits",
            "chat_owed_modes",
            "chat_accounts_left",
            "automation_sign_in_waits",
            "automation_sign_in_notices",
            "agent_run_limit_ends",
            "automation_attention_resolution",
            "session_lineage_predecessors",
            "project_order",
            "chat_pane_successions",
            "browser_owners",
            "browser_owners_by_lineage",
            "browser_closes",
            "browser_owners_end_closed_agent",
            "browser_owners_end_rebound_agent",
            "browser_owners_end_deleted_agent",
            "browser_owners_end_left_lineage",
            "browser_owners_keep_close",
            "native_actor_ownerships_by_allocation",
            "native_actor_ownerships_by_boot",
            "automation_auto_panes",
            "automation_detached_agents",
            "automation_workspace_panes",
            "agents_in_workspace",
            "browser_owners_end_archived_agent",
            "live_agents",
            "device_peer_lineages",
            "device_peer_lineages_by_peer",
            "device_lineages",
            "automations_by_builtin",
            "automation_prompt_decisions",
            "automation_prompt_decisions_by_time",
            "automation_prompt_decisions_by_session",
            "automation_prompt_decisions_by_automation",
            "automation_prompt_settled",
            "automation_prompt_opt_outs",
            "automation_builtins_added",
            "automation_merge_arms",
            "automation_merge_starts",
            "automation_steward_queue",
            "automation_merge_arm_added",
            "automation_merge_arm",
            "automation_merge_disarm",
        ];
        for name in retention_names {
            let index = inventory
                .iter()
                .position(|object| object.1 == name)
                .unwrap();
            inventory.remove(index);
        }
        // Schemas 44 and 46 add command definitions, proposals and runs.
        let command_tables = super::super::command_schema::TABLE_NAMES;
        inventory.retain(|object| {
            !command_tables.contains(&object.2.as_str())
                && !super::super::COMMAND_RUNTIME_TABLES.contains(&object.2.as_str())
                && object.1 != "command_run_activity"
        });
        for table in [
            "terminal_retention_pins",
            "shared_terminal_retention_pins",
            "automation_run_attention",
            "automation_precheck_history_cleanup",
            "automation_retired_manual_requests",
            "automation_auto_panes",
            "automation_detached_agents",
            "console_relaunches",
            "session_channels",
            "terminal_pane_bindings",
            "pane_chat_starts",
            "pane_chat_allocations",
            "project_close_sequences",
            "local_pane_chat_drafts",
            "pane_chat_prepared_resumes",
            "local_pane_chat_replacements",
            "scope_retired_panes",
            "detached_view_operations",
            "deleted_channels",
            "chat_pane_successions",
            "agent_run_continuations",
            "browser_owners",
            "browser_closes",
            "agent_run_update_suspensions",
            "agent_run_update_resumptions",
            "agent_run_update_forgone",
            "agent_run_limits",
            "chat_limit_waits",
            "chat_accounts_left",
            "automation_sign_in_waits",
            "automation_sign_in_notices",
            "device_peer_lineages",
            "device_lineages",
            "automation_prompt_decisions",
            "automation_prompt_settled",
            "automation_prompt_opt_outs",
            "automation_builtins_added",
            "automation_merge_arms",
            "automation_merge_starts",
            "automation_steward_queue",
        ]
        .into_iter()
        .chain(command_tables)
        {
            assert_eq!(
                registry
                    .db
                    .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row
                        .get::<_, u32>(0))
                    .unwrap(),
                0
            );
        }
        // An older store owes no mode. Its chats are only noted as such.
        assert!(registry.owed_modes().unwrap().is_empty());
        // These migrations extend existing tables. Strip the exact
        // added columns and compare the remaining published DDL.
        use super::super::native_actor_retirement::{CENSUS_ALLOCATION, CENSUS_BOOT};
        let census_allocation = format!(", {CENSUS_ALLOCATION}");
        let census_boot = format!(", {CENSUS_BOOT}");
        for (table, added) in [
            (
                "agents",
                ", workspace_visible INTEGER NOT NULL DEFAULT 1 CHECK(workspace_visible IN (0,1))",
            ),
            ("agent_runs", ", stop_asked INTEGER NOT NULL DEFAULT 0"),
            ("agent_policies", ", permission_mode TEXT"),
            (
                "agent_policies",
                ", sandbox INTEGER CHECK(sandbox IN (0,1,2))",
            ),
            (
                "agent_policies",
                ", within_lead INTEGER CHECK(within_lead IN (0,1))",
            ),
            ("automation_firings", ", previous_firing TEXT"),
            ("automation_firings", ", input TEXT"),
            ("automations", ", builtin TEXT"),
            (
                "automation_firings",
                ", auto_open INTEGER CHECK(auto_open IN (0,1))",
            ),
            ("channels", ", checkout TEXT"),
            ("channels", ", internal INTEGER NOT NULL DEFAULT 0"),
            ("channels", ", agent_title TEXT"),
            ("channels", ", creator_lineage TEXT"),
            ("messages", ", delivery_claim BLOB"),
            ("messages", ", exact_recipient TEXT"),
            ("messages", ", sender_device TEXT"),
            ("messages", ", carried_from TEXT"),
            ("native_actor_ownerships", census_allocation.as_str()),
            ("native_actor_ownerships", census_boot.as_str()),
        ] {
            let ddl = &mut inventory
                .iter_mut()
                .find(|object| object.1 == table)
                .unwrap()
                .3;
            let column = tokens(added).unwrap();
            let start = ddl
                .windows(column.len())
                .position(|tokens| tokens == column)
                .unwrap();
            ddl.drain(start..start + column.len());
        }
        assert_eq!(
            inventory, old_layout,
            "other schema objects must match the published predecessor exactly"
        );
        assert!(
            registry
                .pending_automation_notifications(100)
                .unwrap()
                .is_empty(),
            "migration must not backfill even an actionable historical audit cause"
        );
        assert_eq!(audit_rows(&registry.db), historical);
        assert_eq!(registry.automation(automation.id).unwrap(), automation);
        let model = registry.model().unwrap();
        assert_eq!(model.identity.to_string(), identity);
        assert_eq!(model.sequence, 7);
        assert_eq!(model.projects[0].ordinal, 4);
        assert_eq!(model.channels[0].id, channel);
        assert_eq!(model.channels[0].ordinal, 5);
    }
}

#[test]
fn failed_eighteen_to_nineteen_rolls_back_outbox_and_published_header() {
    let _clear = Clear;
    let directory = fixture_dir();
    let path = directory.path().join("attention18-rollback.sqlite3");
    let (identity, channel) = legacy(&path, 18);
    let before = bytes(&path);
    let old_layout = inspect(&Connection::open(&path).unwrap()).unwrap();
    FAIL_STEP.with(|step| step.set(Some(19)));
    let error = Registry::at(&path).err().expect("injected step19 failure");
    FAIL_STEP.with(|step| step.set(None));
    assert!(error.contains("failure at 19"), "{error}");
    assert_eq!(bytes(&path), before);
    assert!(!wal(&path).exists());
    let db = Connection::open(&path).unwrap();
    assert_eq!(inspect(&db).unwrap(), old_layout);
    assert_eq!(old_layout.version, 18);
    assert!(
        !old_layout
            .objects
            .iter()
            .any(|object| object.1 == "automation_notifications")
    );
    drop(db);
    let registry = Registry::at(&path).unwrap();
    require_current(&registry.db).unwrap();
    let model = registry.model().unwrap();
    assert_eq!(model.identity.to_string(), identity);
    assert_eq!(model.sequence, 7);
    assert_eq!(model.channels[0].id, channel);
    assert!(
        registry
            .pending_automation_notifications(100)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn failed_twenty_six_to_twenty_seven_keeps_published_history_and_header() {
    let _clear = Clear;
    let directory = fixture_dir();
    let path = directory.path().join("channel-work26-rollback.sqlite3");
    legacy(&path, 26);
    let db = Connection::open(&path).unwrap();
    db.execute("INSERT INTO channel_work_entries(channel,incarnation,target,entry,bucket,sequence) SELECT channel,incarnation,'pr','{}','history',1 FROM channel_work_homes", []).unwrap();
    let old_layout = inspect(&db).unwrap();
    drop(db);
    let before = bytes(&path);
    FAIL_STEP.with(|step| step.set(Some(27)));
    let error = Registry::at(&path)
        .err()
        .expect("injected schema27 failure");
    FAIL_STEP.with(|step| step.set(None));
    assert!(error.contains("failure at 27"), "{error}");
    assert_eq!(bytes(&path), before);
    let db = Connection::open(&path).unwrap();
    assert_eq!(inspect(&db).unwrap(), old_layout);
    assert_eq!(
        db.query_row("SELECT count(*) FROM channel_work_entries", [], |row| row
            .get::<_, i64>(
            0
        ))
        .unwrap(),
        1
    );
    drop(db);
    let registry = Registry::at(&path).unwrap();
    require_current(&registry.db).unwrap();
    assert_eq!(inspect(&registry.db).unwrap().version, SCHEMA_VERSION);
}

#[test]
fn published_twenty_six_upgrade_drops_channel_work_and_keeps_its_channel() {
    let _clear = Clear;
    let directory = fixture_dir();
    let path = directory.path().join("channel-work26.sqlite3");
    let (identity, channel) = legacy(&path, 26);
    // Declarations, their receipts and placement epochs, as schema 26
    // stored them. Nothing reads them any more.
    let db = Connection::open(&path).unwrap();
    db.execute_batch(&format!(
        "INSERT INTO channel_work_entries(channel,incarnation,target,entry,bucket,sequence)
                 VALUES('{channel}',5,'pr','{{}}','ongoing',1);
             INSERT INTO channel_work_operations(operation,channel,incarnation,record)
                 VALUES('{operation}','{channel}',5,'{{}}');
             INSERT INTO channel_work_placement_epochs(pane,epoch) VALUES('{pane}',1);
             UPDATE channel_work_placement_clock SET last_epoch=1 WHERE id=1;",
        operation = uuid::Uuid::new_v4(),
        pane = crate::model::CardId::new(),
    ))
    .unwrap();
    drop(db);

    let registry = Registry::at(&path).unwrap();
    assert_eq!(inspect(&registry.db).unwrap().version, SCHEMA_VERSION);
    let tables: Vec<String> = registry
        .db
        .prepare("SELECT name FROM sqlite_schema WHERE name GLOB 'channel_work*'")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert!(tables.is_empty(), "{tables:?}");
    let model = registry.model().unwrap();
    assert_eq!(model.identity.to_string(), identity);
    assert_eq!(model.sequence, 7, "dropping channel work is no model edit");
    let kept = model.channel(channel).unwrap();
    assert_eq!((kept.ordinal, kept.title.as_str()), (5, "My channel"));
    drop(registry);
    let mut registry = Registry::at(&path).unwrap();
    assert_eq!(registry.model().unwrap(), model);
    // Its declarations no longer keep the emptied channel.
    let scope = crate::workspace_model::views::Scope::Channel(channel);
    let retire = ModelEdit::RetireEmptyChannel {
        home: crate::workspace_model::ChannelIncarnation {
            registry: model.identity,
            channel,
            creation_ordinal: 5,
        },
        expected_view_revision: registry.view_revision(&scope).unwrap(),
    };
    assert!(registry.apply(&retire).unwrap().changed);
    assert!(registry.model().unwrap().channel(channel).is_none());
}

#[test]
fn legacy_view_conversion_preserves_consumed_rows_and_rejects_unknown_shapes() {
    let _clear = Clear;
    // Synthesized compatibility fixture for the actual version-eight
    // reader; the old version-seven CREATE writer is not in Git history.
    let dir = fixture_dir();
    let path = dir.path().join("legacy7.sqlite3");
    let (_, channel) = legacy(&path, 6);
    let db = Connection::open(&path).unwrap();
    db.execute_batch("CREATE TABLE workspace_views(channel TEXT PRIMARY KEY REFERENCES channels(id),revision INTEGER NOT NULL,panes TEXT NOT NULL,retired TEXT NOT NULL) STRICT;
            CREATE TABLE workspace_view_panes(id TEXT PRIMARY KEY,channel TEXT NOT NULL REFERENCES workspace_views(channel)) STRICT;
            CREATE TABLE workspace_view_edits(operation TEXT PRIMARY KEY,channel TEXT NOT NULL REFERENCES workspace_views(channel)) STRICT;
            PRAGMA user_version=7;").unwrap();
    db.execute(
        "INSERT INTO workspace_views VALUES(?1,9,'[]','[\"00000000-0000-4000-8000-000000000071\"]')",
        [channel.to_string()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO workspace_view_panes VALUES('pane',?1)",
        [channel.to_string()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO workspace_view_edits VALUES('edit',?1)",
        [channel.to_string()],
    )
    .unwrap();
    drop(db);
    let original = bytes(&path);
    FAIL_STEP.with(|s| s.set(Some(8)));
    assert!(Registry::at(&path).err().unwrap().contains("failure at 8"));
    FAIL_STEP.with(|s| s.set(None));
    assert_eq!(
        bytes(&path),
        original,
        "converted legacy rows must roll back with the failed migration"
    );
    let registry = Registry::at(&path).unwrap();
    let view = super::super::views::read(
        &registry.db,
        &crate::workspace_model::views::Scope::Channel(channel),
    )
    .unwrap();
    assert_eq!(view.revision, 9);
    assert!(view.panes.is_empty());
    assert_eq!(
        view.retired,
        vec!["00000000-0000-4000-8000-000000000071".parse().unwrap()]
    );
    assert_eq!(
        registry
            .db
            .query_row(
                "SELECT s.channel FROM view_operations o JOIN view_scopes s ON s.id = o.scope
                     WHERE o.operation = 'edit'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        channel.to_string()
    );
    // The legacy index named a pane no view held; nothing open is lost
    // when the converted store forgets it.
    assert_eq!(
        registry
            .db
            .query_row("SELECT count(*) FROM panes", [], |r| r.get::<_, u32>(0))
            .unwrap(),
        0
    );
    assert!(
        !inspect(&registry.db)
            .unwrap()
            .objects
            .iter()
            .any(|o| o.1.starts_with("workspace_view"))
    );
    drop(registry);
    let malformed = dir.path().join("unknown7.sqlite3");
    legacy(&malformed, 7);
    Connection::open(&malformed)
        .unwrap()
        .execute_batch("CREATE INDEX future_shape ON projects(name);")
        .unwrap();
    let before = bytes(&malformed);
    assert!(Registry::at(&malformed).is_err());
    assert_eq!(bytes(&malformed), before);
}

#[test]
fn unknown_legacy_view_columns_indexes_and_triggers_are_not_dropped() {
    for extra in [
        "ALTER TABLE workspace_views ADD COLUMN secret TEXT; UPDATE workspace_views SET secret='keep me';",
        "CREATE INDEX unknown_legacy_index ON workspace_views(revision);",
        "CREATE TRIGGER unknown_legacy_trigger BEFORE DELETE ON workspace_views BEGIN SELECT RAISE(ABORT, 'keep'); END;",
    ] {
        let dir = fixture_dir();
        let path = dir.path().join("unknown-legacy.sqlite3");
        let (_, channel) = legacy(&path, 6);
        let db = Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE workspace_views(channel TEXT PRIMARY KEY REFERENCES channels(id),revision INTEGER NOT NULL,panes TEXT NOT NULL,retired TEXT NOT NULL) STRICT;
            CREATE TABLE workspace_view_panes(id TEXT PRIMARY KEY,channel TEXT NOT NULL REFERENCES workspace_views(channel)) STRICT;
            CREATE TABLE workspace_view_edits(operation TEXT PRIMARY KEY,channel TEXT NOT NULL REFERENCES workspace_views(channel)) STRICT;
            PRAGMA user_version=7;").unwrap();
        db.execute(
            "INSERT INTO workspace_views VALUES(?1,9,'[]','[]')",
            [channel.to_string()],
        )
        .unwrap();
        db.execute_batch(extra).unwrap();
        drop(db);
        let before = bytes(&path);
        assert!(
            Registry::at(&path)
                .err()
                .unwrap()
                .contains("unsupported legacy")
        );
        assert_eq!(bytes(&path), before);
    }
}

#[test]
fn published_twenty_run_attention_failure_rolls_back_before_retry() {
    let _clear = Clear;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention21-rollback.sqlite3");
    let (identity, channel) = legacy(&path, 20);
    let before = bytes(&path);
    FAIL_STEP.with(|step| step.set(Some(21)));
    let error = Registry::at(&path)
        .err()
        .expect("injected21 failure must refuse");
    FAIL_STEP.with(|step| step.set(None));
    assert!(
        error.contains("injected migration failure at 21"),
        "{error}"
    );
    assert_eq!(bytes(&path), before);
    assert!(!wal(&path).exists());
    let db = Connection::open(&path).unwrap();
    assert_eq!(
        db.pragma_query_value::<u32, _>(None, "user_version", |row| row.get(0))
            .unwrap(),
        20
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name='automation_run_attention'",
            [],
            |row| row.get::<_, u64>(0)
        )
        .unwrap(),
        0
    );
    drop(db);
    let registry = Registry::at(&path).unwrap();
    assert_eq!(registry.model().unwrap().identity.to_string(), identity);
    assert_eq!(
        registry.model().unwrap().channel(channel).unwrap().ordinal,
        5
    );
    assert!(
        registry
            .pending_automation_attention(100)
            .unwrap()
            .is_empty()
    );
    require_current(&registry.db).unwrap();
    drop(registry);
    assert!(
        Registry::at(&path)
            .unwrap()
            .pending_automation_attention(100)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn published_forty_three_adds_empty_command_tables_and_can_downgrade() {
    let directory = fixture_dir();
    let path = directory.path().join("commands44.sqlite3");
    let (identity, channel) = legacy(&path, 43);
    let previous_layout = inspect(&connect(&path, true).unwrap()).unwrap().objects;
    let registry = Registry::at(&path).unwrap();
    require_current(&registry.db).unwrap();
    for table in super::super::command_schema::TABLE_NAMES {
        assert_eq!(
            registry
                .db
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0,
            "{table}"
        );
    }
    let model = registry.model().unwrap();
    assert_eq!(model.identity.to_string(), identity);
    assert_eq!(model.channel(channel).unwrap().title, "My channel");
    drop(registry);

    assert_eq!(downgrade(&path, 43).unwrap(), Some(SCHEMA_VERSION));
    let previous = inspect(&connect(&path, true).unwrap()).unwrap();
    assert_eq!(previous.version, 43);
    assert_eq!(previous.objects, previous_layout);
    assert_eq!(Registry::at(&path).unwrap().model().unwrap(), model);
}

#[test]
fn published_forty_eight_seeds_active_project_closes_after_downgrade() {
    use crate::workspace_model::ModelEdit;

    let directory = fixture_dir();
    let path = directory.path().join("closed-project.sqlite3");
    let mut registry = Registry::at(&path).unwrap();
    let repository = directory.path().join("project");
    registry
        .apply(&ModelEdit::CloseProject {
            repository: repository.clone(),
        })
        .unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: directory.path().join("unrelated"),
            name: "Unrelated".into(),
            kind: crate::model::ProjectKind::Folder,
        })
        .unwrap();
    let expected = registry.model().unwrap();
    drop(registry);

    assert_eq!(downgrade(&path, 48).unwrap(), Some(SCHEMA_VERSION));
    assert_eq!(stored_version(&path).unwrap(), Some(48));
    let registry = Registry::at(&path).unwrap();
    assert_eq!(registry.model().unwrap(), expected);
    let sequence: u64 = registry
        .db
        .query_row(
            "SELECT close_sequence FROM project_close_sequences WHERE repository=?1",
            [repository.to_str().unwrap()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(sequence, expected.sequence);
}

/// A daemon from before agents' names keeps each one it can show as the
/// name someone gave, where no person's name hid it.
#[test]
fn published_fifty_eight_keeps_agents_names_it_could_show() {
    use crate::model::{CardId, CardKind, ChannelId, ChannelTitleSource};
    use crate::workspace_model::{
        ModelEdit,
        views::{Pane, Scope},
    };

    let directory = fixture_dir();
    let path = directory.path().join("agent-names.sqlite3");
    let mut registry = Registry::at(&path).unwrap();
    let repository = directory.path().join("project");
    registry
        .apply(&ModelEdit::OpenProject {
            repository: repository.clone(),
            name: "Project".into(),
            kind: crate::model::ProjectKind::Folder,
        })
        .unwrap();
    let (agents, persons) = (ChannelId::new(), ChannelId::new());
    for (id, title, source) in [
        (agents, "Conversation's", ChannelTitleSource::Prompt),
        (persons, "Person's", ChannelTitleSource::Manual),
    ] {
        registry
            .apply(&ModelEdit::CreateChannel {
                id,
                repository: repository.clone(),
                title: title.into(),
                title_source: source,
                checkout: None,
            })
            .unwrap();
        registry
            .apply(&ModelEdit::AgentRetitleChannel {
                id,
                title: "Agent's".into(),
            })
            .unwrap();
    }
    let pane = |user_title: Option<&str>| Pane {
        id: CardId::new(),
        title: "Own".into(),
        user_title: user_title.map(Into::into),
        agent_title: Some("Agent's".into()),
        pending_terminal_start: false,
        width_fraction: 0.5,
        kind: CardKind::Browser(crate::model::BrowserSession {
            id: crate::model::BrowserId::new(),
            current_url: "https://example.com".parse().unwrap(),
            history: vec![],
            history_index: 0,
            scroll_x: 0.,
            scroll_y: 0.,
            fidelity: crate::model::BrowserRestoreFidelity::UrlOnly,
        }),
        scope: None,
    };
    let (named_by_agent, named_by_person) = (pane(None), pane(Some("Person's")));
    registry
        .apply(&ModelEdit::SeedView {
            scope: Scope::Channel(agents),
            panes: vec![named_by_agent.clone(), named_by_person.clone()],
            closed: vec![],
        })
        .unwrap();
    drop(registry);

    assert_eq!(downgrade(&path, 58).unwrap(), Some(SCHEMA_VERSION));
    assert_eq!(stored_version(&path).unwrap(), Some(58));
    let db = Connection::open(&path).unwrap();
    let channel = |id: ChannelId| -> (String, i64) {
        db.query_row(
            "SELECT title, title_source FROM channels WHERE id=?1",
            [id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    };
    let manual = ChannelTitleSource::Manual as i64;
    assert_eq!(channel(agents), ("Agent's".into(), manual));
    assert_eq!(channel(persons), ("Person's".into(), manual));
    let user_title = |pane: &Pane| -> Option<String> {
        db.query_row(
            "SELECT user_title FROM panes WHERE id=?1",
            [pane.id.to_string()],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(user_title(&named_by_agent).as_deref(), Some("Agent's"));
    assert_eq!(user_title(&named_by_person).as_deref(), Some("Person's"));
}

#[test]
fn command_schema_preserves_immutable_records_through_downgrade() {
    let directory = fixture_dir();
    let path = directory.path().join("saved-commands44.sqlite3");
    let mut registry = Registry::at(&path).unwrap();
    let tx = registry.db.transaction().unwrap();
    tx.execute(
        "INSERT INTO commands(id,name_key,current_revision) VALUES('build','build',1)",
        [],
    )
    .unwrap();
    assert!(tx.commit().is_err(), "a command needs its current revision");

    let tx = registry.db.transaction().unwrap();
    tx.execute_batch(
        "INSERT INTO commands(id,name_key,current_revision) VALUES('build','build',1);
             INSERT INTO command_revisions VALUES('build',1,'{}','{}');
             INSERT INTO command_proposals VALUES('proposal','owner',1,'{}','{}');
             UPDATE command_proposals SET pending=0, record='resolved' WHERE id='proposal';",
    )
    .unwrap();
    tx.commit().unwrap();
    drop(registry);

    assert_eq!(downgrade(&path, 44).unwrap(), Some(SCHEMA_VERSION));
    assert_eq!(stored_version(&path).unwrap(), Some(44));
    assert_eq!(downgrade(&path, 42).unwrap(), Some(44));
    assert_eq!(stored_version(&path).unwrap(), Some(42));
    let registry = Registry::at(&path).unwrap();
    for sql in [
        "UPDATE command_revisions SET record='retry' WHERE command='build'",
        "UPDATE command_proposals SET record='retry' WHERE id='proposal'",
        "UPDATE command_proposals SET pending=1 WHERE id='proposal'",
    ] {
        let error = registry.db.execute(sql, []).unwrap_err().to_string();
        assert!(error.contains("are immutable"), "{error}");
    }
    require_current(&registry.db).unwrap();
}

#[test]
fn command_archive_publication_and_restore_failures_keep_the_authoritative_copy() {
    let _clear = Clear;
    let directory = fixture_dir();
    let path = directory.path().join("workspace.sqlite3");
    legacy(&path, 44);
    let db = connect(&path, false).unwrap();
    db.execute(
        "INSERT INTO command_proposals VALUES('proposal','owner',1,'{}','{}')",
        [],
    )
    .unwrap();
    drop(db);

    let archive = directory
        .path()
        .join("workspace.sqlite3.command-definitions-rollback.json");
    std::fs::create_dir(&archive).unwrap();
    assert!(
        downgrade(&path, 43)
            .unwrap_err()
            .contains("Cannot preserve saved commands")
    );
    assert_eq!(stored_version(&path).unwrap(), Some(44));
    std::fs::remove_dir(&archive).unwrap();
    hook(|phase| {
        if phase == "commands_preserved" {
            return Err("injected after archive publication".into());
        }
        Ok(())
    });
    assert_eq!(
        downgrade(&path, 43).unwrap_err(),
        "injected after archive publication"
    );
    assert!(archive.is_file());
    assert_eq!(
        std::fs::metadata(&archive).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let db = connect(&path, false).unwrap();
    let pending: i64 = db
        .query_row("SELECT pending FROM command_proposals", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(pending, 1);
    db.execute(
        "UPDATE command_proposals SET pending=0,record='resolved'",
        [],
    )
    .unwrap();
    drop(db);

    HOOK.with(|hook| *hook.borrow_mut() = None);
    assert_eq!(downgrade(&path, 43).unwrap(), Some(44));
    let hidden = archive.with_extension("held");
    std::fs::rename(&archive, &hidden).unwrap();
    assert!(
        Registry::at(&path)
            .err()
            .unwrap()
            .contains("Cannot restore saved commands")
    );
    assert_eq!(stored_version(&path).unwrap(), Some(43));
    std::fs::rename(hidden, &archive).unwrap();

    // An interim installation can upgrade the schema without knowing
    // about the archive. Its schema header alone cannot release custody.
    let mut db = connect(&path, false).unwrap();
    let tx = db.transaction().unwrap();
    super::super::migrate_through(&tx, 43, SCHEMA_VERSION).unwrap();
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)
        .unwrap();
    tx.commit().unwrap();
    drop(db);
    let registry = Registry::at(&path).unwrap();
    assert_eq!(
        registry
            .db
            .query_row("SELECT record FROM command_proposals", [], |row| row
                .get::<_, String>(0))
            .unwrap(),
        "resolved"
    );
    assert!(!archive.exists());
}

#[test]
fn command_names_are_unique_until_the_command_is_removed() {
    let directory = fixture_dir();
    let path = directory.path().join("command-names44.sqlite3");
    let mut registry = Registry::at(&path).unwrap();
    let tx = registry.db.transaction().unwrap();
    tx.execute_batch(
        "INSERT INTO commands(id,name_key,current_revision) VALUES('first','build',1);
             INSERT INTO command_revisions VALUES('first',1,'{}','{}');",
    )
    .unwrap();
    assert!(
        tx.execute(
            "INSERT INTO commands(id,name_key,current_revision) VALUES('second','Build',1)",
            [],
        )
        .unwrap_err()
        .to_string()
        .contains("UNIQUE constraint failed: commands.name_key")
    );
    tx.execute_batch(
        "UPDATE commands SET removed=1 WHERE id='first';
             INSERT INTO commands(id,name_key,current_revision) VALUES('second','Build',1);
             INSERT INTO command_revisions VALUES('second',1,'{}','{}');",
    )
    .unwrap();
    tx.commit().unwrap();
}

#[test]
fn each_actual_migration_failure_rolls_back_all_prior_steps_and_header() {
    let _clear = Clear;
    for step in [
        1, 2, 3, 4, 5, 6, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26,
        27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49,
        50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69, 70, 71, 72,
        73,
    ] {
        let dir = fixture_dir();
        let path = dir.path().join("rollback.sqlite3");
        legacy(&path, 0);
        let before = bytes(&path);
        FAIL_STEP.with(|s| s.set(Some(step)));
        let error = Registry::at(&path).err().expect("injected failure");
        FAIL_STEP.with(|s| s.set(None));
        assert!(error.contains(&format!("failure at {step}")), "{error}");
        assert_eq!(
            bytes(&path),
            before,
            "migration {step} published partial bytes"
        );
        let db = Connection::open(&path).unwrap();
        assert_eq!(inspect(&db).unwrap().version, 0);
        assert_eq!(
            db.query_row("SELECT name FROM projects", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "My project"
        );
    }
}

#[test]
fn future_delete_and_wal_refusal_preserves_database_and_wal_bytes() {
    let dir = fixture_dir();
    let delete = dir.path().join("future-delete.sqlite3");
    legacy(&delete, 12);
    let db = Connection::open(&delete).unwrap();
    db.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
        .unwrap();
    drop(db);
    std::fs::set_permissions(&delete, std::fs::Permissions::from_mode(0o640)).unwrap();
    let before = bytes(&delete);
    let refusal = format!(
        "workspace registry schema {} is newer than supported schema {SCHEMA_VERSION}",
        SCHEMA_VERSION + 1
    );
    assert_eq!(Registry::at(&delete).err().as_ref(), Some(&refusal));
    assert_eq!(
        Registry::newer_schema_at(&delete).unwrap(),
        Some(SCHEMA_VERSION + 1)
    );
    assert_eq!(bytes(&delete), before);
    assert_eq!(
        std::fs::metadata(&delete).unwrap().permissions().mode() & 0o777,
        0o640
    );
    let path = dir.path().join("future-wal.sqlite3");
    let registry = Registry::at(&path).unwrap();
    assert_eq!(Registry::newer_schema_at(&path).unwrap(), None);
    let writer = connect(&path, false).unwrap();
    writer
        .execute_batch(&format!(
            "PRAGMA user_version={}; INSERT INTO projects VALUES('/future','Future',1,'git');",
            SCHEMA_VERSION + 1
        ))
        .unwrap();
    drop(registry);
    drop(writer);
    let original = bytes(&path);
    let original_wal = bytes(&wal(&path));
    assert!(!original_wal.is_empty());
    assert_eq!(Registry::at(&path).err(), Some(refusal));
    assert_eq!(bytes(&path), original);
    assert_eq!(bytes(&wal(&path)), original_wal);
}

#[test]
fn unjournaled_wal_refusal_preserves_absent_sidecars_and_literal_filename() {
    #[cfg(target_os = "linux")]
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::MetadataExt;
    for future in [false, true] {
        let dir = fixture_dir();
        // Path components must reach SQLite as literal filename data.
        #[cfg(target_os = "linux")]
        let name = std::ffi::OsString::from_vec(b"refusal ?#%\xff.sqlite3".to_vec());
        #[cfg(target_os = "macos")]
        let name = "refusal ?#%é.sqlite3";
        let path = dir.path().join(name);
        drop(Registry::at(&path).unwrap());
        let db = Connection::open(&path).unwrap();
        if future {
            db.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
                .unwrap();
        } else {
            db.execute_batch("CREATE INDEX unknown_refusal ON projects(name);")
                .unwrap();
        }
        // A normal last SQLite close checkpoints and removes the sidecars,
        // leaving the persistent WAL-mode header in the original database.
        drop(db);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let original = bytes(&path);
        let metadata = std::fs::metadata(&path).unwrap();
        let sidecars = ["-wal", "-shm", "-journal"].map(|suffix| {
            let mut name = path.as_os_str().to_os_string();
            name.push(suffix);
            std::path::PathBuf::from(name)
        });
        assert_eq!(&original[18..20], &[2, 2], "actual WAL-mode header");
        assert!(sidecars.iter().all(|sidecar| !sidecar.exists()));
        let error = Registry::at(&path).err().expect("must refuse");
        assert!(
            if future {
                error.contains("newer")
            } else {
                error.contains("layout does not match published schema")
            },
            "{error}"
        );
        assert_eq!(bytes(&path), original);
        let after = std::fs::metadata(&path).unwrap();
        assert_eq!((after.dev(), after.ino()), (metadata.dev(), metadata.ino()));
        assert_eq!(after.permissions().mode() & 0o777, 0o640);
        assert!(sidecars.iter().all(|sidecar| !sidecar.exists()));
    }
}

#[test]
fn immutable_precheck_cannot_admit_a_later_writer_or_new_wal() {
    let _clear = Clear;
    for future in [false, true] {
        let dir = fixture_dir();
        let path = dir.path().join("prechecked.sqlite3");
        drop(Registry::at(&path).unwrap());
        // Prepare a current WAL database without sidecars, just as after
        // an external writer's ordinary last close.
        let db = Connection::open(&path).unwrap();
        assert_eq!(
            db.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .unwrap(),
            SCHEMA_VERSION
        );
        drop(db);
        assert!(!wal(&path).exists());
        let saved = Rc::new(std::cell::RefCell::new(None));
        let observed = Rc::clone(&saved);
        let target = path.clone();
        hook(move |stage| {
            if stage == "prechecked" {
                let writer = connect(&target, false)?;
                if future {
                    writer
                        .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
                        .map_err(|error| error.to_string())?;
                } else {
                    writer
                        .execute_batch("CREATE INDEX concurrent_unknown ON projects(name);")
                        .map_err(|error| error.to_string())?;
                }
                drop(writer);
                *observed.borrow_mut() = Some((bytes(&target), bytes(&wal(&target))));
            }
            Ok(())
        });
        let error = Registry::at(&path)
            .err()
            .expect("immutable precheck must never authorize a later writer");
        HOOK.with(|hook| *hook.borrow_mut() = None);
        assert!(
            if future {
                error.contains("newer")
            } else {
                error.contains("layout does not match published schema")
            },
            "{error}"
        );
        let (original, original_wal) = saved.borrow_mut().take().unwrap();
        assert!(!original_wal.is_empty(), "actual newly created WAL");
        assert_eq!(bytes(&path), original);
        assert_eq!(bytes(&wal(&path)), original_wal);
    }
}

#[test]
fn authoritative_writer_rejects_concurrent_header_and_layout_changes() {
    let _clear = Clear;
    for change in [
        format!("PRAGMA user_version={};", SCHEMA_VERSION + 1),
        "ALTER TABLE projects RENAME COLUMN name TO nameifnotexists;".into(),
    ] {
        let dir = fixture_dir();
        let path = dir.path().join("stale-wal.sqlite3");
        drop(Registry::at(&path).unwrap());
        let saved = Rc::new(std::cell::RefCell::new(None));
        let observed = Rc::clone(&saved);
        let target = path.clone();
        hook(move |stage| {
            if stage == "inspected" {
                let writer = connect(&target, false)?;
                writer.execute_batch(&change).map_err(|e| e.to_string())?;
                drop(writer);
                *observed.borrow_mut() = Some((bytes(&target), bytes(&wal(&target))));
            }
            Ok(())
        });
        let error = Registry::at(&path)
            .err()
            .expect("stale inspection must refuse");
        HOOK.with(|h| *h.borrow_mut() = None);
        assert!(
            error.contains("newer") || error.contains("changed"),
            "{error}"
        );
        let (original, original_wal) = saved.borrow_mut().take().unwrap();
        assert_eq!(bytes(&path), original);
        assert_eq!(bytes(&wal(&path)), original_wal);
    }
}

#[test]
fn current_delete_writer_lock_spans_commit_and_persistent_wal_conversion() {
    let _clear = Clear;
    let dir = fixture_dir();
    let path = dir.path().join("current-delete.sqlite3");
    legacy(&path, 12);
    let observed = Rc::new(Cell::new(0));
    let flag = Rc::clone(&observed);
    let target = path.clone();
    hook(move |stage| {
        if matches!(stage, "committed" | "normal_before_wal") {
            let writer = connect(&target, false)?;
            writer
                .busy_timeout(Duration::ZERO)
                .map_err(|e| e.to_string())?;
            let error = writer
                .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
                .expect_err("future writer must remain excluded after COMMIT");
            assert!(
                matches!(error,rusqlite::Error::SqliteFailure(ref code,_) if matches!(code.code,rusqlite::ErrorCode::DatabaseBusy|rusqlite::ErrorCode::DatabaseLocked)),
                "{error}"
            );
            flag.set(flag.get() + 1);
        }
        Ok(())
    });
    let mut registry = Registry::at(&path).unwrap();
    HOOK.with(|h| *h.borrow_mut() = None);
    assert_eq!(
        observed.get(),
        2,
        "both conversion boundaries must exclude writers"
    );
    require_current(&registry.db).unwrap();
    assert_eq!(
        registry
            .db
            .pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))
            .unwrap(),
        "wal"
    );
    // Exclusive mode was released after configuration, not held forever.
    let writer = connect(&path, false).unwrap();
    writer
        .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
        .unwrap();
    assert!(
        registry
            .apply(&ModelEdit::OpenProject {
                repository: "/late".into(),
                name: "Late".into(),
                kind: ProjectKind::Git
            })
            .is_err()
    );
}

#[test]
fn wal_opener_has_no_persistent_configuration_after_migration_commit() {
    let _clear = Clear;
    let dir = fixture_dir();
    let path = dir.path().join("current-wal.sqlite3");
    drop(Registry::at(&path).unwrap());
    let saved = Rc::new(std::cell::RefCell::new(None));
    let observed = Rc::clone(&saved);
    let target = path.clone();
    hook(move |stage| {
        if stage == "committed" {
            let writer = connect(&target, false)?;
            writer.execute_batch(&format!("PRAGMA user_version={}; INSERT INTO projects VALUES('/future','Future',1,'git');", SCHEMA_VERSION + 1)).map_err(|e|e.to_string())?;
            drop(writer);
            *observed.borrow_mut() = Some((bytes(&target), bytes(&wal(&target))));
        }
        Ok(())
    });
    // Admission linearizes at COMMIT. A later writer may advance it, but
    // this old handle must perform no persistent configuration afterwards.
    let mut registry = Registry::at(&path).unwrap();
    HOOK.with(|h| *h.borrow_mut() = None);
    let (original, original_wal) = saved.borrow_mut().take().unwrap();
    assert_eq!(bytes(&path), original);
    assert_eq!(bytes(&wal(&path)), original_wal);
    assert!(
        registry
            .apply(&ModelEdit::CloseProject {
                repository: "/future".into()
            })
            .is_err()
    );
    drop(registry);
    assert_eq!(bytes(&path), original);
    assert_eq!(bytes(&wal(&path)), original_wal);
}

#[test]
fn retained_outer_edits_refuse_future_or_unknown_layout_before_dml() {
    for change in [
        format!("PRAGMA user_version={};", SCHEMA_VERSION + 1),
        "ALTER TABLE projects RENAME COLUMN name TO nameifnotexists;".into(),
    ] {
        let dir = fixture_dir();
        let path = dir.path().join("outer.sqlite3");
        let (_, channel) = legacy(&path, 12);
        let mut registry = Registry::at(&path).unwrap();
        let other = connect(&path, false).unwrap();
        other.execute_batch(&change).unwrap();
        let edits = [
            ModelEdit::OpenProject {
                repository: "/new".into(),
                name: "New".into(),
                kind: ProjectKind::Git,
            },
            ModelEdit::ReopenProject {
                repository: "/kept".into(),
                name: "Overwrite".into(),
                kind: ProjectKind::Git,
            },
            ModelEdit::CloseProject {
                repository: "/kept".into(),
            },
            ModelEdit::CreateChannel {
                id: ChannelId::new(),
                repository: "/kept".into(),
                title: "New channel".into(),
                title_source: ChannelTitleSource::Manual,
                checkout: None,
            },
        ];
        let changed = registry.db.total_changes();
        for edit in edits {
            assert!(registry.apply(&edit).is_err());
            assert_eq!(registry.db.total_changes(), changed);
        }
        assert_eq!(
            other
                .query_row("SELECT sequence FROM metadata", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            7
        );
        assert_eq!(
            other
                .query_row("SELECT count(*) FROM projects", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            other
                .query_row("SELECT id FROM channels", [], |r| r.get::<_, String>(0))
                .unwrap(),
            channel.to_string()
        );
        assert_eq!(
            other
                .query_row("SELECT count(*) FROM closed_projects", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
}

#[test]
fn current_edits_keep_cascade_sequence_and_reopen_semantics() {
    let dir = fixture_dir();
    let path = dir.path().join("current.sqlite3");
    let (_, channel) = legacy(&path, 12);
    let mut registry = Registry::at(&path).unwrap();
    let closed = registry
        .apply(&ModelEdit::CloseProject {
            repository: "/kept".into(),
        })
        .unwrap();
    assert_eq!(closed.model.sequence, 8);
    assert!(closed.model.channel(channel).is_none());
    let reopened = registry
        .apply(&ModelEdit::ReopenProject {
            repository: "/kept".into(),
            name: "Returned".into(),
            kind: ProjectKind::Git,
        })
        .unwrap();
    assert_eq!(reopened.model.sequence, 9);
    assert_eq!(reopened.model.projects[0].name, "Returned");
    drop(registry);
    assert_eq!(
        Registry::at(&path).unwrap().model().unwrap(),
        reopened.model
    );
}

#[test]
fn current_header_preserves_the_unversioned_legacy_project_kind_upgrade() {
    let dir = fixture_dir();
    let path = dir.path().join("legacy-kind.sqlite3");
    legacy(&path, 12);
    let mut registry = Registry::at(&path).unwrap();
    registry
        .db
        .execute_batch("ALTER TABLE projects DROP COLUMN kind;")
        .unwrap();
    assert!(
        registry
            .apply(&ModelEdit::CloseProject {
                repository: "/kept".into()
            })
            .is_err()
    );
    drop(registry);
    let restored = Registry::at(&path).unwrap();
    let model = restored.model().unwrap();
    assert_eq!(model.sequence, 7);
    assert_eq!(model.projects[0].name, "My project");
    assert_eq!(model.projects[0].kind, ProjectKind::Git);
    require_current(&restored.db).unwrap();
}

#[test]
fn failed_opener_cannot_release_another_connections_actual_writer_lock() {
    use crate::process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor};
    let _clear = Clear;
    let dir = tempfile::Builder::new()
        .prefix("registry12-lock-")
        .tempdir()
        .unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = root.join("writer.sqlite3");
    let mut registry = Registry::at(&path).unwrap();
    assert_eq!(
        registry
            .db
            .query_row("PRAGMA journal_mode=DELETE", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "delete"
    );
    let tx = registry
        .db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    tx.execute("INSERT INTO projects VALUES('/owner','Writer',1,'git')", [])
        .unwrap();
    let prove = |busy: bool| {
        let spec = CommandSpec::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "host::model::schema::tests::writer_lock_child",
                "--nocapture",
            ])
            .env("CAGENTS_REGISTRY12_LOCK_CHILD", &root)
            .env("CAGENTS_REGISTRY12_LOCK_BUSY", if busy { "1" } else { "0" })
            .timeout(Duration::from_secs(20))
            .output_limits(8192, 8192);
        let out = SystemProcessExecutor
            .execute(&spec, &CancellationToken::new())
            .and_then(|out| out.require_success(&spec.program))
            .unwrap();
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("1 passed; 0 failed"),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
    };
    prove(true);
    hook(|stage| {
        if stage == "inspected" {
            Err("forced second-opener refusal".into())
        } else {
            Ok(())
        }
    });
    assert!(
        Registry::at(&path)
            .err()
            .unwrap()
            .contains("forced second-opener refusal")
    );
    HOOK.with(|h| *h.borrow_mut() = None);
    assert!(!tx.is_autocommit());
    prove(true);
    tx.rollback().unwrap();
    prove(false);
}

#[test]
fn writer_lock_child() {
    let Some(root) = std::env::var_os("CAGENTS_REGISTRY12_LOCK_CHILD") else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    assert!(root.is_absolute());
    assert_eq!(root.canonicalize().unwrap(), root);
    assert!(
        root.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("registry12-lock-")
    );
    assert_eq!(
        std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let mut db = connect(&root.join("writer.sqlite3"), false).unwrap();
    db.busy_timeout(Duration::ZERO).unwrap();
    match std::env::var("CAGENTS_REGISTRY12_LOCK_BUSY")
        .unwrap()
        .as_str()
    {
        "1" => {
            let error = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect_err("the original writer must remain excluded");
            assert!(
                matches!(error,rusqlite::Error::SqliteFailure(ref code,_) if matches!(code.code,rusqlite::ErrorCode::DatabaseBusy|rusqlite::ErrorCode::DatabaseLocked)),
                "{error}"
            );
        }
        "0" => db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap()
            .rollback()
            .unwrap(),
        _ => panic!("invalid child expectation"),
    }
}

#[test]
fn schema_tokens_do_not_erase_identifiers_or_change_literal_meaning() {
    assert_ne!(
        tokens("CREATE TABLE t(instance TEXT)").unwrap(),
        tokens("CREATE TABLE t(instanceifnotexists TEXT)").unwrap()
    );
    assert_ne!(
        tokens("CREATE TABLE t(x TEXT DEFAULT 'A B')").unwrap(),
        tokens("CREATE TABLE t(x TEXT DEFAULT 'ab')").unwrap()
    );
    assert_eq!(
        tokens("CREATE TABLE IF NOT EXISTS t(x TEXT);").unwrap(),
        tokens("create table t (x text)").unwrap()
    );
    assert!(tokens("CREATE TABLE t(é TEXT)").is_ok());
}

/// Stores a definition of `channels_by_repository` in a store at `version`, then
/// opens it.
fn open_with_index(version: u32, definition: &str) -> Result<Registry, String> {
    let directory = fixture_dir();
    let path = directory.path().join("index.sqlite3");
    legacy(&path, version);
    let db = Connection::open(&path).unwrap();
    db.execute_batch(&format!("DROP INDEX channels_by_repository; {definition};"))
        .unwrap();
    let stored: String = db
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name='channels_by_repository'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, definition);
    drop(db);
    Registry::at(&path)
}

#[test]
fn a_layout_is_held_to_its_tokens_not_its_text() {
    for version in [OLDEST_PUBLISHED, SCHEMA_VERSION] {
        open_with_index(
            version,
            "CREATE INDEX channels_by_repository ON  CHANNELS ( repository )",
        )
        .unwrap();
        let error = open_with_index(
            version,
            "CREATE INDEX channels_by_repository ON channels(title)",
        )
        .err()
        .expect("another column must refuse");
        assert!(
            error.contains(&format!("does not match published schema {version}")),
            "{error}"
        );
    }
}

#[test]
fn a_definition_without_tokens_is_refused_at_any_version() {
    for version in [OLDEST_PUBLISHED - 1, OLDEST_PUBLISHED, SCHEMA_VERSION] {
        let error = open_with_index(
            version,
            "CREATE INDEX channels_by_repository ON channels(repository /* isn't read */)",
        )
        .err()
        .expect("an unterminated token must refuse");
        assert_eq!(error, "unterminated registry schema token");
    }
}

#[test]
fn hot_rollback_journal_refusal_does_not_recover_or_change_bytes() {
    use crate::process::{
        CancellationToken, CommandSpec, ProcessExecutor, ProcessFailureKind, SystemProcessExecutor,
    };
    let dir = tempfile::Builder::new()
        .prefix("registry12-hot-")
        .tempdir()
        .unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = root.join("hot.sqlite3");
    let spec = CommandSpec::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "host::model::schema::tests::hot_journal_child",
            "--nocapture",
        ])
        .env("CAGENTS_REGISTRY12_HOT_CHILD", &root)
        .timeout(Duration::from_secs(20))
        .output_limits(8192, 8192);
    let failure = SystemProcessExecutor
        .execute(&spec, &CancellationToken::new())
        .and_then(|out| out.require_success(&spec.program))
        .expect_err("child must die during uncommitted transaction");
    assert_eq!(failure.kind, ProcessFailureKind::Exit);
    assert_eq!(failure.signal, Some(libc::SIGKILL));
    let journal = path.with_file_name("hot.sqlite3-journal");
    let original = bytes(&path);
    let original_journal = bytes(&journal);
    assert!(original_journal.len() > 512);
    assert_ne!(&original_journal[..8], &[0; 8]);
    assert!(Registry::at(&path).is_err());
    assert_eq!(bytes(&path), original);
    assert_eq!(bytes(&journal), original_journal);
}

#[test]
fn hot_journal_child() {
    let Some(root) = std::env::var_os("CAGENTS_REGISTRY12_HOT_CHILD") else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    assert!(root.is_absolute());
    assert_eq!(root.canonicalize().unwrap(), root);
    assert!(
        root.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("registry12-hot-")
    );
    assert_eq!(
        std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let db = Connection::open(root.join("hot.sqlite3")).unwrap();
    db.execute_batch(&format!("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; CREATE TABLE future_payload(value BLOB); INSERT INTO future_payload VALUES(zeroblob(1048576)); PRAGMA user_version={}; PRAGMA cache_size=4; PRAGMA cache_spill=ON; BEGIN IMMEDIATE; UPDATE future_payload SET value=randomblob(1048576);", SCHEMA_VERSION + 1)).unwrap();
    assert!(root.join("hot.sqlite3-journal").is_file());
    // The bounded original-child executor owns this exact process and its
    // wait/cleanup. No numeric PID lookup or fixture killing Drop exists.
    unsafe {
        libc::raise(libc::SIGKILL);
    }
    panic!("SIGKILL returned");
}

#[test]
fn schema_62_backfills_peer_lineage_seen_ms_and_downgrades_cleanly() {
    let dir = fixture_dir();
    let path = dir.path().join("schema62.sqlite3");
    let mut db = Connection::open(&path).unwrap();
    {
        let tx = db.transaction().unwrap();
        reference_migration(&tx, 61).unwrap();
        tx.pragma_update(None, "user_version", 61).unwrap();
        tx.execute(
            "INSERT INTO device_peer_lineages(lineage, peer, remote) VALUES ('l-msg', 'p1', 'r1')",
            [],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO device_peer_lineages(lineage, peer, remote) VALUES ('l-empty', 'p1', 'r2')",
            [],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO messages(id, recipient_lineage, body, state, created_ms)
             VALUES ('m1', 'l-msg', 'hi', 'pending', 123456)",
            [],
        )
        .unwrap();
        tx.commit().unwrap();
    }
    drop(db);

    let registry = Registry::at(&path).unwrap();
    drop(registry);

    let db = Connection::open(&path).unwrap();
    assert_eq!(inspect(&db).unwrap().version, SCHEMA_VERSION);
    let msg_seen: i64 = db
        .query_row(
            "SELECT seen_ms FROM device_peer_lineages WHERE lineage = 'l-msg'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let empty_seen: i64 = db
        .query_row(
            "SELECT seen_ms FROM device_peer_lineages WHERE lineage = 'l-empty'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(msg_seen, 123456);
    assert!(
        empty_seen > 0,
        "unmessaged lineage must backfill non-zero seen_ms"
    );
    drop(db);

    assert_eq!(downgrade(&path, 61).unwrap(), Some(SCHEMA_VERSION));
    let db = Connection::open(&path).unwrap();
    assert_eq!(inspect(&db).unwrap().version, 61);
    let count: i64 = db
        .query_row("SELECT COUNT(*) FROM device_peer_lineages", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(count, 2);
}

#[test]
fn schema_64_records_channel_creator_lineage_and_downgrades_cleanly() {
    let dir = fixture_dir();
    let path = dir.path().join("schema64.sqlite3");
    let existing = ChannelId::new();
    let mut db = Connection::open(&path).unwrap();
    {
        let tx = db.transaction().unwrap();
        reference_migration(&tx, 63).unwrap();
        tx.pragma_update(None, "user_version", 63).unwrap();
        tx.execute("INSERT INTO projects VALUES('/work','Work',1,'git')", [])
            .unwrap();
        tx.execute(
            "INSERT INTO channels(id,repository,title,ordinal,title_source) \
             VALUES(?1,'/work','Existing',1,2)",
            [existing.to_string()],
        )
        .unwrap();
        tx.execute("UPDATE metadata SET next_channel_ordinal = 2", [])
            .unwrap();
        tx.commit().unwrap();
    }
    drop(db);

    let creator = crate::agent_execution::Lineage(crate::model::TerminalId::new());
    let created = ChannelId::new();
    {
        let mut registry = Registry::at(&path).unwrap();
        assert_eq!(registry.channel_creator(existing).unwrap(), None);
        registry
            .apply_chat_source_delta(
                &ModelEdit::CreateChannel {
                    id: created,
                    repository: std::path::PathBuf::from("/work"),
                    title: "Created".into(),
                    title_source: ChannelTitleSource::Manual,
                    checkout: None,
                },
                None,
                Some(creator),
                false,
                |_, _| Ok(((), None)),
            )
            .unwrap();
        assert_eq!(registry.channel_creator(created).unwrap(), Some(creator));
    }

    // Reopening the registry preserves the stored creator lineage.
    {
        let registry = Registry::at(&path).unwrap();
        assert_eq!(registry.channel_creator(created).unwrap(), Some(creator));
        assert_eq!(registry.channel_creator(existing).unwrap(), None);
    }

    // Downgrading 64 -> 63 drops the column while preserving channels.
    assert_eq!(downgrade(&path, 63).unwrap(), Some(SCHEMA_VERSION));
    let db = Connection::open(&path).unwrap();
    assert_eq!(inspect(&db).unwrap().version, 63);
    let count: i64 = db
        .query_row("SELECT COUNT(*) FROM channels", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 2);
}

#[test]
fn current_wal_reopen_writes_no_wal_bytes_and_conditionally_chmods() {
    let _clear = Clear;
    let dir = fixture_dir();
    let path = dir.path().join("fast-current.sqlite3");
    let mut registry = Registry::at(&path).unwrap();
    let applied = registry
        .apply(&ModelEdit::OpenProject {
            repository: "/work".into(),
            name: "Work".into(),
            kind: ProjectKind::Git,
        })
        .unwrap();
    drop(registry);

    let before = (bytes(&path), bytes(&wal(&path)));
    assert!(!before.1.is_empty());
    assert_eq!(
        std::fs::symlink_metadata(&path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        FILE_MODE
    );

    let stages = Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    let observed = Rc::clone(&stages);
    hook(move |stage| {
        observed.borrow_mut().push(stage.to_owned());
        Ok(())
    });
    let reopened = Registry::at(&path).unwrap();
    assert_eq!(*stages.borrow(), ["inspected", "admitted", "committed"]);
    assert_eq!(
        (bytes(&path), bytes(&wal(&path))),
        before,
        "reopening a current WAL registry must write zero WAL bytes"
    );
    assert!(reopened.validated_schema_cookie.get().is_some());
    assert_eq!(reopened.model().unwrap(), applied.model);
    drop(reopened);

    // Relaxed permissions are tightened after admission without writing WAL frames.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    stages.borrow_mut().clear();
    let tightened = Registry::at(&path).unwrap();
    assert_eq!(*stages.borrow(), ["inspected", "admitted", "committed"]);
    assert_eq!((bytes(&path), bytes(&wal(&path))), before);
    assert_eq!(
        std::fs::symlink_metadata(&path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        FILE_MODE
    );
    assert_eq!(tightened.model().unwrap(), applied.model);
}

#[test]
fn current_wal_reopen_falls_back_when_metadata_row_is_missing() {
    let dir = fixture_dir();
    let path = dir.path().join("missing-metadata.sqlite3");
    drop(Registry::at(&path).unwrap());

    let db = connect(&path, false).unwrap();
    db.execute("DELETE FROM metadata", []).unwrap();
    assert!(!has_metadata(&db).unwrap());
    drop(db);

    let reopened = Registry::at(&path).unwrap();
    assert!(has_metadata(&reopened.db).unwrap());
    let model = reopened.model().unwrap();
    assert_eq!(model.sequence, 0);
    assert!(reopened.validated_schema_cookie.get().is_some());
    require_current(&reopened.db).unwrap();
}

#[test]
fn readonly_database_is_refused_before_chmod() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let dir = fixture_dir();
    let path = dir.path().join("readonly.sqlite3");
    let mut registry = Registry::at(&path).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: "/work".into(),
            name: "Work".into(),
            kind: ProjectKind::Git,
        })
        .unwrap();
    drop(registry);

    let wal_path = wal(&path);
    let before = (bytes(&path), bytes(&wal_path));
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
    std::fs::set_permissions(&wal_path, std::fs::Permissions::from_mode(0o400)).unwrap();

    let error = Registry::at(&path)
        .err()
        .expect("a read-only registry file must be refused");
    assert!(!error.is_empty());
    assert_eq!(
        std::fs::symlink_metadata(&path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o400,
        "refusal must happen before tightening permissions"
    );
    assert_eq!(
        std::fs::symlink_metadata(&wal_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o400
    );
    assert_eq!((bytes(&path), bytes(&wal_path)), before);

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(FILE_MODE)).unwrap();
    // Writable main database with a read-only WAL must also be refused by BEGIN IMMEDIATE.
    let wal_only_error = Registry::at(&path)
        .err()
        .expect("a read-only WAL sidecar must be refused");
    assert!(!wal_only_error.is_empty());
    assert_eq!(
        std::fs::symlink_metadata(&wal_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o400
    );
    assert_eq!((bytes(&path), bytes(&wal_path)), before);

    std::fs::set_permissions(&wal_path, std::fs::Permissions::from_mode(FILE_MODE)).unwrap();
}

#[test]
fn cookie_cache_checks_version_and_schema_cookie_without_seeding_mid_transaction() {
    let dir = fixture_dir();
    let path = dir.path().join("cookie-cache.sqlite3");
    let registry = Registry::at(&path).unwrap();
    let initial_cookie = registry
        .validated_schema_cookie
        .get()
        .expect("opening a registry must seed its schema cookie cache");

    // A cache miss inside an active transaction must validate without seeding.
    let unseeded = CookieCache::new(None);
    let tx = registry.db.unchecked_transaction().unwrap();
    assert!(!tx.is_autocommit());
    require_current_with_cache(&tx, &unseeded).unwrap();
    assert_eq!(unseeded.get(), None);
    tx.commit().unwrap();

    // Outside a transaction, a miss validates in a snapshot and seeds the cache.
    assert!(registry.db.is_autocommit());
    require_current_with_cache(&registry.db, &unseeded).unwrap();
    assert_eq!(unseeded.get(), Some(initial_cookie));

    // External user_version bump leaves schema_version unchanged, yet must be rejected.
    let other = connect(&path, false).unwrap();
    let future = SCHEMA_VERSION + 1;
    other
        .pragma_update(Some("main"), "user_version", future)
        .unwrap();
    let cookie_after_version_bump: i64 = other
        .pragma_query_value(Some("main"), "schema_version", |r| r.get(0))
        .unwrap();
    assert_eq!(cookie_after_version_bump, initial_cookie);

    let err = require_current_with_cache(&registry.db, &registry.validated_schema_cookie)
        .expect_err("external future user_version must bypass cache and fail");
    assert!(err.contains(&format!("schema {future}")), "{err}");
    {
        let tx = registry.db.unchecked_transaction().unwrap();
        let err = require_current_with_cache(&tx, &registry.validated_schema_cookie)
            .expect_err("mid-tx check must reject external future user_version");
        assert!(err.contains(&format!("schema {future}")), "{err}");
    }

    // Restore user_version, then perform external DDL leaving user_version == SCHEMA_VERSION.
    other
        .pragma_update(Some("main"), "user_version", SCHEMA_VERSION)
        .unwrap();
    require_current_with_cache(&registry.db, &registry.validated_schema_cookie).unwrap();
    other
        .execute_batch("ALTER TABLE projects DROP COLUMN kind;")
        .unwrap();
    let version_after_ddl: u32 = other
        .pragma_query_value(Some("main"), "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(version_after_ddl, SCHEMA_VERSION);

    let err = require_current_with_cache(&registry.db, &registry.validated_schema_cookie)
        .expect_err("external legacy-kind DDL must bypass cache and fail");
    assert!(err.contains("published schema"), "{err}");
    {
        let tx = registry.db.unchecked_transaction().unwrap();
        let err = require_current_with_cache(&tx, &registry.validated_schema_cookie)
            .expect_err("mid-tx check must reject external legacy-kind DDL");
        assert!(err.contains("published schema"), "{err}");
    }
    assert_eq!(registry.validated_schema_cookie.get(), Some(initial_cookie));
}

#[test]
fn readonly_registry_reads_without_writing_sees_fresh_snapshots_and_rejects_invalid_schemas() {
    let dir = fixture_dir();
    let path = dir.path().join("readonly-registry.sqlite3");
    let mut registry = Registry::at(&path).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: "/work".into(),
            name: "Work".into(),
            kind: ProjectKind::Git,
        })
        .unwrap();

    let before = (bytes(&path), bytes(&wal(&path)));
    let (projects, ran, named) = ReadonlyRegistry::read_snapshot(&path, |snapshot| {
        Ok((
            snapshot.projects()?,
            snapshot.conversations_ran()?,
            snapshot.names_directory(&[Path::new("/work")])?,
        ))
    })
    .unwrap();
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].repository, Path::new("/work"));
    assert!(ran.is_empty());
    assert!(!named);
    assert_eq!(
        (bytes(&path), bytes(&wal(&path))),
        before,
        "ReadonlyRegistry::read_snapshot must not write"
    );

    let readonly = ReadonlyRegistry::open(&path).unwrap();
    let seq1 = readonly.saved_session_inventory_sequence().unwrap();
    assert_eq!(seq1, 1);
    assert_eq!(
        (bytes(&path), bytes(&wal(&path))),
        before,
        "ReadonlyRegistry::open and sequence reads must not write"
    );

    // Commits made after ReadonlyRegistry::open are visible on subsequent snapshots.
    registry
        .apply(&ModelEdit::OpenProject {
            repository: "/second".into(),
            name: "Second".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let seq2 = readonly.saved_session_inventory_sequence().unwrap();
    assert_eq!(seq2, 2);
    let fresh_projects = readonly
        .in_snapshot(|snapshot| snapshot.projects())
        .unwrap();
    assert_eq!(fresh_projects.len(), 2);

    // External user_version = SCHEMA_VERSION + 1 is rejected by both existing and new readers.
    registry
        .db
        .pragma_update(Some("main"), "user_version", SCHEMA_VERSION + 1)
        .unwrap();
    let before_future = (bytes(&path), bytes(&wal(&path)));
    assert!(readonly.saved_session_inventory_sequence().is_err());
    assert!(ReadonlyRegistry::open(&path).is_err());
    assert!(ReadonlyRegistry::read_snapshot(&path, |snapshot| snapshot.projects()).is_err());
    assert_eq!((bytes(&path), bytes(&wal(&path))), before_future);

    // legacy_kind (missing projects.kind) is rejected by ReadonlyRegistry without writing.
    let legacy_path = dir.path().join("readonly-legacy-kind.sqlite3");
    let legacy_registry = Registry::at(&legacy_path).unwrap();
    let legacy_reader = ReadonlyRegistry::open(&legacy_path).unwrap();
    legacy_registry
        .db
        .execute_batch("ALTER TABLE projects DROP COLUMN kind;")
        .unwrap();
    let before_legacy = (bytes(&legacy_path), bytes(&wal(&legacy_path)));
    assert!(legacy_reader.saved_session_inventory_sequence().is_err());
    assert!(ReadonlyRegistry::open(&legacy_path).is_err());
    assert!(ReadonlyRegistry::read_snapshot(&legacy_path, |snapshot| snapshot.projects()).is_err());
    assert_eq!(
        (bytes(&legacy_path), bytes(&wal(&legacy_path))),
        before_legacy
    );
}

#[test]
fn complete_and_legacy_kind_admission_distinguish_open_from_strict_layout() {
    let dir = fixture_dir();
    let path = dir.path().join("layout-admission.sqlite3");
    let registry = Registry::at(&path).unwrap();

    let complete = inspect(&registry.db).unwrap();
    assert_eq!(complete.version, SCHEMA_VERSION);
    assert_eq!(
        require_open_layout(&complete).unwrap(),
        AdmittedLayout::Complete
    );
    assert_eq!(
        require_openable(&complete).unwrap(),
        AdmittedLayout::Complete
    );
    require_layout(&complete.objects).unwrap();
    validate_current(&registry.db).unwrap();

    // Dropping `projects.kind` yields the legacy_kind layout: openable for
    // migration, but rejected by strict current-layout validation.
    registry
        .db
        .execute_batch("ALTER TABLE projects DROP COLUMN kind;")
        .unwrap();
    let legacy_kind = inspect(&registry.db).unwrap();
    assert_eq!(legacy_kind.version, SCHEMA_VERSION);
    assert_eq!(
        require_open_layout(&legacy_kind).unwrap(),
        AdmittedLayout::Legacy
    );
    assert_eq!(
        require_openable(&legacy_kind).unwrap(),
        AdmittedLayout::Legacy
    );
    let err =
        require_layout(&legacy_kind.objects).expect_err("strict layout must refuse legacy_kind");
    assert!(
        err.contains(&format!("published schema {SCHEMA_VERSION}")),
        "{err}"
    );
    assert!(validate_current(&registry.db).is_err());

    // Further schema damage is rejected by both open and strict checks.
    registry
        .db
        .execute_batch("DROP TABLE navigation_orders;")
        .unwrap();
    let damaged = inspect(&registry.db).unwrap();
    assert!(require_open_layout(&damaged).is_err());
    assert!(require_openable(&damaged).is_err());
    assert!(require_layout(&damaged.objects).is_err());
}

#[test]
fn execution_connection_uses_fast_sibling_open_and_falls_back_on_drift() {
    let _clear = Clear;
    let dir = fixture_dir();
    let path = dir.path().join("fast-sibling.sqlite3");
    let mut registry = Registry::at(&path).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: "/work".into(),
            name: "Work".into(),
            kind: ProjectKind::Git,
        })
        .unwrap();

    let stages = Rc::new(std::cell::RefCell::new(Vec::new()));
    let observed = stages.clone();
    hook(move |stage| {
        observed.borrow_mut().push(stage.to_owned());
        Ok(())
    });

    // When schema cookie and file identity match, execution_connection takes
    // the fast sibling path without entering schema::open or writing WAL bytes.
    let before = (bytes(&path), bytes(&wal(&path)));
    let mut sibling = registry.execution_connection().unwrap();
    assert!(
        stages.borrow().is_empty(),
        "fast sibling open must bypass full schema::open: {:?}",
        stages.borrow()
    );
    assert_eq!((bytes(&path), bytes(&wal(&path))), before);
    assert!(sibling.validated_schema_cookie.get().is_some());
    assert_eq!(
        sibling.validated_schema_cookie.get(),
        registry.validated_schema_cookie.get()
    );
    assert!(sibling.validated_file_id.is_some());
    assert_eq!(sibling.validated_file_id, registry.validated_file_id);
    assert!(std::sync::Arc::ptr_eq(
        &registry.concurrency,
        &sibling.concurrency
    ));
    assert!(std::sync::Arc::ptr_eq(
        &registry.mail_posted,
        &sibling.mail_posted
    ));

    // Connection settings (foreign_keys=ON, synchronous=FULL, WAL) are active.
    let foreign_keys: i64 = sibling
        .db
        .pragma_query_value(None, "foreign_keys", |row| row.get(0))
        .unwrap();
    let synchronous: i64 = sibling
        .db
        .pragma_query_value(None, "synchronous", |row| row.get(0))
        .unwrap();
    let journal: String = sibling
        .db
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .unwrap();
    assert_eq!(foreign_keys, 1);
    assert_eq!(synchronous, 2);
    assert!(journal.eq_ignore_ascii_case("wal"), "{journal}");
    assert!(
        sibling
            .db
            .execute(
                "INSERT INTO channels(id,repository,title,ordinal,title_source) \
                 VALUES(?1,'/missing','Nope',1,2)",
                [ChannelId::new().to_string()],
            )
            .is_err(),
        "foreign keys must be enforced on the fast sibling connection"
    );

    // Session-scoped execution_deltas triggers and automation_changes hooks are
    // installed and active on the fast sibling connection.
    let channel = ChannelId::new();
    sibling
        .db
        .execute(
            "INSERT INTO channels(id,repository,title,ordinal,title_source) \
             VALUES(?1,'/work','Fast',1,2)",
            [channel.to_string()],
        )
        .unwrap();
    let (_, effects) = sibling.execution_delta().unwrap();
    assert_eq!(effects.channels.len(), 1);
    assert_eq!(effects.channels[0].id, channel);

    let signal = super::super::AutomationsChanged::for_database(&path);
    let before_generation = signal.generation();
    sibling
        .db
        .execute(
            "INSERT INTO automation_builtins_added(key, added_ms) VALUES('fast-sibling-test', 1)",
            [],
        )
        .unwrap();
    assert_eq!(signal.generation(), before_generation + 1);

    // A schema_version bump falls back transparently to full Registry::at.
    sibling
        .db
        .execute_batch("CREATE TABLE future_sibling_table(id INTEGER PRIMARY KEY) STRICT;")
        .unwrap();
    stages.borrow_mut().clear();
    let drifted = registry.execution_connection().unwrap();
    assert_eq!(*stages.borrow(), ["inspected", "admitted", "committed"]);
    assert_ne!(
        drifted.validated_schema_cookie.get(),
        registry.validated_schema_cookie.get()
    );
    drop(drifted);
    drop(sibling);

    // Replacing the file at `path` changes (dev, ino) and falls back cleanly.
    let replacement_path = dir.path().join("replacement.sqlite3");
    let replacement = Registry::at(&replacement_path).unwrap();
    let (busy, _, _): (i64, i64, i64) = replacement
        .db
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .unwrap();
    assert_eq!(busy, 0);
    drop(replacement);
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        let _ = std::fs::remove_file(std::path::PathBuf::from(sidecar));
    }
    std::fs::rename(&replacement_path, &path).unwrap();
    stages.borrow_mut().clear();
    let replaced = registry.execution_connection().unwrap();
    assert!(
        stages.borrow().iter().any(|stage| stage == "admitted"),
        "replacing the file must fall back to full schema::open: {:?}",
        stages.borrow()
    );
    assert_ne!(replaced.validated_file_id, registry.validated_file_id);
    assert_eq!(replaced.validated_file_id, super::super::file_id(&path));
}
