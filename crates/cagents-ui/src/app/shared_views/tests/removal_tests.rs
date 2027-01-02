use super::*;

/// What the person is told when a close of `card` was refused: the pane, by
/// its title, closed here and may still show in other windows.
fn closed_here_notice(app: &Cagents, card: CardId) -> String {
    closed_notice(app.pane_notice_title(card))
}

/// [`closed_here_notice`] for a chat named, as its tab was, for the channel it
/// closed out of.
fn closed_out_of_notice(app: &Cagents, card: CardId, scope: &Scope) -> String {
    closed_notice(app.closed_pane_notice_title(card, scope))
}

fn closed_notice(title: Option<String>) -> String {
    let title = title.expect("a closed pane keeps the title it is named by");
    let notice = pane_closed_here_kept_elsewhere(Some(&title));
    assert!(notice.starts_with(&format!("The pane \u{201c}{title}\u{201d} closed here")));
    notice
}

#[test]
fn refused_shared_close_readmits_only_its_obsolete_surface_without_retargeting_intent() {
    use crate::workspace_model::views::TerminalRemovalBasis;
    for newer_surface in [false, true] {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let (mut app, _, _, mut pane) = channel_move_fixture();
        let owner = HostSessionProof {
            host_session_id: "fixture".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let mut source = fresh_terminal_session(LaunchRecipe::shell("/repo".into()).unwrap());
        source.continuity = TerminalContinuity::Live {
            host_session_id: owner.host_session_id.clone(),
            boot_id: owner.boot_id.clone(),
            host_incarnation: owner.host_incarnation.clone(),
        };
        pane.kind = CardKind::Terminal(source.clone());
        app.workspace_model.views[0].panes[0] = pane.clone();
        app.card_state_mut(pane.id).unwrap().kind = pane.kind.clone();
        let original_worker = uuid::Uuid::new_v4();
        let surface = crate::app::tests::unconnected_surface(directory.path(), source.id);
        surface.set_worker_receipt_for_test(&owner, original_worker);
        app.cards.insert(pane.id, CardRuntime::Terminal(surface));
        assert!(app.capture_shared_removal(pane.id));
        let original_basis = TerminalRemovalBasis::Worker {
            owner: owner.clone(),
            instance: original_worker,
        };
        assert_eq!(
            app.terminal_cleanup_authority(pane.id).worker(),
            Some(&original_basis)
        );
        // A's surface can retain its exit after the canonical source is B.
        if let CardKind::Terminal(local) = &mut app.card_state_mut(pane.id).unwrap().kind {
            local.continuity = TerminalContinuity::Exited {
                last_exit: crate::model::TerminalExit {
                    code: Some(0),
                    signal: None,
                    occurred_at_unix_ms: 1,
                },
            };
        }
        let replacement_worker = uuid::Uuid::new_v4();
        if newer_surface {
            app.card_state_mut(pane.id).unwrap().kind = pane.kind.clone();
            let current = crate::app::tests::unconnected_surface(directory.path(), source.id);
            current.set_worker_receipt_for_test(&owner, replacement_worker);
            app.cards.insert(pane.id, CardRuntime::Terminal(current));
        }
        let (tx, published) = crate::app::workspace_model_sync::model_channel();
        app.workspace_model_tx = tx;
        drop(app.readmit_shared_terminal_after_source_refusal(pane.id));
        assert_eq!(
            app.terminal_cleanup_authority(pane.id).worker(),
            Some(&original_basis),
            "refreshing display never grants B to the old Close"
        );
        if newer_surface {
            let Some(CardRuntime::Terminal(current)) = app.cards.get(&pane.id) else {
                panic!("new surface must survive")
            };
            assert_eq!(current.execution_instance(), Some(replacement_worker));
            app.reset_shared_removal_for_new_close(pane.id);
            assert!(app.capture_shared_removal(pane.id));
            assert_eq!(
                app.terminal_cleanup_authority(pane.id).worker(),
                Some(&TerminalRemovalBasis::Worker {
                    owner: owner.clone(),
                    instance: replacement_worker,
                })
            );
        } else {
            assert!(matches!(
                app.cards.get(&pane.id),
                Some(CardRuntime::Loading)
            ));
            assert_eq!(app.card_state(pane.id).unwrap().kind, pane.kind);
        }
        assert!(
            published.try_recv().is_err(),
            "readmission is not pane deletion or execution"
        );
    }
}

#[test]
fn completed_shared_close_cannot_adopt_a_replacement_worker_receipt() {
    use crate::workspace_model::views::TerminalRemovalBasis;
    let mut source = fresh_terminal_session(LaunchRecipe::shell("/repo".into()).unwrap());
    source.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: source.launch.clone(),
        last_exit: Some(crate::model::TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        }),
    };
    let (mut app, _, _, mut pane) = channel_move_fixture();
    pane.kind = CardKind::Terminal(source);
    app.workspace_model.views[0].panes[0] = pane.clone();
    app.card_state_mut(pane.id).unwrap().kind = pane.kind.clone();
    app.cards.remove(&pane.id);
    assert!(app.capture_shared_removal(pane.id));
    let replacement = TerminalRemovalBasis::Worker {
        owner: HostSessionProof {
            host_session_id: "fixture-host".into(),
            boot_id: "fixture-boot".into(),
            host_incarnation: "fixture-incarnation".into(),
        },
        instance: uuid::Uuid::new_v4(),
    };
    // The current inventory may name B, even though the saved pane still
    // describes A. Neither a completion nor Active/Confirm grants B to Close.
    let authority = app.terminal_cleanup_authority(pane.id);
    assert!(matches!(
        &authority,
        TerminalCleanupAuthority::Shared {
            basis: None | Some(TerminalRemovalBasis::Absent { .. }),
            ..
        }
    ));
    assert!(!authority.permits(&replacement));
    assert!(!app.shared_removal_terminal_basis(pane.id, replacement));
    assert!(!app.shared_removal_ready(pane.id));
    assert!(app.card_state(pane.id).unwrap().existence.is_open());
}

#[test]
fn active_confirmation_preserves_the_captured_worker_authority() {
    use super::super::TerminalCleanupAuthority;
    use crate::workspace_model::views::TerminalRemovalBasis;
    let owner = HostSessionProof {
        host_session_id: "fixture-host".into(),
        boot_id: "fixture-boot".into(),
        host_incarnation: "fixture-incarnation".into(),
    };
    let original = TerminalRemovalBasis::Worker {
        owner: owner.clone(),
        instance: uuid::Uuid::new_v4(),
    };
    let replacement = TerminalRemovalBasis::Worker {
        owner,
        instance: uuid::Uuid::new_v4(),
    };
    let authority = TerminalCleanupAuthority::Shared {
        basis: Some(original.clone()),
        capture: None,
    };
    assert!(authority.permits(&original));
    assert!(!authority.permits(&replacement));
}

#[test]
fn missing_worker_receipt_can_only_probe_a_shared_live_terminal() {
    let mut source = fresh_terminal_session(LaunchRecipe::shell("/repo".into()).unwrap());
    source.continuity = TerminalContinuity::Live {
        host_session_id: "fixture-host".into(),
        boot_id: "fixture-boot".into(),
        host_incarnation: "fixture-incarnation".into(),
    };
    let (mut app, _, _, pane) = channel_move_fixture_with_kind(Some(CardKind::Terminal(source)));
    app.terminal_close_state.uncertain_proofs.remove(&pane.id);
    drop(app.begin_card_close(pane.id));
    assert!(
        app.terminal_close_state
            .intent
            .as_ref()
            .unwrap()
            .is_probe_only()
    );
    assert!(app.card_state(pane.id).unwrap().existence.is_open());
}

/// A queued close continues only for the source it captured. The pane
/// holding a replacement now, it stays, for a fresh Close of what it shows.
#[test]
fn queued_close_continuation_keeps_the_original_shared_source() {
    let (mut app, _, _, original) = channel_move_fixture();
    let (tx, published) = crate::app::workspace_model_sync::model_channel();
    app.workspace_model_tx = tx;
    assert!(app.capture_shared_removal(original.id));
    app.queue_card_close(original.id, false);
    let mut replacement = original.clone();
    if let CardKind::Browser(browser) = &mut replacement.kind {
        browser.id = BrowserId::new();
    }
    app.workspace_model.views[0].panes[0] = replacement.clone();
    app.card_state_mut(original.id).unwrap().kind = replacement.kind.clone();
    drop(app.next_queued_card_close());
    assert!(app.card_state(original.id).unwrap().existence.is_open());
    assert!(app.workspace.pending_close().is_none());
    assert!(!app.closes_here_only(original.id));
    app.publish_view_changes();
    let removals = removals_published(&published);
    assert!(
        !removals
            .iter()
            .any(|change| matches!(change, Change::Remove { .. } | Change::RemoveSource { .. })),
        "nothing removes the replacement from the registry: {removals:?}"
    );
    assert_eq!(app.workspace_model.views[0].panes, vec![replacement]);
}

#[test]
fn shared_close_keeps_its_captured_source_through_focus_handoff() {
    let (mut app, channel, _, original) = channel_move_fixture();
    let (tx, published) = crate::app::workspace_model_sync::model_channel();
    app.workspace_model_tx = tx;
    assert!(app.capture_shared_removal(original.id));
    assert!(app.prepare_shared_removal(original.id));
    let mut replacement = original.clone();
    if let CardKind::Browser(browser) = &mut replacement.kind {
        browser.id = BrowserId::new();
    }
    app.workspace_model.views[0].panes[0] = replacement.clone();
    app.workspace_model.views[0].revision += 1;
    app.card_state_mut(original.id).unwrap().kind = replacement.kind.clone();
    assert!(!app.prepare_shared_removal(original.id));
    assert!(app.card_state(original.id).unwrap().existence.is_open());
    assert!(published.try_recv().is_err());
    assert_eq!(
        app.local_view_panes(&Scope::Channel(channel))[0].kind,
        replacement.kind
    );
}

#[test]
fn local_scope_change_cannot_borrow_captured_shared_close_consent() {
    let (mut app, _, _, original) = channel_move_fixture();
    assert!(app.capture_shared_removal(original.id));
    Arc::make_mut(&mut app.durable)
        .card_scopes
        .insert(original.id, "/repo/elsewhere".into());
    assert!(!app.prepare_shared_removal(original.id));
    assert!(app.card_state(original.id).unwrap().existence.is_open());
}

#[test]
fn unpublished_close_cannot_acquire_a_later_shared_replacement() {
    let (mut app, channel, _, original) = channel_move_fixture();
    app.workspace_model.views.clear();
    app.shared_views.baseline.clear();
    app.shared_views.attached.remove(&original.id);
    assert!(app.capture_shared_removal(original.id));
    app.workspace_model.views = vec![View {
        panes: vec![original.clone()],
        ..View::empty(channel)
    }];
    assert!(!app.prepare_shared_removal(original.id));
}

#[test]
fn canonical_retirement_before_cleanup_reply_needs_no_new_removal() {
    let (mut app, channel, _, original) = channel_move_fixture();
    assert!(app.capture_shared_removal(original.id));
    app.workspace_model.views[0]
        .apply(&Change::Remove { id: original.id })
        .unwrap();
    assert!(app.prepare_shared_removal(original.id));
    assert!(
        app.shared_removal_change(original.id, &Scope::Channel(channel))
            .is_none()
    );
}

#[test]
fn shared_close_publication_contains_the_original_source_and_registry() {
    let (mut app, channel, _, original) = channel_move_fixture();
    let (tx, published) = crate::app::workspace_model_sync::model_channel();
    app.workspace_model_tx = tx;
    assert!(app.capture_shared_removal(original.id));
    app.workspace.request_close(original.id).unwrap();
    drop(app.commit_card_removal(original.id, None));
    app.publish_view_changes();
    let changes = std::iter::from_fn(|| published.try_recv().ok())
        .filter_map(|edit| {
            if let ModelEdit::ChangeView { scope, change, .. } = edit.edit {
                Some((scope, change))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert!(changes.iter().any(|(scope, change)| matches!(change,
        Change::RemoveSource { registry, before, .. }
        if scope == &Scope::Channel(channel) && *registry == app.workspace_model.identity && before == &original)));
    assert!(
        !changes
            .iter()
            .any(|(_, change)| matches!(change, Change::Remove { .. }))
    );
}

#[test]
fn a_cold_completed_source_readmits_a_live_successor_without_retargeting_close() {
    let (mut app, _, _, mut pane) = channel_move_fixture();
    let mut source = fresh_terminal_session(LaunchRecipe::shell("/repo".into()).unwrap());
    source.continuity = TerminalContinuity::Exited {
        last_exit: crate::model::TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        },
    };
    pane.kind = CardKind::Terminal(source.clone());
    app.workspace_model.views[0].panes[0] = pane.clone();
    app.card_state_mut(pane.id).unwrap().kind = pane.kind.clone();
    app.cards.insert(pane.id, CardRuntime::Completed);
    let owned = HashSet::from([pane.id]);
    let ended = app.workspace_model.views[0].clone();
    drop(app.project_shared_view(&ended, &owned));
    assert!(app.capture_shared_removal(pane.id));
    let captured = app.terminal_cleanup_authority(pane.id).capture().cloned();
    source.continuity = TerminalContinuity::DetachedSameBoot {
        host_session_id: "fixture-host".into(),
        boot_id: "fixture-boot".into(),
        host_incarnation: "fixture-daemon".into(),
    };
    let mut live = ended;
    live.revision += 1;
    live.panes[0].kind = CardKind::Terminal(source.clone());
    app.workspace_model.views[0] = live.clone();
    drop(app.project_shared_view(&live, &owned));
    assert!(matches!(
        app.cards.get(&pane.id),
        Some(CardRuntime::Loading)
    ));
    assert!(app.ended_terminal(pane.id).is_none());
    assert_eq!(
        app.card_state(pane.id).unwrap().kind,
        CardKind::Terminal(source)
    );
    assert_eq!(
        app.terminal_cleanup_authority(pane.id).capture(),
        captured.as_ref()
    );
}

#[test]
fn a_resolved_receipt_cannot_fill_another_gestures_missing_authority() {
    use crate::workspace_model::views::TerminalRemovalBasis;
    let (mut app, _, _, mut pane) = channel_move_fixture();
    pane.kind = CardKind::Terminal(fresh_terminal_session(
        LaunchRecipe::shell("/repo".into()).unwrap(),
    ));
    app.workspace_model.views[0].panes[0] = pane.clone();
    app.card_state_mut(pane.id).unwrap().kind = pane.kind.clone();
    app.cards.insert(pane.id, CardRuntime::Completed);
    assert!(app.capture_shared_removal(pane.id));
    let basis = TerminalRemovalBasis::Absent {
        owner: HostSessionProof {
            host_session_id: "fixture-host".into(),
            boot_id: "fixture-boot".into(),
            host_incarnation: "fixture-daemon".into(),
        },
        latest_worker: None,
        history_epoch: 0,
    };
    let mut receipt = app.terminal_cleanup_authority(pane.id).receipt(basis);
    receipt.capture.as_mut().unwrap().model_sequence += 1;
    assert!(!app.accept_shared_removal_receipt(pane.id, receipt));
    assert!(!app.shared_removal_ready(pane.id));
}

#[test]
fn close_capture_uses_only_complete_authority_for_its_scope() {
    let (mut app, _, _, pane) = channel_move_fixture();
    let scope = app.workspace_model.views[0].scope.clone();
    app.shared_views.snapshot_sequence = 10;
    app.workspace_model.sequence = 900; // metadata alone did not read the pane
    app.shared_views.view_sequences.insert(scope, 20);
    let terminal = CardKind::Terminal(fresh_terminal_session(
        LaunchRecipe::shell("/repo".into()).unwrap(),
    ));
    app.workspace_model.views[0].panes[0].kind = terminal.clone();
    app.card_state_mut(pane.id).unwrap().kind = terminal;
    app.cards.insert(pane.id, CardRuntime::Completed);
    assert!(app.capture_shared_removal(pane.id));
    assert_eq!(
        app.terminal_cleanup_authority(pane.id)
            .capture()
            .unwrap()
            .model_sequence,
        20
    );
}

#[test]
fn a_refused_close_readmits_an_ended_successor_as_retained_output_only() {
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    let (mut app, _, _, mut pane) = channel_move_fixture();
    let owner = HostSessionProof {
        host_session_id: "fixture".into(),
        boot_id: "boot".into(),
        host_incarnation: "daemon".into(),
    };
    let mut source = fresh_terminal_session(LaunchRecipe::shell("/repo".into()).unwrap());
    source.continuity = TerminalContinuity::Live {
        host_session_id: owner.host_session_id.clone(),
        boot_id: owner.boot_id.clone(),
        host_incarnation: owner.host_incarnation.clone(),
    };
    pane.kind = CardKind::Terminal(source.clone());
    app.workspace_model.views[0].panes[0] = pane.clone();
    app.card_state_mut(pane.id).unwrap().kind = pane.kind.clone();
    let old = uuid::Uuid::new_v4();
    let surface = crate::app::tests::unconnected_surface(directory.path(), source.id);
    surface.set_worker_receipt_for_test(&owner, old);
    app.cards.insert(pane.id, CardRuntime::Terminal(surface));
    assert!(app.capture_shared_removal(pane.id));
    source.continuity = TerminalContinuity::Exited {
        last_exit: crate::model::TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 42,
        },
    };
    app.workspace_model.views[0].panes[0].kind = CardKind::Terminal(source.clone());
    drop(app.readmit_shared_terminal_after_source_refusal(pane.id));
    assert!(matches!(
        app.cards.get(&pane.id),
        Some(CardRuntime::Completed)
    ));
    assert_eq!(
        app.card_state(pane.id).unwrap().kind,
        CardKind::Terminal(source)
    );
    assert_eq!(
        app.terminal_cleanup_authority(pane.id).worker(),
        Some(&views::TerminalRemovalBasis::Worker {
            owner,
            instance: old
        })
    );
}

/// This window changed the pane's source and the registry has not answered:
/// the window shows the new source, and its update is published ahead of Close.
fn with_own_source_update_pending(app: &mut Cagents, original: &Pane) -> Pane {
    let (tx, _published) = crate::app::workspace_model_sync::model_channel();
    app.workspace_model_tx = tx;
    let mut shown = original.clone();
    if let CardKind::Browser(browser) = &mut shown.kind {
        browser.id = BrowserId::new();
    }
    app.card_state_mut(original.id).unwrap().kind = shown.kind.clone();
    app.publish_view_changes();
    assert!(app.shared_views.pending.iter().any(|(_, _, change)| matches!(
        change,
        Change::Update { before, pane } if before.kind == original.kind && pane.kind == shown.kind
    )));
    shown
}

#[test]
fn close_during_this_windows_own_update_removes_the_source_it_shows() {
    let (mut app, channel, _, original) = channel_move_fixture();
    let shown = with_own_source_update_pending(&mut app, &original);

    assert!(app.capture_shared_removal(original.id));
    assert!(app.prepare_shared_removal(original.id));
    // The update lands; the Close still refers to the same source.
    app.workspace_model.views[0].panes[0] = shown.clone();
    app.workspace_model.views[0].revision += 1;
    app.shared_views.pending.clear();
    assert!(app.prepare_shared_removal(original.id));
    assert!(matches!(
        app.shared_removal_change(original.id, &Scope::Channel(channel)),
        Some(Change::RemoveSource { before, .. }) if before == shown
    ));
}

#[test]
fn close_during_this_windows_own_update_cannot_take_another_windows_replacement() {
    let (mut app, _, _, original) = channel_move_fixture();
    with_own_source_update_pending(&mut app, &original);
    // Another window replaced the source first, so the registry refuses the
    // update this window still shows.
    let mut replacement = original.clone();
    if let CardKind::Browser(browser) = &mut replacement.kind {
        browser.id = BrowserId::new();
    }
    app.workspace_model.views[0].panes[0] = replacement;
    app.workspace_model.views[0].revision += 1;

    assert!(!app.capture_shared_removal(original.id));
    assert!(app.card_state(original.id).unwrap().existence.is_open());
}

#[test]
fn close_captured_during_own_update_refuses_once_that_update_is_refused() {
    let (mut app, _, _, original) = channel_move_fixture();
    with_own_source_update_pending(&mut app, &original);
    assert!(app.capture_shared_removal(original.id));

    let mut replacement = original.clone();
    if let CardKind::Browser(browser) = &mut replacement.kind {
        browser.id = BrowserId::new();
    }
    app.workspace_model.views[0].panes[0] = replacement.clone();
    app.workspace_model.views[0].revision += 1;
    // Before and after the refusal returns this window to the registry's pane.
    assert!(!app.prepare_shared_removal(original.id));
    app.shared_views.pending.clear();
    app.card_state_mut(original.id).unwrap().kind = replacement.kind;
    assert!(!app.prepare_shared_removal(original.id));
    assert!(app.card_state(original.id).unwrap().existence.is_open());
}

#[test]
fn a_refused_own_update_leaves_close_to_the_registrys_pane() {
    let (mut app, channel, _, original) = channel_move_fixture();
    with_own_source_update_pending(&mut app, &original);
    // Another window's replacement reached this window's pane first; this
    // window's earlier update will be refused, and Close refers to what it shows.
    let mut replacement = original.clone();
    if let CardKind::Browser(browser) = &mut replacement.kind {
        browser.id = BrowserId::new();
    }
    app.workspace_model.views[0].panes[0] = replacement.clone();
    app.workspace_model.views[0].revision += 1;
    app.card_state_mut(original.id).unwrap().kind = replacement.kind.clone();

    assert!(app.capture_shared_removal(original.id));
    assert!(matches!(
        app.shared_removal_change(original.id, &Scope::Channel(channel)),
        Some(Change::RemoveSource { before, .. }) if before == replacement
    ));
}

/// Closes `original` in this window and returns the Close it published.
fn published_close(app: &mut Cagents, name: &str, original: &Pane) -> (uuid::Uuid, Scope, Change) {
    let (tx, _published) = crate::app::workspace_model_sync::model_channel();
    app.workspace_model_tx = tx;
    assert!(
        app.capture_shared_removal(original.id),
        "{name}: the close captures its source"
    );
    app.workspace.request_close(original.id).unwrap();
    drop(app.commit_card_removal(original.id, None));
    app.publish_view_changes();
    app.shared_views
        .pending
        .iter()
        .find_map(|(operation, scope, change)| {
            matches!(change, Change::RemoveSource { before, .. } if before == original)
                .then(|| (*operation, scope.clone(), change.clone()))
        })
        .unwrap_or_else(|| {
            panic!(
                "{name}: the close is published: pending {:?}, status {:?}, removals {:?}",
                app.shared_views.pending,
                app.status,
                app.shared_views.removals.keys().collect::<Vec<_>>()
            )
        })
}

/// The registry refuses `change` and reports `view` as the scope it now
/// holds, as the publisher delivers a refused Close or source update.
fn registry_refuses(app: &mut Cagents, operation: uuid::Uuid, change: Change, mut view: View) {
    use super::super::workspace_model_sync::ModelUpdate;
    view.revision += 1;
    let scope = view.scope.clone();
    let identity = app.workspace_model.identity;
    drop(
        app.apply_workspace_model_update(ModelUpdate::ScopeConflicted {
            identity: Some(identity),
            scope,
            operation,
            change,
            views: crate::workspace_model::delta::ViewChanges {
                sequence: 1_000,
                views: vec![view],
                ..Default::default()
            },
            error: crate::workspace_model::views::REMOVAL_SOURCE_CONFLICT.into(),
        }),
    );
}

fn notices(app: &Cagents) -> Vec<String> {
    app.status
        .iter()
        .chain(app.notices.recent().map(|entry| &entry.notice))
        .map(|notice| notice.message.to_string())
        .collect()
}

/// Each pane a Close is tested on: a browser or a terminal, shown in its
/// channel or in a worktree's own view.
const CLOSE_CASES: [(&str, bool, bool); 4] = [
    ("browser in a channel", false, false),
    ("browser in a worktree", false, true),
    ("terminal in a channel", true, false),
    ("terminal in a worktree", true, true),
];

/// Files `pane`, the only one of `channel`, in a worktree's own view instead,
/// as the registry and this window both then hold it.
fn move_to_worktree_view(app: &mut Cagents, channel: ChannelId, pane: &mut Pane) {
    let scope = Scope::Worktree {
        repository: PathBuf::from("/repo/.git"),
        path: PathBuf::from("/repo/worktree"),
    };
    pane.scope = Some(PathBuf::from("/repo/worktree"));
    let view = app
        .workspace_model
        .views
        .iter_mut()
        .find(|view| view.scope == Scope::Channel(channel))
        .unwrap();
    view.scope = scope.clone();
    view.panes[0] = pane.clone();
    // The registry and this window agree: the pane is the worktree's,
    // and its old channel is empty.
    let mut emptied = View::empty(channel);
    emptied.revision = 17;
    app.workspace_model.views.push(emptied);
    app.shared_views.initialize(scope, vec![pane.clone()]);
    app.shared_views.initialize(Scope::Channel(channel), vec![]);
    app.sidebar_model.projects.push(SidebarProject::new(
        ProjectId::new(),
        RepositoryId::new(),
        "repo".into(),
        PathBuf::from("/repo/.git"),
        vec![],
        vec![],
    ));
    let durable = Arc::make_mut(&mut app.durable);
    durable.active_channel = None;
    for channel in &mut durable.channels {
        channel.cards.retain(|card| *card != pane.id);
    }
    durable
        .card_scopes
        .insert(pane.id, PathBuf::from("/repo/worktree"));
    drop(app.reconcile_shared_views());
}

fn close_fixture(directory: &std::path::Path, terminal: bool, worktree: bool) -> (Cagents, Pane) {
    let kind = terminal.then(moving_terminal_kind);
    let (mut app, channel, _, mut pane) = channel_move_fixture_with_kind(kind);
    if worktree {
        move_to_worktree_view(&mut app, channel, &mut pane);
    }
    if let CardKind::Terminal(session) = &pane.kind {
        // A live terminal's Close captures the worker it closes.
        let owner = session.continuity.live_proof().unwrap();
        let surface = crate::app::tests::unconnected_surface(directory, session.id);
        surface.set_worker_receipt_for_test(&owner, uuid::Uuid::new_v4());
        app.cards.insert(pane.id, CardRuntime::Terminal(surface));
    }
    // Only what the Close itself reports matters here.
    app.status = None;
    app.notices.entries.clear();
    assert!(
        app.workspace.order().any(|id| id == pane.id),
        "terminal {terminal}, worktree {worktree}: the pane is shown"
    );
    (app, pane)
}

fn view_holding(app: &Cagents, scope: &Scope) -> View {
    app.workspace_model
        .views
        .iter()
        .find(|view| &view.scope == scope)
        .unwrap()
        .clone()
}

/// Projecting while a Close is on its way overlays it once, without
/// reporting anything: the pane is simply gone (#2905).
#[test]
fn a_pending_close_projects_without_a_notice() {
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    for (name, terminal, worktree) in CLOSE_CASES {
        let (mut app, original) = close_fixture(directory.path(), terminal, worktree);
        let (operation, ..) = published_close(&mut app, name, &original);
        drop(app.reconcile_shared_views());
        drop(app.reconcile_shared_views());
        assert_eq!(notices(&app), Vec::<String>::new(), "{name}");
        assert!(!app.workspace.order().any(|id| id == original.id), "{name}");
        assert!(
            app.shared_views
                .pending
                .iter()
                .any(|(id, ..)| *id == operation),
            "{name}: the Close still waits for its answer"
        );
    }
}

/// Closing an agent's conversation retires its pane in the registry as
/// well, which can land before this window's own Close is answered (#2905).
#[test]
fn a_close_retired_first_reports_nothing() {
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    for (name, terminal, worktree) in CLOSE_CASES {
        let (mut app, original) = close_fixture(directory.path(), terminal, worktree);
        let (operation, scope, change) = published_close(&mut app, name, &original);
        let mut retired = view_holding(&app, &scope);
        retired.apply(&Change::Remove { id: original.id }).unwrap();
        retired.revision += 1;
        let held = app
            .workspace_model
            .views
            .iter_mut()
            .find(|view| view.scope == scope)
            .unwrap();
        *held = retired.clone();
        drop(app.reconcile_shared_views());
        registry_refuses(&mut app, operation, change, retired);
        assert_eq!(notices(&app), Vec::<String>::new(), "{name}");
        assert!(!app.workspace.order().any(|id| id == original.id), "{name}");
        assert!(
            !app.shared_views
                .pending
                .iter()
                .any(|(id, ..)| *id == operation),
            "{name}"
        );
    }
}

/// A refused Close whose pane the registry no longer holds at all, as when
/// its scope's last pane went with another window's edit, left the pane
/// closed, as the person asked.
#[test]
fn a_refused_close_of_a_pane_already_gone_reports_nothing() {
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    for (name, terminal, worktree) in CLOSE_CASES {
        let (mut app, original) = close_fixture(directory.path(), terminal, worktree);
        let (operation, scope, change) = published_close(&mut app, name, &original);
        let mut gone = view_holding(&app, &scope);
        gone.panes.clear();
        registry_refuses(&mut app, operation, change, gone);
        assert_eq!(notices(&app), Vec::<String>::new(), "{name}");
        assert!(!app.workspace.order().any(|id| id == original.id), "{name}");
    }
}

/// The removal of `card` this window sent again after `refused`, if any.
fn resent_close(app: &Cagents, card: CardId, refused: uuid::Uuid) -> Option<(uuid::Uuid, Change)> {
    app.shared_views
        .pending
        .iter()
        .find_map(|(operation, _, change)| {
            (*operation != refused
                && matches!(change, Change::RemoveSource { before, .. } if before.id == card))
            .then(|| (*operation, change.clone()))
        })
}

/// A Close the registry refused while it still holds the pane leaves the
/// pane closed here: its identity is never reopened, which storage would
/// refuse (#2093, #2444). Other windows may still show it, which is what the
/// person is told; nothing is sent again behind their back.
#[test]
fn a_refused_close_keeps_the_pane_closed_and_says_other_windows_may_show_it() {
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    for (name, terminal, worktree) in CLOSE_CASES {
        let (mut app, original) = close_fixture(directory.path(), terminal, worktree);
        let (operation, scope, change) = published_close(&mut app, name, &original);
        let held = view_holding(&app, &scope);
        assert!(held.panes.contains(&original), "{name}");
        registry_refuses(&mut app, operation, change, held);
        if worktree {
            assert!(
                app.notices
                    .recent()
                    .any(|entry| entry.worktree_close_retry() == Some(original.id)
                        && entry.notice.message.contains("closed here")),
                "{name}"
            );
        } else {
            assert_eq!(
                notices(&app),
                [closed_here_notice(&app, original.id)],
                "{name}"
            );
        }
        assert!(!app.workspace.order().any(|id| id == original.id), "{name}");
        assert!(
            !app.card_state(original.id)
                .is_some_and(|card| card.existence.is_open()),
            "{name}: the closed card stays closed"
        );
        assert!(
            !app.shared_views
                .pending
                .iter()
                .any(|(id, ..)| *id == operation),
            "{name}"
        );
        drop(app.reconcile_shared_views());
        assert_eq!(resent_close(&app, original.id, operation), None, "{name}");
        assert!(!app.workspace.order().any(|id| id == original.id), "{name}");
    }
}

#[test]
fn a_worktree_close_waits_for_its_panes_insertion_to_settle() {
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    for inserted in [false, true] {
        let (mut app, pane) = close_fixture(directory.path(), false, true);
        let scope = app
            .workspace_model
            .views
            .iter_mut()
            .find(|view| view.panes.contains(&pane))
            .map(|view| {
                view.panes.clear();
                view.scope.clone()
            })
            .unwrap();
        app.shared_views.initialize(scope.clone(), Vec::new());
        let (tx, requests) = test_model_channel();
        app.workspace_model_tx = tx;
        app.publish_view_changes();
        let insertion = std::iter::from_fn(|| requests.try_recv_request().ok())
            .find(|request| {
                matches!(
                    &request.edit,
                    ModelEdit::ChangeView { change: Change::Insert { pane: added, .. }, .. }
                        if added.id == pane.id
                )
            })
            .expect("the local pane's insertion is still awaiting a reply");
        assert!(!app.listed_in_registry(pane.id));

        assert!(app.capture_shared_removal(pane.id));
        app.workspace.request_close(pane.id).unwrap();
        drop(app.commit_card_removal(pane.id, None));
        app.publish_view_changes();
        let saved = app.durable.pending_pane_closes[&pane.id].clone();
        assert_eq!(app.shared_views.detached_closes.get(&pane.id), Some(&saved));
        assert_no_detached_close_publication(&requests, pane.id);

        let mut registry = (*app.workspace_model).clone();
        let answer = if inserted {
            commit_fixture_view_edit(&mut registry, insertion)
        } else {
            let ModelEdit::ChangeView { operation, .. } = insertion.edit else {
                unreachable!()
            };
            ModelUpdate::ViewRefused {
                scope: scope.clone(),
                operation,
                error: "The registry did not insert this pane".into(),
            }
        };
        drop(app.update(Message::WorkspaceModelObserved(Box::new(answer))));
        app.publish_view_changes();
        assert!(!app.card_state(pane.id).unwrap().existence.is_open());
        if inserted {
            let removal = requests.try_recv_request().unwrap();
            assert!(matches!(&removal.edit,
                ModelEdit::ChangeView { scope: source, expected_revision, operation, change }
                    if source == &scope && *expected_revision == saved.revision
                        && *operation == saved.operation.as_uuid() && change == &saved.change
            ));
            let committed = commit_fixture_view_edit(&mut registry, removal);
            drop(app.update(Message::WorkspaceModelObserved(Box::new(committed))));
        }
        assert!(!app.durable.pending_pane_closes.contains_key(&pane.id));
        assert_no_detached_close_publication(&requests, pane.id);
    }
}

#[test]
fn retrying_a_refused_worktree_close_keeps_the_tombstone_and_original_source() {
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    for replacement in [false, true] {
        let (mut app, original) = close_fixture(directory.path(), false, true);
        let card = original.id;
        let (first, scope, change) = published_close(&mut app, "worktree", &original);
        let tombstone = app.card_state(card).unwrap().existence.clone();
        assert!(matches!(tombstone, Existence::Closed { .. }));
        let held = view_holding(&app, &scope);
        registry_refuses(&mut app, first, change.clone(), held);

        let (tx, requests) = test_model_channel();
        app.workspace_model_tx = tx;
        let retry_notice = |app: &Cagents| {
            app.notices
                .recent()
                .find(|entry| entry.worktree_close_retry() == Some(card))
                .expect("the originating window offers Retry close")
                .id
        };
        let notice = retry_notice(&app);
        // Changing other durable cards can invalidate the cached positions
        // before the update tail looks for obsolete notices.
        let mut other = app.card_state(card).unwrap().clone();
        other.id = CardId::new();
        other.kind = CardKind::Settings;
        Arc::make_mut(&mut app.durable).cards.insert(0, other);
        assert_ne!(
            app.card_indices.positions.get(&card).copied(),
            app.card_index(card)
        );
        app.resolve_worktree_close_notices();
        assert_eq!(retry_notice(&app), notice);
        drop(app.update(Message::RetrySharedWorktreeClose(notice)));
        drop(app.update(Message::RetrySharedWorktreeClose(notice)));
        let retry = requests.try_recv_request().unwrap();
        let ModelEdit::ChangeView {
            operation,
            scope: actual_scope,
            change: actual_change,
            ..
        } = &retry.edit
        else {
            panic!("Retry close publishes a scoped removal");
        };
        assert_ne!(*operation, first);
        assert_eq!(actual_scope, &scope);
        assert_eq!(actual_change, &change);
        let operation = *operation;
        assert!(requests.try_recv_request().is_err());
        assert_eq!(app.card_state(card).unwrap().existence, tombstone);
        assert!(!app.workspace.order().any(|id| id == card));

        // Repeating the refusal can be retried again, from a notice with its own ID.
        drop(app.update(Message::WorkspaceModelObserved(Box::new(
            ModelUpdate::ViewRefused {
                scope: scope.clone(),
                operation,
                error: "still held".into(),
            },
        ))));
        let next = retry_notice(&app);
        assert_ne!(next, notice);
        drop(app.update(Message::RetrySharedWorktreeClose(notice)));
        assert!(requests.try_recv_request().is_err());

        if replacement {
            let mut after = (*app.workspace_model).clone();
            let before = after.clone();
            let held = after
                .views
                .iter_mut()
                .find(|view| view.scope == scope)
                .unwrap();
            let pane = &mut held.panes[0];
            let original = pane.clone();
            let CardKind::Browser(source) = &mut pane.kind else {
                panic!("browser fixture")
            };
            source.id = BrowserId::new();
            let successor = pane.clone();
            let update = Change::Update {
                before: original,
                pane: successor.clone(),
            };
            advance_views(&mut after, std::slice::from_ref(&scope));
            let effects = view_effects(&before, &after, std::slice::from_ref(&scope));
            let edit = change_view(
                scope.clone(),
                view_holding(&app, &scope).revision,
                uuid::Uuid::new_v4(),
                update,
            );
            drop(
                app.update(Message::WorkspaceModelObserved(Box::new(observe_views(
                    &before, &after, edit, effects,
                )))),
            );
            drop(app.update(Message::RetrySharedWorktreeClose(next)));
            assert!(requests.try_recv_request().is_err());
            assert!(view_holding(&app, &scope).panes.contains(&successor));
        } else {
            drop(app.update(Message::RetrySharedWorktreeClose(next)));
            let final_retry = requests.try_recv_request().unwrap();
            let before = (*app.workspace_model).clone();
            let mut after = before.clone();
            let held = after
                .views
                .iter_mut()
                .find(|view| view.scope == scope)
                .unwrap();
            held.apply(&change).unwrap();
            advance_views(&mut after, std::slice::from_ref(&scope));
            let effects = view_effects(&before, &after, std::slice::from_ref(&scope));
            drop(
                app.update(Message::WorkspaceModelObserved(Box::new(commit_view_edit(
                    &before,
                    &after,
                    final_retry,
                    effects,
                )))),
            );
            assert!(view_holding(&app, &scope).panes.is_empty());
        }
        assert!(!app.notice_stands(NoticeKey::SharedWorktreeClose(card)));
        assert_eq!(app.card_state(card).unwrap().existence, tombstone);
        assert!(!app.workspace.order().any(|id| id == card));
    }
}

#[test]
fn a_replacement_registry_clears_refused_and_retrying_worktree_close_notices() {
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    for retry in [false, true] {
        let (mut app, pane) = close_fixture(directory.path(), false, true);
        Arc::make_mut(&mut app.durable).workspace_model_identity =
            Some(app.workspace_model.identity);
        let (operation, scope, change) = published_close(&mut app, "worktree", &pane);
        assert_eq!(
            app.durable.pending_pane_closes[&pane.id]
                .operation
                .as_uuid(),
            operation
        );
        let Existence::Closed { tombstone } = &app.card_state(pane.id).unwrap().existence else {
            panic!("the source-bound close must have a local tombstone");
        };
        assert_eq!(
            tombstone.operation_id.map(|id| id.as_uuid()),
            Some(operation)
        );
        let held = view_holding(&app, &scope);
        registry_refuses(&mut app, operation, change, held);
        let notice = app
            .notices
            .recent()
            .find(|entry| entry.worktree_close_retry() == Some(pane.id))
            .unwrap()
            .id;
        let (tx, requests) = test_model_channel();
        app.workspace_model_tx = tx;
        let mut operation = operation;
        if retry {
            drop(app.update(Message::RetrySharedWorktreeClose(notice)));
            let ModelEdit::ChangeView {
                operation: sent, ..
            } = requests.try_recv().unwrap()
            else {
                panic!("expected a shared close retry");
            };
            operation = sent;
        }
        assert!(app.notice_stands(NoticeKey::SharedWorktreeClose(pane.id)));

        let mut replacement = (*app.workspace_model).clone();
        replacement.identity = uuid::Uuid::new_v4();
        let identity = replacement.identity;
        drop(app.update(Message::WorkspaceModelObserved(Box::new(
            test_server::connected(replacement),
        ))));
        assert_eq!(app.workspace_model.identity, identity);
        assert!(!app.notice_stands(NoticeKey::SharedWorktreeClose(pane.id)));

        drop(app.update(Message::RetrySharedWorktreeClose(notice)));
        drop(app.update(Message::WorkspaceModelObserved(Box::new(
            ModelUpdate::ViewRefused {
                scope,
                operation,
                error: "Refused by the old registry".into(),
            },
        ))));
        assert!(!app.notice_stands(NoticeKey::SharedWorktreeClose(pane.id)));
        assert!(!app.card_state(pane.id).unwrap().existence.is_open());
        assert_no_detached_close_publication(&requests, pane.id);
    }
}

#[test]
fn a_stopped_returned_chat_that_becomes_fenced_settles_its_removal_once() {
    use super::super::workspace_model_sync::ModelUpdate;
    use crate::app::chat_ui::Action;

    for offstrip in [false, true] {
        let (mut app, pane, stopping) = closed_chat_its_view_kept();
        let scope = app
            .workspace_model
            .views
            .iter()
            .find(|view| view.panes.contains(&pane))
            .unwrap()
            .scope
            .clone();
        let (tx, requests) = test_model_channel();
        app.workspace_model_tx = tx;
        app.shared_views.quarantined.insert(pane.id);
        if offstrip {
            let CardKind::Chat(session) = &pane.kind else {
                unreachable!()
            };
            Arc::make_mut(&mut app.durable)
                .pending_chat_pane_removals
                .insert(pane.id, session.clone());
            app.workspace = Cagents::rebuild_workspace(&Default::default());
            app.shared_views.seeding.insert(scope.clone());
        }
        drop(app.update(Message::ChatUi(Action::Retired(stopping, Ok(())))));
        assert!(!app.card_state(pane.id).unwrap().existence.is_open());
        assert!(notices(&app).is_empty());
        let saved = app.durable.pending_pane_closes[&pane.id].clone();
        if offstrip {
            assert!(
                requests.try_recv().is_err(),
                "the seed still holds publication"
            );
            // Restart while the close is waiting. It has to resume with the
            // same operation and source that were saved with the tombstone.
            app.shared_views = State::for_workspace(&app.durable);
            app.shared_views.initialized.insert(scope.clone());
            app.publish_view_changes();
        }
        let (operation, change) = std::iter::from_fn(|| requests.try_recv().ok())
            .find_map(|edit| match edit {
                ModelEdit::ChangeView {
                    operation, change, ..
                } if change.pane_id() == pane.id => Some((operation, change)),
                _ => None,
            })
            .expect("the fenced return is removed from its original scope");
        assert!(matches!(&change, Change::RemoveSource { before, .. } if before == &pane));
        assert_eq!(operation, saved.operation.as_uuid());
        assert_eq!(change, saved.change);

        let held = view_holding(&app, &scope);
        registry_refuses(&mut app, operation, change, held);
        assert!(app.durable.pending_pane_closes.is_empty());
        // A duplicate refusal, later publications and a new seed must not
        // turn the local tombstone back into a shared removal.
        drop(app.apply_workspace_model_update(ModelUpdate::ViewRefused {
            scope: scope.clone(),
            operation,
            error: "duplicate refusal".into(),
        }));
        app.shared_views = State::for_workspace(&app.durable);
        for _ in 0..2 {
            drop(app.reconcile_shared_views());
        }
        assert!(
            std::iter::from_fn(|| requests.try_recv().ok()).all(|edit| match edit {
                ModelEdit::ChangeView { change, .. } => change.pane_id() != pane.id,
                ModelEdit::SeedView { closed, .. } => !closed.contains(&pane.id),
                _ => true,
            })
        );
        assert_eq!(notices(&app), [closed_out_of_notice(&app, pane.id, &scope)]);
        assert!(!app.card_state(pane.id).unwrap().existence.is_open());
        assert!(view_holding(&app, &scope).panes.contains(&pane));
    }
}

fn detached_close_waiting_for_seed() -> (Cagents, Scope, Scope, Pane, TestModelRequests) {
    let (mut app, source, destination, pane) =
        channel_move_fixture_with_kind(Some(moving_terminal_kind()));
    let source = Scope::Channel(source);
    let destination = Scope::Channel(destination);
    Arc::make_mut(&mut app.durable).workspace_model_identity = Some(app.workspace_model.identity);
    let (tx, requests) = test_model_channel();
    app.workspace_model_tx = tx;
    app.shared_views.initialized.remove(&source);
    app.shared_views.seeding.insert(source.clone());
    app.shared_views
        .seed_attempts
        .insert(source.clone(), uuid::Uuid::new_v4());
    app.shared_views.quarantined.insert(pane.id);
    drop(app.update(Message::CloseCard(pane.id)));
    drop(app.update(Message::CommitClose(pane.id)));
    assert!(app.durable.pending_pane_closes.contains_key(&pane.id));
    assert!(app.shared_views.detached_closes.contains_key(&pane.id));
    assert!(!app.card_state(pane.id).unwrap().existence.is_open());
    assert!(notices(&app).is_empty());
    (app, source, destination, pane, requests)
}

fn assert_no_detached_close_publication(requests: &TestModelRequests, card: CardId) {
    for edit in std::iter::from_fn(|| requests.try_recv().ok()) {
        match edit {
            ModelEdit::ChangeView { change, .. } => assert_ne!(change.pane_id(), card),
            ModelEdit::SeedView { closed, .. } => assert!(!closed.contains(&card)),
            _ => {}
        }
    }
}

#[test]
fn a_detached_close_waiting_for_seed_distinguishes_transfer_from_retirement() {
    use crate::workspace_model::delta::ViewChanges;

    #[derive(Debug)]
    enum Delivery {
        Watcher,
        SourceRead,
        OlderSnapshot,
        Restart,
    }
    for delivery in [
        Delivery::Watcher,
        Delivery::SourceRead,
        Delivery::OlderSnapshot,
        Delivery::Restart,
    ] {
        for moved in [false, true] {
            let (mut app, source, destination, pane, requests) = detached_close_waiting_for_seed();
            let before = app.workspace_model.clone();
            let mut after = before.clone();
            let (change, scopes) = if moved {
                views::transfer(&mut after.views, &source, pane.id, &destination, None).unwrap();
                (
                    Change::Transfer {
                        id: pane.id,
                        destination: destination.clone(),
                        before: None,
                    },
                    vec![source.clone(), destination.clone()],
                )
            } else {
                let change = Change::Remove { id: pane.id };
                after
                    .views
                    .iter_mut()
                    .find(|view| view.scope == source)
                    .unwrap()
                    .apply(&change)
                    .unwrap();
                (change, vec![source.clone()])
            };
            advance_views(&mut after, &scopes);
            if matches!(delivery, Delivery::SourceRead | Delivery::OlderSnapshot) {
                let saved = app.durable.pending_pane_closes[&pane.id].clone();
                let attempt = app.shared_views.seed_attempts[&source];
                let request = seed_request(&app, &source, attempt);
                // A no-op seed is acknowledged at the old sequence. Its
                // follow-up read sees the peer's newer edit in the source
                // scope alone, before the watcher supplies the whole edge.
                drop(
                    app.apply_workspace_model_update(ModelUpdate::SeedCommitted {
                        attempt,
                        receipt: EditReceipt {
                            identity: before.identity,
                            sequence: before.sequence,
                            effects: EditEffects::default(),
                        },
                        edit: request.edit,
                        views: ViewChanges {
                            sequence: before.sequence,
                            observed: HashMap::from([(source.clone(), after.sequence)]),
                            views: vec![view_in(&after, &source).unwrap().clone()],
                            ..ViewChanges::default()
                        },
                    }),
                );
                assert!(app.shared_views.initialized.contains(&source));
                assert!(!app.listed_in_registry(pane.id));
                assert_eq!(app.durable.pending_pane_closes.get(&pane.id), Some(&saved));
                assert!(notices(&app).is_empty());
                assert_no_detached_close_publication(&requests, pane.id);
                if matches!(delivery, Delivery::OlderSnapshot) {
                    // Overlaying the newer source on a complete read taken
                    // before the peer's edit still leaves a partial model.
                    drop(app.apply_workspace_model_update(ModelUpdate::Read(before.clone())));
                    assert!(!app.shared_views.closed.contains(&pane.id));
                    assert_eq!(app.durable.pending_pane_closes.get(&pane.id), Some(&saved));
                    assert!(notices(&app).is_empty());
                    assert_no_detached_close_publication(&requests, pane.id);
                }
            }
            let update = if matches!(delivery, Delivery::Restart) {
                app.shared_views = State::for_workspace(&app.durable);
                app.workspace_model = WorkspaceModel::default().into();
                app.publish_view_changes();
                assert!(app.durable.pending_pane_closes.contains_key(&pane.id));
                test_server::connected(after)
            } else {
                let effects = view_effects(&before, &after, &scopes);
                let revision = view_in(&before, &source).unwrap().revision;
                let edit = change_view(source.clone(), revision, uuid::Uuid::new_v4(), change);
                observe_views(&before, &after, edit, effects)
            };
            drop(app.apply_workspace_model_update(update));
            drop(app.reconcile_shared_views());

            let expected: Vec<_> = moved
                .then(|| closed_here_notice(&app, pane.id))
                .into_iter()
                .collect();
            assert_eq!(
                notices(&app),
                expected,
                "delivery={delivery:?} moved={moved}"
            );
            assert!(app.durable.pending_pane_closes.is_empty());
            assert!(app.shared_views.detached_closes.is_empty());
            assert!(!app.card_state(pane.id).unwrap().existence.is_open());
            assert_eq!(
                view_holding(&app, &destination)
                    .panes
                    .iter()
                    .any(|held| held.id == pane.id),
                moved
            );
            assert_no_detached_close_publication(&requests, pane.id);
        }
    }
}

#[test]
fn a_detached_close_waiting_for_seed_settles_only_on_the_matching_refusal() {
    let (mut app, source, _, pane, requests) = detached_close_waiting_for_seed();
    let attempt = app.shared_views.seed_attempts[&source];
    // During an explicit retry, the notice still holds the previous reason.
    // Its refusal, including a duplicate reply, cannot settle the new close.
    app.shared_views
        .seed_failures
        .insert(source.clone(), "An earlier attempt was refused".into());
    let refuse = |app: &mut Cagents, attempt| {
        drop(app.apply_workspace_model_update(ModelUpdate::SeedRefused {
            scope: source.clone(),
            attempt,
            error: "The workspace refused to seed this view".into(),
        }));
    };
    refuse(&mut app, uuid::Uuid::new_v4());
    drop(app.reconcile_shared_views());
    assert!(app.durable.pending_pane_closes.contains_key(&pane.id));
    assert!(notices(&app).is_empty());

    refuse(&mut app, attempt);
    assert!(app.durable.pending_pane_closes.is_empty());
    assert!(app.shared_views.detached_closes.is_empty());
    assert_eq!(notices(&app), [closed_here_notice(&app, pane.id)]);
    assert_no_detached_close_publication(&requests, pane.id);

    app.retry_view_seed(&source);
    let retry = queued_seed_requests(&requests).remove(&source).unwrap();
    assert!(
        matches!(&retry.edit, ModelEdit::SeedView { closed, .. } if !closed.contains(&pane.id))
    );
    refuse(&mut app, attempt);
    let kept = app.workspace_model.clone();
    drop(app.apply_workspace_model_update(seeded_view(retry, &kept, &kept)));
    drop(app.reconcile_shared_views());
    assert_eq!(notices(&app), [closed_here_notice(&app, pane.id)]);
    assert!(app.shared_views.initialized.contains(&source));
    assert!(app.durable.pending_pane_closes.is_empty());
    assert!(!app.card_state(pane.id).unwrap().existence.is_open());
    assert!(view_holding(&app, &source).panes.contains(&pane));
    assert_no_detached_close_publication(&requests, pane.id);
}

#[test]
fn a_stopped_shared_chat_retries_removal_once_and_reports_only_the_final_refusal() {
    use super::super::workspace_model_sync::ModelUpdate;
    use crate::app::chat_ui::Action;

    for (stop_arrives_first, with_view, seeding) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (true, true, false),
        (false, true, true),
        (true, true, true),
    ] {
        let (mut app, _, _, pane) = retained_chat_move_fixture();
        let (tx, rx) = test_model_channel();
        app.workspace_model_tx = tx;
        drop(app.begin_chat_close(pane.id));
        let stopping = app.background_close_for_test(pane.id).unwrap();
        let (first, scope, change) = app
            .shared_views
            .pending
            .iter()
            .find(|(_, _, change)| {
                matches!(change, Change::RemoveSource { before, .. } if before.id == pane.id)
            })
            .cloned()
            .expect("the original Close is published");
        let finish_stop = |app: &mut Cagents| {
            drop(app.update(Message::ChatUi(Action::Retired(stopping, Ok(())))));
        };
        let refuse = |app: &mut Cagents, operation, change| {
            if with_view {
                let view = view_holding(app, &scope);
                registry_refuses(app, operation, change, view);
            } else {
                drop(app.apply_workspace_model_update(ModelUpdate::ViewRefused {
                    scope: scope.clone(),
                    operation,
                    error: "the removal was refused".into(),
                }));
            }
        };

        if stop_arrives_first {
            finish_stop(&mut app);
        }
        if seeding {
            app.shared_views.seeding.insert(scope.clone());
        }
        refuse(&mut app, first, change);
        assert!(
            notices(&app).is_empty(),
            "the first refusal leaves the close settling: {:?}",
            notices(&app)
        );
        if !stop_arrives_first {
            if !seeding {
                assert!(app.workspace.is_hidden(pane.id));
            }
            finish_stop(&mut app);
        }
        if seeding {
            assert_eq!(resent_close(&app, pane.id, first), None);
            assert!(notices(&app).is_empty());
            app.shared_views.seeding.remove(&scope);
            drop(app.reconcile_shared_views());
        }
        let (retry, change) = resent_close(&app, pane.id, first)
            .expect("one removal is sent after the conversation stops");
        assert!(!app.workspace.order().any(|card| card == pane.id));
        assert!(notices(&app).is_empty());

        refuse(&mut app, retry, change);
        assert_eq!(notices(&app), [closed_out_of_notice(&app, pane.id, &scope)]);
        assert!(view_holding(&app, &scope).panes.contains(&pane));
        assert!(!app.card_state(pane.id).unwrap().existence.is_open());
        assert!(!app.workspace.order().any(|card| card == pane.id));
        assert!(!app.cards.contains_key(&pane.id));
        assert!(app.background_close_for_test(pane.id).is_none());
        drop(app.reconcile_shared_views());
        assert_eq!(resent_close(&app, pane.id, first), None);
        assert_eq!(
            std::iter::from_fn(|| rx.try_recv().ok())
                .filter(|edit| matches!(edit,
                    ModelEdit::ChangeView { change: Change::RemoveSource { before, .. }, .. }
                        if before.id == pane.id
                ))
                .count(),
            2,
            "the original removal and one retry are the only requests"
        );
    }
}

/// The registry's pane for `pane`, as another window changed it.
fn changed_elsewhere(app: &mut Cagents, pane: &Pane) {
    let listed = app
        .workspace_model
        .views
        .iter_mut()
        .flat_map(|view| &mut view.panes)
        .find(|listed| listed.id == pane.id)
        .expect("a view lists the chat");
    let CardKind::Chat(session) = &mut listed.kind else {
        panic!("the pane is a chat")
    };
    session.launch.session_id = Some("changed-elsewhere".into());
}

/// The registry's pane for `pane`, as this window has it again.
fn settled_here(app: &mut Cagents, pane: &Pane) {
    for view in &mut app.workspace_model.views {
        for listed in &mut view.panes {
            if listed.id == pane.id {
                listed.clone_from(pane);
            }
        }
    }
}

/// What the registry says `card`'s pane holds.
fn listed_kind(app: &Cagents, card: CardId) -> CardKind {
    app.workspace_model
        .views
        .iter()
        .flat_map(|view| &view.panes)
        .find(|listed| listed.id == card)
        .unwrap()
        .kind
        .clone()
}

fn held_up(app: &Cagents, card: CardId) -> usize {
    app.terminal_close_state.held_chats[&card].tries
}

fn close_again(app: &mut Cagents, card: CardId) {
    let tries = held_up(app, card);
    drop(app.update(Message::CloseChatAgain(card, tries)));
}

/// What closing a chat takes out of its view can differ from it for a moment.
/// The person closed it once, and that is enough.
#[test]
fn a_chat_its_views_hold_up_closes_by_itself_once_they_agree() {
    for answered in [false, true] {
        let (mut app, _, _, pane) = retained_chat_move_fixture();
        let card = pane.id;
        changed_elsewhere(&mut app, &pane);
        drop(if answered {
            app.begin_chat_close(card)
        } else {
            app.request_chat_close(card)
        });
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert!(notices(&app).is_empty(), "{:?}", notices(&app));

        assert!(
            !app.close_control_enabled(card),
            "its tab says it is closing"
        );

        let first = held_up(&app, card);
        close_again(&mut app, card);
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert!(notices(&app).is_empty(), "{:?}", notices(&app));

        settled_here(&mut app, &pane);
        // A timer that fires late does nothing.
        drop(app.update(Message::CloseChatAgain(card, first)));
        assert!(app.card_state(card).unwrap().existence.is_open());
        close_again(&mut app, card);
        if !answered && app.dialogs.chat_close_confirm.is_some() {
            drop(app.confirm_chat_close());
        }
        assert!(app.dialogs.chat_close_confirm.is_none());
        assert!(!app.card_state(card).unwrap().existence.is_open());
        assert!(app.terminal_close_state.held_chats.is_empty());
        assert!(notices(&app).is_empty(), "{:?}", notices(&app));
    }
}

#[test]
fn a_chat_its_views_keep_holding_up_says_why_it_stays() {
    let (mut app, _, _, pane) = retained_chat_move_fixture();
    let card = pane.id;
    changed_elsewhere(&mut app, &pane);
    drop(app.request_chat_close(card));
    let mut tries = 0;
    while app.terminal_close_state.held_chats.contains_key(&card) {
        assert!(notices(&app).is_empty(), "{:?}", notices(&app));
        close_again(&mut app, card);
        tries += 1;
        assert!(tries < 20, "it gives up in the end");
    }
    assert!(app.card_state(card).unwrap().existence.is_open());
    let notices = notices(&app);
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(
        notices[0].contains("couldn't catch up with the latest changes"),
        "{notices:?}"
    );

    // Closing it again starts anew.
    settled_here(&mut app, &pane);
    drop(app.begin_chat_close(card));
    assert!(!app.card_state(card).unwrap().existence.is_open());
}

/// The pane may hold another conversation by the time its views agree, which
/// the person didn't close.
#[test]
fn a_held_up_close_keeps_a_pane_that_moved_on_to_another_conversation() {
    let (mut app, _, _, pane) = retained_chat_move_fixture();
    let card = pane.id;
    changed_elsewhere(&mut app, &pane);
    drop(app.request_chat_close(card));
    // Another window cleared it: the pane goes on under the same chat.
    let listed = listed_kind(&app, card);
    app.card_state_mut(card).unwrap().kind = listed;
    close_again(&mut app, card);
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert!(app.terminal_close_state.held_chats.is_empty());
    let notices = notices(&app);
    assert!(
        notices.len() == 1 && notices[0].contains("went on to something new"),
        "{notices:?}"
    );
}

/// A chat another window moved leaves one view before the other is known to
/// list it. Closed in between, it goes from the view it moved to as well.
#[test]
fn a_chat_closed_on_its_way_between_views_leaves_the_one_it_moved_to() {
    let (mut app, source, destination, pane) = retained_chat_move_fixture();
    let (tx, _rx) = test_model_channel();
    app.workspace_model_tx = tx;
    let card = pane.id;
    let (from, to) = (Scope::Channel(source), Scope::Channel(destination));
    let left = app
        .workspace_model
        .views
        .iter_mut()
        .find(|view| view.scope == from)
        .unwrap();
    left.panes.retain(|listed| listed.id != card);
    left.retired.push(card);
    left.revision += 1;
    let revision = left.revision;
    app.shared_views.view_sequences.insert(from, revision);

    drop(app.begin_chat_close(card));
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert_eq!(held_up(&app, card), 1);

    match app
        .workspace_model
        .views
        .iter_mut()
        .find(|view| view.scope == to)
    {
        Some(view) => view.panes.push(pane),
        None => app.workspace_model.views.push(View {
            scope: to.clone(),
            revision: 1,
            panes: vec![pane],
            retired: Vec::new(),
            chat_pane_successions: Vec::new(),
        }),
    }
    drop(app.reconcile_shared_views());
    close_again(&mut app, card);
    assert!(!app.card_state(card).unwrap().existence.is_open());
    assert!(
        app.shared_views
            .pending
            .iter()
            .any(|(_, scope, change)| *scope == to && change.pane_id() == card),
        "the view it moved to lets it go"
    );
}

/// A held-up close asks nothing over what the person opened since, and an
/// update waits for it. Pressed again meanwhile, it goes on as it was.
#[test]
fn a_held_up_close_waits_for_what_the_person_opened_since() {
    let (mut app, _, _, pane) = retained_chat_move_fixture();
    let card = pane.id;
    changed_elsewhere(&mut app, &pane);
    assert_eq!(app.window_update_blocker(), None);
    drop(app.request_chat_close(card));
    assert!(app.window_update_blocker().is_some());
    close_again(&mut app, card);
    drop(app.request_chat_close(card));
    assert_eq!(held_up(&app, card), 2, "it isn't started over");

    settled_here(&mut app, &pane);
    let wait = |app: &mut Cagents| {
        for _ in 0..10 {
            close_again(app, card);
        }
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert_eq!(held_up(app, card), 2, "waiting its turn uses up no try");
        assert!(!app.close_control_enabled(card));
        assert!(notices(app).is_empty(), "{:?}", notices(app));
    };
    app.window_exit.update_prepared = true;
    wait(&mut app);
    app.window_exit.update_prepared = false;
    app.dialogs.transient_work_close = Some(cosmic::iced::window::Id::unique());
    assert!(app.other_modal_is_open());
    wait(&mut app);
    app.dialogs.transient_work_close = None;

    close_again(&mut app, card);
    if app.dialogs.chat_close_confirm.is_some() {
        drop(app.confirm_chat_close());
    }
    assert!(!app.card_state(card).unwrap().existence.is_open());
    assert_eq!(app.terminal_close_state.held_chats.len(), 0);
}

/// However long it waited, only the conversation the person closed goes.
#[test]
fn a_held_up_close_that_waited_its_turn_keeps_another_conversation() {
    let (mut app, _, _, pane) = retained_chat_move_fixture();
    let card = pane.id;
    changed_elsewhere(&mut app, &pane);
    drop(app.request_chat_close(card));
    app.window_exit.update_prepared = true;
    close_again(&mut app, card);
    let listed = listed_kind(&app, card);
    app.card_state_mut(card).unwrap().kind = listed;
    app.window_exit.update_prepared = false;
    close_again(&mut app, card);
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert!(app.terminal_close_state.held_chats.is_empty());
    let notices = notices(&app);
    assert!(
        notices.len() == 1 && notices[0].contains("went on to something new"),
        "{notices:?}"
    );
}

/// The pane another window cleared between the person's close and its answer,
/// or its turn, holds a conversation they never closed.
#[test]
fn a_close_captured_for_one_conversation_never_takes_the_next() {
    for answered in [false, true] {
        let (mut app, _, _, pane) = retained_chat_move_fixture();
        let card = pane.id;
        app.reset_shared_removal_for_new_close(card);
        assert!(app.prepare_shared_removal(card));
        changed_elsewhere(&mut app, &pane);
        let listed = listed_kind(&app, card);
        app.card_state_mut(card).unwrap().kind = listed;
        drop(if answered {
            app.begin_chat_close(card)
        } else {
            app.continue_chat_close(card)
        });
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert!(app.terminal_close_state.held_chats.is_empty());
        assert!(!app.shared_views.removals.contains_key(&card));
        let notices = notices(&app);
        assert!(
            notices.len() == 1 && notices[0].contains("went on to something new"),
            "{notices:?}"
        );
    }
}

/// Has the chat of `pane` not begun yet, here and in the registry, and returns
/// what it holds once it has.
fn not_begun(app: &mut Cagents, pane: &mut Pane) -> CardKind {
    let begun = pane.kind.clone();
    let CardKind::Chat(session) = &mut pane.kind else {
        panic!("the pane is a chat")
    };
    session.proof = None;
    session.launch.session_id = None;
    session.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
    assert!(session.is_unstarted());
    app.card_state_mut(pane.id).unwrap().kind = pane.kind.clone();
    settled_here(app, pane);
    begun
}

/// A first message sent before the person closed its chat may start it while
/// they read the question. What they closed is still that chat.
#[test]
fn a_chat_that_starts_while_its_close_is_asked_about_still_closes() {
    let (mut app, _, _, mut pane) = retained_chat_move_fixture();
    let card = pane.id;
    let begun = not_begun(&mut app, &mut pane);
    app.reset_shared_removal_for_new_close(card);
    assert!(app.prepare_shared_removal(card));
    app.card_state_mut(card).unwrap().kind = begun.clone();

    drop(app.begin_chat_close(card));
    assert_eq!(held_up(&app, card), 1);
    assert!(notices(&app).is_empty(), "{:?}", notices(&app));
    pane.kind = begun;
    settled_here(&mut app, &pane);
    close_again(&mut app, card);
    assert!(!app.card_state(card).unwrap().existence.is_open());
}

/// A chat closed with nothing in it isn't that any more once it has had its
/// first message, which its close may not stop.
#[test]
fn a_held_up_close_keeps_an_empty_chat_that_was_used_since() {
    let (mut app, _, _, mut pane) = retained_chat_move_fixture();
    let card = pane.id;
    let begun = not_begun(&mut app, &mut pane);
    changed_elsewhere(&mut app, &pane);
    drop(app.request_chat_close(card));
    assert_eq!(held_up(&app, card), 1);
    app.card_state_mut(card).unwrap().kind = begun;
    close_again(&mut app, card);
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert!(app.terminal_close_state.held_chats.is_empty());
    let notices = notices(&app);
    assert!(
        notices.len() == 1 && notices[0].contains("went on to something new"),
        "{notices:?}"
    );
}

/// Close others, or another press, adds nothing to a close that is held.
#[test]
fn a_held_up_close_is_not_made_twice() {
    let (mut app, _, _, pane) = retained_chat_move_fixture();
    let card = pane.id;
    changed_elsewhere(&mut app, &pane);
    drop(app.request_chat_close(card));
    settled_here(&mut app, &pane);
    for message in [Message::EndCard(card), Message::CloseCard(card)] {
        drop(app.update(message));
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert_eq!(held_up(&app, card), 1);
    }
    drop(app.continue_card_close(card, false));
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert_eq!(held_up(&app, card), 1);
}

/// Closed along with other panes, a chat its views hold up goes by itself too.
#[test]
fn a_chat_closed_from_the_queue_waits_for_its_views() {
    let (mut app, _, _, pane) = retained_chat_move_fixture();
    let card = pane.id;
    changed_elsewhere(&mut app, &pane);
    app.queue_card_close(card, true);
    drop(app.next_queued_card_close());
    assert_eq!(held_up(&app, card), 1);
    assert!(notices(&app).is_empty(), "{:?}", notices(&app));

    settled_here(&mut app, &pane);
    close_again(&mut app, card);
    assert!(!app.card_state(card).unwrap().existence.is_open());
}

/// A chat closed in a worktree's view never comes back there, so its refused
/// removal is sent again only on its own account: once its conversation has
/// stopped, and not while that goes on running (#9577).
#[test]
fn a_refused_worktree_chat_close_goes_out_again_once_the_chat_has_stopped() {
    use crate::app::chat_ui::Action;

    /// What became of the stop before the registry's refusal, and after it.
    /// A refused stop is asked for again with Stop it.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Stop {
        StopsAfter,
        StopsBefore,
        RefusedAfter,
        RefusedBefore,
    }

    for stop in [
        Stop::StopsAfter,
        Stop::StopsBefore,
        Stop::RefusedAfter,
        Stop::RefusedBefore,
    ] {
        let (mut app, channel, _, mut pane) = retained_chat_move_fixture();
        // The close, and what follows it, only counts as sent while someone
        // can receive it.
        let (tx, _requests) = test_model_channel();
        app.workspace_model_tx = tx;
        move_to_worktree_view(&mut app, channel, &mut pane);
        app.status = None;
        app.notices.entries.clear();
        drop(app.begin_chat_close(pane.id));
        let CardKind::Chat(session) = pane.kind.clone() else {
            panic!("a chat's pane")
        };
        let (first, scope, change) = app
            .shared_views
            .pending
            .iter()
            .find(|(_, _, change)| {
                matches!(change, Change::RemoveSource { before, .. } if before.id == pane.id)
            })
            .cloned()
            .expect("the Close is published");
        let offers_retry = |app: &Cagents| {
            app.notices
                .recent()
                .any(|entry| entry.worktree_close_retry() == Some(pane.id))
        };
        let answer_stop = |app: &mut Cagents, answer: Result<(), String>| {
            let stopping = app.background_close_for_test(pane.id).unwrap();
            drop(app.update(Message::ChatUi(Action::Retired(stopping, answer))));
        };
        let refuse_removal = |app: &mut Cagents| {
            let view = view_holding(app, &scope);
            registry_refuses(app, first, change.clone(), view);
        };

        match stop {
            Stop::StopsBefore => {
                answer_stop(&mut app, Ok(()));
                refuse_removal(&mut app);
                // The chat is no longer in the way, so only the person can
                // say whether to try again.
                assert_eq!(resent_close(&app, pane.id, first), None);
                assert!(offers_retry(&app));
                continue;
            }
            Stop::StopsAfter => refuse_removal(&mut app),
            Stop::RefusedAfter => {
                refuse_removal(&mut app);
                answer_stop(&mut app, Err("still working".into()));
            }
            Stop::RefusedBefore => {
                answer_stop(&mut app, Err("still working".into()));
                refuse_removal(&mut app);
            }
        }
        // What other windows show may still run.
        assert_eq!(resent_close(&app, pane.id, first), None, "{stop:?}");
        assert!(!offers_retry(&app), "{stop:?}");
        if stop != Stop::StopsAfter {
            drop(app.update(Message::ChatUi(Action::StopRefusedChat(session.id))));
            assert_eq!(resent_close(&app, pane.id, first), None, "{stop:?}");
        }

        answer_stop(&mut app, Ok(()));
        let (retry, resent) = resent_close(&app, pane.id, first)
            .unwrap_or_else(|| panic!("{stop:?}: one removal is sent once the chat has stopped"));
        assert_eq!(resent, change);
        assert!(!offers_retry(&app), "{stop:?}");
        let view = view_holding(&app, &scope);
        registry_refuses(&mut app, retry, resent, view);
        assert_eq!(resent_close(&app, pane.id, retry), None, "{stop:?}");
        assert!(offers_retry(&app), "{stop:?}");
        assert!(!app.card_state(pane.id).unwrap().existence.is_open());
        assert!(
            !app.workspace.order().any(|card| card == pane.id),
            "{stop:?}"
        );
    }
}

/// A closed pane is named in its notice by what its tab showed: the person's
/// name for it, the name of the channel it led, or, in a worktree's view,
/// its conversation's own.
#[test]
fn a_closed_chat_is_named_as_its_tab_was() {
    use crate::{app::chat_ui::Action, model::ChannelTitleSource};

    for (case, person, worktree, name) in [
        (
            "named by the person",
            Some("Ship checklist"),
            false,
            "Ship checklist",
        ),
        ("leading a renamed channel", None, false, "Release week"),
        ("in a worktree", None, true, "Fix the login form"),
        (
            "named in a worktree",
            Some("Ship checklist"),
            true,
            "Ship checklist",
        ),
    ] {
        let (mut app, channel, _, mut pane) = retained_chat_move_fixture();
        // Every name is saved with the workspace, whose answer to the close
        // brings it back to this window.
        pane.title = "Fix the login form".into();
        pane.user_title = person.map(str::to_owned);
        if worktree {
            move_to_worktree_view(&mut app, channel, &mut pane);
        } else {
            let scope = Scope::Channel(channel);
            let views = &mut app.workspace_model.views;
            let view = views.iter_mut().find(|view| view.scope == scope).unwrap();
            view.panes[0] = pane.clone();
            app.shared_views.initialize(scope, vec![pane.clone()]);
        }
        let channels = &mut app.workspace_model.channels;
        let shared = channels.iter_mut().find(|held| held.id == channel).unwrap();
        shared.title = "Release week".into();
        shared.title_source = ChannelTitleSource::Manual;
        let durable = Arc::make_mut(&mut app.durable);
        let renamed = durable
            .channels
            .iter_mut()
            .find(|candidate| candidate.id == channel)
            .unwrap();
        renamed.title = "Release week".into();
        renamed.title_source = ChannelTitleSource::Manual;
        app.card_state_mut(pane.id).unwrap().title = "Fix the login form".into();
        if let Some(person) = person {
            app.chrome_ui.user_titles.insert(pane.id, person.into());
        }
        app.status = None;
        app.notices.entries.clear();
        assert_eq!(
            app.pane_notice_title(pane.id).as_deref(),
            Some(name),
            "{case}: its tab"
        );

        let (tx, _requests) = test_model_channel();
        app.workspace_model_tx = tx;
        drop(app.begin_chat_close(pane.id));
        let stopping = app.background_close_for_test(pane.id).unwrap();
        let (first, scope, change) = app
            .shared_views
            .pending
            .iter()
            .find(|(_, _, change)| {
                matches!(change, Change::RemoveSource { before, .. } if before.id == pane.id)
            })
            .cloned()
            .expect("the Close is published");
        assert_eq!(matches!(scope, Scope::Worktree { .. }), worktree, "{case}");
        assert_eq!(
            app.closed_pane_notice_title(pane.id, &scope).as_deref(),
            Some(name),
            "{case}: once closed"
        );
        let view = view_holding(&app, &scope);
        registry_refuses(&mut app, first, change, view);
        drop(app.update(Message::ChatUi(Action::Retired(stopping, Ok(())))));
        let (retry, change) = resent_close(&app, pane.id, first)
            .unwrap_or_else(|| panic!("{case}: its removal is sent once more"));
        let view = view_holding(&app, &scope);
        registry_refuses(&mut app, retry, change, view);

        assert!(!app.card_state(pane.id).unwrap().existence.is_open());
        let said = notices(&app);
        assert_eq!(said.len(), 1, "{case}: {said:?}");
        assert!(
            said[0].contains(&format!("\u{201c}{name}\u{201d} closed here")),
            "{case}: {said:?}"
        );
    }
}

/// A Close the registry refuses without reporting the scope, as when its
/// resend waited too long - the daemon trouble behind #2444 - leaves the
/// pane closed here, and says other windows may show it only while the
/// observed view still holds it. The registry's own wording stays in the trace.
#[test]
fn a_close_refused_without_a_view_says_only_what_happened_to_the_pane() {
    use super::super::workspace_model_sync::ModelUpdate;
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    for retired in [false, true] {
        let (mut app, original) = close_fixture(directory.path(), false, false);
        let (operation, scope, _) = published_close(&mut app, "browser in a channel", &original);
        if retired {
            let held = app
                .workspace_model
                .views
                .iter_mut()
                .find(|view| view.scope == scope)
                .unwrap();
            held.apply(&Change::Remove { id: original.id }).unwrap();
            held.revision += 1;
            drop(app.reconcile_shared_views());
        }
        drop(app.apply_workspace_model_update(ModelUpdate::ViewRefused {
            scope,
            operation,
            error: "The pane change waited too long for the background service to be resent".into(),
        }));
        let expected: Vec<String> = if retired {
            Vec::new()
        } else {
            vec![closed_here_notice(&app, original.id)]
        };
        assert_eq!(notices(&app), expected, "retired={retired}");
        assert!(
            !app.workspace.order().any(|id| id == original.id),
            "retired={retired}"
        );
        assert_eq!(
            resent_close(&app, original.id, operation),
            None,
            "retired={retired}"
        );
        assert!(
            !app.shared_views
                .pending
                .iter()
                .any(|(id, ..)| *id == operation),
            "retired={retired}"
        );
    }
}

/// A terminal whose Close the registry refused stays closed: its shell was
/// already ended by that Close, so nothing is left to close again, and
/// nothing still counts it as closing (#3266).
#[test]
fn a_terminal_whose_close_was_refused_stays_closed() {
    use crate::app::terminal_close::CloseOutcome;
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    let (mut app, original) = close_fixture(directory.path(), true, false);
    let card = original.id;
    let (tx, _published) = crate::app::workspace_model_sync::model_channel();
    app.workspace_model_tx = tx;
    drop(app.update(Message::CloseCard(card)));
    let intent = app
        .terminal_close_state
        .intent
        .clone()
        .expect("the Close asks the daemon to end the terminal");
    let authority = app.terminal_cleanup_authority(card);
    let worker = authority.worker().cloned().unwrap();
    let receipt = authority.receipt(worker);
    drop(app.update(Message::TerminalCloseFinished {
        card,
        terminal: intent.terminal,
        proof: intent.proof,
        generation: intent.generation,
        outcome: Box::new(CloseOutcome::ClosedWithBasis(receipt)),
    }));
    drop(app.update(Message::CommitClose(card)));
    app.publish_view_changes();
    let (operation, scope, change) = app
        .shared_views
        .pending
        .iter()
        .find_map(|(operation, scope, change)| {
            matches!(change, Change::RemoveSource { before, .. } if before.id == card)
                .then(|| (*operation, scope.clone(), change.clone()))
        })
        .expect("the Close is published");
    let held = view_holding(&app, &scope);
    registry_refuses(&mut app, operation, change, held);
    assert_eq!(notices(&app), [closed_here_notice(&app, card)]);
    assert!(!app.workspace.order().any(|id| id == card));
    assert!(
        !app.cards.contains_key(&card),
        "nothing attaches the closed terminal"
    );
    assert!(
        !app.terminal_close_state.closed_cards.contains(&card) && !app.terminal_close_pending(card),
        "the closed pane is no longer closing"
    );
    assert!(
        app.terminal_close_state.intent.is_none(),
        "the daemon is not asked again"
    );
    assert_eq!(resent_close(&app, card, operation), None);
}

/// When the pane changed to a successor in the registry, as another window
/// navigating it does, the Close is refused. The pane stays closed here, and
/// open in that window, which this one does not close for it.
#[test]
fn a_close_refused_for_a_successor_stays_closed_here_and_says_so() {
    let (mut app, channel, _, original) = channel_move_fixture();
    let (operation, scope, change) = published_close(&mut app, "browser in a channel", &original);
    let mut successor = view_holding(&app, &scope);
    let CardKind::Browser(browser) = &mut successor.panes[0].kind else {
        panic!("browser fixture")
    };
    browser.current_url = "https://example.com/next".parse().unwrap();
    assert_eq!(scope, Scope::Channel(channel));
    registry_refuses(&mut app, operation, change, successor);
    assert_eq!(notices(&app), [closed_here_notice(&app, original.id)]);
    assert!(!app.workspace.order().any(|id| id == original.id));
    let card = app.card_state(original.id).unwrap();
    assert!(!card.existence.is_open());
    assert_eq!(
        card.kind, original.kind,
        "the closed card keeps what it closed"
    );
    assert_eq!(
        resent_close(&app, original.id, operation),
        None,
        "another window's pane is not closed for it"
    );
}

/// A terminal's refused source update says nothing once the person has
/// closed its pane, and plainly that the pane changed elsewhere while it is
/// still shown.
#[test]
fn a_refused_terminal_source_update_speaks_only_for_a_shown_pane() {
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    for close in [false, true] {
        for (name, terminal, worktree) in CLOSE_CASES {
            let (mut app, original) = close_fixture(directory.path(), terminal, worktree);
            if !matches!(original.kind, CardKind::Terminal(_)) {
                continue;
            }
            let scope = app
                .workspace_model
                .views
                .iter()
                .find(|view| view.panes.iter().any(|pane| pane.id == original.id))
                .unwrap()
                .scope
                .clone();
            let mut updated = original.clone();
            updated.pending_terminal_start = true;
            let change = Change::UpdateTerminalSource {
                before: original.clone(),
                pane: updated,
                worker: views::TerminalRemovalBasis::Absent {
                    owner: HostSessionProof {
                        host_session_id: "fixture".into(),
                        boot_id: "boot".into(),
                        host_incarnation: "incarnation".into(),
                    },
                    latest_worker: None,
                    history_epoch: 0,
                },
            };
            let operation = uuid::Uuid::new_v4();
            app.shared_views
                .pending
                .push((operation, scope.clone(), change.clone()));
            if close {
                published_close(&mut app, name, &original);
            }
            let held = view_holding(&app, &scope);
            registry_refuses(&mut app, operation, change, held);
            let expected = if close {
                Vec::new()
            } else {
                vec![pane_changed_elsewhere(
                    &app.notice_pane_name(original.id).unwrap(),
                    false,
                )]
            };
            assert_eq!(notices(&app), expected, "{name}, closed {close}");
        }
    }
}

/// Two windows can each take a tab they share somewhere at once. Both keep
/// their page, so the one the registry refuses says nothing, and the tab keeps
/// the name of the site it is saved at.
#[test]
fn a_page_that_moved_as_another_windows_did_says_nothing() {
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    for renamed in [false, true] {
        let (mut app, original) = close_fixture(directory.path(), false, false);
        let at = |site: &str| {
            let mut pane = original.clone();
            let CardKind::Browser(session) = &mut pane.kind else {
                unreachable!()
            };
            session.current_url = format!("https://{site}/").parse().unwrap();
            pane.title = site.into();
            pane
        };
        let mut here = at("here.test");
        if renamed {
            here.user_title = Some("Release notes".into());
        }
        let scope = app
            .workspace_model
            .views
            .iter()
            .find(|view| view.panes.iter().any(|pane| pane.id == original.id))
            .unwrap()
            .scope
            .clone();
        let change = Change::Update {
            before: original.clone(),
            pane: here,
        };
        let operation = uuid::Uuid::new_v4();
        app.shared_views
            .pending
            .push((operation, scope.clone(), change.clone()));
        // As when the change was sent.
        let Scope::Channel(channel) = &scope else {
            unreachable!()
        };
        let repository = app
            .workspace_model
            .channel(*channel)
            .unwrap()
            .repository
            .clone();
        app.shared_views
            .source_bases
            .insert(operation, (app.workspace_model.identity, repository));
        let mut held = view_holding(&app, &scope);
        held.panes = vec![at("there.test")];
        registry_refuses(&mut app, operation, change, held);

        assert_eq!(notices(&app), Vec::<String>::new(), "renamed {renamed}");
        let retried: Vec<_> = app
            .shared_views
            .pending
            .iter()
            .filter_map(|(_, _, change)| match change {
                Change::Update { pane, .. } if pane.id == original.id => {
                    Some((pane.title.to_string(), pane.user_title.is_some()))
                }
                _ => None,
            })
            .collect();
        // A name the person gave it is theirs, and is sent again.
        let expected = if renamed {
            vec![("there.test".to_string(), true)]
        } else {
            vec![]
        };
        assert_eq!(retried, expected, "renamed {renamed}");
    }
}

/// What a terminal reports of itself is nothing a person did, so a report
/// that comes too late says nothing: another window saw the same end first,
/// an agent's pane shows its chat again, the terminal was started again, or
/// the pane is gone.
#[test]
fn a_terminals_late_report_says_nothing() {
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    for now in ["the same end", "its chat", "another terminal", "gone"] {
        let (mut app, original) = close_fixture(directory.path(), true, false);
        let CardKind::Terminal(terminal) = &original.kind else {
            unreachable!()
        };
        app.retire_ended_terminal(original.id, 0, None, false);
        app.publish_view_changes();
        let (operation, scope, change) = app
            .shared_views
            .pending
            .iter()
            .find(|(_, _, change)| matches!(change, Change::UpdateTerminalSource { .. }))
            .cloned()
            .expect("the terminal's end is reported");
        let mut held = view_holding(&app, &scope);
        match now {
            "the same end" => {
                let CardKind::Terminal(seen) = &mut held.panes[0].kind else {
                    unreachable!()
                };
                // Each window has its own clock's time of it.
                seen.continuity = TerminalContinuity::RelaunchAvailable {
                    recipe: terminal.launch.clone(),
                    last_exit: Some(crate::model::TerminalExit {
                        code: Some(0),
                        signal: None,
                        occurred_at_unix_ms: 1,
                    }),
                };
            }
            "its chat" => {
                held.panes[0].kind = CardKind::Chat(crate::chat::Session {
                    id: terminal.id,
                    proof: terminal.continuity.live_proof(),
                    terminal: None,
                    owned_codex_listener: None,
                    native_continuity: Default::default(),
                    launch: crate::chat::Launch {
                        provider: crate::agent::Provider::Claude,
                        recipe: terminal.launch.clone(),
                        session_id: Some("its-conversation".into()),
                        draft_model: None,
                    },
                });
            }
            "another terminal" => held.panes[0].kind = moving_terminal_kind(),
            _ => {
                held.panes.clear();
                held.retired.push(original.id);
            }
        }
        assert!(
            held.change_source_conflicts(&change),
            "{now}: it is refused"
        );
        registry_refuses(&mut app, operation, change, held);
        assert_eq!(notices(&app), Vec::<String>::new(), "{now}");
    }
}

#[test]
fn superseded_terminal_metadata_conflict_suppresses_warning_and_retries_presentation() {
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    let (mut app, original) = close_fixture(directory.path(), true, false);
    let scope = app
        .workspace_model
        .views
        .iter()
        .find(|view| view.panes.iter().any(|pane| pane.id == original.id))
        .unwrap()
        .scope
        .clone();
    let repository = match &scope {
        Scope::Channel(channel) => app
            .workspace_model
            .channel(*channel)
            .unwrap()
            .repository
            .clone(),
        Scope::Worktree { repository, .. } => repository.clone(),
    };
    let (tx, published) = crate::app::workspace_model_sync::model_channel();
    app.workspace_model_tx = tx;

    // Window queued a terminal resume_hint update bundled with a user rename and resize.
    let mut stale_with_layout = original.clone();
    if let CardKind::Terminal(session) = &mut stale_with_layout.kind {
        session.resume_hint = Some("codex resume stale".into());
    }
    stale_with_layout.user_title = Some("Pinned title".into());
    stale_with_layout.title = "Pinned title".into();
    stale_with_layout.width_fraction = 0.72;
    let change = Change::UpdateTerminalSource {
        before: original.clone(),
        pane: stale_with_layout,
        worker: views::TerminalRemovalBasis::Worker {
            owner: HostSessionProof {
                host_session_id: "fixture".into(),
                boot_id: "boot".into(),
                host_incarnation: "incarnation".into(),
            },
            instance: uuid::Uuid::new_v4(),
        },
    };
    let operation = uuid::Uuid::new_v4();
    app.shared_views
        .pending
        .push((operation, scope.clone(), change.clone()));
    app.shared_views
        .source_bases
        .insert(operation, (app.workspace_model.identity, repository));

    // Daemon already advanced resume_hint on the same live terminal.
    let mut held = view_holding(&app, &scope);
    let current = held
        .panes
        .iter_mut()
        .find(|pane| pane.id == original.id)
        .unwrap();
    if let CardKind::Terminal(session) = &mut current.kind {
        session.resume_hint = Some("codex resume newer".into());
    }
    registry_refuses(&mut app, operation, change, held);

    // No spurious warning that it changed elsewhere is shown, and the user's
    // rename/resize is retried on top of the daemon's newer resume_hint.
    assert!(
        notices(&app).is_empty(),
        "unexpected notices: {:?}",
        notices(&app)
    );
    let mut retried = Vec::new();
    while let Ok(request) = published.try_recv() {
        if let ModelEdit::ChangeView { change, .. } = request.edit {
            retried.push(change);
        }
    }
    assert_eq!(retried.len(), 1);
    let Change::Update { pane, .. } = &retried[0] else {
        panic!("expected presentation retry, got {:?}", retried[0]);
    };
    assert_eq!(pane.user_title.as_deref(), Some("Pinned title"));
    assert!((pane.width_fraction - 0.72).abs() < 1e-6);
    let CardKind::Terminal(session) = &pane.kind else {
        unreachable!()
    };
    assert_eq!(session.resume_hint.as_deref(), Some("codex resume newer"));
}

/// A shared ended terminal whose release fails as its pane closes: the pane
/// closes, and its registry removal waits in the saved outbox for the
/// release, unpublished.
fn shared_pane_owing_its_release() -> (
    Cagents,
    ChannelId,
    Pane,
    async_channel::Receiver<ModelRequest>,
) {
    let (mut app, channel, _, mut pane) = channel_move_fixture();
    let mut source = fresh_terminal_session(LaunchRecipe::shell("/repo".into()).unwrap());
    source.continuity = TerminalContinuity::Exited {
        last_exit: crate::model::TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        },
    };
    pane.kind = CardKind::Terminal(source.clone());
    app.workspace_model.views[0].panes[0] = pane.clone();
    app.card_state_mut(pane.id).unwrap().kind = pane.kind.clone();
    app.cards.insert(pane.id, CardRuntime::Completed);
    let owned = HashSet::from([pane.id]);
    let view = app.workspace_model.views[0].clone();
    drop(app.project_shared_view(&view, &owned));
    let (tx, published) = crate::app::workspace_model_sync::model_channel();
    app.workspace_model_tx = tx;

    drop(app.update(Message::CloseCard(pane.id)));
    assert_eq!(app.terminal_close_state.completed_release, Some(pane.id));
    assert!(matches!(
        app.terminal_cleanup_authority(pane.id),
        TerminalCleanupAuthority::Shared { .. }
    ));
    drop(app.update(Message::CompletedTerminalClosed {
        card: pane.id,
        session: Box::new(source),
        allow_active: false,
        result: Err("the daemon went away".into()),
    }));
    assert!(!app.shared_views.removals.contains_key(&pane.id));
    assert!(app.shared_views.detached_closes.contains_key(&pane.id));
    drop(app.update(Message::CommitClose(pane.id)));
    assert!(!app.card_state(pane.id).unwrap().existence.is_open());
    let release = app
        .durable
        .releasing_terminals
        .iter()
        .find(|release| release.card == pane.id)
        .expect("its release is owed");
    assert!(matches!(
        release.authority,
        Some(TerminalCleanupAuthority::Shared { .. })
    ));
    assert!(matches!(
        app.durable
            .pending_pane_closes
            .get(&pane.id)
            .map(|close| &close.change),
        Some(Change::RemoveSource { terminal: None, .. })
    ));
    app.publish_view_changes();
    assert!(
        removals_published(&published).is_empty(),
        "other windows keep the pane until its terminal is released"
    );
    assert!(
        app.publication_has_no_outstanding_default_or_close(),
        "a removal held for its release doesn't keep every save projecting the views"
    );
    assert!(
        !app.shared_views
            .pending
            .iter()
            .any(|(_, _, change)| matches!(
                change,
                Change::RemoveSource { .. } | Change::Remove { .. }
            ) && change.pane_id() == pane.id),
        "no removal of it is pending"
    );
    (app, channel, pane, published)
}

fn removals_published(published: &async_channel::Receiver<ModelRequest>) -> Vec<Change> {
    std::iter::from_fn(|| published.try_recv().ok())
        .filter_map(|request| match request.edit {
            ModelEdit::ChangeView { change, .. } => Some(change),
            _ => None,
        })
        .collect()
}

fn owed_receipt(
    app: &Cagents,
    card: CardId,
) -> crate::workspace_model::removal::TerminalRemovalReceipt {
    let release = app
        .durable
        .releasing_terminals
        .iter()
        .find(|release| release.card == card)
        .unwrap();
    release.authority.as_ref().unwrap().receipt(
        crate::workspace_model::views::TerminalRemovalBasis::Absent {
            owner: HostSessionProof {
                host_session_id: "fixture-host".into(),
                boot_id: "fixture-boot".into(),
                host_incarnation: "fixture-incarnation".into(),
            },
            latest_worker: None,
            history_epoch: 0,
        },
    )
}

/// The release's receipt lets the held removal go to the registry, carrying
/// the daemon's word that the terminal is gone.
#[test]
fn a_shared_pane_removal_is_published_once_its_release_brings_a_receipt() {
    let (mut app, channel, pane, published) = shared_pane_owing_its_release();
    let CardKind::Terminal(source) = &pane.kind else {
        unreachable!()
    };
    let receipt = owed_receipt(&app, pane.id);
    drop(app.update(Message::TerminalReleased {
        card: pane.id,
        terminal: source.id,
        outcome: crate::app::terminal_release::ReleaseOutcome::Released(Some(receipt.clone())),
    }));
    assert!(app.durable.releasing_terminals.is_empty());
    assert!(matches!(
        app.durable.pending_pane_closes.get(&pane.id).map(|close| &close.change),
        Some(Change::RemoveSource { terminal: Some(basis), .. }) if *basis == receipt.basis
    ));
    app.publish_view_changes();
    let removals = removals_published(&published);
    assert!(
        removals.iter().any(|change| matches!(change,
            Change::RemoveSource { before, terminal: Some(basis), .. }
                if before.id == pane.id && *basis == receipt.basis)),
        "the removal goes, with its receipt: {removals:?}"
    );
    assert_eq!(app.workspace_model.views[0].scope, Scope::Channel(channel));
}

/// A shared pane's release holding its removal stops what its terminal
/// runs only with the registry checking the captured source as it does, so
/// that the release's receipt lets the removal go: never by the daemon's
/// proof alone, which brings none.
#[test]
fn a_shared_pane_release_stops_its_terminal_only_against_its_capture() {
    use crate::app::terminal_close::{HostedClose, hosted_close};
    let (app, _, pane, _) = shared_pane_owing_its_release();
    let release = app
        .durable
        .releasing_terminals
        .iter()
        .find(|release| release.card == pane.id)
        .unwrap();
    let authority = release.authority.as_ref().unwrap();
    assert!(
        matches!(hosted_close(authority), HostedClose::Captured(_)),
        "{:?}",
        hosted_close(authority)
    );
    assert_eq!(
        hosted_close(&TerminalCleanupAuthority::Local),
        HostedClose::Proof
    );
}

/// A removal held for its terminal's release, which can take hours, leaves
/// the shared views settled, so saves meanwhile don't project them again;
/// the release's receipt still publishes it.
#[test]
fn a_removal_held_for_its_release_leaves_the_views_settled_until_released() {
    let (mut app, _, pane, published) = shared_pane_owing_its_release();
    let CardKind::Terminal(source) = &pane.kind else {
        unreachable!()
    };
    app.publish_view_changes();
    assert!(
        app.shared_views.settled_publication.is_some(),
        "settled while the removal is held"
    );
    let projected = app.shared_views.local_projection_count.get();
    app.publish_view_changes();
    app.publish_view_changes();
    assert_eq!(
        app.shared_views.local_projection_count.get(),
        projected,
        "not projected again"
    );
    assert!(removals_published(&published).is_empty());

    let receipt = owed_receipt(&app, pane.id);
    drop(app.update(Message::TerminalReleased {
        card: pane.id,
        terminal: source.id,
        outcome: crate::app::terminal_release::ReleaseOutcome::Released(Some(receipt.clone())),
    }));
    app.publish_view_changes();
    assert!(
        removals_published(&published)
            .iter()
            .any(|change| matches!(change,
            Change::RemoveSource { before, terminal: Some(basis), .. }
                if before.id == pane.id && *basis == receipt.basis)),
        "published once released"
    );
}

/// A closed shared pane is shown nowhere only once its removal has gone and
/// the registry no longer lists it: only then may its release follow its
/// terminal to a daemon that adopted it. A removal still on its way is
/// waited for.
#[test]
fn a_closed_shared_pane_is_shown_nowhere_only_once_its_removal_has_gone() {
    use crate::app::terminal_release::Shown;
    let (mut app, _, pane, _) = shared_pane_owing_its_release();
    assert_eq!(
        app.where_shown(pane.id),
        Shown::Elsewhere,
        "its removal is held"
    );
    // A removal naming the worker its close found goes on its own.
    let basis = owed_receipt(&app, pane.id).basis;
    let close = Arc::make_mut(&mut app.durable)
        .pending_pane_closes
        .get_mut(&pane.id)
        .unwrap();
    let Change::RemoveSource { terminal, .. } = &mut close.change else {
        unreachable!()
    };
    *terminal = Some(basis);
    assert_eq!(app.where_shown(pane.id), Shown::RemovalOnItsWay);
    Arc::make_mut(&mut app.durable)
        .pending_pane_closes
        .remove(&pane.id);
    app.shared_views.detached_closes.remove(&pane.id);
    // The registry acknowledged what this window sent it.
    app.shared_views.pending.clear();
    assert_eq!(app.where_shown(pane.id), Shown::Elsewhere, "still listed");
    for view in &mut app.workspace_model.views {
        view.panes.retain(|listed| listed.id != pane.id);
    }
    assert_eq!(app.where_shown(pane.id), Shown::Nowhere);
}

/// A removal that goes on its own, as one naming the worker its close
/// found, isn't the release's to drop: a release left to other windows
/// leaves it in the outbox.
#[test]
fn a_release_left_to_other_windows_keeps_a_removal_that_goes_on_its_own() {
    let (mut app, _, pane, _) = shared_pane_owing_its_release();
    let CardKind::Terminal(source) = &pane.kind else {
        unreachable!()
    };
    let basis = owed_receipt(&app, pane.id).basis;
    let close = Arc::make_mut(&mut app.durable)
        .pending_pane_closes
        .get_mut(&pane.id)
        .unwrap();
    let Change::RemoveSource { terminal, .. } = &mut close.change else {
        unreachable!()
    };
    *terminal = Some(basis);
    drop(app.update(Message::TerminalReleased {
        card: pane.id,
        terminal: source.id,
        outcome: crate::app::terminal_release::ReleaseOutcome::SourceChanged,
    }));
    assert!(
        app.durable.pending_pane_closes.contains_key(&pane.id),
        "still in the outbox"
    );
}

/// Another window runs the pane's terminal now: the held removal is dropped
/// unpublished, nothing is owed, and the pane stays where it shows.
#[test]
fn a_shared_pane_whose_source_changed_settles_its_held_removal() {
    let (mut app, _, pane, published) = shared_pane_owing_its_release();
    let CardKind::Terminal(source) = &pane.kind else {
        unreachable!()
    };
    drop(app.update(Message::TerminalReleased {
        card: pane.id,
        terminal: source.id,
        outcome: crate::app::terminal_release::ReleaseOutcome::SourceChanged,
    }));
    assert!(app.durable.releasing_terminals.is_empty());
    assert!(!app.durable.pending_pane_closes.contains_key(&pane.id));
    assert!(!app.shared_views.detached_closes.contains_key(&pane.id));
    app.publish_view_changes();
    assert!(removals_published(&published).is_empty());
    assert!(
        app.notices
            .entries
            .iter()
            .any(|entry| entry.notice.message.contains("closed here")),
        "it says other windows may still show it"
    );
}

/// A receipt that isn't for the source the removal captured publishes
/// nothing: the pane closed here only.
#[test]
fn a_shared_pane_release_with_a_foreign_receipt_publishes_nothing() {
    let (mut app, _, pane, published) = shared_pane_owing_its_release();
    let CardKind::Terminal(source) = &pane.kind else {
        unreachable!()
    };
    let receipt = crate::workspace_model::removal::TerminalRemovalReceipt {
        basis: crate::workspace_model::views::TerminalRemovalBasis::Worker {
            owner: HostSessionProof {
                host_session_id: "fixture-host".into(),
                boot_id: "fixture-boot".into(),
                host_incarnation: "fixture-incarnation".into(),
            },
            instance: uuid::Uuid::new_v4(),
        },
        capture: None,
    };
    drop(app.update(Message::TerminalReleased {
        card: pane.id,
        terminal: source.id,
        outcome: crate::app::terminal_release::ReleaseOutcome::Released(Some(receipt)),
    }));
    assert!(app.durable.releasing_terminals.is_empty());
    assert!(!app.durable.pending_pane_closes.contains_key(&pane.id));
    app.publish_view_changes();
    assert!(removals_published(&published).is_empty());
}

/// A restored window holding a shared ended terminal pane, its views not
/// answered yet.
fn restored_shared_ended_pane() -> (Cagents, Pane, async_channel::Receiver<ModelRequest>) {
    let (mut app, _, _, mut pane) = channel_move_fixture();
    let mut source = fresh_terminal_session(LaunchRecipe::shell("/repo".into()).unwrap());
    source.continuity = TerminalContinuity::Exited {
        last_exit: crate::model::TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        },
    };
    pane.kind = CardKind::Terminal(source);
    app.workspace_model.views[0].panes[0] = pane.clone();
    app.card_state_mut(pane.id).unwrap().kind = pane.kind.clone();
    app.cards.insert(pane.id, CardRuntime::Completed);
    Arc::make_mut(&mut app.durable).workspace_model_identity = Some(app.workspace_model.identity);
    app.shared_views = State::for_workspace(&app.durable);
    assert!(app.shared_views.held_ended.contains(&pane.id));
    // The registry hasn't listed the pane to this window yet.
    app.workspace_model.views[0].panes.clear();
    let (tx, published) = crate::app::workspace_model_sync::model_channel();
    app.workspace_model_tx = tx;
    app.settings.confirm_terminal_close = false;
    (app, pane, published)
}

/// The registry admits every view of the window.
fn answer_views(app: &mut Cagents) {
    for view in app.workspace_model.views.clone() {
        app.acknowledge_view_edit(view.scope, None);
    }
    assert_eq!(app.shared_views_startup_hold(), None);
    drop(app.release_held_terminals());
}

/// Closes the pane before its views answer: it closes at once, and its
/// removal waits, saved, for them.
fn close_before_the_views_answer(app: &mut Cagents, pane: &Pane) -> crate::model::OperationId {
    drop(app.update(Message::CloseCard(pane.id)));
    drop(app.update(Message::CommitClose(pane.id)));
    assert!(!app.card_state(pane.id).unwrap().existence.is_open());
    assert!(app.workspace.card(pane.id).is_none(), "the pane is gone");
    let deferred = app
        .durable
        .deferred_pane_removals
        .get(&pane.id)
        .expect("its removal waits for the views");
    assert_eq!(&deferred.pane, pane);
    let operation = deferred.operation;
    assert!(app.durable.pending_pane_closes.is_empty());
    assert!(app.shared_views.pending.is_empty());
    operation
}

/// A pane closed before its views answered, which they turn out to list,
/// is removed where they show it under the operation its tombstone names,
/// once the daemon has released its terminal.
#[test]
fn a_pane_closed_before_its_views_answer_is_removed_where_they_list_it() {
    let (mut app, pane, published) = restored_shared_ended_pane();
    let operation = close_before_the_views_answer(&mut app, &pane);
    let CardKind::Terminal(source) = &pane.kind else {
        unreachable!()
    };

    // It does now.
    app.workspace_model.views[0].panes.push(pane.clone());
    app.workspace_model.views[0].revision += 1;
    answer_views(&mut app);
    assert!(app.durable.deferred_pane_removals.is_empty(), "decided");
    let close = app
        .durable
        .pending_pane_closes
        .get(&pane.id)
        .expect("its removal is saved in the outbox");
    assert_eq!(
        close.operation, operation,
        "under its tombstone's operation"
    );
    assert!(matches!(
        close.change,
        Change::RemoveSource { terminal: None, .. }
    ));
    let release = app
        .durable
        .releasing_terminals
        .iter()
        .find(|release| release.card == pane.id)
        .expect("its release is owed");
    assert!(matches!(
        release.authority,
        Some(TerminalCleanupAuthority::Shared {
            capture: Some(_),
            ..
        })
    ));
    app.publish_view_changes();
    let early = removals_published(&published);
    assert!(early.is_empty(), "held for the release: {early:#?}");

    assert_eq!(app.terminal_release_in_flight(), Some(pane.id));
    let receipt = owed_receipt(&app, pane.id);
    drop(app.update(Message::TerminalReleased {
        card: pane.id,
        terminal: source.id,
        outcome: crate::app::terminal_release::ReleaseOutcome::Released(Some(receipt.clone())),
    }));
    assert!(app.durable.releasing_terminals.is_empty());
    app.publish_view_changes();
    let removals = removals_published(&published);
    assert!(
        removals.iter().any(|change| matches!(change,
            Change::RemoveSource { before, terminal: Some(basis), .. }
                if before.id == pane.id && *basis == receipt.basis)),
        "the removal goes, with its receipt: {removals:?}"
    );
}

/// A pane closed before its views answered, which another window has given
/// another terminal meanwhile, stays where it shows: nothing is removed or
/// released, and the person is told it closed here only.
#[test]
fn a_pane_closed_before_its_views_answer_stays_where_another_window_changed_it() {
    let (mut app, pane, published) = restored_shared_ended_pane();
    close_before_the_views_answer(&mut app, &pane);
    app.notices.entries.clear();
    app.status = None;

    let mut replaced = pane.clone();
    replaced.kind = CardKind::Terminal(fresh_terminal_session(
        LaunchRecipe::shell("/repo".into()).unwrap(),
    ));
    app.workspace_model.views[0].panes.push(replaced);
    app.workspace_model.views[0].revision += 1;
    answer_views(&mut app);
    assert!(app.durable.deferred_pane_removals.is_empty());
    assert!(
        app.durable.releasing_terminals.is_empty(),
        "nothing is owed"
    );
    assert!(app.durable.pending_pane_closes.is_empty());
    app.publish_view_changes();
    assert!(removals_published(&published).is_empty());
    assert!(
        notices(&app)
            .iter()
            .any(|notice| notice.contains("closed here")),
        "it says other windows may still show it: {:?}",
        notices(&app)
    );
}

/// Only a captured terminal removal waiting on its own release is held
/// back. A close the outbox holds for other reasons, as a fenced placement
/// or a removal captured from another source, goes as it is, and a release
/// coming in leaves it so.
#[test]
fn only_a_removal_waiting_on_its_own_release_is_held_back() {
    let (mut app, _, pane, _) = shared_pane_owing_its_release();
    let held = app.durable.pending_pane_closes[&pane.id].clone();
    assert!(app.close_awaits_release(pane.id, &held));

    let mut fenced = held.clone();
    fenced.change = Change::Remove { id: pane.id };
    fenced.placement = Some(Box::new(pane.clone()));
    assert!(!app.close_awaits_release(pane.id, &fenced));

    let mut other_capture = held.clone();
    let Change::RemoveSource { capture, .. } = &mut other_capture.change else {
        unreachable!()
    };
    capture.as_mut().expect("captured").view_revision += 1;
    assert!(!app.close_awaits_release(pane.id, &other_capture));

    let mut with_receipt = held.clone();
    let Change::RemoveSource { terminal, .. } = &mut with_receipt.change else {
        unreachable!()
    };
    *terminal = Some(owed_receipt(&app, pane.id).basis);
    assert!(!app.close_awaits_release(pane.id, &with_receipt));

    // The release comes in for a fenced close: it is left as it was.
    Arc::make_mut(&mut app.durable)
        .pending_pane_closes
        .insert(pane.id, fenced.clone());
    assert!(app.complete_held_removal(pane.id, None));
    assert_eq!(app.durable.pending_pane_closes[&pane.id], fenced);
}

/// The registry the release was captured from has been replaced, as when it
/// was seeded again: whether another window shows the pane is decided again,
/// at once, against the registry there is now. One that lists it shows it
/// elsewhere, so nothing is released here; one that doesn't list it yet is
/// waited on, and the release only proves the terminal gone from then on.
#[test]
fn a_release_from_a_replaced_registry_is_decided_again() {
    for listed in [true, false] {
        let (mut app, _, pane, published) = shared_pane_owing_its_release();
        let CardKind::Terminal(source) = &pane.kind else {
            unreachable!()
        };
        app.workspace_model.identity = uuid::Uuid::new_v4();
        if !listed {
            app.workspace_model.views[0].panes.clear();
        }
        let saves = crate::app::terminal_output_tests::persists();
        drop(app.update(Message::TerminalReleased {
            card: pane.id,
            terminal: source.id,
            outcome: crate::app::terminal_release::ReleaseOutcome::SourceChanged,
        }));
        assert!(
            crate::app::terminal_output_tests::persists() > saves,
            "saved as decided again"
        );
        assert!(!app.durable.pending_pane_closes.contains_key(&pane.id));
        assert!(!app.shared_views.detached_closes.contains_key(&pane.id));
        app.publish_view_changes();
        assert!(removals_published(&published).is_empty());
        let release = app
            .durable
            .releasing_terminals
            .iter()
            .find(|release| release.card == pane.id);
        if listed {
            assert_eq!(release, None, "another window shows it");
            assert_eq!(app.terminal_release_in_flight(), None);
            assert_eq!(
                notices(&app),
                vec![super::super::pane_closed_here_kept_elsewhere(Some(
                    app.card_display_title(app.card_state(pane.id).unwrap())
                ))]
            );
        } else {
            // What this window sent the registry about it is still on its
            // way: it waits for the registry to answer for it.
            let release = release.expect("still owed");
            assert_eq!(release.authority, None);
            // Another window may show it without having listed it in the
            // new registry yet: from now on it is only proved gone.
            assert!(release.probe_only);
            assert_eq!(app.terminal_release_in_flight(), None);
            assert!(notices(&app).is_empty(), "nothing to say");

            // The registry answers without the pane: it is this window's own
            // now, and its release goes, still only proving it gone. Its
            // terminal still hosted, nothing is released or stopped: it waits
            // quietly.
            app.shared_views.pending.clear();
            app.shared_views.sent_creations.remove(&pane.id);
            app.shared_views.unqueued_creations.remove(&pane.id);
            drop(app.release_undecided_terminals());
            assert_eq!(app.terminal_release_in_flight(), Some(pane.id));
            let release = app
                .durable
                .releasing_terminals
                .iter()
                .find(|release| release.card == pane.id)
                .expect("still owed")
                .clone();
            let mut proved = false;
            let outcome = crate::app::terminal_close::prove_ended_release_gone(
                &release,
                &TerminalCleanupAuthority::Local,
                |_, _, _| {
                    proved = true;
                    Err(crate::close_proof::STILL_HOSTED.into())
                },
            );
            assert!(proved, "only proved gone");
            assert!(matches!(
                outcome,
                Some(crate::app::terminal_release::ReleaseOutcome::NotYet { quiet: true, .. })
            ));
        }
    }
}

/// A release sent once its wait was over, then decided again as its
/// registry was replaced, waits for the views without the timer firing
/// again and again for the wait already over.
#[test]
fn a_release_decided_again_after_a_wait_sets_no_timer_for_it() {
    let (mut app, _, pane, _) = shared_pane_owing_its_release();
    let CardKind::Terminal(source) = &pane.kind else {
        unreachable!()
    };
    drop(app.update(Message::TerminalReleased {
        card: pane.id,
        terminal: source.id,
        outcome: crate::app::terminal_release::ReleaseOutcome::NotYet {
            reason: "the daemon is busy".into(),
            quiet: false,
        },
    }));
    assert_eq!(app.terminal_release_in_flight(), None);
    app.end_terminal_release_waits();
    let due = app.terminal_release_timer().expect("its wait is timed");
    drop(app.update(Message::TerminalReleaseDue(due)));
    assert_eq!(
        app.terminal_release_in_flight(),
        Some(pane.id),
        "asked again"
    );

    // The registry was seeded again, and hasn't answered for the pane yet.
    app.workspace_model.identity = uuid::Uuid::new_v4();
    app.workspace_model.views[0].panes.clear();
    app.shared_views.sent_creations.insert(pane.id);
    let before = std::time::Instant::now();
    drop(app.update(Message::TerminalReleased {
        card: pane.id,
        terminal: source.id,
        outcome: crate::app::terminal_release::ReleaseOutcome::SourceChanged,
    }));
    assert!(
        app.durable
            .releasing_terminals
            .iter()
            .any(|release| release.card == pane.id && release.authority.is_none()),
        "still owed, decided again"
    );
    assert_eq!(app.terminal_release_in_flight(), None);
    assert!(
        app.terminal_release_timer().is_none_or(|due| due > before),
        "no timer for a wait already over"
    );
}

/// A daemon without a shared registry has answered for good: a pane closed
/// before it said so was this window's own, and its terminal is released
/// here.
#[test]
fn a_deferred_removal_is_this_windows_own_once_no_registry_is_coming() {
    let (mut app, pane, published) = restored_shared_ended_pane();
    close_before_the_views_answer(&mut app, &pane);
    app.shared_views.registry_unavailable = true;
    drop(app.release_held_terminals());
    assert!(app.durable.deferred_pane_removals.is_empty(), "decided");
    assert!(
        app.durable
            .releasing_terminals
            .iter()
            .any(|release| release.card == pane.id
                && release.authority == Some(TerminalCleanupAuthority::Local)),
        "released as its own"
    );
    assert_eq!(app.terminal_release_in_flight(), Some(pane.id));
    app.publish_view_changes();
    assert!(removals_published(&published).is_empty());
}

/// A pane closed before its views answered, whose creation may still land
/// in a view, waits for it rather than release its terminal as this
/// window's own.
#[test]
fn a_deferred_removal_waits_for_a_creation_still_on_its_way() {
    let (mut app, pane, _) = restored_shared_ended_pane();
    close_before_the_views_answer(&mut app, &pane);
    app.shared_views.sent_creations.insert(pane.id);
    answer_views(&mut app);
    assert!(
        app.durable.deferred_pane_removals.contains_key(&pane.id),
        "it waits"
    );
    assert_eq!(app.terminal_release_in_flight(), None);
    assert!(
        app.durable
            .releasing_terminals
            .iter()
            .all(|release| release.card != pane.id || release.authority.is_none())
    );

    // The creation was answered without listing it: it was this window's own.
    app.shared_views.sent_creations.remove(&pane.id);
    drop(app.release_held_terminals());
    assert!(app.durable.deferred_pane_removals.is_empty());
    assert_eq!(app.terminal_release_in_flight(), Some(pane.id));
}

/// A creation saved for a pane, which a restart doesn't send again once
/// the pane has closed, doesn't keep that pane's removal waiting when it
/// closed before its views answered: no view lists it, and its terminal is
/// released as this window's own.
#[test]
fn a_deferred_removal_doesnt_wait_on_a_closed_panes_saved_creation() {
    let (mut app, pane, _) = restored_shared_ended_pane();
    Arc::make_mut(&mut app.durable)
        .pending_terminal_creations
        .insert(pane.id);
    close_before_the_views_answer(&mut app, &pane);
    answer_views(&mut app);
    assert!(app.durable.deferred_pane_removals.is_empty(), "decided");
    assert_eq!(app.terminal_release_in_flight(), Some(pane.id));
}

/// A pane closed before its views answered keeps its removal across a
/// restart: the restored window captures it once they answer, and
/// publishes it under its tombstone's operation once the terminal is
/// released.
#[test]
fn a_deferred_removal_survives_a_restart() {
    let (mut app, pane, _) = restored_shared_ended_pane();
    let operation = close_before_the_views_answer(&mut app, &pane);
    let saved: crate::model::WorkspaceState =
        serde_json::from_value(serde_json::to_value(&*app.durable).unwrap()).unwrap();
    assert!(saved.deferred_pane_removals.contains_key(&pane.id));
    assert!(
        saved
            .releasing_terminals
            .iter()
            .any(|release| release.card == pane.id)
    );

    // The restarted window.
    app.durable = Arc::new(saved);
    app.shared_views = State::for_workspace(&app.durable);
    app.terminal_recovery.releases = Default::default();
    let (tx, published) = crate::app::workspace_model_sync::model_channel();
    app.workspace_model_tx = tx;
    drop(app.release_owed_terminals());
    assert_eq!(
        app.terminal_release_in_flight(),
        None,
        "its views haven't answered"
    );

    app.workspace_model.views[0].panes.push(pane.clone());
    app.workspace_model.views[0].revision += 1;
    answer_views(&mut app);
    assert!(app.durable.deferred_pane_removals.is_empty());
    assert_eq!(
        app.durable.pending_pane_closes[&pane.id].operation,
        operation
    );
    assert_eq!(app.terminal_release_in_flight(), Some(pane.id));
    let CardKind::Terminal(source) = &pane.kind else {
        unreachable!()
    };
    let receipt = owed_receipt(&app, pane.id);
    drop(app.update(Message::TerminalReleased {
        card: pane.id,
        terminal: source.id,
        outcome: crate::app::terminal_release::ReleaseOutcome::Released(Some(receipt.clone())),
    }));
    app.publish_view_changes();
    let removals = removals_published(&published);
    assert!(
        removals.iter().any(|change| matches!(change,
            Change::RemoveSource { before, terminal: Some(basis), .. }
                if before.id == pane.id && *basis == receipt.basis)),
        "the removal goes, with its receipt: {removals:?}"
    );
}

/// Once the views have answered, a refused capture closes a pane here only
/// for a real change by another window, and never a running terminal's: one
/// another window changed keeps its pane, and while the terminal's start is on
/// its way the close waits for it.
#[test]
fn a_running_listed_terminal_whose_capture_is_refused_stays() {
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    for change in ["starting", "replaced"] {
        let (mut app, pane) = close_fixture(directory.path(), true, false);
        let listed = &mut app.workspace_model.views[0].panes[0];
        match change {
            "starting" => listed.pending_terminal_start = true,
            _ => {
                listed.kind = CardKind::Terminal(fresh_terminal_session(
                    LaunchRecipe::shell("/repo".into()).unwrap(),
                ))
            }
        }
        assert_eq!(app.shared_views_startup_hold(), None);
        drop(app.update(Message::CloseCard(pane.id)));
        assert!(
            app.card_state(pane.id).unwrap().existence.is_open(),
            "{change}: it stays"
        );
        assert!(app.workspace.pending_close().is_none(), "{change}");
        assert!(!app.closes_here_only(pane.id), "{change}");
        assert!(
            !app.terminal_close_state.closed_cards.contains(&pane.id),
            "{change}"
        );
        assert!(
            if change == "starting" {
                app.close_held(pane.id)
            } else {
                app.notice_stands(NoticeKey::CloseKept(pane.id))
            },
            "{change}: it says so: {:?}",
            notices(&app)
        );
    }
}

/// A pane closed before its views answered, which more than one view turns
/// out to show, can't be removed as the one it closed from: it closes here
/// only and stays where it shows, rather than wait on them forever.
#[test]
fn a_deferred_removal_listed_in_two_views_closes_here_only() {
    let (mut app, pane, published) = restored_shared_ended_pane();
    close_before_the_views_answer(&mut app, &pane);
    for view in &mut app.workspace_model.views {
        view.panes.push(pane.clone());
        view.revision += 1;
    }
    answer_views(&mut app);
    assert!(app.durable.deferred_pane_removals.is_empty());
    assert!(app.durable.releasing_terminals.is_empty());
    assert!(!app.terminal_releases_owed(), "the wake watch is let go");
    app.publish_view_changes();
    assert!(removals_published(&published).is_empty());
}

/// The closes a window started again asks its views to take over.
pub(super) fn seeded_closes_after_a_restart(app: &mut Cagents) -> Vec<CardId> {
    app.shared_views = State::for_workspace(&app.durable);
    let (tx, published) = crate::app::workspace_model_sync::model_channel();
    app.workspace_model_tx = tx;
    app.publish_view_changes();
    let seeds = std::iter::from_fn(|| published.try_recv().ok())
        .filter_map(|request| match request.edit {
            ModelEdit::SeedView { closed, .. } => Some(closed),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(!seeds.is_empty(), "the window offers its views again");
    seeds.into_iter().flatten().collect()
}

/// A pane closed here because another window runs its terminal now stays
/// there, also once this window has started again.
#[test]
fn a_pane_closed_here_only_stays_in_its_view_after_a_restart() {
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    let (mut app, pane) = close_fixture(directory.path(), true, false);
    drop(app.close_pane_here(pane.id));
    if app.card_state(pane.id).unwrap().existence.is_open() {
        drop(app.update(Message::CommitClose(pane.id)));
    }
    assert!(!app.card_state(pane.id).unwrap().existence.is_open());
    assert!(app.listed_in_registry(pane.id), "its view keeps it");
    assert_eq!(seeded_closes_after_a_restart(&mut app), []);
}

/// A close no view heard of goes out with the next seed, but only for what
/// closed: a pane another window has given a new terminal stays.
#[test]
fn a_seed_closes_only_the_terminal_that_closed_here() {
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    for replaced in [false, true] {
        let (mut app, pane) = close_fixture(directory.path(), true, false);
        app.card_state_mut(pane.id).unwrap().existence = Existence::Closed {
            tombstone: crate::model::Tombstone {
                operation_id: None,
                closed_at_unix_ms: 1,
                reason: Some("closed by user".into()),
            },
        };
        if replaced {
            app.workspace_model.views[0].panes[0].kind = moving_terminal_kind();
        }
        let closed = seeded_closes_after_a_restart(&mut app);
        let expected = if replaced { vec![] } else { vec![pane.id] };
        assert_eq!(closed, expected, "replaced {replaced}");
    }
}

/// Settings, Accounts, Automations and the work board belong to the window, so
/// no view lists them. Restored in a shared channel, they close like any other
/// time.
#[test]
fn a_utility_pane_restored_in_a_shared_channel_closes() {
    for kind in [
        CardKind::Settings,
        CardKind::Accounts,
        CardKind::Automations,
        CardKind::Work,
    ] {
        let (mut app, _, _, shared) = channel_move_fixture();
        drop(app.add_utility_card(kind.clone()));
        let pane = app.utility_card(&kind).unwrap();
        let durable = Arc::make_mut(&mut app.durable);
        let channel = durable
            .channels
            .iter_mut()
            .find(|channel| channel.cards.contains(&pane))
            .expect("the pane opens in the channel on screen");
        channel.shared = true;
        channel.cards.push(shared.id);
        app.shared_views = State::for_workspace(&app.durable);
        assert!(
            app.shared_views.attached.contains(&shared.id),
            "the channel's shared panes still wait for their view"
        );

        drop(app.update(Message::CloseCard(pane)));
        drop(app.update(Message::CommitClose(pane)));

        assert!(!app.notice_stands(NoticeKey::CloseKept(pane)), "{kind:?}");
        assert_eq!(app.utility_card(&kind), None, "{kind:?}");
    }
}
