//! Durable saved-pane membership. Pins defer retirement; they never certify
//! cleanup, authenticate a process, or release an exact terminal worker.
use super::{Registry, schema};
use crate::{model::TerminalId, workspace_model::views::Pane};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::collections::BTreeSet;

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "CREATE TABLE terminal_retention_pins(
            terminal TEXT PRIMARY KEY,
            generation TEXT NOT NULL
        ) STRICT;",
    )
    .map_err(|error| error.to_string())?;
    tx.execute_batch(super::views::store::V22_RETENTION_PINS)
        .map_err(|error| error.to_string())?;
    // The only all-view scan is this migration. Stream one saved view at a
    // time; later censuses perform only indexed candidate lookups. A corrupt
    // pane/owner cannot silently lose its conservative retention pin.
    let mut views = tx
        .prepare("SELECT scope,panes FROM shared_views")
        .map_err(|error| error.to_string())?;
    let rows = views
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|error| error.to_string())?;
    for row in rows {
        let (scope, panes) = row.map_err(|error| error.to_string())?;
        let panes: Vec<Pane> = serde_json::from_str(&panes)
            .map_err(|error| format!("Cannot recover saved terminal retention: {error}"))?;
        for pane in &panes {
            let owner: Option<String> = tx
                .query_row(
                    "SELECT scope FROM shared_view_panes WHERE id=?1",
                    [pane.id.to_string()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| error.to_string())?;
            if owner.as_deref() != Some(scope.as_str()) {
                return Err(
                    "Saved pane ownership is inconsistent; terminal retention is unknown".into(),
                );
            }
        }
        sync_view_pins(tx, &panes)?;
    }
    Ok(())
}

/// Called within the same existing writer transaction as the saved view.
/// FK cascade removes closed panes; updates also clear a changed nonterminal.
pub(super) fn sync_view_pins(db: &Connection, panes: &[Pane]) -> Result<(), String> {
    let mut put = db
        .prepare(
            "INSERT INTO shared_terminal_retention_pins(pane,terminal) VALUES (?1,?2)
         ON CONFLICT(pane) DO UPDATE SET terminal=excluded.terminal
         WHERE shared_terminal_retention_pins.terminal<>excluded.terminal",
        )
        .map_err(|error| error.to_string())?;
    let mut remove = db
        .prepare("DELETE FROM shared_terminal_retention_pins WHERE pane=?1")
        .map_err(|error| error.to_string())?;
    let mut seen = BTreeSet::new();
    for pane in panes {
        if !seen.insert(pane.id) {
            return Err("Saved pane IDs are duplicated; terminal retention is unknown".into());
        }
        let id = pane.id.to_string();
        let terminal = match &pane.kind {
            crate::model::CardKind::Terminal(session) => Some(session.id),
            crate::model::CardKind::Chat(session) => {
                session.terminal.as_ref().map(|terminal| terminal.id)
            }
            _ => None,
        };
        if let Some(terminal) = terminal {
            put.execute(params![id, terminal.to_string()])
                .map_err(|error| error.to_string())?;
        } else {
            remove.execute([id]).map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

const PINNED_SQL: &str = "SELECT EXISTS(SELECT 1 FROM terminal_retention_pins WHERE terminal=?1)
         OR EXISTS(SELECT 1 FROM shared_terminal_retention_pins WHERE terminal=?1)";
const PIN_GENERATION_SQL: &str = "SELECT generation FROM terminal_retention_pins WHERE terminal=?1";

pub(super) fn pinned_terminals(
    db: &Connection,
    cookie_cache: &schema::CookieCache,
    candidates: &BTreeSet<TerminalId>,
) -> Result<BTreeSet<TerminalId>, String> {
    // Header/layout admission and membership use one snapshot. An old retained
    // connection must not treat a newer store as a successful empty census.
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Deferred)
        .map_err(|error| error.to_string())?;
    schema::require_current_with_cache(&tx, cookie_cache)?;
    let mut pinned = BTreeSet::new();
    {
        let mut query = tx.prepare(PINNED_SQL).map_err(|error| error.to_string())?;
        for id in candidates {
            if query
                .query_row([id.to_string()], |row| row.get::<_, bool>(0))
                .map_err(|error| error.to_string())?
            {
                pinned.insert(*id);
            }
        }
    }
    tx.commit().map_err(|error| error.to_string())?;
    Ok(pinned)
}

pub(super) fn read_generation(
    db: &Connection,
    terminal: TerminalId,
) -> Result<Option<String>, String> {
    db.query_row(PIN_GENERATION_SQL, [terminal.to_string()], |row| row.get(0))
        .optional()
        .map_err(|e| e.to_string())
}

/// Only a first claim can join a pending direct Close. A second window
/// can publish before the writer drains, so absence at the start of Close
/// alone cannot distinguish the two. Older generations stay opaque.
const FIRST_CLAIM: &str = "first:";

pub(in crate::host) fn initial_window_pin(generation: &str) -> bool {
    generation
        .strip_prefix(FIRST_CLAIM)
        .is_some_and(|id| uuid::Uuid::try_parse(id).is_ok())
}

impl Registry {
    /// A pin only defers retiring a worker alive on this boot. A process crash
    /// keeps a committed WAL frame in the OS, and power loss ends the worker
    /// with its pin, so a window or Close need not wait for this commit's sync.
    /// A checkpoint or a WAL restart that lands on one still syncs.
    pub(crate) fn pin_window_terminals(&mut self, terminals: &[TerminalId]) -> Result<(), String> {
        self.commit_current_without_sync(|tx| {
            // Even delete/recreate must differ from a stale close's opaque receipt.
            let generation = uuid::Uuid::new_v4().to_string();
            for terminal in terminals {
                tx.execute(
                    "INSERT INTO terminal_retention_pins(terminal,generation) VALUES (?1,?3 || ?2)
                     ON CONFLICT(terminal) DO UPDATE SET generation=?2",
                    params![terminal.to_string(), generation, FIRST_CLAIM],
                )
                .map_err(|error| error.to_string())?;
            }
            Ok(())
        })
    }

    pub(crate) fn retention_pin_generation(
        &self,
        terminal: TerminalId,
    ) -> Result<Option<String>, String> {
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Deferred)
            .map_err(|error| error.to_string())?;
        schema::require_current_with_cache(&tx, &self.validated_schema_cookie)?;
        let generation = read_generation(&tx, terminal)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(generation)
    }

    /// Find held window claims that lost their saved pin in one checked snapshot.
    pub(crate) fn missing_retention_pins(
        &self,
        terminals: &[TerminalId],
    ) -> Result<Vec<TerminalId>, String> {
        if terminals.is_empty() {
            return Ok(Vec::new());
        }
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Deferred)
            .map_err(|error| error.to_string())?;
        schema::require_current_with_cache(&tx, &self.validated_schema_cookie)?;
        let mut missing = Vec::new();
        {
            let mut query = tx.prepare(PIN_GENERATION_SQL).map_err(|e| e.to_string())?;
            for &terminal in terminals {
                let generation: Option<String> = query
                    .query_row([terminal.to_string()], |row| row.get(0))
                    .optional()
                    .map_err(|e| e.to_string())?;
                if generation.is_none() {
                    missing.push(terminal);
                }
            }
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(missing)
    }

    /// Only removes this saved membership generation. A successful metadata
    /// delete is not a successful Close, OS join, or native-holder teardown.
    pub(crate) fn forget_retention_pin(
        &mut self,
        terminal: TerminalId,
        generation: &str,
    ) -> Result<(), String> {
        self.commit_current_without_sync(|tx| {
            tx.execute(
                "DELETE FROM terminal_retention_pins WHERE terminal=?1 AND generation=?2",
                params![terminal.to_string(), generation],
            )
            .map(drop)
            .map_err(|error| error.to_string())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{CardId, CardKind, LaunchRecipe, TerminalContinuity, TerminalSession},
        workspace_model::views::Scope,
    };
    use std::path::Path;

    fn terminal_pane() -> Pane {
        let recipe = LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: vec![],
            working_directory: "/saved".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        Pane {
            id: CardId::new(),
            title: "saved terminal".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 1.0,
            scope: Some("/saved".into()),
            kind: CardKind::Terminal(TerminalSession {
                id: TerminalId::new(),
                launch: recipe.clone(),
                transcript_path: None,
                resume_hint: None,
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                continuity: TerminalContinuity::RelaunchAvailable {
                    recipe,
                    last_exit: None,
                },
            }),
        }
    }
    fn terminal(pane: &Pane) -> TerminalId {
        match &pane.kind {
            CardKind::Terminal(session) => session.id,
            CardKind::Chat(session) => session.terminal.as_ref().expect("terminal-backed chat").id,
            _ => panic!("expected terminal"),
        }
    }

    /// Construct published18 through the real 17 and 18 migrations, saving the
    /// view between them; never downgrade a newer store.
    fn published18(path: &Path, pane: &Pane) -> (String, String) {
        let mut db = Connection::open(path).unwrap();
        let tx = db.transaction().unwrap();
        super::super::migrate_through(&tx, 0, 17).unwrap();
        let channel = crate::model::ChannelId::new();
        tx.execute("INSERT INTO projects(repository,name,ordinal,kind) VALUES('/saved','saved',1,'folder')", []).unwrap();
        tx.execute("INSERT INTO channels(id,repository,title,ordinal,title_source) VALUES(?1,'/saved','saved',1,2)", [channel.to_string()]).unwrap();
        let scope = serde_json::to_string(&Scope::Channel(channel)).unwrap();
        let panes = serde_json::to_string(&vec![pane.clone()]).unwrap();
        tx.execute(
            "INSERT INTO shared_view_scopes(scope,channel) VALUES(?1,?2)",
            params![scope, channel.to_string()],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO shared_views(scope,revision,panes,retired) VALUES(?1,7,?2,'[]')",
            params![scope, panes],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO shared_view_panes(id,scope) VALUES(?1,?2)",
            params![pane.id.to_string(), scope],
        )
        .unwrap();
        let identity: String = tx
            .query_row("SELECT identity FROM metadata WHERE key=0", [], |row| {
                row.get(0)
            })
            .unwrap();
        super::super::migrate_through(&tx, 17, 18).unwrap();
        tx.pragma_update(None, "user_version", 18).unwrap();
        tx.commit().unwrap();
        (identity, scope)
    }
    fn files(path: &Path) -> (Vec<u8>, Option<Vec<u8>>) {
        let wal = path.with_file_name(format!(
            "{}-wal",
            path.file_name().unwrap().to_str().unwrap()
        ));
        (std::fs::read(path).unwrap(), std::fs::read(wal).ok())
    }

    #[test]
    fn pin_commits_leave_the_connection_as_durable_as_they_found_it() {
        let directory = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&directory.path().join("registry.sqlite3")).unwrap();
        let synchronous = |registry: &Registry| -> i64 {
            registry
                .db
                .pragma_query_value(None, "synchronous", |row| row.get(0))
                .unwrap()
        };
        let durable = synchronous(&registry);
        let terminal = TerminalId::new();
        registry.pin_window_terminals(&[terminal]).unwrap();
        assert_eq!(synchronous(&registry), durable);
        let generation = registry
            .retention_pin_generation(terminal)
            .unwrap()
            .unwrap();
        registry
            .forget_retention_pin(terminal, &generation)
            .unwrap();
        assert_eq!(synchronous(&registry), durable);
        assert_eq!(registry.retention_pin_generation(terminal).unwrap(), None);
        // A failed write reports its own cause and still restores durability.
        registry
            .db
            .execute_batch("PRAGMA user_version=9999")
            .unwrap();
        assert!(registry.pin_window_terminals(&[terminal]).is_err());
        assert_eq!(synchronous(&registry), durable);
    }

    #[test]
    fn local_window_terminal_pins_survive_disconnect_and_registry_restart() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("registry.sqlite3");
        let terminal = TerminalId::new();
        let mut registry = Registry::at(&path).unwrap();
        registry.pin_window_terminals(&[terminal]).unwrap();
        registry.pin_window_terminals(&[]).unwrap();
        assert_eq!(
            registry
                .pinned_terminals(&BTreeSet::from([terminal]))
                .unwrap(),
            BTreeSet::from([terminal])
        );
        drop(registry);
        let mut reopened = Registry::at(&path).unwrap();
        assert!(
            reopened
                .pinned_terminals(&BTreeSet::from([terminal]))
                .unwrap()
                .contains(&terminal)
        );
        let generation = reopened
            .retention_pin_generation(terminal)
            .unwrap()
            .unwrap();
        reopened
            .forget_retention_pin(terminal, &generation)
            .unwrap();
        assert!(
            reopened
                .pinned_terminals(&BTreeSet::from([terminal]))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn stale_close_cannot_erase_republished_or_recreated_window_ownership() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("registry.sqlite3");
        let mut registry = Registry::at(&path).unwrap();
        let mut publisher = registry.execution_connection().unwrap();
        let terminal = TerminalId::new();
        publisher.pin_window_terminals(&[terminal]).unwrap();
        let closing = registry
            .retention_pin_generation(terminal)
            .unwrap()
            .unwrap();
        publisher.pin_window_terminals(&[terminal]).unwrap();
        let replacement = registry
            .retention_pin_generation(terminal)
            .unwrap()
            .unwrap();
        assert_ne!(replacement, closing);
        registry.forget_retention_pin(terminal, &closing).unwrap();
        assert_eq!(
            registry.retention_pin_generation(terminal).unwrap(),
            Some(replacement.clone())
        );
        registry
            .forget_retention_pin(terminal, &replacement)
            .unwrap();
        publisher.pin_window_terminals(&[terminal]).unwrap();
        registry
            .forget_retention_pin(terminal, &replacement)
            .unwrap();
        let recreated = registry
            .retention_pin_generation(terminal)
            .unwrap()
            .unwrap();
        assert_ne!(recreated, replacement);
        assert!(
            registry
                .pinned_terminals(&BTreeSet::from([terminal]))
                .unwrap()
                .contains(&terminal)
        );
    }

    #[test]
    fn published18_migration_backfills_saved_panes_without_changing_model() {
        for as_chat in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("registry.sqlite3");
            let mut pane = terminal_pane();
            if as_chat {
                let CardKind::Terminal(terminal) = pane.kind else {
                    unreachable!()
                };
                pane.kind = CardKind::Chat(crate::chat::Session {
                    id: terminal.id,
                    launch: crate::chat::Launch {
                        provider: crate::agent::Provider::Claude,
                        recipe: terminal.launch.clone(),
                        session_id: None,
                        draft_model: None,
                    },
                    proof: terminal.continuity.live_proof(),
                    terminal: Some(Box::new(terminal)),
                    owned_codex_listener: None,
                    native_continuity: Default::default(),
                });
            }
            let (identity, scope) = published18(&path, &pane);
            let before = Connection::open(&path).unwrap();
            assert_eq!(
                before
                    .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                    .unwrap(),
                18
            );
            assert_eq!(
                before
                    .query_row(
                        "SELECT count(*) FROM sqlite_schema WHERE name='terminal_retention_pins'",
                        [],
                        |row| row.get::<_, u32>(0)
                    )
                    .unwrap(),
                0
            );
            drop(before);
            let registry = Registry::at(&path).unwrap();
            assert_eq!(
                registry
                    .db
                    .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                    .unwrap(),
                super::super::SCHEMA_VERSION
            );
            assert_eq!(registry.model().unwrap().identity.to_string(), identity);
            let saved = super::super::views::read(
                &registry.db,
                &serde_json::from_str::<Scope>(&scope).unwrap(),
            )
            .unwrap();
            assert_eq!(saved.panes, vec![pane.clone()]);
            assert_eq!(saved.revision, 7);
            assert!(
                registry
                    .pinned_terminals(&BTreeSet::from([terminal(&pane)]))
                    .unwrap()
                    .contains(&terminal(&pane))
            );
            drop(registry);
            assert!(
                Registry::at(&path)
                    .unwrap()
                    .pinned_terminals(&BTreeSet::from([terminal(&pane)]))
                    .unwrap()
                    .contains(&terminal(&pane))
            );
        }
    }

    #[test]
    fn damaged_published18_pane_backfill_refuses_without_publishing_schema_or_losing_bytes() {
        for damage in ["json", "owner", "duplicate"] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("registry.sqlite3");
            let pane = terminal_pane();
            let (_, scope) = published18(&path, &pane);
            let db = Connection::open(&path).unwrap();
            match damage {
                "json" => {
                    db.execute("UPDATE shared_views SET panes='not-json'", [])
                        .unwrap();
                }
                "owner" => {
                    db.execute("DELETE FROM shared_view_panes", []).unwrap();
                }
                "duplicate" => {
                    db.execute(
                        "UPDATE shared_views SET panes=?1",
                        [serde_json::to_string(&vec![pane.clone(), pane]).unwrap()],
                    )
                    .unwrap();
                }
                _ => unreachable!(),
            }
            let saved: String = db
                .query_row(
                    "SELECT panes FROM shared_views WHERE scope=?1",
                    [&scope],
                    |row| row.get(0),
                )
                .unwrap();
            drop(db);
            let original = files(&path);
            assert!(Registry::at(&path).is_err());
            assert_eq!(
                files(&path),
                original,
                "failed {damage} migration must retain original bytes"
            );
            let db = Connection::open(&path).unwrap();
            assert_eq!(
                db.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                    .unwrap(),
                18
            );
            assert_eq!(
                db.query_row(
                    "SELECT panes FROM shared_views WHERE scope=?1",
                    [&scope],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
                saved
            );
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM sqlite_schema WHERE name='terminal_retention_pins'",
                    [],
                    |row| row.get::<_, u32>(0)
                )
                .unwrap(),
                0
            );
        }
    }

    /// Build the actual outbox19 predecessor, never a downgraded retention store.
    fn outbox19(path: &Path, pane: &Pane) -> (String, String) {
        use crate::{
            agent::Provider,
            agent_execution::{Spec, Surface, Target},
            automations::{
                Definition, DirectoryIdentity, LifecycleCause, Schedule, SchedulePattern,
                SessionMode,
            },
        };
        let (identity, scope) = published18(path, pane);
        let mut db = Connection::open(path).unwrap();
        let tx = db.transaction().unwrap();
        super::super::migrate_through(&tx, 18, 19).unwrap();
        let automation = super::super::automations::create_automation_in(
            &tx,
            Definition {
                name: "Retained private name".into(),
                prompt: "Retained private prompt".into(),
                agent: Spec {
                    provider: Provider::Codex,
                    account: None,
                    target: Target {
                        repository: "/saved".into(),
                        directory: "/saved".into(),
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
        super::super::automation_audit::record(
            &tx,
            &automation,
            LifecycleCause::ProjectClosed,
            None,
        )
        .unwrap();
        super::super::automation_notifications::queue(
            &tx,
            &automation,
            LifecycleCause::ProjectClosed,
            None,
        )
        .unwrap();
        tx.execute(
            "INSERT INTO shared_view_edits(operation,scope) VALUES(?1,?2)",
            params![uuid::Uuid::new_v4().to_string(), scope],
        )
        .unwrap();
        tx.pragma_update(None, "user_version", 19).unwrap();
        tx.commit().unwrap();
        (identity, scope)
    }

    fn table_rows(
        db: &Connection,
    ) -> std::collections::BTreeMap<String, Vec<Vec<rusqlite::types::Value>>> {
        let names = db
            .prepare("SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        names
            .into_iter()
            .map(|name| {
                let quoted = name.replace('"', "\"\"");
                // A WITHOUT ROWID table orders by its primary key instead.
                let mut statement = db
                    .prepare(&format!("SELECT * FROM \"{quoted}\" ORDER BY rowid"))
                    .or_else(|_| db.prepare(&format!("SELECT * FROM \"{quoted}\" ORDER BY 1")))
                    .unwrap();
                let columns = statement.column_count();
                let rows = statement
                    .query_map([], |row| {
                        (0..columns)
                            .map(|column| row.get(column))
                            .collect::<rusqlite::Result<Vec<_>>>()
                    })
                    .unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .unwrap();
                (name, rows)
            })
            .collect()
    }

    #[test]
    fn authentic_outbox19_migrates_to_retention20_without_changing_receipts() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("outbox19.sqlite3");
        let pane = terminal_pane();
        let (identity, scope) = outbox19(&path, &pane);
        let db = Connection::open(&path).unwrap();
        assert_eq!(
            db.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .unwrap(),
            19
        );
        // The new history column has an exact insertion-order backfill;
        // original payload projection must not hide its value or lineage.
        let expected_previous = db.prepare(
            "SELECT id,lag(id) OVER(PARTITION BY automation ORDER BY rowid) FROM automation_firings ORDER BY rowid"
        ).unwrap().query_map([], |row| Ok((row.get::<_,String>(0)?, row.get::<_,Option<String>>(1)?)))
            .unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap();
        let mut before = table_rows(&db);
        assert!(!before.contains_key("terminal_retention_pins"));
        assert!(!before.contains_key("shared_terminal_retention_pins"));
        assert!(!before.contains_key("deleted_channels"));
        assert_eq!(before["automation_notifications"].len(), 1);
        assert_eq!(before["automation_lifecycle"].len(), 2);
        assert_eq!(before["shared_view_edits"].len(), 1);
        // Schema 27 drops the retired channel-work tables.
        before.retain(|name, _| !name.starts_with("channel_work_"));
        let attention = super::super::automation_notifications::pending(&db, 100).unwrap();
        assert_eq!(attention.len(), 1);
        drop(db);
        // Schema 23 replaces the view tables; their content is compared as views.
        let edit = before.remove("shared_view_edits").unwrap()[0][0].clone();
        for table in ["shared_view_scopes", "shared_views", "shared_view_panes"] {
            before.remove(table).unwrap();
        }
        let scope_value: Scope = serde_json::from_str(&scope).unwrap();
        let mut migrated_binding = None;
        for _ in 0..2 {
            let registry = Registry::at(&path).unwrap();
            let previous = registry
                .db
                .prepare("SELECT id,previous_firing FROM automation_firings ORDER BY rowid")
                .unwrap()
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            assert_eq!(previous, expected_previous);
            assert_eq!(
                registry
                    .db
                    .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                    .unwrap(),
                super::super::SCHEMA_VERSION
            );
            let mut after = table_rows(&registry.db);
            assert!(after.remove("console_relaunches").unwrap().is_empty());
            assert!(
                after.remove("automation_run_attention").unwrap().is_empty(),
                "the added run-attention table must not replay historical runs"
            );
            assert!(
                after
                    .remove("automation_precheck_history_cleanup")
                    .unwrap()
                    .is_empty()
            );
            assert!(
                after
                    .remove("automation_retired_manual_requests")
                    .unwrap()
                    .is_empty()
            );
            // History22 appends the previous firing and schema 55 whether the
            // run opened its pane; preserve every original firing payload in
            // this published19 comparison.
            for row in after.get_mut("automation_firings").unwrap() {
                assert_eq!(row.len(), 10);
                assert_eq!(row.pop(), Some(rusqlite::types::Value::Null));
                row.pop().unwrap();
            }
            // Schema 56 shows every agent of an older store in the workspace.
            for agent in after.get_mut("agents").unwrap() {
                assert_eq!(agent.pop(), Some(rusqlite::types::Value::Integer(1)));
            }
            assert!(after.remove("terminal_retention_pins").unwrap().is_empty());
            let operations = after.remove("view_operations").unwrap();
            assert_eq!(operations.len(), 1);
            assert_eq!(
                operations[0][0], edit,
                "the applied edit must still be recognized"
            );
            assert!(after.remove("retired_panes").unwrap().is_empty());
            for table in ["view_scopes", "view_revision_clock", "panes"] {
                after.remove(table).unwrap();
            }
            let view = super::super::views::read(&registry.db, &scope_value).unwrap();
            assert_eq!((view.revision, view.panes), (7, vec![pane.clone()]));
            // Schema 25 records each session's channel, backfilled from the
            // saved view so the terminal keeps it after its pane goes.
            let Scope::Channel(channel) = &scope_value else {
                panic!("outbox19 saves a channel view")
            };
            assert_eq!(
                after.remove("session_channels").unwrap(),
                vec![vec![
                    rusqlite::types::Value::Text(terminal(&pane).to_string()),
                    rusqlite::types::Value::Text(channel.to_string())
                ]]
            );
            assert_eq!(
                after.remove("shared_terminal_retention_pins").unwrap(),
                vec![vec![
                    rusqlite::types::Value::Text(pane.id.to_string()),
                    rusqlite::types::Value::Text(terminal(&pane).to_string())
                ]]
            );
            // Schema 26 binds each saved terminal pane to a durable generation.
            // The backfill advances the registry watermark once so an older
            // gesture cannot act on the newly initialized binding.
            let prior_sequence = match before["metadata"][0][2] {
                rusqlite::types::Value::Integer(sequence) => sequence,
                ref value => panic!("unexpected metadata sequence: {value:?}"),
            };
            let bindings = after.remove("terminal_pane_bindings").unwrap();
            if let Some(migrated_binding) = &migrated_binding {
                assert_eq!(&bindings, migrated_binding);
            } else {
                let expected = vec![vec![
                    rusqlite::types::Value::Text(pane.id.to_string()),
                    rusqlite::types::Value::Integer(prior_sequence + 1),
                    rusqlite::types::Value::Integer(view.revision as i64),
                    rusqlite::types::Value::Text(serde_json::to_string(&pane.kind).unwrap()),
                    rusqlite::types::Value::Null,
                ]];
                assert_eq!(bindings, expected);
                before.get_mut("metadata").unwrap()[0][2] =
                    rusqlite::types::Value::Integer(prior_sequence + 1);
                migrated_binding = Some(bindings);
            }
            // Schema 28 adds private pane chat ownership, schema 29 deletion
            // history, schema 32 automation attention resolution, schema 33
            // lineage predecessors, schema 34 project order, schema 35
            // chat-pane successions, schema 37 agent run continuations,
            // schema 39 agent browser panes and schema 42 local draft
            // provenance. Schemas 44 and 46 add saved commands, and schema 47
            // prepared-resume receipts. Schema 49 adds project-close
            // sequence stamps, schema 55 automation run panes and schema 56
            // conversations taken over from automations. These start empty
            // for this fixture.
            for table in [
                "pane_chat_starts",
                "pane_chat_allocations",
                "local_pane_chat_drafts",
                "pane_chat_prepared_resumes",
                "local_pane_chat_replacements",
                "deleted_channels",
                "automation_attention_resolution",
                "session_lineage_predecessors",
                "project_order",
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
                "scope_retired_panes",
                "detached_view_operations",
                "project_close_sequences",
                "automation_auto_panes",
                "automation_detached_agents",
                "device_peer_lineages",
                "device_lineages",
                "automation_prompt_decisions",
                "automation_prompt_settled",
                "automation_prompt_opt_outs",
                "automation_builtins_added",
                "automation_merge_arms",
                "automation_merge_starts",
                "automation_steward_queue",
                "holds",
                "agent_widenings",
                "automation_prompts_sent",
            ]
            .into_iter()
            .chain(super::super::command_schema::TABLE_NAMES)
            .chain(super::super::COMMAND_RUNTIME_TABLES.iter().copied())
            {
                assert_eq!(after.remove(table).unwrap(), Vec::<Vec<_>>::new());
            }
            // Schema 68 notes whose permission mode an older store never kept.
            for row in after.remove("chat_owed_modes").unwrap() {
                assert_eq!(row[1], rusqlite::types::Value::Text(String::new()));
            }
            // The build that opened the store, which none did before.
            assert_eq!(after.remove("last_opened").unwrap().len(), 1);
            // Schema 60 adds the built-in an automation is and the input an
            // event gave a firing; none of these has either.
            for (table, columns) in [("automations", 1), ("automation_firings", 1)] {
                for row in after.get_mut(table).unwrap() {
                    for _ in 0..columns {
                        assert_eq!(row.pop(), Some(rusqlite::types::Value::Null));
                    }
                }
            }
            // Schema 30 adds each channel's checkout, which a channel made
            // before it lacks: it works in the main checkout. Schema 51 marks
            // a channel internal, which none of these is. Schema 59 adds the
            // name an agent gave it, which none has. Schema 64 adds the agent
            // lineage that created it, which none has.
            for channel in after.get_mut("channels").unwrap() {
                assert_eq!(channel.pop(), Some(rusqlite::types::Value::Null));
                assert_eq!(channel.pop(), Some(rusqlite::types::Value::Null));
                assert_eq!(channel.pop(), Some(rusqlite::types::Value::Integer(0)));
                assert_eq!(channel.pop(), Some(rusqlite::types::Value::Null));
            }
            // Schema 61 takes the folder's own name from the channel opening
            // it made, which its conversation names instead.
            for channel in before.get_mut("channels").unwrap() {
                channel[2] = rusqlite::types::Value::Text(String::new());
            }
            // Schema 43 adds a nullable courier claim to each message, and
            // schema 58 the computers a relayed or carried one came from.
            for message in after.get_mut("messages").unwrap() {
                assert_eq!(message.pop(), Some(rusqlite::types::Value::Null));
                assert_eq!(message.pop(), Some(rusqlite::types::Value::Null));
                assert_eq!(message.pop(), Some(rusqlite::types::Value::Null));
            }
            assert_eq!(
                after, before,
                "every original table value, including audit/outbox/view receipts, must remain exact"
            );
            assert_eq!(
                registry.pending_automation_notifications(100).unwrap(),
                attention
            );
            assert_eq!(registry.model().unwrap().identity.to_string(), identity);
            assert_eq!(
                super::super::views::store::owner(&registry.db, pane.id).unwrap(),
                Some(scope_value.clone())
            );
            assert!(
                registry
                    .pinned_terminals(&BTreeSet::from([terminal(&pane)]))
                    .unwrap()
                    .contains(&terminal(&pane))
            );
        }
        // The exact pending journal receipt still acknowledges after migration;
        // terminal membership is independent of this destructive outbox ACK.
        let mut registry = Registry::at(&path).unwrap();
        assert!(
            registry
                .acknowledge_automation_notification(&attention[0])
                .unwrap()
        );
        assert!(
            registry
                .pending_automation_notifications(100)
                .unwrap()
                .is_empty()
        );
        assert!(
            registry
                .pinned_terminals(&BTreeSet::from([terminal(&pane)]))
                .unwrap()
                .contains(&terminal(&pane))
        );
        assert!(
            !registry
                .acknowledge_automation_notification(&attention[0])
                .unwrap()
        );
    }

    #[test]
    fn outbox19_unknown_layout_and_retention_version_aliases_refuse_without_writes() {
        for damage in [
            "unknown19",
            "false20",
            "private_retention19",
            "damaged_saved19",
            "downgraded20",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("refused.sqlite3");
            let pane = terminal_pane();
            if damage == "private_retention19" {
                published18(&path, &pane);
                let mut db = Connection::open(&path).unwrap();
                let tx = db.transaction().unwrap();
                // Reproduce the old PRIVATE conflicting19 allocation only as
                // a negative preimage. It is not the authentic predecessor.
                super::migrate(&tx).unwrap();
                tx.pragma_update(None, "user_version", 19).unwrap();
                tx.commit().unwrap();
            } else {
                outbox19(&path, &pane);
                if damage == "downgraded20" {
                    // Start from an actually migrated current store, then
                    // relabel only its header. Extra known objects are not an
                    // authentic outbox19 layout and must not be reopened.
                    drop(Registry::at(&path).unwrap());
                }
                let db = Connection::open(&path).unwrap();
                db.execute_batch(if damage == "unknown19" {
                    "CREATE TABLE unknown_outbox_payload(value TEXT) STRICT;"
                } else if damage == "damaged_saved19" {
                    "UPDATE shared_views SET panes='not-json';"
                } else if damage == "downgraded20" {
                    "PRAGMA user_version=19;"
                } else {
                    "PRAGMA user_version=20;"
                })
                .unwrap();
            }
            let original = files(&path);
            let error = Registry::at(&path)
                .err()
                .expect("an unknown or mislabeled layout must refuse");
            assert!(
                if damage == "damaged_saved19" {
                    error.contains("Cannot recover saved terminal retention")
                } else {
                    error.contains("layout does not match published schema")
                },
                "{damage}: {error}"
            );
            assert_eq!(
                files(&path),
                original,
                "{damage} may not publish migration or change journal bytes"
            );
        }
    }

    #[test]
    fn retained_pin_connections_refuse_newer_or_drifted_schema_without_empty_success_or_dml() {
        for alteration in [
            format!("PRAGMA user_version={}", super::super::SCHEMA_VERSION + 1),
            "CREATE INDEX unexpected_retention ON terminal_retention_pins(generation)".to_owned(),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("registry.sqlite3");
            let mut registry = Registry::at(&path).unwrap();
            let terminal = TerminalId::new();
            registry.pin_window_terminals(&[terminal]).unwrap();
            let generation = registry
                .retention_pin_generation(terminal)
                .unwrap()
                .unwrap();
            let writer = registry.execution_connection().unwrap();
            writer.db.execute_batch(&alteration).unwrap();
            let changed = registry.db.total_changes();
            assert!(
                registry
                    .pinned_terminals(&BTreeSet::from([terminal]))
                    .is_err()
            );
            assert!(registry.retention_pin_generation(terminal).is_err());
            assert!(registry.missing_retention_pins(&[terminal]).is_err());
            assert_eq!(registry.missing_retention_pins(&[]), Ok(Vec::new()));
            assert!(registry.pin_window_terminals(&[terminal]).is_err());
            assert!(
                registry
                    .forget_retention_pin(terminal, &generation)
                    .is_err()
            );
            assert_eq!(registry.db.total_changes(), changed);
            assert_eq!(
                writer
                    .db
                    .query_row(
                        "SELECT generation FROM terminal_retention_pins WHERE terminal=?1",
                        [terminal.to_string()],
                        |row| row.get::<_, String>(0)
                    )
                    .unwrap(),
                generation
            );
            drop(writer);
            drop(registry);
            let original = files(&path);
            assert!(Registry::at(&path).is_err());
            assert_eq!(files(&path), original);
        }
    }

    #[test]
    fn candidate_census_uses_indexes_and_does_not_parse_unrelated_saved_view_bodies() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("registry.sqlite3");
        let pane = terminal_pane();
        published18(&path, &pane);
        let mut registry = Registry::at(&path).unwrap();
        let history: Vec<_> = (0..2000).map(|_| TerminalId::new()).collect();
        registry.pin_window_terminals(&history).unwrap();
        let unrelated = Scope::Worktree {
            repository: "/saved".into(),
            path: "/saved/unrelated".into(),
        };
        registry
            .apply(&crate::workspace_model::ModelEdit::SeedView {
                scope: unrelated.clone(),
                panes: vec![],
                closed: vec![],
            })
            .unwrap();
        // A census that read saved panes would fail on these descriptors.
        // Target membership was already established by the migration.
        assert!(
            registry
                .db
                .execute("UPDATE panes SET descriptor='not-json'", [])
                .unwrap()
                > 0
        );
        let missing = TerminalId::new();
        let candidates = BTreeSet::from([terminal(&pane), history[17], missing]);
        assert_eq!(
            registry.pinned_terminals(&candidates).unwrap(),
            BTreeSet::from([terminal(&pane), history[17]])
        );
        let plan: Vec<String> = registry
            .db
            .prepare(&format!("EXPLAIN QUERY PLAN {PINNED_SQL}"))
            .unwrap()
            .query_map([missing.to_string()], |row| row.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|line| line.contains("SEARCH terminal_retention_pins")),
            "{plan:?}"
        );
        assert!(
            plan.iter()
                .any(|line| line.contains("SEARCH shared_terminal_retention_pins")),
            "{plan:?}"
        );
        assert!(
            !plan
                .iter()
                .any(|line| line.contains("SCAN terminal_retention_pins")
                    || line.contains("SCAN shared_terminal_retention_pins")
                    || line.contains(" panes")),
            "{plan:?}"
        );
    }
}
