use super::*;
use crate::{
    agent::Provider,
    agent_execution::{Agent, Origin, Spec, Surface, Target},
    automations::{Definition, DirectoryIdentity, Schedule, SchedulePattern, SessionMode},
    host::model::{Pause, pause_at},
    model::AgentId,
    workspace_model::delta::Mirror,
};
use std::process::Command;

fn fixture(kind: ProjectKind) -> (Registry, tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let repository = root.path().canonicalize().unwrap().join("project");
    fs::create_dir(&repository).unwrap();
    let mut registry = Registry::at(&root.path().join("workspace.sqlite3")).unwrap();
    registry
        .apply_delta(&ModelEdit::OpenProject {
            repository: repository.clone(),
            name: "Project".into(),
            kind,
        })
        .unwrap();
    (registry, root, repository)
}

fn worktree(repository: &Path, name: &str) -> Scope {
    Scope::Worktree {
        repository: repository.to_owned(),
        path: repository.join(name),
    }
}

fn seed_edit(scope: &Scope, panes: Vec<Pane>, closed: Vec<CardId>) -> ModelEdit {
    ModelEdit::SeedView {
        scope: scope.clone(),
        panes,
        closed,
    }
}

fn spec(repository: &Path, directory: PathBuf, placement: Option<Scope>) -> Spec {
    Spec {
        provider: Provider::Claude,
        account: None,
        target: Target {
            repository: repository.into(),
            directory,
            placement,
        },
        surface: Surface::Chat,
        model: None,
        permission_mode: None,
        reasoning_effort: None,
    }
}

fn definition(agent: Spec) -> Definition {
    Definition {
        name: "Review daily".into(),
        prompt: "Review the fixture".into(),
        agent,
        when: crate::automations::When::Schedule(Schedule {
            pattern: SchedulePattern::Daily { hour: 9, minute: 0 },
            timezone: "America/Vancouver".into(),
        }),
        builtin: None,
        visibility: None,
        session_mode: SessionMode::Fresh,
        reuse_minutes: None,
        account_chosen: false,
        precheck: None,
    }
}

fn open_placed_agent(registry: &Registry, repository: &Path, placement: &Scope) -> AgentId {
    // New agents start in channels. Model the retained placement an older
    // agent can still have after its worktree and pane are gone.
    let agent = Agent {
        id: AgentId::new(),
        name: None,
        origin: Origin::User,
        spec: spec(repository, repository.into(), Some(placement.clone())),
        placement: placement.clone(),
        session: None,
        console: None,
        created_ms: 1,
        closed: false,
    };
    registry
        .db
        .execute(
            "INSERT INTO agents(id, origin, record, closed) VALUES (?1, ?2, ?3, 0)",
            params![
                agent.id.to_string(),
                serde_json::to_string(&agent.origin).unwrap(),
                serde_json::to_string(&agent).unwrap(),
            ],
        )
        .unwrap();
    agent.id
}

#[test]
fn sweep_keeps_every_guard_including_disabled_automation_targets() {
    let (mut registry, root, repository) = fixture(ProjectKind::Folder);
    let channel = ChannelId::new();
    registry
        .apply_delta(&ModelEdit::CreateChannel {
            id: channel,
            repository: repository.clone(),
            title: "Empty channel".into(),
            title_source: Default::default(),
            checkout: None,
        })
        .unwrap();
    let populated = worktree(&repository, "has-pane");
    let retired = worktree(&repository, "retired-pane");
    let operation = worktree(&repository, "operation-history");
    let existing_path = repository.with_file_name("existing-directory");
    let existing = Scope::Worktree {
        repository: repository.clone(),
        path: existing_path.clone(),
    };
    let agent = worktree(&repository, "agent-placement");
    let placement = Scope::Worktree {
        repository: repository.clone(),
        path: repository.clone(),
    };
    let directory = worktree(&repository, "automation-directory");
    let eligible = worktree(&repository, "eligible");
    fs::create_dir(existing_path).unwrap();
    for edit in [
        seed_edit(&populated, vec![pane()], vec![]),
        seed_edit(&retired, vec![], vec![CardId::new()]),
        seed_edit(&operation, vec![], vec![]),
        seed_edit(&existing, vec![], vec![]),
        seed_edit(&agent, vec![], vec![]),
        seed_edit(&placement, vec![], vec![]),
        seed_edit(&directory, vec![], vec![]),
        seed_edit(&eligible, vec![], vec![]),
    ] {
        assert!(registry.apply_delta(&edit).unwrap().changed);
    }

    // A no-op still has an idempotency receipt without adding any pane rows.
    let operation_id = Uuid::new_v4();
    let no_op = ModelEdit::ChangeView {
        scope: operation.clone(),
        expected_revision: registry.view_revision(&operation).unwrap(),
        operation: operation_id,
        change: Change::Move {
            id: CardId::new(),
            before: None,
        },
    };
    assert!(!registry.apply_delta(&no_op).unwrap().changed);
    assert!(registry.view_operation_seen(operation_id).unwrap());

    let open_agent = open_placed_agent(&registry, &repository, &agent);
    let identity = DirectoryIdentity {
        device: 1,
        inode: 1,
    };
    let by_placement = registry
        .create_automation(
            definition(spec(&repository, root.path().into(), Some(placement))),
            1,
            identity.clone(),
        )
        .unwrap();
    let by_directory = registry
        .create_automation(
            definition(spec(
                &repository,
                repository.join("automation-directory"),
                None,
            )),
            1,
            identity,
        )
        .unwrap();
    assert!(!by_placement.enabled && !by_directory.enabled);
    fs::rename(&repository, root.path().join("removed-project")).unwrap();

    let compactor = registry.execution_connection().unwrap();
    let mut retained = registry.model().unwrap().views;
    retained.retain(|view| view.scope != eligible && view.scope != operation);
    let (_, effects) = compactor.compact_worktree_views().unwrap().unwrap();
    assert_eq!(effects.views.len(), 2);
    assert!(effects.views.iter().any(|view| view.scope == eligible));
    assert!(effects.views.iter().any(|view| view.scope == operation));
    assert_eq!(registry.model().unwrap().views, retained);
    assert!(registry.view_operation_seen(operation_id).unwrap());

    registry.close_agent(&Origin::User, open_agent).unwrap();
    registry
        .remove_automation(by_directory.id, by_directory.revision, 2)
        .unwrap();
    retained.retain(|view| view.scope != agent && view.scope != directory);
    let (_, effects) = compactor.compact_worktree_views().unwrap().unwrap();
    assert_eq!(effects.views.len(), 2);
    assert_eq!(registry.model().unwrap().views, retained);
}

#[test]
fn sweep_rechecks_revision_and_durable_guards_at_deletion() {
    let (mut registry, _root, repository) = fixture(ProjectKind::Folder);
    let [
        revised,
        transferred,
        retired,
        operation,
        placement,
        eligible,
    ] = [
        "revised",
        "transferred",
        "retired",
        "operation",
        "placement",
        "eligible",
    ]
    .map(|name| worktree(&repository, name));
    let candidates = [
        &revised,
        &transferred,
        &retired,
        &operation,
        &placement,
        &eligible,
    ];
    for scope in candidates {
        registry
            .apply_delta(&seed_edit(scope, vec![], vec![]))
            .unwrap();
    }
    let [
        old_revision,
        transfer_revision,
        retired_revision,
        operation_revision,
        placement_revision,
        eligible_revision,
    ] = candidates.map(|scope| registry.view_revision(scope).unwrap());

    let source = worktree(&repository, "source");
    let moved = pane();
    registry
        .apply_delta(&seed_edit(&source, vec![moved.clone()], vec![]))
        .unwrap();
    let destination_row = store::scope_id(&registry.db, &transferred)
        .unwrap()
        .unwrap();
    let retired_row = store::scope_id(&registry.db, &retired).unwrap().unwrap();
    let moved_id = moved.id;
    let tombstone = CardId::new();
    let new_operation = Uuid::new_v4();
    let revision_operation = Uuid::new_v4();
    let removed = CardId::new();
    let revision_bump = ModelEdit::ChangeView {
        scope: revised.clone(),
        expected_revision: old_revision,
        operation: revision_operation,
        change: Change::Remove { id: removed },
    };
    let no_op = ModelEdit::ChangeView {
        scope: operation.clone(),
        expected_revision: operation_revision,
        operation: new_operation,
        change: Change::Move {
            id: CardId::new(),
            before: None,
        },
    };
    let agent_placement = placement.clone();
    let mut writer = registry.execution_connection().unwrap();
    let compactor = registry.execution_connection().unwrap();
    pause_at(Pause::BeforeCompactionDelete, move || {
        assert!(writer.apply_delta(&revision_bump).unwrap().changed);
        // Isolate the revision check by removing the ChangeView side effects.
        writer
            .db
            .execute(
                "DELETE FROM retired_panes WHERE pane = ?1",
                [removed.to_string()],
            )
            .unwrap();
        writer
            .db
            .execute(
                "DELETE FROM view_operations WHERE operation = ?1",
                [revision_operation.to_string()],
            )
            .unwrap();

        // Modern view edits refuse transfers into worktrees. Move the pane's
        // backing row and add the tombstone without changing either revision,
        // so each guard must protect its own scope at deletion.
        store::move_pane(&writer.db, moved_id, destination_row).unwrap();
        writer
            .db
            .execute(
                "INSERT INTO retired_panes (scope, pane, ordinal, retired_at_unix_ms)
                 VALUES (?1, ?2, 1, 1)",
                params![retired_row, tombstone.to_string()],
            )
            .unwrap();
        assert!(!writer.apply_delta(&no_op).unwrap().changed);
        open_placed_agent(&writer, &repository, &agent_placement);
    });

    let (sequence, effects) = compactor.compact_worktree_views().unwrap().unwrap();
    assert_eq!(effects.views.len(), 2);
    assert!(effects.views.contains(&ViewRevision {
        scope: eligible.clone(),
        before: Some(eligible_revision),
        after: None,
    }));
    assert!(effects.views.contains(&ViewRevision {
        scope: operation.clone(),
        before: Some(operation_revision),
        after: None,
    }));
    assert!(effects.closed.is_empty());
    assert_eq!(registry.view_snapshot(&eligible).unwrap(), (None, sequence));
    let view = |scope: &Scope| registry.view_snapshot(scope).unwrap().0.unwrap();
    let revised = view(&revised);
    assert!(revised.revision > old_revision);
    assert!(revised.panes.is_empty() && revised.retired.is_empty());
    assert!(!registry.view_operation_seen(revision_operation).unwrap());
    assert_eq!(view(&transferred).revision, transfer_revision);
    assert_eq!(view(&transferred).panes, [moved]);
    assert!(view(&source).panes.is_empty());
    assert_eq!(view(&retired).revision, retired_revision);
    assert_eq!(view(&retired).retired, [tombstone]);
    assert_eq!(
        registry.view_snapshot(&operation).unwrap(),
        (None, sequence)
    );
    assert!(registry.view_operation_seen(new_operation).unwrap());
    assert_eq!(view(&placement).revision, placement_revision);
}

fn git(repository: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "maintenance.auto=false",
        ])
        .args(args)
        .current_dir(repository)
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.com")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.com")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn targeted_removal_preserves_registered_worktrees_and_publishes_the_later_deletion() {
    let (mut registry, root, repository) = fixture(ProjectKind::Git);
    git(&repository, &["init", "-q"]);
    git(
        &repository,
        &[
            "commit",
            "-q",
            "--no-gpg-sign",
            "--allow-empty",
            "-m",
            "initial",
        ],
    );
    git(
        &repository,
        &["worktree", "add", "-q", "--detach", "linked"],
    );
    let scope = worktree(&repository, "linked");
    let other = worktree(&repository, "other-dead-scope");
    let path = repository.join("linked");
    registry
        .apply_delta(&seed_edit(&scope, vec![], vec![]))
        .unwrap();
    registry
        .apply_delta(&seed_edit(&other, vec![], vec![]))
        .unwrap();

    fs::rename(&path, root.path().join("parked")).unwrap();
    let before = registry.model().unwrap();
    let old_revision = registry.view_revision(&scope).unwrap();
    assert_ne!(old_revision, 0);
    let mut mirror = Mirror::for_model(&before);
    let compactor = registry.execution_connection().unwrap();
    assert!(
        compactor
            .compact_worktree_view(&repository, &path)
            .unwrap()
            .is_none()
    );
    assert_eq!(registry.model().unwrap(), before);

    git(&repository, &["worktree", "prune", "--expire", "now"]);
    let (sequence, removal) = compactor
        .compact_worktree_view(&repository, &path)
        .unwrap()
        .unwrap();
    assert_eq!(registry.view_revision(&scope).unwrap(), 0);
    assert!(registry.view_snapshot(&other).unwrap().0.is_some());
    assert_eq!(sequence, before.sequence + 1);
    assert_eq!(registry.view_snapshot(&scope).unwrap(), (None, sequence));
    assert_eq!(
        removal.views,
        vec![ViewRevision {
            scope: scope.clone(),
            before: Some(old_revision),
            after: None,
        }],
    );
    assert!(removal.closed.is_empty());
    let applied = mirror.apply(&ModelEdit::AgentsChanged, &removal);
    assert!(applied.unresolved.is_empty());
    assert_eq!(applied.changes.removed, vec![(scope.clone(), old_revision)]);
    assert_eq!(mirror.revision(&scope), None);

    let operation = Uuid::new_v4();
    let stale_edit = ModelEdit::ChangeView {
        scope: scope.clone(),
        expected_revision: old_revision,
        operation,
        change: Change::Insert {
            pane: pane(),
            before: None,
        },
    };
    assert_eq!(
        registry.apply_delta(&stale_edit).unwrap_err(),
        Registry::VIEW_REVISION_CONFLICT
    );
    assert_eq!(registry.view_snapshot(&scope).unwrap(), (None, sequence));

    let seed = seed_edit(&scope, vec![], vec![]);
    let recreated = registry.apply_delta(&seed).unwrap().receipt;
    let revision = registry.view_revision(&scope).unwrap();
    assert!(revision > old_revision);
    assert_eq!(
        recreated.effects.views,
        vec![ViewRevision {
            scope: scope.clone(),
            before: None,
            after: Some(revision),
        }]
    );
    assert_eq!(
        mirror.apply(&seed, &recreated.effects).unresolved,
        vec![scope.clone()]
    );
    let snapshot = registry.view_snapshot(&scope).unwrap();
    mirror.install(scope.clone(), snapshot.0.clone());
    mirror.apply(&ModelEdit::AgentsChanged, &removal);
    assert_eq!(mirror.revision(&scope), Some(revision));
    assert_eq!(
        registry.apply_delta(&stale_edit).unwrap_err(),
        Registry::VIEW_REVISION_CONFLICT
    );
    assert!(!registry.view_operation_seen(operation).unwrap());
    assert_eq!(registry.view_snapshot(&scope).unwrap(), snapshot);
}

#[test]
fn a_scopes_operations_are_found_by_index() {
    let (registry, _root, _repository) = fixture(ProjectKind::Folder);
    let query = "SELECT operation FROM view_operations WHERE scope = 7";
    let plan: Vec<String> = registry
        .db
        .prepare(&format!("EXPLAIN QUERY PLAN {query}"))
        .unwrap()
        .query_map([], |row| row.get(3))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert!(
        plan.iter().any(|step| step
            .contains("SEARCH view_operations USING COVERING INDEX view_operations_by_scope")),
        "{query}: {plan:?}"
    );
}

#[test]
fn whatever_would_open_in_a_directory_names_it() {
    let (mut registry, root, repository) = fixture(ProjectKind::Folder);
    let checkout = |name: &str| repository.join(name);
    let names = |registry: &Registry, name: &str| {
        registry
            .names_directory(&[&checkout("unrelated"), &checkout(name)])
            .unwrap()
    };
    registry
        .apply_delta(&seed_edit(
            &worktree(&repository, "paned"),
            vec![pane()],
            vec![],
        ))
        .unwrap();
    registry
        .apply_delta(&seed_edit(
            &worktree(&repository, "emptied"),
            vec![],
            vec![CardId::new()],
        ))
        .unwrap();
    assert!(names(&registry, "paned"));
    assert!(!names(&registry, "emptied"));

    let agent = open_placed_agent(&registry, &repository, &worktree(&repository, "placed"));
    assert!(names(&registry, "placed"));
    registry.close_agent(&Origin::User, agent).unwrap();
    assert!(!names(&registry, "placed"));

    // An automation that is turned off, and works below the checkout.
    let automation = registry
        .create_automation(
            definition(spec(&repository, checkout("daily").join("nested"), None)),
            1,
            DirectoryIdentity {
                device: 1,
                inode: 1,
            },
        )
        .unwrap();
    assert!(!automation.enabled);
    assert!(names(&registry, "daily"));
    // A longer name that starts alike is another checkout.
    assert!(!names(&registry, "dail"));
    registry
        .remove_automation(automation.id, automation.revision, 2)
        .unwrap();
    assert!(!names(&registry, "daily"));
    drop(root);
}

#[test]
fn a_shell_names_the_directory_it_was_in_last() {
    use std::io::Write as _;

    let (mut registry, root, repository) = fixture(ProjectKind::Folder);
    let below = repository.join("visited/src");
    fs::create_dir_all(&below).unwrap();
    // It went there through a link.
    let link = root.path().join("link");
    std::os::unix::fs::symlink(&repository, &link).unwrap();
    let transcript = root.path().join("shell.log");
    let went = |directory: &Path| {
        let url = url::Url::from_directory_path(directory).unwrap();
        crate::secure_file::open_private_append_file(&transcript)
            .unwrap()
            .write_all(format!("\x1b]7;{url}\x07$ ").as_bytes())
            .unwrap();
    };
    let mut pane = live_source_pane();
    let CardKind::Terminal(session) = &mut pane.kind else {
        unreachable!()
    };
    session.transcript_path = Some(transcript.clone());
    registry
        .apply_delta(&seed_edit(
            &worktree(&repository, "beside"),
            vec![pane],
            vec![],
        ))
        .unwrap();
    let names = |name: &str| {
        registry
            .names_directory(&[&repository.join("unrelated"), &repository.join(name)])
            .unwrap()
    };
    assert!(!names("visited"));
    went(&link.join("visited/src"));
    assert!(names("visited"));
    // A longer name that starts alike is another checkout.
    assert!(!names("visit"));
    went(&repository);
    assert!(!names("visited"));
}

#[test]
fn only_a_setup_that_ended_with_success_leaves_its_directory_unnamed() {
    use crate::model::{TerminalContinuity, TerminalExit};

    let (mut registry, _root, repository) = fixture(ProjectKind::Folder);
    let ended = |code: Option<i32>, signal: Option<&str>| {
        Some(TerminalExit {
            code,
            signal: signal.map(str::to_owned),
            occurred_at_unix_ms: 1,
        })
    };
    let success = || ended(Some(0), None);
    // What the pane is, and whether it still names its directory.
    let cases = [
        ("finished", true, success(), false),
        ("failed", true, ended(Some(1), None), true),
        ("killed", true, ended(Some(0), Some("Killed")), true),
        ("unknown", true, None, true),
        ("shell", false, success(), true),
    ];
    for (name, setup, last_exit, named) in cases {
        let directory = repository.join(name);
        let mut pane = live_source_pane();
        let CardKind::Terminal(session) = &mut pane.kind else {
            unreachable!()
        };
        session.launch.working_directory = directory.clone();
        if setup {
            session
                .launch
                .environment
                .insert("CAGENTS_WORKTREE_SETUP".into(), "1".into());
        }
        session.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: session.launch.clone(),
            last_exit,
        };
        let mut running = live_source_pane();
        if let CardKind::Terminal(session) = &mut running.kind {
            session.launch.working_directory = directory.clone();
            session
                .launch
                .environment
                .insert("CAGENTS_WORKTREE_SETUP".into(), "1".into());
        }
        registry
            .apply_delta(&seed_edit(&worktree(&repository, name), vec![pane], vec![]))
            .unwrap();
        assert_eq!(
            registry.names_directory(&[&directory]).unwrap(),
            named,
            "{name}"
        );
        // One that still runs, saved in another checkout's view.
        registry
            .apply_delta(&seed_edit(
                &worktree(&repository, &format!("beside-{name}")),
                vec![running],
                vec![],
            ))
            .unwrap();
        assert!(registry.names_directory(&[&directory]).unwrap(), "{name}");
    }
}
