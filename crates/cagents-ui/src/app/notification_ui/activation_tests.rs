//! Desktop activations of retained notices. Tasks that could contact a daemon
//! are left unpolled; a typed read completion stands in for the daemon's.
use super::*;

fn automation(index: u128) -> uuid::Uuid {
    uuid::Uuid::from_u128(index + 1001)
}

fn notice(index: u128) -> crate::notifications::Notice {
    crate::notifications::Notice {
        id: uuid::Uuid::from_u128(index + 1),
        delivered: false,
        acknowledged: false,
        window: None,
        event: crate::notifications::Event {
            target: Target::Automation {
                id: automation(index),
                sequence: 42,
            },
            source_session: None,
            provider: None,
            directory: None,
            destination: None,
            content: None,
            evidence: crate::notifications::Evidence {
                key: format!("automation:{}:lifecycle:42", automation(index)),
                kind: crate::notifications::Kind::AutomationPaused,
            },
        },
    }
}

fn proof(name: &str) -> HostSessionProof {
    HostSessionProof {
        host_session_id: crate::model::HostSessionId::new(name),
        boot_id: crate::model::BootId::new(name),
        host_incarnation: crate::model::HostIncarnation::new(name),
    }
}

/// The automation being opened arrives.
pub(super) fn show_automation(app: &mut Cagents, id: uuid::Uuid) {
    let shown = crate::automation_ui::test_support::shown(&app.automation_ui, id);
    drop(app.update_automation_ui(shown));
}

fn no_ack(app: &Cagents, id: uuid::Uuid) {
    assert!(!app.notification_ui.acknowledged.contains(&id));
    assert!(
        !app.notification_ui
            .pending
            .lock()
            .unwrap()
            .acknowledged
            .contains(&id)
    );
    assert!(
        !app.notification_ui
            .snapshot
            .notices
            .iter()
            .find(|n| n.id == id)
            .unwrap()
            .acknowledged
    );
}

fn page(id: uuid::Uuid, sequence: u64) -> crate::automations::LifecyclePage {
    crate::automations::LifecyclePage {
        events: vec![crate::automations::LifecycleEvent {
            automation: id,
            sequence,
            revision: 3,
            occurred_ms: 600,
            cause: crate::automations::LifecycleCause::ProjectClosed,
            actor: crate::automations::LifecycleActor::System,
            enabled: false,
            blocked: false,
            firing: None,
            by_agent: None,
        }],
        next: None,
        earlier_events_unavailable: false,
    }
}

/// A desktop click on a lifecycle notice reads its exact receipt before
/// mounting Automations, opens no conversation, and leaves the notice unread
/// until the automation it opens is read, whether or not that receipt is kept.
#[test]
fn automation_activation_opens_it_without_acknowledging_yet() {
    for available in [true, false] {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.workspace_model.identity = uuid::Uuid::new_v4();
        drop(app.update_notifications(Action::HostBound(proof("automation-activation"))));
        drop(app.update_notifications(Action::Snapshot(Snapshot {
            notices: vec![notice(0)],
            diagnostic: None,
        })));
        let original = app.durable.cards.clone();
        drop(
            app.update_notifications(Action::Activated(Target::Automation {
                id: automation(0),
                sequence: 42,
            })),
        );
        assert_eq!(
            app.durable.cards, original,
            "read must precede mounting a utility"
        );
        let activation = app.notification_ui.lifecycle_activation.as_ref().unwrap();
        assert_eq!((activation.id, activation.sequence), (automation(0), 42));
        let generation = activation.generation;
        no_ack(&app, notice(0).id);
        drop(app.update_notifications(Action::LifecycleResolved {
            generation,
            result: if available {
                Ok(page(automation(0), 42))
            } else {
                Err(LifecycleReadError::Unavailable)
            },
        }));
        assert!(
            app.durable
                .cards
                .iter()
                .any(|card| card.kind == CardKind::Automations)
        );
        assert!(
            app.durable
                .cards
                .iter()
                .all(|card| !matches!(card.kind, CardKind::Terminal(_) | CardKind::Chat(_)))
        );
        assert!(app.notification_ui.lifecycle_read.is_none());
        no_ack(&app, notice(0).id);
    }
}

/// Marking a pane read keeps its notice out of the sidebar's unread news
/// even when the broker's unchanged snapshot arrives before its
/// acknowledgement, and acknowledges nothing else.
#[test]
fn locally_read_session_stays_read_after_stale_snapshot_without_acknowledging_automation() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    app.workspace_model.identity = uuid::Uuid::new_v4();
    let card = app.workspace.focused().unwrap();
    let session = card_session(&app.durable.cards[0]).unwrap();
    let local = crate::notifications::Notice {
        id: uuid::Uuid::new_v4(),
        event: crate::notifications::Event::session(
            session,
            crate::agent::Provider::Claude,
            "/tmp".into(),
            crate::notifications::Evidence {
                key: "read-before-broker-ack".into(),
                kind: crate::notifications::Kind::Succeeded,
            },
        ),
        delivered: true,
        acknowledged: false,
        window: None,
    };
    let automation = notice(0);
    let stale = Snapshot {
        notices: vec![local.clone(), automation.clone()],
        diagnostic: None,
    };
    drop(app.update(Message::NotificationUi(Action::HostBound(proof(
        "attention-local-ack",
    )))));
    drop(app.update(Message::NotificationUi(Action::Snapshot(stale.clone()))));
    let AttentionUpdates { unread, .. } =
        app.notification_attention_updates(&app.notification_ui.snapshot);
    assert!(unread.contains(&card), "the notice is the pane's news");

    drop(app.mark_cards_read(vec![card]));
    assert!(app.notification_ui.acknowledged_for_test(local.id));
    no_ack(&app, automation.id);

    drop(app.update(Message::NotificationUi(Action::Snapshot(stale))));
    assert!(app.notification_ui.acknowledged_for_test(local.id));
    let AttentionUpdates { unread, .. } =
        app.notification_attention_updates(&app.notification_ui.snapshot);
    assert!(
        !unread.contains(&card),
        "a stale snapshot never revives read news"
    );
    no_ack(&app, automation.id);
    assert_eq!(
        app.notification_ui.pending.lock().unwrap().acknowledged,
        BTreeSet::from([local.id]),
    );
}

/// Automations counts unread automation notices, which no channel row can
/// show, once each, and stops counting one the daemon acknowledges.
#[test]
fn automations_counts_unread_automation_notices() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    drop(app.update_notifications(Action::HostBound(proof("automation-count"))));
    let snapshot = |app: &mut Cagents, notices| {
        drop(app.update_notifications(Action::Snapshot(Snapshot {
            notices,
            diagnostic: None,
        })));
    };
    snapshot(&mut app, vec![notice(0), notice(0), notice(1)]);
    assert_eq!(app.sidebar_state.automation_attention(), 2);
    let mut resolved = notice(1);
    resolved.acknowledged = true;
    snapshot(&mut app, vec![notice(0), resolved]);
    assert_eq!(app.sidebar_state.automation_attention(), 1);
    snapshot(&mut app, Vec::new());
    assert_eq!(app.sidebar_state.automation_attention(), 0);
}

/// A failed run no pane shows counts on Automations until it is read. One a
/// pane shows is marked there, and one that worked needs no look.
#[test]
fn automations_counts_failed_runs_that_no_pane_shows() {
    use crate::notifications::{Evidence, Kind};
    let mut app = super::super::tests::context_inspector_test_app(true);
    let shown = card_session(&app.durable.cards[0]).unwrap();
    drop(app.update_notifications(Action::HostBound(proof("failed-runs"))));
    let run = |id: u128, kind, source_session| {
        let run = RunId::from_uuid(uuid::Uuid::from_u128(id));
        let mut notice = notice(id);
        notice.event.target = Target::AgentRun(run);
        notice.event.source_session = source_session;
        notice.event.evidence = Evidence {
            key: run.to_string(),
            kind,
        };
        notice
    };
    let failed = run(10, Kind::Failed, None);
    let snapshot = Snapshot {
        notices: vec![
            notice(0),
            failed.clone(),
            run(11, Kind::Interrupted, Some(TerminalId::new())),
            run(12, Kind::Succeeded, None),
            run(13, Kind::Cancelled, None),
            run(14, Kind::Failed, Some(shown)),
        ],
        diagnostic: None,
    };
    drop(app.update_notifications(Action::Snapshot(snapshot.clone())));
    assert_eq!(app.sidebar_state.automation_attention(), 3);

    // Read here, it stays read while the daemon's snapshot catches up.
    app.notification_ui.acknowledge(failed.id);
    drop(app.update_notifications(Action::Snapshot(snapshot)));
    assert_eq!(app.sidebar_state.automation_attention(), 2);

    // Seen among its automation's runs, one is read as well. A pane's own
    // news stays with the pane.
    let listed = [11, 14].map(|id| RunId::from_uuid(uuid::Uuid::from_u128(id)));
    app.acknowledge_listed_failures(&listed);
    assert_eq!(app.sidebar_state.automation_attention(), 1);
    no_ack(&app, notice(14).id);
}

/// Opening a paused automation in the Automations list is the user seeing
/// its pause: every notice of it stops counting once it is shown, and stays
/// acknowledged while the daemon's snapshot catches up. Others still count.
#[test]
fn opening_a_paused_automation_acknowledges_its_pauses() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    drop(app.update_notifications(Action::HostBound(proof("automation-opened"))));
    let mut again = notice(0);
    again.id = uuid::Uuid::from_u128(100);
    again.event.target = Target::Automation {
        id: automation(0),
        sequence: 43,
    };
    let notices = vec![notice(0), again.clone(), notice(1)];
    let snapshot = |app: &mut Cagents, notices: Vec<crate::notifications::Notice>| {
        drop(app.update_notifications(Action::Snapshot(Snapshot {
            notices,
            diagnostic: None,
        })));
    };
    snapshot(&mut app, notices.clone());
    assert_eq!(app.sidebar_state.automation_attention(), 2);

    drop(app.update_automation_ui(crate::automation_ui::Action::Select(automation(0))));
    // It may yet fail to open.
    assert_eq!(app.sidebar_state.automation_attention(), 2);
    show_automation(&mut app, automation(0));
    for id in [notice(0).id, again.id] {
        assert!(app.notification_ui.acknowledged_for_test(id));
    }
    no_ack(&app, notice(1).id);
    assert_eq!(app.sidebar_state.automation_attention(), 1);
    assert_eq!(
        app.notification_ui.pending.lock().unwrap().acknowledged,
        BTreeSet::from([notice(0).id, again.id]),
    );
    // The daemon's next snapshot may still predate the acknowledgement.
    snapshot(&mut app, notices);
    assert_eq!(app.sidebar_state.automation_attention(), 1);

    // Opening one with nothing unseen acknowledges nothing else.
    drop(app.update_automation_ui(crate::automation_ui::Action::Select(automation(2))));
    show_automation(&mut app, automation(2));
    no_ack(&app, notice(1).id);
}

#[test]
fn merged_worktree_daemon_notice_mirrors_acknowledges_retires_and_activates() {
    use crate::notifications::{MergedWorktree, MergedWorktreeReason};
    let mut app = super::super::tests::context_inspector_test_app(false);
    let repo = PathBuf::from("/repo");
    let wt_path = repo.join(".worktrees/fix");
    let worktree_id = crate::repository::stable_worktree_id(&wt_path);

    let daemon_id = uuid::Uuid::new_v4();
    let target = MergedWorktree {
        repository: repo.clone(),
        worktree: wt_path.clone(),
        pull_request_repository: "acme/repo".into(),
        number: 42,
        branch: "fix".into(),
        reason: MergedWorktreeReason::UncommittedAndIgnored,
    };
    let merged_notice = crate::notifications::Notice {
        id: daemon_id,
        event: crate::notifications::Event::merged_worktree(
            target.clone(),
            "fp-1".into(),
            Some(crate::notifications::Content {
                conversation: "fix".into(),
                preview:
                    "Uncommitted changes and ignored files (.env) would be discarded if deleted"
                        .into(),
                request: None,
            }),
        ),
        delivered: true,
        acknowledged: false,
        window: None,
    };

    // Unread daemon notice mirrors into the in-app Notices tray.
    drop(app.update_notifications(Action::Snapshot(Snapshot {
        notices: vec![merged_notice.clone()],
        diagnostic: None,
    })));
    let entry = app
        .notices
        .recent()
        .find(|e| e.notice.key == Some(NoticeKey::MergedWorktree(worktree_id)))
        .expect("merged worktree notice mirrored into app notices");
    assert_eq!(entry.notice.daemon_notice_id, Some(daemon_id));
    assert!(entry.notice.message.contains("fix (#42) is merged."));
    assert!(entry.notice.message.contains(".env"));
    let entry_id = entry.id;

    // Dismissing the in-app notice acknowledges it in the daemon too.
    drop(app.update(Message::DismissNotice(entry_id)));
    assert!(app.notification_ui.acknowledged_for_test(daemon_id));
    assert!(!app.notices.has(NoticeKey::MergedWorktree(worktree_id)));

    // Re-receiving the same unread snapshot before daemon ack lands does not revive it.
    drop(app.update_notifications(Action::Snapshot(Snapshot {
        notices: vec![merged_notice],
        diagnostic: None,
    })));
    assert!(!app.notices.has(NoticeKey::MergedWorktree(worktree_id)));

    // A newer daemon notice without previews still explains the category in-app.
    let updated_id = uuid::Uuid::new_v4();
    let updated_notice = crate::notifications::Notice {
        id: updated_id,
        event: crate::notifications::Event::merged_worktree(target.clone(), "fp-2".into(), None),
        delivered: true,
        acknowledged: false,
        window: None,
    };
    drop(app.update_notifications(Action::Snapshot(Snapshot {
        notices: vec![updated_notice],
        diagnostic: None,
    })));
    let entry = app
        .notices
        .recent()
        .find(|e| e.notice.key == Some(NoticeKey::MergedWorktree(worktree_id)))
        .expect("updated notice appears");
    assert!(entry.notice.message.contains(
        "Its worktree has uncommitted changes and ignored files that deleting it would discard."
    ));

    // Cold launch: activation arrives BEFORE sidebar projects load — must NOT prematurely
    // acknowledge, and must complete once the project/worktree arrives.
    app.chrome_ui.projects_collapsed = true;
    drop(app.update_notifications(Action::Activated(Target::MergedWorktree(target.clone()))));
    assert!(
        !app.notification_ui.acknowledged_for_test(updated_id),
        "cold-launch activation must not acknowledge before the worktree loads"
    );

    let project = crate::sidebar::SidebarProject::new(
        crate::model::ProjectId::new(),
        crate::repository::RepositoryId::new(),
        "repo".into(),
        repo.clone(),
        vec![crate::sidebar::SidebarWorktree::from_durable(
            worktree_id,
            wt_path.clone(),
            Some("fix".into()),
        )],
        Vec::new(),
    );
    app.sidebar_model.projects.push(project);
    drop(app.retry_notification_activation());
    assert!(app.notification_ui.acknowledged_for_test(updated_id));
    assert!(!app.chrome_ui.projects_collapsed);
    assert_eq!(app.active_workspace.as_deref(), Some(wt_path.as_path()));

    // Expiry for a closed project warns without crashing.
    let missing_target = MergedWorktree {
        worktree: PathBuf::from("/closed/.worktrees/gone"),
        ..target
    };
    drop(
        app.update_notifications(Action::Activated(Target::MergedWorktree(
            missing_target.clone(),
        ))),
    );
    let generation = app.notification_ui.activation_generation;
    drop(
        app.update_notifications(Action::MergedWorktreeActivationExpired {
            worktree: missing_target.worktree,
            generation,
        }),
    );
    assert!(
        app.status
            .as_ref()
            .is_some_and(|notice| notice.message.contains("no longer open in Projects"))
    );

    // Retiring the notice on the daemon withdraws it from the in-app tray.
    drop(app.update_notifications(Action::Snapshot(Snapshot::default())));
    assert!(!app.notices.has(NoticeKey::MergedWorktree(worktree_id)));
}
