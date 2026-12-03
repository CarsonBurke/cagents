use super::*;

#[test]
fn scope_removal_preserves_closed_pane_ids_across_restart() {
    let (mut registry, directory, channel, other) = setup();
    let closed = pane();
    let in_channel = pane();
    let in_worktree = pane();
    let moved = pane();
    seed(
        &mut registry,
        channel,
        vec![closed.clone(), in_channel.clone(), moved.clone()],
    );
    let remove = edit(&mut registry, channel, Change::Remove { id: closed.id });
    registry.apply(&remove).unwrap();
    let transfer = edit(
        &mut registry,
        channel,
        Change::Transfer {
            id: moved.id,
            destination: Scope::Channel(other),
            before: None,
        },
    );
    registry.apply(&transfer).unwrap();
    registry
        .apply(&ModelEdit::SeedView {
            scope: Scope::Worktree {
                repository: "/repo".into(),
                path: "/repo/tree".into(),
            },
            panes: vec![in_worktree.clone()],
            closed: vec![closed.id],
        })
        .unwrap();
    let deleted = registry
        .apply_delta(&ModelEdit::DeleteChannel { id: channel })
        .unwrap();
    assert_eq!(deleted.receipt.effects.closed, vec![in_channel.id]);
    assert!(!store::retired_by_scope_removal(&registry.db, moved.id).unwrap());
    assert_eq!(owner(&registry.db, moved.id).unwrap(), Some(other.into()));

    registry
        .apply(&ModelEdit::CloseProject {
            repository: "/repo".into(),
        })
        .unwrap();
    drop(registry);

    let path = directory.path().join("model.sqlite3");
    let registry = Registry::at(&path).unwrap();
    let retired = [closed, in_channel, in_worktree, moved];
    let mut expected: Vec<_> = retired.iter().map(|pane| pane.id).collect();
    expected.sort_unstable();
    let before = registry.subscriber_snapshot().unwrap();
    assert_eq!(before.1, expected);
    // Let the operation-ledger conversion proceed. Scope retirement still
    // refuses the downgrade, which must roll back the preceding conversion.
    let detached = registry
        .db
        .execute(
            "UPDATE view_operations SET applied_at_unix_ms = 0 WHERE scope IS NULL",
            [],
        )
        .unwrap();
    assert_eq!(detached, 2);
    drop(registry);
    let error = schema::downgrade(&path, 41).unwrap_err();
    assert!(
        error.contains("outlive deleted workspace scopes"),
        "{error}"
    );
    assert_eq!(schema::stored_version(&path).unwrap(), Some(SCHEMA_VERSION));
    let mut registry = Registry::at(&path).unwrap();
    assert_eq!(registry.subscriber_snapshot().unwrap(), before);
    assert_eq!(
        registry
            .db
            .query_row(
                "SELECT count(*) FROM view_operations WHERE scope IS NULL",
                [],
                |row| row.get::<_, usize>(0)
            )
            .unwrap(),
        detached
    );
    for pane in &retired {
        let start = registry.pane_chat_start_view(pane.id).unwrap();
        assert!(start.retired && start.view.is_none());
    }

    registry
        .apply(&ModelEdit::OpenProject {
            repository: "/destination".into(),
            name: "Destination".into(),
            kind: Default::default(),
        })
        .unwrap();
    let destination = ChannelId::new();
    registry
        .apply(&ModelEdit::CreateChannel {
            id: destination,
            repository: "/destination".into(),
            title: "Destination".into(),
            title_source: Default::default(),
            checkout: None,
        })
        .unwrap();
    seed(&mut registry, destination, retired.to_vec());
    let scope = Scope::Channel(destination);
    assert!(read(&registry.db, &scope).unwrap().panes.is_empty());
    for pane in &retired {
        for change in [
            Change::Insert {
                pane: pane.clone(),
                before: None,
            },
            Change::InsertIfEmpty { pane: pane.clone() },
        ] {
            let insert = edit(&mut registry, destination, change);
            assert!(!registry.apply(&insert).unwrap().changed);
        }
    }
    let reopened = pane_with_kind(&retired[0]);
    let insert = edit(
        &mut registry,
        destination,
        Change::InsertIfEmpty {
            pane: reopened.clone(),
        },
    );
    assert!(registry.apply(&insert).unwrap().changed);
    assert_eq!(read(&registry.db, &scope).unwrap().panes, vec![reopened]);
}

#[test]
fn a_retired_transfer_source_allows_downgrading_without_losing_the_pane() {
    let (mut registry, directory, source, destination) = setup();
    let pane = pane();
    seed(&mut registry, source, vec![pane.clone()]);
    let transfer = edit(
        &mut registry,
        source,
        Change::Transfer {
            id: pane.id,
            destination: Scope::Channel(destination),
            before: None,
        },
    );
    registry.apply(&transfer).unwrap();
    registry
        .apply(&ModelEdit::DeleteChannel { id: source })
        .unwrap();
    assert_eq!(
        registry
            .db
            .execute(
                "UPDATE view_operations SET applied_at_unix_ms = 0 WHERE scope IS NULL",
                [],
            )
            .unwrap(),
        1
    );
    let before = registry.subscriber_snapshot().unwrap();
    assert!(before.1.is_empty());
    drop(registry);

    let path = directory.path().join("model.sqlite3");
    assert_eq!(schema::downgrade(&path, 41).unwrap(), Some(SCHEMA_VERSION));
    assert_eq!(schema::stored_version(&path).unwrap(), Some(41));
    let registry = Registry::at(&path).unwrap();
    assert_eq!(registry.subscriber_snapshot().unwrap(), before);
    assert_eq!(
        read(&registry.db, &Scope::Channel(destination))
            .unwrap()
            .panes,
        vec![pane]
    );
}

#[test]
fn retry_of_a_committed_transfer_leaves_the_recreated_source_unchanged() {
    let (mut registry, directory, source, destination) = setup();
    let source_scope = Scope::Channel(source);
    let destination_scope = Scope::Channel(destination);
    let pane = pane();
    seed(&mut registry, source, vec![pane.clone()]);
    let change = Change::Transfer {
        id: pane.id,
        destination: destination_scope.clone(),
        before: None,
    };
    let mut transfer = edit(&mut registry, source, change);
    let ModelEdit::ChangeView { operation, .. } = transfer else {
        unreachable!();
    };
    assert!(registry.apply(&transfer).unwrap().changed);
    let recorded_operation = |registry: &Registry| {
        registry
            .db
            .query_row(
                "SELECT scope, applied_at_unix_ms FROM view_operations WHERE operation = ?1",
                [operation.to_string()],
                |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, i64>(1)?)),
            )
            .unwrap()
    };
    let (stored_scope, applied_at) = recorded_operation(&registry);
    assert!(stored_scope.is_some());

    let model = registry.model().unwrap();
    let retirement = ModelEdit::RetireEmptyChannel {
        home: crate::workspace_model::ChannelIncarnation {
            registry: model.identity,
            channel: source,
            creation_ordinal: model.channel(source).unwrap().ordinal,
        },
        expected_view_revision: registry.view_revision(&source_scope).unwrap(),
    };
    assert!(registry.apply(&retirement).unwrap().changed);
    assert!(registry.model().unwrap().channel(source).is_none());
    assert_eq!(registry.collect_view_operations().unwrap(), 0);
    let after_retirement = registry.model().unwrap();
    drop(registry);

    let path = directory.path().join("model.sqlite3");
    let error = schema::downgrade(&path, 42).unwrap_err();
    assert!(error.contains("outlive deleted scopes"), "{error}");
    assert_eq!(schema::stored_version(&path).unwrap(), Some(SCHEMA_VERSION));
    let mut registry = Registry::at(&path).unwrap();
    assert_eq!(registry.model().unwrap(), after_retirement);
    assert_eq!(recorded_operation(&registry), (None, applied_at));
    assert_eq!(
        registry.apply(&transfer).err().as_deref(),
        Some("The source view is no longer open")
    );

    assert!(
        registry
            .apply(&ModelEdit::CreateChannel {
                id: source,
                repository: "/repo".into(),
                title: String::new(),
                title_source: Default::default(),
                checkout: None,
            })
            .unwrap()
            .changed
    );
    let (view, sequence) = registry.view_snapshot(&source_scope).unwrap();
    assert!(view.is_none());
    let replay = registry.apply_delta(&transfer).unwrap();
    assert!(!replay.changed);
    assert!(replay.receipt.effects.is_empty());
    assert_eq!(replay.receipt.sequence, sequence);
    assert_eq!(
        registry.view_snapshot(&source_scope).unwrap(),
        (None, sequence)
    );
    let move_back = edit(
        &mut registry,
        destination,
        Change::Transfer {
            id: pane.id,
            destination: source_scope.clone(),
            before: None,
        },
    );
    assert!(registry.apply(&move_back).unwrap().changed);
    let ModelEdit::ChangeView {
        expected_revision, ..
    } = &mut transfer
    else {
        unreachable!();
    };
    *expected_revision = registry.view_revision(&source_scope).unwrap();
    let before_retry = registry.model().unwrap();
    let replay = registry.apply_delta(&transfer).unwrap();
    assert!(!replay.changed);
    assert!(replay.receipt.effects.is_empty());
    assert_eq!(registry.model().unwrap(), before_retry);
    assert_eq!(owner(&registry.db, pane.id).unwrap(), Some(source_scope));
}

#[test]
fn scope_removal_retirement_rolls_back_with_a_refused_delete() {
    let (mut registry, _directory, channel, _) = setup();
    let pane = pane();
    seed(&mut registry, channel, vec![pane.clone()]);
    let before = registry.subscriber_snapshot().unwrap();
    registry
        .db
        .execute_batch(
            "CREATE TEMP TRIGGER refuse_fixture_delete AFTER DELETE ON main.channels
             BEGIN
                 SELECT RAISE(ABORT, 'refused after cascade')
                 WHERE EXISTS (SELECT 1 FROM scope_retired_panes);
             END;",
        )
        .unwrap();
    let error = registry
        .apply(&ModelEdit::DeleteChannel { id: channel })
        .err()
        .expect("fixture refused the delete after the retirement was written");
    assert!(error.contains("refused after cascade"), "{error}");
    assert_eq!(registry.subscriber_snapshot().unwrap(), before);
    assert!(!store::retired_by_scope_removal(&registry.db, pane.id).unwrap());
}
