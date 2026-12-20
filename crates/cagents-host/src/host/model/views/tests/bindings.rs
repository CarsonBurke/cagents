use super::*;
use crate::{
    model::{HostSessionProof, LaunchRecipe, TerminalContinuity, TerminalId, TerminalSession},
    workspace_model::views::{CapturedTerminalSource, TerminalRemovalBasis},
};

fn source() -> TerminalSession {
    let launch = LaunchRecipe::shell("/repo".into()).unwrap();
    TerminalSession {
        id: TerminalId::new(),
        launch: launch.clone(),
        transcript_path: None,
        resume_hint: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: launch,
            last_exit: None,
        },
    }
}
fn worker() -> TerminalRemovalBasis {
    TerminalRemovalBasis::Worker {
        instance: Uuid::new_v4(),
        owner: HostSessionProof {
            host_session_id: "fixture-host".into(),
            boot_id: "fixture-boot".into(),
            host_incarnation: "fixture-daemon".into(),
        },
    }
}
fn capture(registry: &Registry, channel: ChannelId) -> CapturedTerminalSource {
    let model = registry.model().unwrap();
    let view = model
        .views
        .iter()
        .find(|v| v.scope == Scope::Channel(channel))
        .unwrap();
    CapturedTerminalSource {
        registry: model.identity,
        repository: "/repo".into(),
        scope: view.scope.clone(),
        view_revision: view.revision,
        model_sequence: model.sequence,
        before: Box::new(view.panes[0].clone()),
    }
}
fn publish(registry: &mut Registry, source: &TerminalSession, worker: &TerminalRemovalBasis) {
    registry
        .source_admission()
        .unwrap()
        .publish(source, worker, None, None)
        .unwrap();
}

#[test]
fn identical_publication_fences_cold_close_after_retirement_and_reopen() {
    let (mut registry, directory, channel, _) = setup();
    let source = source();
    let mut pane = pane();
    pane.kind = CardKind::Terminal(source.clone());
    seed(&mut registry, channel, vec![pane]);
    let original = capture(&registry, channel);
    registry
        .source_admission()
        .unwrap()
        .validate(&original)
        .unwrap();
    publish(&mut registry, &source, &worker());
    // Byte-identical source is still another worker. A later absence or an
    // evicted resident cache must not erase the durable publication edge.
    assert!(
        registry
            .source_admission()
            .unwrap()
            .validate(&original)
            .is_err()
    );
    drop(registry);
    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    assert!(
        registry
            .source_admission()
            .unwrap()
            .validate(&original)
            .is_err()
    );
    let fresh = capture(&registry, channel);
    registry
        .source_admission()
        .unwrap()
        .validate(&fresh)
        .unwrap();
}

#[test]
fn stale_exit_cannot_overwrite_an_identical_replacement_or_consume_a_receipt() {
    let (mut registry, _, channel, _) = setup();
    let source = source();
    let mut pane = pane();
    pane.kind = CardKind::Terminal(source.clone());
    seed(&mut registry, channel, vec![pane]);
    let a = worker();
    publish(&mut registry, &source, &a);
    let original = *capture(&registry, channel).before;
    let b = worker();
    publish(&mut registry, &source, &b);
    let mut ended = original.clone();
    if let CardKind::Terminal(s) = &mut ended.kind {
        s.continuity = TerminalContinuity::Exited {
            last_exit: crate::model::TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            },
        };
    }
    let stale = edit(
        &mut registry,
        channel,
        Change::UpdateTerminalSource {
            before: original,
            pane: ended,
            worker: a,
        },
    );
    let before = registry.model().unwrap();
    assert!(registry.apply(&stale).is_err());
    assert_eq!(registry.model().unwrap(), before);
    let ModelEdit::ChangeView { operation, .. } = stale else {
        unreachable!()
    };
    assert!(!registry.view_operation_seen(operation).unwrap());
}

#[test]
fn natural_completion_and_presentation_preserve_the_original_close_generation() {
    let (mut registry, _, channel, _) = setup();
    let source = source();
    let mut pane = pane();
    pane.kind = CardKind::Terminal(source.clone());
    seed(&mut registry, channel, vec![pane]);
    let a = worker();
    publish(&mut registry, &source, &a);
    let original = capture(&registry, channel);
    let mut ended = Pane::clone(&original.before);
    if let CardKind::Terminal(s) = &mut ended.kind {
        s.continuity = TerminalContinuity::Exited {
            last_exit: crate::model::TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            },
        };
    }
    let update = edit(
        &mut registry,
        channel,
        Change::UpdateTerminalSource {
            before: Pane::clone(&original.before),
            pane: ended.clone(),
            worker: a,
        },
    );
    registry.apply(&update).unwrap();
    let mut named = ended.clone();
    named.title = "Completed fixture".into();
    let update = edit(
        &mut registry,
        channel,
        Change::Update {
            before: ended,
            pane: named,
        },
    );
    registry.apply(&update).unwrap();
    registry
        .source_admission()
        .unwrap()
        .validate(&original)
        .unwrap();
}

#[test]
fn moving_a_source_invalidates_old_cleanup_context() {
    let (mut registry, _, channel, target) = setup();
    let mut pane = pane();
    pane.kind = CardKind::Terminal(source());
    seed(&mut registry, channel, vec![pane]);
    let original = capture(&registry, channel);
    let transfer = edit(
        &mut registry,
        channel,
        Change::Transfer {
            id: original.before.id,
            destination: Scope::Channel(target),
            before: None,
        },
    );
    registry.apply(&transfer).unwrap();
    assert!(
        registry
            .source_admission()
            .unwrap()
            .validate(&original)
            .is_err()
    );
}

#[test]
fn cold_conversion_never_reuses_a_captured_generation_watermark() {
    let (mut registry, directory, channel, _) = setup();
    let mut pane = pane();
    pane.kind = CardKind::Terminal(source());
    seed(&mut registry, channel, vec![pane]);
    let mut old = capture(&registry, channel);
    // Model metadata can outrun a scope snapshot; an old high revision alone
    // must not authorize a newly initialized generation after conversion.
    old.view_revision = u64::MAX;
    drop(registry);
    let path = directory.path().join("model.sqlite3");
    crate::host::model::schema::downgrade(&path, 25).unwrap();
    let mut registry = Registry::at(&path).unwrap();
    assert!(registry.source_admission().unwrap().validate(&old).is_err());
    let fresh = capture(&registry, channel);
    registry
        .source_admission()
        .unwrap()
        .validate(&fresh)
        .unwrap();
}

#[test]
fn publication_cannot_overwrite_a_source_changed_while_the_worker_started() {
    let (mut registry, _, channel, _) = setup();
    let a = source();
    let mut pane = pane();
    pane.kind = CardKind::Terminal(a.clone());
    seed(&mut registry, channel, vec![pane.clone()]);
    let original = registry.terminal_publication_source(a.id).unwrap();
    let mut replacement = pane.clone();
    if let CardKind::Terminal(s) = &mut replacement.kind {
        s.launch.arguments.push("--other".into());
    }
    let update = edit(
        &mut registry,
        channel,
        Change::Update {
            before: pane,
            pane: replacement,
        },
    );
    registry.apply(&update).unwrap();
    let before = registry.model().unwrap();
    assert!(
        registry
            .source_admission()
            .unwrap()
            .publish(&a, &worker(), None, original)
            .is_err()
    );
    assert_eq!(registry.model().unwrap(), before);
    // An unplaced start cannot claim an independently seeded source either.
    assert!(
        registry
            .source_admission()
            .unwrap()
            .publish(&a, &worker(), None, None)
            .is_err()
    );
    assert_eq!(registry.model().unwrap(), before);
}

#[test]
fn a_rebased_removal_cannot_borrow_the_replacements_absence_stamp() {
    let (mut registry, _, channel, _) = setup();
    let a = source();
    let mut pane = pane();
    pane.kind = CardKind::Terminal(a.clone());
    seed(&mut registry, channel, vec![pane]);
    let old = capture(&registry, channel);
    let b = worker();
    publish(&mut registry, &a, &b);
    let operation = Uuid::new_v4();
    let TerminalRemovalBasis::Worker { owner, instance } = b else {
        unreachable!()
    };
    let b = TerminalRemovalBasis::Absent {
        owner,
        latest_worker: Some(instance),
        history_epoch: 0,
    };
    let removal = ModelEdit::ChangeView {
        scope: old.scope.clone(),
        expected_revision: registry.view_revision(&old.scope).unwrap(),
        operation,
        change: Change::RemoveSource {
            registry: old.registry,
            repository: old.repository.clone(),
            before: Pane::clone(&old.before),
            terminal: Some(b),
            capture: Some(old),
        },
    };
    let before = registry.model().unwrap();
    assert!(registry.apply(&removal).is_err());
    assert_eq!(registry.model().unwrap(), before);
    assert!(!registry.view_operation_seen(operation).unwrap());
}

#[test]
fn publication_admits_daemon_transcript_and_resume_hint_and_preserves_birth_on_metadata_update() {
    let (mut registry, _, channel, _) = setup();
    let base = source();
    let mut pane = pane();
    pane.kind = CardKind::Terminal(base.clone());
    seed(&mut registry, channel, vec![pane.clone()]);

    // Unplaced publication (original == None) carrying a daemon-filled
    // transcript_path and a non-launch resume_hint succeeds for the same
    // terminal identity and writes both into the shared view.
    let mut published = base.clone();
    published.transcript_path = Some("/tmp/daemon-transcript.log".into());
    published.resume_hint = Some("codex resume discovered-1".into());
    let live_worker = worker();
    let (_, edges) = registry
        .source_admission()
        .unwrap()
        .publish(&published, &live_worker, None, None)
        .unwrap();
    assert_eq!(edges.len(), 1);
    let model = registry.model().unwrap();
    let CardKind::Terminal(saved) = &model.views[0].panes[0].kind else {
        unreachable!()
    };
    assert_eq!(saved.transcript_path, published.transcript_path);
    assert_eq!(saved.resume_hint, published.resume_hint);

    // Capturing the close generation before a metadata update stays valid
    // after publish_terminal_metadata updates resume_hint and transcript_path.
    let close_capture = capture(&registry, channel);
    let mut reported = published.clone();
    reported.resume_hint = Some("codex resume discovered-2".into());
    reported.transcript_path = Some("/tmp/daemon-transcript-2.log".into());
    let updated = registry
        .source_admission()
        .unwrap()
        .publish_terminal_metadata(&reported, &live_worker)
        .unwrap();
    assert!(updated.is_some());
    registry
        .source_admission()
        .unwrap()
        .validate(&close_capture)
        .unwrap();
    let model = registry.model().unwrap();
    let CardKind::Terminal(saved) = &model.views[0].panes[0].kind else {
        unreachable!()
    };
    assert_eq!(
        saved.resume_hint.as_deref(),
        Some("codex resume discovered-2")
    );
    assert_eq!(
        saved.transcript_path.as_deref(),
        Some(std::path::Path::new("/tmp/daemon-transcript-2.log"))
    );

    // A stale/different worker cannot update metadata.
    let mut stale_report = reported.clone();
    stale_report.resume_hint = Some("codex resume stale".into());
    assert!(
        registry
            .source_admission()
            .unwrap()
            .publish_terminal_metadata(&stale_report, &worker())
            .unwrap()
            .is_none()
    );
    let model = registry.model().unwrap();
    let CardKind::Terminal(saved) = &model.views[0].panes[0].kind else {
        unreachable!()
    };
    assert_eq!(
        saved.resume_hint.as_deref(),
        Some("codex resume discovered-2")
    );

    // Identity changes (e.g. predecessor) are still refused on unplaced and
    // pending publication.
    let mut different_identity = base.clone();
    different_identity.predecessor = Some(crate::model::TerminalId::new());
    assert!(
        registry
            .source_admission()
            .unwrap()
            .publish(&different_identity, &worker(), None, None)
            .is_err()
    );

    let mut pending_pane = super::pane();
    pending_pane.pending_terminal_start = true;
    let pending_source = source();
    pending_pane.kind = CardKind::Terminal(pending_source.clone());
    let insert = edit(
        &mut registry,
        channel,
        Change::Insert {
            pane: pending_pane.clone(),
            before: None,
        },
    );
    registry.apply(&insert).unwrap();
    let mut wrong_predecessor = pending_source;
    wrong_predecessor.predecessor = Some(crate::model::TerminalId::new());
    assert!(
        registry
            .source_admission()
            .unwrap()
            .publish(&wrong_predecessor, &worker(), Some(pending_pane.id), None)
            .is_err()
    );
}

#[test]
fn publish_terminal_metadata_fences_unbound_panes_and_preserves_ended_source_retention() {
    let (mut registry, _, channel, _) = setup();
    let live_worker = worker();
    let TerminalRemovalBasis::Worker { owner, .. } = &live_worker else {
        unreachable!()
    };

    // 1. Unbound pane with mismatched incarnation is skipped.
    let mut foreign = source();
    foreign.continuity = TerminalContinuity::Live {
        host_session_id: "other-host".into(),
        boot_id: owner.boot_id.clone(),
        host_incarnation: owner.host_incarnation.clone(),
    };
    let mut foreign_pane = pane();
    foreign_pane.kind = CardKind::Terminal(foreign.clone());

    // 2. Unbound Exited pane is skipped.
    let mut ended_unbound = source();
    ended_unbound.continuity = TerminalContinuity::Exited {
        last_exit: crate::model::TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        },
    };
    let mut ended_pane = pane();
    ended_pane.kind = CardKind::Terminal(ended_unbound.clone());

    // 3. Unbound pending_terminal_start pane is skipped even with matching proof.
    let mut pending_session = source();
    pending_session.continuity = TerminalContinuity::Live {
        host_session_id: owner.host_session_id.clone(),
        boot_id: owner.boot_id.clone(),
        host_incarnation: owner.host_incarnation.clone(),
    };
    let mut pending_pane = pane();
    pending_pane.pending_terminal_start = true;
    pending_pane.kind = CardKind::Terminal(pending_session.clone());

    // 4. Unbound pane with matching live_proof succeeds and binds worker.
    let mut matching = source();
    matching.continuity = TerminalContinuity::Live {
        host_session_id: owner.host_session_id.clone(),
        boot_id: owner.boot_id.clone(),
        host_incarnation: owner.host_incarnation.clone(),
    };
    let mut matching_pane = pane();
    matching_pane.kind = CardKind::Terminal(matching.clone());

    seed(
        &mut registry,
        channel,
        vec![
            foreign_pane,
            ended_pane,
            pending_pane,
            matching_pane.clone(),
        ],
    );

    for rejected in [&foreign, &ended_unbound, &pending_session] {
        let mut reported = rejected.clone();
        reported.resume_hint = Some("codex resume rejected".into());
        assert!(
            registry
                .source_admission()
                .unwrap()
                .publish_terminal_metadata(&reported, &live_worker)
                .unwrap()
                .is_none()
        );
    }

    let mut reported = matching.clone();
    reported.resume_hint = Some("codex resume bound-1".into());
    reported.transcript_path = Some("/tmp/bound.log".into());
    assert!(
        registry
            .source_admission()
            .unwrap()
            .publish_terminal_metadata(&reported, &live_worker)
            .unwrap()
            .is_some()
    );

    // 3-way merged Live -> Exited against pre-hint `matching_pane` preserves
    // `shared_view_terminal_sources` for managed-agent retirement.
    let mut ended = matching_pane.clone();
    if let CardKind::Terminal(session) = &mut ended.kind {
        session.continuity = TerminalContinuity::Exited {
            last_exit: crate::model::TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 77,
            },
        };
    }
    let exit_edit = edit(
        &mut registry,
        channel,
        Change::UpdateTerminalSource {
            before: matching_pane.clone(),
            pane: ended,
            worker: live_worker.clone(),
        },
    );
    registry.apply(&exit_edit).unwrap();

    let agent = crate::agent_execution::Agent {
        name: None,
        id: crate::model::AgentId::from_uuid(matching_pane.id.as_uuid()),
        origin: crate::agent_execution::Origin::User,
        spec: crate::agent_execution::Spec {
            provider: crate::agent::Provider::Codex,
            account: None,
            target: crate::agent_execution::Target {
                repository: std::path::PathBuf::from("/repo"),
                directory: std::path::PathBuf::from("/repo"),
                placement: Some(crate::agent_execution::Placement::Channel(channel)),
            },
            surface: crate::agent_execution::Surface::Terminal,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        },
        placement: crate::agent_execution::Placement::Channel(channel),
        session: Some(crate::agent_execution::HostedSession::Terminal(
            reported.clone(),
        )),
        console: None,
        created_ms: 1,
        closed: false,
    };
    // Preflight retirement succeeds after 3-way merged Live -> Exited.
    crate::host::model::views::preflight_retire_agent(&registry.db, &agent).unwrap();

    // A later metadata update on the already-Exited bound pane keeps the
    // retained ended-source proof synchronized so retirement actually retires it.
    reported.resume_hint = Some("codex resume bound-2".into());
    assert!(
        registry
            .source_admission()
            .unwrap()
            .publish_terminal_metadata(&reported, &live_worker)
            .unwrap()
            .is_some()
    );
    assert!(crate::host::model::views::retire_agent(&registry.db, &agent).unwrap());
    assert!(
        !registry.model().unwrap().views[0]
            .panes
            .iter()
            .any(|pane| pane.id == matching_pane.id)
    );
}
