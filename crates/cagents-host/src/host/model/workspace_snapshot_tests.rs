use super::*;

#[test]
fn model_snapshot_keeps_one_sequence_across_independent_commits() {
    let directory = tempfile::tempdir().unwrap();
    let registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    let before = registry.model().unwrap();
    let mut other = registry.execution_connection().unwrap();
    let repository = directory.path().to_owned();
    pause_at(Pause::SequenceRead, move || {
        other
            .apply(&ModelEdit::OpenProject {
                repository,
                name: "Concurrent".into(),
                kind: Default::default(),
            })
            .unwrap();
    });
    assert_eq!(registry.model().unwrap(), before);
    let after = registry.model().unwrap();
    assert_eq!(after.sequence, before.sequence + 1);
    assert_eq!(after.projects.len(), 1);
}

#[test]
fn session_directory_snapshot_omits_empty_views() {
    let directory = tempfile::tempdir().unwrap();
    let registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    let mut writer = registry.execution_connection().unwrap();
    let emptied = views::EmptiedView::plant(&mut writer);
    let full = registry.model().unwrap();
    assert_eq!(full.views.len(), 1);
    assert!(full.views[0].panes.is_empty());
    assert!(!full.views[0].retired.is_empty());

    emptied.unreadable_during(&mut writer, |writer| {
        writer
            .with_session_directory(|directory| {
                assert_eq!(directory.projects, full.projects);
                assert_eq!(directory.channels, full.channels);
                assert_eq!(directory.agents, full.agents);
                assert!(directory.views.is_empty());
                Ok(())
            })
            .unwrap();
    });
    assert_eq!(registry.model().unwrap(), full);
}

#[test]
fn applied_sequence_belongs_to_its_commit_even_if_snapshot_is_newer() {
    let directory = tempfile::tempdir().unwrap();
    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    let mut other = registry.execution_connection().unwrap();
    let repository = directory.path().to_owned();
    pause_at(Pause::AfterCommit, move || {
        other
            .apply(&ModelEdit::OpenProject {
                repository,
                name: "Concurrent".into(),
                kind: Default::default(),
            })
            .unwrap();
    });
    let applied = registry
        .apply(&ModelEdit::OpenProject {
            repository: directory.path().into(),
            name: "Original".into(),
            kind: Default::default(),
        })
        .unwrap();
    assert_eq!(applied.sequence, 1);
    assert_eq!(applied.model.sequence, 2);
    assert_eq!(applied.model.projects[0].name, "Concurrent");
}

#[cfg(target_os = "linux")]
#[test]
fn a_reopening_workspace_reads_a_published_schema_38_under_a_writer_lock() {
    use crate::{
        agent::Provider,
        agent_execution::{Destination, HostedSession, Origin, Spec, Submit, Surface, Target},
        model::{
            BootId, CardId, CardKind, HostIncarnation, HostSessionId, HostSessionProof,
            LaunchRecipe, TerminalId,
        },
        workspace_model::{
            metadata::{Query, Reply},
            views::{Pane, Scope},
        },
    };

    let directory = tempfile::tempdir().unwrap();
    let repository = directory.path().canonicalize().unwrap();
    let path = repository.join("model.sqlite3");
    let mut registry = Registry::at(&path).unwrap();
    registry
        .apply_delta(&ModelEdit::OpenProject {
            repository: repository.clone(),
            name: "Fixture".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let channel = ChannelId::new();
    registry
        .apply_delta(&ModelEdit::CreateChannel {
            id: channel,
            repository: repository.clone(),
            title: "Fixture channel".into(),
            title_source: Default::default(),
            checkout: None,
        })
        .unwrap();
    let scope = Scope::Channel(channel);
    let agent = registry
        .submit_agent(
            &Origin::User,
            &Submit {
                name: None,
                destination: Destination::New(Spec {
                    provider: Provider::Claude,
                    account: None,
                    target: Target {
                        repository: repository.clone(),
                        directory: repository.clone(),
                        placement: Some(scope.clone()),
                    },
                    surface: Surface::Chat,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                }),
                prompt: "Review the fixture".into(),
                idempotency_key: "first-request".into(),
            },
            1,
        )
        .unwrap()
        .agent;
    let chat = crate::chat::Session {
        id: TerminalId::new(),
        launch: crate::chat::Launch {
            provider: Provider::Claude,
            recipe: LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: repository,
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: Some("retained-fixture-conversation".into()),
            draft_model: None,
        },
        proof: Some(HostSessionProof {
            host_session_id: HostSessionId::new("source-session"),
            boot_id: BootId::new("source-boot"),
            host_incarnation: HostIncarnation::new("source-incarnation"),
        }),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 1 },
    };
    let agent = registry
        .bind_agent(agent.id, None, HostedSession::Chat(chat.clone()))
        .unwrap();
    let pane = Pane {
        id: CardId::from_uuid(agent.id.as_uuid()),
        title: "Fixture pane".into(),
        user_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        scope: None,
        kind: CardKind::Chat(chat),
    };
    registry
        .apply_delta(&ModelEdit::SeedView {
            scope: scope.clone(),
            panes: vec![pane.clone()],
            closed: vec![],
        })
        .unwrap();
    let (expected, expected_closed) = registry.subscriber_snapshot().unwrap();
    assert_eq!(
        expected
            .views
            .iter()
            .find(|view| view.scope == scope)
            .unwrap()
            .panes,
        [pane]
    );
    assert_eq!(expected.agents, std::slice::from_ref(&agent));
    drop(registry);

    assert_eq!(schema::downgrade(&path, 38).unwrap(), Some(SCHEMA_VERSION));
    let mut connection = Connection::open(&path).unwrap();
    let writer = connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    writer
        .execute("UPDATE metadata SET sequence = sequence + 1", [])
        .unwrap();

    let (snapshot, labels) = Registry::read_reopening_workspace_at(&path, |reader| {
        let snapshot = reader.subscriber_snapshot_in_snapshot()?;
        let labels = reader.metadata_in_snapshot(Query::AgentLabels)?;
        let refused = reader
            .db
            .execute("UPDATE metadata SET sequence = sequence + 1", [])
            .unwrap_err();
        assert_eq!(
            refused.sqlite_error_code(),
            Some(rusqlite::ErrorCode::ReadOnly)
        );
        Ok((snapshot, labels))
    })
    .unwrap();
    assert_eq!(
        labels,
        Reply::AgentLabels {
            identity: expected.identity,
            labels: vec![(agent.id, "Review the fixture".into())],
        }
    );
    assert_eq!(snapshot, (expected, expected_closed));
    writer.rollback().unwrap();
    assert_eq!(schema::stored_version(&path).unwrap(), Some(38));
}

#[cfg(target_os = "linux")]
#[test]
fn a_reopening_current_workspace_refuses_a_missing_browser_owner_table() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("model.sqlite3");
    let registry = Registry::at(&path).unwrap();
    registry
        .db
        .execute_batch("DROP TABLE browser_owners")
        .unwrap();
    drop(registry);

    let refused =
        Registry::read_reopening_workspace_at(&path, Registry::subscriber_snapshot_in_snapshot)
            .unwrap_err();
    assert!(
        refused.contains("does not match published schema"),
        "{refused}"
    );
}
