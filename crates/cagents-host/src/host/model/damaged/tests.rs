use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use rusqlite::Connection;
use uuid::Uuid;

use crate::{
    agent::Provider,
    agent_execution::{Destination, Origin, Spec, Submit, Surface, Target},
    automations::{
        Definition, DirectoryIdentity, Occurrence, Schedule, SchedulePattern, SessionMode, Trigger,
        When,
    },
    damaged_database::{self, Loss, Report},
    host::model::{Registry, Retained},
    model::{
        BrowserId, BrowserRestoreFidelity, BrowserSession, CardId, CardKind, ChannelId, ProjectKind,
    },
    workspace_model::{
        ModelEdit,
        views::{Pane, Scope},
    },
};

const UNFINISHED: &str =
    "SELECT count(*) FROM agent_runs WHERE state IN ('accepted', 'running', 'waiting')";
const DISPATCHED: &str = "SELECT count(*) FROM agent_dispatches";
const FIRING: &str = "SELECT count(*) FROM automation_firings
     WHERE json_extract(record, '$.state') IN ('prechecking', 'accepted', 'running', 'waiting')
        OR state IN ('\"prechecking\"', '\"accepted\"', '\"running\"', '\"waiting\"')";
const ENABLED: &str = "SELECT count(*) FROM automations
     WHERE json_extract(record, '$.enabled') OR json_extract(record, '$.next') IS NOT NULL";
const HELD: &str =
    "SELECT count(*) FROM automations WHERE json_extract(record, '$.active_firing') IS NOT NULL";

/// The registry of a service that stopped with a project open, an agent handed
/// its prompt, another waiting to be, and an automation that is on and has a
/// run under way.
fn saved_registry(directory: &Path) -> PathBuf {
    let path = directory.join("model.sqlite3");
    let repository = directory.join("Fixture");
    std::fs::create_dir(&repository).unwrap();
    let mut registry = Registry::at(&path).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: repository.clone(),
            name: "Fixture".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let agent = Spec {
        provider: Provider::Claude,
        account: None,
        target: Target {
            repository: repository.clone(),
            directory: repository,
            placement: None,
        },
        surface: Surface::Chat,
        model: None,
        permission_mode: None,
        reasoning_effort: None,
    };
    for key in ["handed over", "waiting"] {
        let accepted = registry
            .submit_agent(
                &Origin::User,
                &Submit {
                    name: None,
                    destination: Destination::New(agent.clone()),
                    prompt: format!("Read the fixture, {key}"),
                    idempotency_key: key.into(),
                },
                1,
            )
            .unwrap();
        if key == "handed over" {
            assert!(registry.claim_agent_dispatch(&accepted, 2).unwrap());
        }
    }
    let created = registry
        .create_automation(
            Definition {
                name: "Review daily".into(),
                prompt: "Review the fixture".into(),
                agent,
                when: When::Schedule(Schedule {
                    pattern: SchedulePattern::Daily { hour: 9, minute: 0 },
                    timezone: "America/Vancouver".into(),
                }),
                builtin: None,
                bot: Default::default(),
                visibility: None,
                session_mode: SessionMode::Reuse,
                reuse_minutes: None,
                account_chosen: false,
                precheck: None,
                command: None,
            },
            100,
            DirectoryIdentity {
                device: 1,
                inode: 1,
            },
        )
        .unwrap();
    let automation = registry
        .set_automation_enabled(
            created.id,
            created.revision,
            Some(Occurrence {
                due_ms: 60_000,
                local: "future fixture minute".into(),
            }),
            true,
            150,
        )
        .unwrap();
    registry
        .claim_automation(
            automation.id,
            automation.execution_revision,
            None,
            Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            200,
        )
        .unwrap();
    drop(registry);
    let db = Connection::open(&path).unwrap();
    for (what, expected) in [
        (UNFINISHED, 3),
        (DISPATCHED, 1),
        (FIRING, 1),
        (ENABLED, 1),
        (HELD, 1),
    ] {
        assert_eq!(count(&db, what), expected, "{what}");
    }
    db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
    path
}

fn count(db: &Connection, query: &str) -> i64 {
    db.query_row(query, [], |row| row.get(0)).unwrap()
}

/// What the registry has its rows in, by the first page of each.
fn trees(path: &Path, kind: &str) -> Vec<(String, u64)> {
    Connection::open(path)
        .unwrap()
        .prepare("SELECT name, rootpage FROM sqlite_schema WHERE type = ?1 AND rootpage > 0")
        .unwrap()
        .query_map([kind], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// Copies the registry at `from` with its page `page` as a bad sector would
/// leave it.
fn damaged_copy(from: &Path, page: u64, into: &Path) -> PathBuf {
    let mut bytes = std::fs::read(from).unwrap();
    let size = usize::from(u16::from_be_bytes([bytes[16], bytes[17]]));
    let start = usize::try_from(page - 1).unwrap() * size;
    // The first page begins with the header, which names the file as SQLite's.
    let skipped = if page == 1 { 100 } else { 0 };
    bytes[start + skipped..start + 512].fill(0xff);
    let path = into.join("model.sqlite3");
    std::fs::write(&path, bytes).unwrap();
    path
}

fn identity(path: &Path) -> String {
    Connection::open(path)
        .unwrap()
        .query_row("SELECT identity FROM metadata", [], |row| row.get(0))
        .unwrap()
}

/// Does what a start does with the registry, first as it finds it. Then nothing
/// is damaged any more, so the next start keeps all of it.
fn start(path: &Path, what: &str) -> Registry {
    // As the check of a service that ran would leave it: not every start reads
    // the page.
    damaged_database::note(path);
    let registry = Registry::open_or_repair_at(path)
        .unwrap_or_else(|error| panic!("{what} is damaged: {error}"));
    let orphans = count(
        &registry.db,
        "SELECT count(*) FROM pragma_foreign_key_check",
    );
    assert_eq!(orphans, 0, "{what}");
    assert_eq!(damaged_database::find(path).unwrap(), None, "{what}");
    registry
        .model()
        .unwrap_or_else(|error| panic!("{what} is damaged: {error}"));
    registry
}

/// Whatever table is damaged, the service starts, and nothing it may have done
/// already is done again.
#[test]
fn a_service_starts_after_a_page_of_any_table_is_damaged() {
    let source = tempfile::tempdir().unwrap();
    let saved = saved_registry(source.path());
    let before = identity(&saved);
    let tables = trees(&saved, "table");
    for needed in ["agent_dispatches", "automation_firings", "sqlite_sequence"] {
        assert!(tables.iter().any(|(table, _)| table == needed), "{needed}");
    }
    for (table, page) in tables {
        let directory = tempfile::tempdir().unwrap();
        let path = damaged_copy(&saved, page, directory.path());
        let bytes = std::fs::read(&path).unwrap();
        let mut registry = start(&path, &table);
        let report = damaged_database::take_report(&path);
        if table == "last_opened" {
            // Nothing the person had is lost with it, and nothing was ended.
            assert_eq!(report, None);
            let held = [UNFINISHED, DISPATCHED, FIRING, ENABLED, HELD]
                .map(|query| count(&registry.db, query));
            assert_eq!(held, [3, 1, 1, 1, 1]);
            assert_eq!(identity(&path), before);
            continue;
        }
        let report = report.unwrap_or_else(|| panic!("{table} was replaced unsaid"));
        assert_eq!(std::fs::read(&report.kept).unwrap(), bytes, "{table}");
        assert_ne!(identity(&path), before, "{table}");

        let held =
            [UNFINISHED, DISPATCHED, FIRING, ENABLED, HELD].map(|query| count(&registry.db, query));
        match report.loss {
            Loss::Arrangement => assert_eq!(held, [3, 1, 1, 1, 1], "{table}"),
            Loss::Work => assert_eq!(held, [0, 0, 0, 1, 0], "{table}"),
            Loss::Automations => assert_eq!(held, [0; 5], "{table}"),
            Loss::Everything => panic!("{table} is one table"),
        }
        let expected = match table.as_str() {
            "projects" | "channels" | "panes" | "view_scopes" | "metadata" => {
                Some(Loss::Arrangement)
            }
            "agents" | "agent_runs" | "agent_dispatches" | "messages" => Some(Loss::Work),
            "automations" | "automation_firings" | "sqlite_sequence" => Some(Loss::Automations),
            _ => None,
        };
        if let Some(expected) = expected {
            assert_eq!(report.loss, expected, "{table}");
        }

        registry
            .interrupt_unproven_agent_runs_except(5_000, &Retained::default())
            .unwrap_or_else(|error| panic!("{table} is damaged: {error}"));
        registry
            .apply(&ModelEdit::OpenProject {
                repository: directory.path().to_owned(),
                name: "Another".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap_or_else(|error| panic!("{table} is damaged: {error}"));
        drop(registry);
        let after = identity(&path);
        drop(start(&path, &table));
        assert_eq!(identity(&path), after, "{table}");
        assert_eq!(damaged_database::take_report(&path), None, "{table}");
    }
}

/// Runs end with a loss of work, but a chat that is still to get its permission
/// mode back is owed it as before.
#[test]
fn a_chat_is_still_owed_its_permission_mode_after_work_is_lost() {
    let source = tempfile::tempdir().unwrap();
    let saved = saved_registry(source.path());
    let owed = BTreeMap::from([("conversation".to_owned(), "plan".to_owned())]);
    let mut registry = Registry::at(&saved).unwrap();
    registry.save_owed_modes(&owed).unwrap();
    registry
        .db
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
    drop(registry);
    let tables = trees(&saved, "table");
    for (lost, loss) in [
        ("messages", Loss::Work),
        ("agent_runs", Loss::Work),
        ("automations", Loss::Automations),
    ] {
        let (_, page) = tables.iter().find(|(table, _)| table == lost).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = damaged_copy(&saved, *page, directory.path());
        let registry = start(&path, lost);
        let report = damaged_database::take_report(&path).unwrap();
        assert_eq!(report.loss, loss, "{lost}");
        assert_eq!(count(&registry.db, UNFINISHED), 0, "{lost}");
        assert_eq!(registry.owed_modes().unwrap(), owed, "{lost}");
    }
}

/// An index holds nothing its table doesn't, so everything goes on as it was
/// and nobody is told.
#[test]
fn a_damaged_index_costs_nothing() {
    let source = tempfile::tempdir().unwrap();
    let saved = saved_registry(source.path());
    let before = identity(&saved);
    for (index, page) in trees(&saved, "index") {
        let directory = tempfile::tempdir().unwrap();
        let path = damaged_copy(&saved, page, directory.path());
        let registry = start(&path, &index);
        let held =
            [UNFINISHED, DISPATCHED, FIRING, ENABLED, HELD].map(|query| count(&registry.db, query));
        assert_eq!(held, [3, 1, 1, 1, 1], "{index}");
        assert_eq!(identity(&path), before, "{index}");
        assert_eq!(damaged_database::take_report(&path), None, "{index}");
    }
}

/// The channels of a project whose row is lost are worth more than its name.
#[test]
fn a_lost_project_comes_back_by_the_name_of_its_folder() {
    let source = tempfile::tempdir().unwrap();
    let saved = saved_registry(source.path());
    let channels = Registry::at(&saved).unwrap().model().unwrap().channels;
    assert!(!channels.is_empty());
    let (_, page) = trees(&saved, "table")
        .into_iter()
        .find(|(table, _)| table == "projects")
        .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let path = damaged_copy(&saved, page, directory.path());
    let model = start(&path, "projects").model().unwrap();
    let names = model
        .projects
        .iter()
        .map(|project| project.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(names, ["Fixture"]);
    assert_eq!(model.channels.len(), channels.len());
}

/// A channel with one pane open and one closed, in the registry at `path`.
fn with_a_channel(path: &Path) -> (ModelEdit, Scope, [Pane; 2]) {
    let mut registry = Registry::at(path).unwrap();
    let repository = registry.model().unwrap().projects[0].repository.clone();
    let id = ChannelId::new();
    let create = ModelEdit::CreateChannel {
        id,
        repository: repository.clone(),
        title: "Release review".into(),
        title_source: Default::default(),
        checkout: None,
    };
    registry.apply(&create).unwrap();
    let panes = ["open", "closed"].map(|title| Pane {
        id: CardId::new(),
        title: title.into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        scope: None,
        kind: CardKind::Browser(BrowserSession {
            id: BrowserId::new(),
            current_url: format!("https://example.com/{title}").parse().unwrap(),
            history: vec![],
            history_index: 0,
            scroll_x: 0.,
            scroll_y: 0.,
            fidelity: BrowserRestoreFidelity::UrlOnly,
        }),
    });
    let scope = Scope::Channel(id);
    for closed in [vec![], vec![panes[1].id]] {
        registry
            .apply(&ModelEdit::SeedView {
                scope: scope.clone(),
                panes: panes.to_vec(),
                closed,
            })
            .unwrap();
    }
    // One without a channel, as an early version kept them.
    registry
        .apply(&ModelEdit::SeedView {
            scope: Scope::Worktree {
                repository: repository.clone(),
                path: repository.join("tree"),
            },
            panes: vec![],
            closed: vec![CardId::new()],
        })
        .unwrap();
    drop(registry);
    Connection::open(path)
        .unwrap()
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
    (create, scope, panes)
}

/// A window that has a lost view offers it again. What was open comes back,
/// and what the person had closed doesn't.
#[test]
fn a_window_brings_back_the_open_panes_of_a_lost_channel_but_no_closed_one() {
    let source = tempfile::tempdir().unwrap();
    let saved = saved_registry(source.path());
    let (create, scope, panes) = with_a_channel(&saved);
    for (table, page) in trees(&saved, "table") {
        if !matches!(table.as_str(), "channels" | "view_scopes" | "panes") {
            continue;
        }
        let directory = tempfile::tempdir().unwrap();
        let path = damaged_copy(&saved, page, directory.path());
        let mut registry = start(&path, &table);
        if table == "channels" {
            let others = "SELECT count(*) FROM view_scopes WHERE channel IS NULL";
            assert_eq!(count(&registry.db, others), 1);
            registry.apply(&create).unwrap();
        }
        registry
            .apply(&ModelEdit::SeedView {
                scope: scope.clone(),
                panes: panes.to_vec(),
                closed: vec![],
            })
            .unwrap();
        let shown = panes.each_ref().map(|pane| {
            registry
                .db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM panes WHERE id = ?1)",
                    [pane.id.to_string()],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap()
        });
        assert_eq!(shown, [true, false], "{table}");
    }
}

/// An automation may wait for a run that nothing remembers after the damage.
/// The person can turn it on all the same.
#[test]
fn an_automation_held_back_by_a_lost_run_can_be_turned_on_again() {
    let source = tempfile::tempdir().unwrap();
    let saved = saved_registry(source.path());
    let db = Connection::open(&saved).unwrap();
    db.execute(
        "UPDATE automations SET record = json_set(record, '$.blocked', 'Its last run was cut off')",
        [],
    )
    .unwrap();
    db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
    drop(db);
    for (table, page) in trees(&saved, "table") {
        if !matches!(
            table.as_str(),
            "automation_firings" | "automation_revisions" | "agents"
        ) {
            continue;
        }
        let directory = tempfile::tempdir().unwrap();
        let path = damaged_copy(&saved, page, directory.path());
        let mut registry = start(&path, &table);
        let record: String = registry
            .db
            .query_row("SELECT record FROM automations", [], |row| row.get(0))
            .unwrap();
        let automation: crate::automations::Automation = serde_json::from_str(&record).unwrap();
        assert_eq!(automation.blocked, None, "{table}");
        let due = Some(Occurrence {
            due_ms: 120_000,
            local: "a later fixture minute".into(),
        });
        let on = registry
            .set_automation_enabled(automation.id, automation.revision, due, true, 6_000)
            .unwrap_or_else(|error| panic!("{table} is damaged: {error}"));
        assert!(on.enabled, "{table}");
        let revision = count(
            &registry.db,
            "SELECT count(*) FROM automations JOIN automation_revisions AS kept
             ON kept.automation = automations.id
             AND kept.revision = json_extract(automations.record, '$.execution_revision')",
        );
        assert_eq!(revision, 1, "{table}");
    }
}

/// Damage inside a value leaves a file SQLite can read, but not what it says.
#[test]
fn a_record_that_makes_no_sense_any_more_is_lost_alone() {
    let source = tempfile::tempdir().unwrap();
    let saved = saved_registry(source.path());
    let (_, page) = trees(&saved, "index").remove(0);
    let directory = tempfile::tempdir().unwrap();
    let path = damaged_copy(&saved, page, directory.path());
    let mut bytes = std::fs::read(&path).unwrap();
    let prompt = b"\"Read the fixture, waiting\"";
    let mut garbled = 0;
    for at in 0..bytes.len() - prompt.len() {
        if bytes[at..].starts_with(prompt) {
            bytes[at] = b' ';
            garbled += 1;
        }
    }
    assert!(garbled > 0);
    std::fs::write(&path, bytes).unwrap();
    let registry = start(&path, "a record");
    assert_eq!(
        damaged_database::take_report(&path).unwrap().loss,
        Loss::Work
    );
    assert_eq!(count(&registry.db, "SELECT count(*) FROM agent_runs"), 2);
    assert_eq!(count(&registry.db, UNFINISHED), 0);
}

/// Some damage lets a service work for a long time. Where the file can't be
/// replaced, it goes on doing so.
#[test]
fn a_service_that_can_run_starts_although_its_registry_cannot_be_replaced() {
    let source = tempfile::tempdir().unwrap();
    let saved = saved_registry(source.path());
    let mut started = 0;
    for (index, page) in trees(&saved, "index") {
        let alone = tempfile::tempdir().unwrap();
        let runs = Registry::at(&damaged_copy(&saved, page, alone.path())).is_ok();
        let directory = tempfile::tempdir().unwrap();
        let path = damaged_copy(&saved, page, directory.path());
        // As many as are kept.
        for copy in ["", "-2", "-3", "-4", "-5", "-6", "-7", "-8"] {
            let copy = format!("model.sqlite3.damaged{copy}");
            std::fs::write(directory.path().join(copy), b"an earlier one").unwrap();
        }
        damaged_database::note(&path);
        assert_eq!(Registry::open_or_repair_at(&path).is_ok(), runs, "{index}");
        started += usize::from(runs);
    }
    assert!(started > 0);
}

/// A stop once the damaged file has its second name, before the replacement
/// took its place.
#[test]
fn a_replacement_cut_short_is_finished_and_still_tells_what_is_lost() {
    let source = tempfile::tempdir().unwrap();
    let saved = saved_registry(source.path());
    let (_, page) = trees(&saved, "table").remove(0);
    let directory = tempfile::tempdir().unwrap();
    let path = damaged_copy(&saved, page, directory.path());
    let replacement = damaged_database::replacement(&path);
    std::fs::copy(&saved, &replacement).unwrap();
    let mut noted = replacement.into_os_string();
    noted.push(".loss");
    std::fs::write(&noted, serde_json::to_vec(&Loss::Work).unwrap()).unwrap();
    let kept = directory.path().join("model.sqlite3.damaged");
    std::fs::hard_link(&path, &kept).unwrap();

    let registry = Registry::open_or_repair_at(&path).unwrap();
    assert_eq!(count(&registry.db, UNFINISHED), 3);
    assert_eq!(
        damaged_database::take_report(&path),
        Some(Report {
            kept,
            loss: Loss::Work
        })
    );
    assert!(!Path::new(&noted).exists());
}

/// Without the list of its tables nothing of a file can be read. It is kept,
/// and the service starts with a new one.
#[test]
fn a_file_with_nothing_to_read_is_kept_and_the_service_starts_anew() {
    let source = tempfile::tempdir().unwrap();
    let saved = saved_registry(source.path());
    let directory = tempfile::tempdir().unwrap();
    let path = damaged_copy(&saved, 1, directory.path());
    let bytes = std::fs::read(&path).unwrap();
    assert!(Registry::at(&path).is_err());
    let registry = Registry::open_or_repair_at(&path).unwrap();
    assert!(registry.model().unwrap().projects.is_empty());
    let kept = directory.path().join("model.sqlite3.damaged");
    assert_eq!(std::fs::read(&kept).unwrap(), bytes);
    assert_eq!(
        damaged_database::take_report(&path),
        Some(Report {
            kept,
            loss: Loss::Everything
        })
    );
}

/// A start that fails over anything but damage leaves the file alone.
#[test]
fn a_registry_of_a_newer_version_is_not_replaced() {
    let directory = tempfile::tempdir().unwrap();
    let path = saved_registry(directory.path());
    Connection::open(&path)
        .unwrap()
        .pragma_update(None, "user_version", 1_000_000)
        .unwrap();
    let before = std::fs::read(&path).unwrap();
    assert!(Registry::open_or_repair_at(&path).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(!directory.path().join("model.sqlite3.damaged").exists());
}
