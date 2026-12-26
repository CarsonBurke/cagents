use super::*;

#[test]
fn a_long_offline_peer_cannot_reseed_panes_after_scope_removal() {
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
    let path = directory.path().join("model.sqlite3");
    let before_migration = registry.subscriber_snapshot().unwrap();
    assert_eq!(before_migration.1, vec![closed.id]);
    drop(registry);
    assert_eq!(schema::downgrade(&path, 52).unwrap(), Some(SCHEMA_VERSION));
    let mut registry = Registry::at(&path).unwrap();
    assert_eq!(schema::stored_version(&path).unwrap(), Some(SCHEMA_VERSION));
    assert_eq!(registry.subscriber_snapshot().unwrap(), before_migration);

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

    let mut registry = Registry::at(&path).unwrap();
    let retired = [closed, in_channel, in_worktree, moved];
    let mut fenced = retired.each_ref().map(|pane| pane.id);
    fenced.sort_by_key(ToString::to_string);
    assert_eq!(registry.subscriber_snapshot().unwrap().1, fenced);
    // Its project coming back takes away the only other word a window that
    // was away would have had of these closes.
    let reopened = registry
        .apply(&ModelEdit::ReopenProject {
            repository: "/repo".into(),
            name: "repo".into(),
            kind: Default::default(),
        })
        .unwrap();
    assert!(reopened.changed);
    assert_eq!(registry.subscriber_snapshot().unwrap().1, fenced);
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
fn downgrade_with_tombstones_preserves_the_live_model() {
    let (mut registry, directory, source, destination) = setup();
    let pane = pane();
    let closed = super::pane();
    seed(&mut registry, source, vec![pane.clone(), closed.clone()]);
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
    assert!(store::retired_by_scope_removal(&registry.db, closed.id).unwrap());
    assert!(!store::retired_by_scope_removal(&registry.db, pane.id).unwrap());
    let before = registry.subscriber_snapshot().unwrap();
    assert_eq!(before.1, vec![closed.id], "moving a pane doesn't close it");
    drop(registry);

    let path = directory.path().join("model.sqlite3");
    assert_eq!(schema::downgrade(&path, 52).unwrap(), Some(SCHEMA_VERSION));
    assert_eq!(schema::stored_version(&path).unwrap(), Some(52));
    let old_db = rusqlite::Connection::open(&path).unwrap();
    let exists: bool = old_db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'scope_retired_panes')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!exists);
    drop(old_db);
    let registry = Registry::at(&path).unwrap();
    // Going back discards the closes of deleted scopes, and nothing else.
    assert_eq!(registry.subscriber_snapshot().unwrap(), (before.0, vec![]));
    assert_eq!(
        read(&registry.db, &Scope::Channel(destination))
            .unwrap()
            .panes,
        vec![pane]
    );
}

#[test]
fn scope_removal_retirement_rolls_back_with_a_refused_delete() {
    let (mut registry, _directory, channel, _) = setup();
    let pane = pane();
    seed(&mut registry, channel, vec![pane.clone()]);
    let operation = edit(
        &mut registry,
        channel,
        Change::Move {
            id: pane.id,
            before: None,
        },
    );
    assert!(!registry.apply_delta(&operation).unwrap().changed);
    let ModelEdit::ChangeView { operation, .. } = operation else {
        unreachable!();
    };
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
        .expect_err("fixture refused the delete after the retirement was written");
    assert!(error.contains("refused after cascade"), "{error}");
    assert_eq!(registry.subscriber_snapshot().unwrap(), before);
    assert!(!store::retired_by_scope_removal(&registry.db, pane.id).unwrap());
    assert!(registry.view_operation_seen(operation).unwrap());
    assert!(!store::detached_operation_seen(&registry.db, operation).unwrap());
}

#[test]
fn scope_retirement_lookup_uses_the_primary_key() {
    let (registry, _directory, _, _) = setup();
    let mut statement = registry
        .db
        .prepare(&format!(
            "EXPLAIN QUERY PLAN {}",
            store::PANE_RETIREMENT_LOOKUP
        ))
        .unwrap();
    let plan = statement
        .query_map([CardId::new().to_string()], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert!(
        plan.iter()
            .any(|part| part.contains("SEARCH scope_retired_panes USING PRIMARY KEY (pane=?)")),
        "{plan:?}"
    );
}

#[test]
fn detached_transfer_cannot_replay_after_scope_recreation_or_clock_jump() {
    use crate::workspace_model::ChannelIncarnation;

    let (mut registry, directory, source, destination) = setup();
    let source_scope = Scope::Channel(source);
    let pane = pane();
    seed(&mut registry, source, vec![pane.clone()]);
    let mut transfer = edit(
        &mut registry,
        source,
        Change::Transfer {
            id: pane.id,
            destination: destination.into(),
            before: None,
        },
    );
    let ModelEdit::ChangeView { operation, .. } = transfer else {
        unreachable!();
    };
    assert!(registry.apply_delta(&transfer).unwrap().changed);
    // Receipts from before and after a large clock jump are equally durable.
    for timestamp in [i64::MAX, i64::MIN] {
        assert_eq!(
            registry
                .db
                .execute(
                    "UPDATE view_operations SET applied_at_unix_ms = ?1 WHERE operation = ?2",
                    params![timestamp, operation.to_string()],
                )
                .unwrap(),
            1
        );
        assert!(!registry.apply_delta(&transfer).unwrap().changed);
    }
    let model = registry.model().unwrap();
    assert!(
        registry
            .apply_delta(&ModelEdit::RetireEmptyChannel {
                home: ChannelIncarnation {
                    registry: model.identity,
                    channel: source,
                    creation_ordinal: model.channel(source).unwrap().ordinal,
                },
                expected_view_revision: registry.view_revision(&source_scope).unwrap(),
            })
            .unwrap()
            .changed
    );
    let path = directory.path().join("model.sqlite3");
    drop(registry);
    let mut registry = Registry::at(&path).unwrap();
    assert!(store::detached_operation_seen(&registry.db, operation).unwrap());
    let scoped_records: u32 = registry
        .db
        .query_row(
            "SELECT count(*) FROM view_operations WHERE operation = ?1",
            [operation.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(scoped_records, 0);

    let recreated = ModelEdit::CreateChannel {
        id: source,
        repository: "/repo".into(),
        title: String::new(),
        title_source: Default::default(),
        checkout: None,
    };
    assert!(registry.apply_delta(&recreated).unwrap().changed);
    let unseeded = registry.view_snapshot(&source_scope).unwrap();
    assert!(unseeded.0.is_none());
    let replay = registry.apply_delta(&transfer).unwrap();
    assert!(!replay.changed);
    assert!(replay.receipt.effects.is_empty());
    assert_eq!(registry.view_snapshot(&source_scope).unwrap(), unseeded);

    let move_back = edit(
        &mut registry,
        destination,
        Change::Transfer {
            id: pane.id,
            destination: source_scope.clone(),
            before: None,
        },
    );
    let ModelEdit::ChangeView {
        operation: live_operation,
        ..
    } = move_back
    else {
        unreachable!();
    };
    assert!(registry.apply_delta(&move_back).unwrap().changed);
    let ModelEdit::ChangeView {
        expected_revision, ..
    } = &mut transfer
    else {
        unreachable!();
    };
    *expected_revision = registry.view_revision(&source_scope).unwrap();
    let before_retry = registry.subscriber_snapshot().unwrap();
    let replay = registry.apply_delta(&transfer).unwrap();
    assert!(!replay.changed);
    assert!(replay.receipt.effects.is_empty());
    assert_eq!(registry.subscriber_snapshot().unwrap(), before_retry);
    assert_eq!(owner(&registry.db, pane.id).unwrap(), Some(source_scope));
    drop(registry);

    assert_eq!(schema::downgrade(&path, 52).unwrap(), Some(SCHEMA_VERSION));
    assert_eq!(schema::stored_version(&path).unwrap(), Some(52));
    let registry = Registry::at(&path).unwrap();
    assert_eq!(registry.subscriber_snapshot().unwrap(), before_retry);
    assert!(!registry.view_operation_seen(operation).unwrap());
    assert!(registry.view_operation_seen(live_operation).unwrap());
}

#[test]
fn operation_replay_lookup_uses_both_primary_keys() {
    let (registry, _directory, _, _) = setup();
    let mut statement = registry
        .db
        .prepare(&format!(
            "EXPLAIN QUERY PLAN {}",
            store::VIEW_OPERATION_LOOKUP
        ))
        .unwrap();
    let plan = statement
        .query_map([Uuid::new_v4().to_string()], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    for table in ["view_operations", "detached_view_operations"] {
        assert!(
            plan.iter()
                .any(|part| part
                    .contains(&format!("SEARCH {table} USING PRIMARY KEY (operation=?)"))),
            "{plan:?}"
        );
    }
}
