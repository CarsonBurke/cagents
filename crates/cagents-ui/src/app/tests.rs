mod automation_work_authority;
pub(super) mod window_close;

pub(super) const DAEMON_OUTAGE_ERROR: &str = "the daemon closed the connection before responding";

pub(super) const DAEMON_OUTAGE: crate::daemon_health::State =
    crate::daemon_health::State::Unreachable {
        since: std::time::SystemTime::UNIX_EPOCH,
    };

#[test]
fn workspace_failure_notices_explain_when_to_retry_transport_errors() {
    use workspace_model_sync::ModelUpdate;

    let mut app = context_inspector_test_app(false);
    app.workspace_model.identity = uuid::Uuid::new_v4();
    let (publisher, requests) = workspace_model_sync::test_model_channel();
    app.workspace_model_tx = publisher;
    for (error, expected) in [
        (
            DAEMON_OUTAGE_ERROR,
            "Try again once cagents reconnects.\nthe daemon closed the connection before responding",
        ),
        ("The project was renamed.", "The project was renamed."),
    ] {
        let repository = PathBuf::from("/repo/.git");
        assert!(app.publish_picked_project(
            repository.clone(),
            "repo".into(),
            crate::model::ProjectKind::Git,
            Some(crate::workspace_model::ProjectCloseObservation {
                registry: app.workspace_model.identity,
                through: 0,
            }),
            None,
        ));
        let reopen = requests.try_recv_request().unwrap().reopen.unwrap();
        for (update, heading) in [
            (
                ModelUpdate::NavigationFailed(error.into()),
                "Could not reorder the sidebar",
            ),
            (
                ModelUpdate::ReopenFailed {
                    reopen,
                    registry: Some(app.workspace_model.identity),
                    repository,
                    error: error.into(),
                },
                "Could not reopen project",
            ),
        ] {
            drop(app.apply_workspace_model_update(update));
            let notice = app.status.take().unwrap();
            app.report_notice_under(notice, &DAEMON_OUTAGE);
            let notice = &app.notices.recent().next().unwrap().notice;
            assert_eq!(notice.message, heading);
            assert_eq!(notice.details.as_deref(), Some(expected));
        }
        assert!(app.project_ui.reopening.is_empty());
    }
}

#[test]
fn terminal_scrollback_settings_draft_reaches_runtime_as_bytes() {
    let mut app = context_inspector_test_app(false);
    assert_eq!(app.settings.terminal_scrollback_mib, 16);
    for mib in [0, 16, 32, settings::MAX_TERMINAL_SCROLLBACK_MIB] {
        let SettingsDecision::Persist(next) = settings_update(
            &app.settings,
            SettingsField::TerminalScrollbackMib,
            &mib.to_string(),
        ) else {
            panic!("valid MiB setting must persist")
        };
        let draft = SettingsDraft::from_settings(&next);
        assert_eq!(draft.terminal_scrollback_mib(), mib.to_string());
        app.settings = next;
        let config = app.terminal_config(false);
        assert!(!config.initially_visible);
        assert_eq!(config.max_scrollback_bytes, mib * 1024 * 1024);
        assert_eq!(
            crate::terminal::TerminalSpawnOptions::from(config).max_scrollback_bytes,
            mib * 1024 * 1024
        );
    }
    for invalid in ["-1", "1025", "18446744073709551615"] {
        assert!(matches!(
            settings_update(&app.settings, SettingsField::TerminalScrollbackMib, invalid),
            SettingsDecision::Invalid(_)
        ));
    }
}

#[test]
fn completed_push_observation_warning_preserves_known_completion() {
    let report = super::push_report(Ok(crate::repository::PushOutcome::OutcomeUnknown {
        failure: crate::repository::MutationFailure::Reconciliation {
            reason: "The source branch changed during the push".into(),
        },
    }))
    .unwrap();
    let headline = report.headline_for(None);
    assert!(headline.starts_with("Push completed,"), "{headline}");
    assert!(
        headline.contains("published commit couldn't be confirmed"),
        "{headline}"
    );
    assert!(
        headline.contains("Checking what Git holds now."),
        "{headline}"
    );
    assert!(
        !headline.contains("may or may not have reached"),
        "{headline}"
    );
    assert!(
        !headline.to_ascii_lowercase().contains("refresh"),
        "{headline}"
    );
    assert_eq!(report.cause, "The source branch changed during the push");
}

use super::*;
use crate::app::lsp_ui::LspRequestKind;
use crate::lsp::LspError;
use crate::model::WorktreeId;
use cosmic::iced::futures::StreamExt;

#[test]
fn empty_workspace_new_terminal_uses_the_presented_starting_directory() {
    let mut app = context_inspector_test_app(false);
    assert!(app.terminal_directory().is_none());
    let _ = app.update(Message::NewTerminal);
    let card = app.card_state(app.workspace.focused().unwrap()).unwrap();
    let CardKind::Terminal(terminal) = &card.kind else {
        panic!("New terminal must create a terminal without a project");
    };
    assert_eq!(terminal.launch.working_directory, *STARTING_DIRECTORY);
    assert!(app.sidebar_model.projects.is_empty());
}

#[test]
fn update_prepare_vetoes_dirty_editor_without_closing_or_freezing() {
    let (mut app, card) = dirty_repository_app();
    let (response, receiver) = std::sync::mpsc::sync_channel(1);
    let _ = app.update(Message::UiUpdate(instance::UiUpdateRequest {
        action: instance::UiUpdateAction::Prepare,
        response,
    }));
    assert!(receiver.try_recv().unwrap().starts_with("error:"));
    assert!(!app.window_exit.update_prepared);
    assert!(app.cards.contains_key(&card));
    assert!(app.dialogs.dirty_repository_close.is_none());
}

#[test]
fn cancelled_update_unfreezes_the_existing_window() {
    let mut app = context_inspector_test_app(true);
    app.window_exit.update_prepared = true;
    let (response, receiver) = std::sync::mpsc::sync_channel(1);
    let _ = app.update(Message::UiUpdate(instance::UiUpdateRequest {
        action: instance::UiUpdateAction::Cancel,
        response,
    }));
    assert_eq!(receiver.try_recv().unwrap(), "ok");
    assert!(!app.window_exit.update_prepared);
    assert!(app.workspace.focused().is_some());
}

/// A window let go by an update that another window refused has nothing left
/// to say about it.
#[test]
fn a_window_an_update_lets_go_keeps_no_notice_of_it() {
    let mut app = context_inspector_test_app(false);
    for (action, stands) in [
        (instance::UiUpdateAction::Prepare, true),
        (instance::UiUpdateAction::Cancel, false),
    ] {
        let (response, _answer) = std::sync::mpsc::sync_channel(1);
        drop(app.update(Message::UiUpdate(instance::UiUpdateRequest {
            action,
            response,
        })));
        assert_eq!(app.notice_stands(NoticeKey::UpdatePreparation), stands);
    }
    assert!(
        !app.notices
            .recent()
            .any(|entry| entry.notice.message.contains("pdate"))
    );
}

#[test]
fn update_freeze_drains_diff_basis_resolution_without_accepting_new_choices() {
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let (mut runtime, identity) = RepositoryRuntime::open_fixture(card, "notes.txt", "");
    let choice = repository_widget::CommittedChoice::LastCommit;
    drop(runtime.update(RepositoryAction::SelectCommittedBasis { card, choice }));
    app.cards
        .insert(card, CardRuntime::Repository(Box::new(runtime)));
    app.window_exit.update_prepared = true;
    let basis = DiffBasis::CommitToParent {
        oid: crate::repository::Oid::parse_object("ab".repeat(20)).unwrap(),
        parent: None,
    };
    let task = app.update(Message::Repository(RepositoryAction::DiffBasisResolved {
        identity,
        choice,
        result: Ok(repository_widget::ResolvedBasis::Ready(basis)),
    }));
    current_thread_runtime().block_on(async {
        if let Some(mut stream) = iced::runtime::task::into_stream(task) {
            while let Some(action) = stream.next().await {
                if let iced::runtime::Action::Output(cosmic::Action::App(message)) = action {
                    drop(app.update(message));
                }
            }
        }
    });
    let context = repository_runtime(&app, card).inspector_context();
    assert_eq!(context.diff_basis, Some("Commit"));
    drop(
        app.update(Message::Repository(RepositoryAction::ApplyDiffBasis {
            card,
            basis: DiffBasis::IndexToWorktree,
        })),
    );
    let runtime = repository_runtime(&app, card);
    assert_eq!(runtime.inspector_context().diff_basis, Some("Commit"));
}

#[test]
fn archived_worktree_pr_requires_exact_branch_and_head() {
    let head = GitHubRepoKey::new("github.com", None, "acme", "repo").unwrap();
    let record = WorktreeRecord {
        id: WorktreeId::new(),
        path: PathBuf::from("/repo/worktrees/old"),
        created_at_unix_ms: None,
        head_oid: Some("abc".into()),
        branch: Some("refs/heads/old-feature".into()),
        detached: false,
        bare: false,
        lock: Default::default(),
        prunable_reason: None,
    };
    let pr: crate::github::PullRequest = serde_json::from_value(serde_json::json!({
        "number": 7, "title": "Old feature", "state": "MERGED",
        "headRepository":{"name":"repo"},"headRepositoryOwner":{"login":"acme"},
        "headRefName": "old-feature", "headRefOid": "abc", "baseRefName": "main",
        "updatedAt": "2026-01-01T00:00:00Z", "url": "https://github.com/acme/repo/pull/7"
    }))
    .unwrap();
    assert_eq!(
        matching_attached_pr(&record, &head, std::slice::from_ref(&pr)).map(|pr| pr.number),
        Some(7)
    );
    let mut duplicate = pr.clone();
    duplicate.number = 8;
    assert!(matching_attached_pr(&record, &head, &[pr.clone(), duplicate]).is_none());
    for (case, record) in [
        (
            "another head",
            WorktreeRecord {
                head_oid: Some("def".into()),
                ..record.clone()
            },
        ),
        (
            "another branch",
            WorktreeRecord {
                branch: Some("refs/heads/other".into()),
                ..record.clone()
            },
        ),
        (
            "detached",
            WorktreeRecord {
                detached: true,
                ..record
            },
        ),
    ] {
        assert!(
            matching_attached_pr(&record, &head, std::slice::from_ref(&pr)).is_none(),
            "{case}"
        );
    }
}

#[test]
fn attached_pr_overrides_reused_branch_without_hiding_unpushed_open_work() {
    let project_id = ProjectId::new();
    let record = WorktreeRecord {
        id: WorktreeId::new(),
        path: "/repo/feature".into(),
        created_at_unix_ms: None,
        head_oid: Some("old".into()),
        branch: Some("refs/heads/feature".into()),
        detached: false,
        bare: false,
        lock: Default::default(),
        prunable_reason: None,
    };
    let open: crate::github::PullRequest = serde_json::from_value(serde_json::json!({
        "number": 9, "title": "New", "state": "OPEN", "headRefName": "feature", "headRefOid": "new",
        "headRepository":{"name":"repo"},"headRepositoryOwner":{"login":"acme"},
        "baseRefName": "main", "updatedAt": "2026-09-01", "url": "https://github.com/acme/repo/pull/9"
    })).unwrap();
    let merged: crate::github::PullRequest = serde_json::from_value(serde_json::json!({
        "number": 7, "title": "Old", "state": "MERGED", "headRefName": "feature", "headRefOid": "old",
        "headRepository":{"name":"repo"},"headRepositoryOwner":{"login":"acme"},
        "baseRefName": "main", "updatedAt": "2026-01-01", "url": "https://github.com/acme/repo/pull/7"
    })).unwrap();
    let make_project = |record: &WorktreeRecord| {
        let mut row = SidebarWorktree::from_repository(record, None);
        row.head_repository = open.head_repository_key();
        let mut project = SidebarProject::new(
            project_id,
            RepositoryId::new(),
            "repo".into(),
            "/repo".into(),
            vec![row],
            vec![SidebarPullRequest::from_github(project_id, &open)],
        );
        project.github_ready = true;
        project
    };
    let mut project = make_project(&record);
    apply_attached_worktree_prs(
        &mut project,
        &[(record.clone(), None)],
        &[ArchivedWorktreePr {
            pull_request: merged,
            worktree: record.id,
            validated_head: record.head_oid.clone().unwrap(),
            read: None,
        }],
    );
    assert_eq!(
        project.worktrees[0].pull_request_state,
        Some(sidebar::WorktreePullRequestState::Merged)
    );
    let unpushed = WorktreeRecord {
        head_oid: Some("local-only".into()),
        ..record
    };
    let mut project = make_project(&unpushed);
    apply_attached_worktree_prs(&mut project, &[(unpushed, None)], &[]);
    assert_eq!(
        project.worktrees[0].pull_request_state,
        Some(sidebar::WorktreePullRequestState::Open)
    );
}

#[test]
fn archived_pr_with_moved_tip_requires_ancestry() {
    let directory = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(directory.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-q"]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.com",
        "commit",
        "--allow-empty",
        "-qm",
        "first",
    ]);
    let pr_head = git(&["rev-parse", "HEAD"]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.com",
        "commit",
        "--allow-empty",
        "-qm",
        "next",
    ]);
    let advanced = git(&["rev-parse", "HEAD"]);
    assert!(pr_head_is_ancestor(directory.path(), &pr_head, &advanced));
    git(&["checkout", "--orphan", "new-history"]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.com",
        "commit",
        "--allow-empty",
        "-qm",
        "unrelated",
    ]);
    let unrelated = git(&["rev-parse", "HEAD"]);
    assert!(!pr_head_is_ancestor(directory.path(), &pr_head, &unrelated));
}

#[test]
fn pull_request_head_prefers_the_context_worktree() {
    let project_id = ProjectId::new();
    let selected = PathBuf::from("/repo/selected");
    let project = SidebarProject::new(
        project_id,
        RepositoryId::new(),
        "repo".into(),
        PathBuf::from("/repo"),
        vec![
            SidebarWorktree::new(
                crate::model::WorktreeId::new(),
                PathBuf::from("/repo/first"),
                Some("first".into()),
                false,
                false,
                None,
                None,
                None,
            ),
            SidebarWorktree::new(
                crate::model::WorktreeId::new(),
                selected.clone(),
                Some("selected".into()),
                false,
                false,
                None,
                None,
                None,
            ),
        ],
        Vec::new(),
    );

    assert_eq!(
        pull_request_head(std::slice::from_ref(&project), project_id, None),
        "",
        "a project-level create must not adopt the first worktree's branch"
    );
    assert_eq!(
        pull_request_head(std::slice::from_ref(&project), project_id, Some(&selected)),
        "selected"
    );
    assert_eq!(
        pull_request_head(&[project], project_id, Some(Path::new("/repo/missing"))),
        ""
    );
}

#[test]
fn a_proven_remote_default_is_the_branch_github_would_merge_into() {
    let base = crate::repository::ValidatedRefName::parse("refs/remotes/te/am/trunk").unwrap();
    assert_eq!(
        proven_pull_request_base(
            &sidebar::BranchChanges::Loading(base),
            &["te".into(), "te/am".into()],
        ),
        "trunk"
    );
    assert_eq!(
        proven_pull_request_base(&sidebar::BranchChanges::Unavailable("no base"), &[]),
        ""
    );
}

#[test]
fn opening_a_pull_request_does_not_guess_main_or_the_first_branch() {
    let mut app = context_inspector_test_app(false);
    let project_id = ProjectId::new();
    let repository = GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap();
    app.repository_load.github_availability.insert(
        project_id,
        GitHubAvailability::Ready {
            repository_key: repository,
            pull_requests: Vec::new(),
            read: None,
        },
    );
    let selected = PathBuf::from("/repo/selected");
    *app.sidebar_model.projects = vec![SidebarProject::new(
        project_id,
        crate::repository::RepositoryId::new(),
        "repo".into(),
        PathBuf::from("/repo"),
        vec![
            SidebarWorktree::new(
                WorktreeId::new(),
                PathBuf::from("/repo/first"),
                Some("first".into()),
                false,
                false,
                None,
                None,
                None,
            ),
            SidebarWorktree::new(
                WorktreeId::new(),
                selected.clone(),
                Some("selected".into()),
                false,
                false,
                None,
                None,
                None,
            ),
        ],
        Vec::new(),
    )];

    let _ = app.update(Message::Sidebar(SidebarAction::CreatePullRequest {
        project_id,
        worktree: None,
    }));
    let dialog = app.dialogs.pull_request.as_ref().unwrap();
    assert_eq!(dialog.head, "");
    assert_eq!(dialog.base, "");
    assert!(dialog.worktree.is_none());

    let _ = app.update(Message::CancelDialog);
    let _ = app.update(Message::Sidebar(SidebarAction::CreatePullRequest {
        project_id,
        worktree: Some(selected.clone()),
    }));
    let dialog = app.dialogs.pull_request.as_ref().unwrap();
    assert_eq!(dialog.head, "selected");
    assert_eq!(dialog.base, "");
    assert_eq!(dialog.worktree.as_deref(), Some(selected.as_path()));
}

fn health_event(
    revision: u64,
    health: SessionSaveHealth,
    last_successful_flush_at_unix_ms: Option<i64>,
) -> SessionSaveHealthEvent {
    SessionSaveHealthEvent {
        revision,
        health,
        last_successful_flush_at_unix_ms,
        quarantined: Vec::new(),
    }
}

#[test]
fn save_health_timestamps_are_exact_utc_values() {
    assert_eq!(unix_time_label(0), "1970-01-01 00:00:00.000 UTC");
    assert_eq!(
        unix_time_label(946_684_800_123),
        "2000-01-01 00:00:00.123 UTC"
    );
}

#[test]
fn closed_health_channel_reports_unavailable_once_then_ends() {
    use cosmic::iced::futures::{StreamExt, executor::block_on};

    let (sender, receiver) = async_channel::unbounded();
    drop(sender);
    let source = SessionHealthSource(receiver);
    let mut stream = session_health_stream(&source);

    block_on(async {
        assert_eq!(
            stream.next().await,
            Some(SessionSaveHealthEvent {
                revision: u64::MAX,
                health: SessionSaveHealth::WriterUnavailable,
                last_successful_flush_at_unix_ms: None,
                quarantined: Vec::new(),
            })
        );
        assert_eq!(stream.next().await, None);
    });
}

#[test]
fn acknowledging_the_last_recovery_notice_releases_workspace_input() {
    for other_notice in [false, true] {
        let mut app = context_inspector_test_app(false);
        let mut health = SaveHealthState::new("/session.sqlite3".into());
        health.apply(health_event(
            1,
            SessionSaveHealth::Recovered {
                recovered_at_unix_ms: 1,
            },
            Some(1),
        ));
        app.save_health = Some(health);
        app.status =
            other_notice.then(|| TransientNotice::error(Raised::Background, "another failure"));
        let _ = app.update(Message::ChromeUi(chrome_ui::Action::ToggleNotices));
        assert!(app.chrome_ui.is_open());
        let _ = app.update(Message::AcknowledgeSessionRecovery);
        assert_eq!(app.chrome_ui.is_open(), other_notice);
        if !other_notice {
            assert!(!app.workspace_inputs_blocked());
        }
    }
}

#[test]
fn save_health_reducer_preserves_recovery_and_rejects_stale_completion() {
    let mut state = SaveHealthState::new(PathBuf::from("/exact/session.sqlite3"));
    assert!(!state.is_visible());
    assert!(state.apply(health_event(1, SessionSaveHealth::Healthy, Some(10))));
    assert_eq!(state.last_successful_flush_at_unix_ms, Some(10));

    assert!(state.apply(health_event(
        2,
        SessionSaveHealth::Retrying {
            category: crate::session::SaveFailureCategory::Busy,
            first_failed_at_unix_ms: 20,
            attempts: 1,
        },
        Some(10),
    )));
    assert!(state.is_visible());
    assert!(state.apply(health_event(
        3,
        SessionSaveHealth::RetryExhausted {
            category: crate::session::SaveFailureCategory::Busy,
            first_failed_at_unix_ms: 20,
            attempts: 4,
        },
        Some(10),
    )));

    assert!(!state.apply(health_event(
        2,
        SessionSaveHealth::Recovered {
            recovered_at_unix_ms: 25,
        },
        Some(25),
    )));
    assert!(matches!(
        state.health,
        SessionSaveHealth::RetryExhausted { .. }
    ));

    assert!(state.apply(health_event(
        4,
        SessionSaveHealth::Recovered {
            recovered_at_unix_ms: 30,
        },
        Some(30),
    )));
    assert!(state.apply(health_event(5, SessionSaveHealth::Healthy, Some(40))));
    assert!(matches!(state.health, SessionSaveHealth::Recovered { .. }));
    assert_eq!(state.last_successful_flush_at_unix_ms, Some(40));
    assert!(state.acknowledge_recovery());
    assert!(!state.is_visible());

    assert!(!state.apply(health_event(
        4,
        SessionSaveHealth::Retrying {
            category: crate::session::SaveFailureCategory::Database,
            first_failed_at_unix_ms: 30,
            attempts: 9,
        },
        None,
    )));
    assert!(state.apply(health_event(6, SessionSaveHealth::WriterUnavailable, None,)));
    assert_eq!(state.last_successful_flush_at_unix_ms, Some(40));
    assert!(state.is_visible());
}

#[test]
fn terminal_handoff_completion_retires_only_exact_successes_and_reports_only_failures() {
    let mut app = context_inspector_test_app(false);
    let terminal = || {
        let CardKind::Terminal(terminal) = terminal_card_state().kind else {
            unreachable!()
        };
        terminal
    };
    let accepted = terminal();
    let refused = terminal();
    let superseded_success = terminal();
    let superseded_failure = terminal();
    for terminal in [
        &accepted,
        &refused,
        &superseded_success,
        &superseded_failure,
    ] {
        app.terminal_recovery.owe_handoff(terminal);
    }
    app.terminal_recovery.handoff_commit_inflight = true;
    // Recorded again by the same daemon, so only the time tells them apart.
    for terminal in [&superseded_success, &superseded_failure] {
        app.terminal_recovery.owe_handoff(terminal);
    }
    let _ = app.update(Message::TerminalHandoffsCommitted {
        result: Ok(vec![
            (accepted.id, Ok(())),
            (refused.id, Err("receipt refused".into())),
            (superseded_success.id, Ok(())),
            (superseded_failure.id, Err("obsolete failure".into())),
        ]),
    });
    assert!(!app.terminal_recovery.handoff_commit_inflight);
    assert!(
        !app.terminal_recovery
            .pending_handoffs
            .contains_key(&accepted.id)
    );
    assert_eq!(app.terminal_recovery.pending_handoffs.len(), 3);
    // The receipt's own error stays beneath the notice's headline.
    let notices = app
        .notices
        .entries
        .iter()
        .filter_map(|entry| entry.notice.details.as_deref())
        .collect::<Vec<_>>();
    assert!(
        notices
            .iter()
            .any(|notice| notice.contains("receipt refused")
                && !notice.contains(&refused.id.to_string()))
    );
    assert!(
        notices
            .iter()
            .all(|notice| !notice.contains("obsolete failure"))
    );

    // A successful retry removes only the previously failed receipt;
    // newer ones that arrived during the batch still need a save.
    let _ = app.update(Message::TerminalHandoffsCommitted {
        result: Ok(vec![(refused.id, Ok(()))]),
    });
    assert!(
        !app.terminal_recovery
            .pending_handoffs
            .contains_key(&refused.id)
    );
    assert_eq!(app.terminal_recovery.pending_handoffs.len(), 2);

    // The next acknowledgement covers those, and settles them.
    let _ = app.update(Message::TerminalHandoffsCommitted {
        result: Ok(vec![
            (superseded_success.id, Ok(())),
            (superseded_failure.id, Ok(())),
        ]),
    });
    assert!(app.terminal_recovery.pending_handoffs.is_empty());
}

#[test]
fn only_an_unsaved_return_to_terminal_is_reported_as_one() {
    const UNSAVED: &str = "A chat's move to a terminal is not saved";
    let flush_failed = || Message::TerminalHandoffsCommitted {
        result: Err("session flush: refused".into()),
    };
    let reports = |app: &Cagents| {
        app.notices
            .entries
            .iter()
            .filter(|entry| entry.notice.message == UNSAVED)
            .count()
    };

    // Every started terminal waits here too, and it returned from nothing.
    let mut app = context_inspector_test_app(false);
    let card = terminal_card_state();
    let CardKind::Terminal(terminal) = card.kind.clone() else {
        unreachable!()
    };
    Arc::make_mut(&mut app.durable).cards.push(card.clone());
    app.terminal_recovery.owe_handoff(&terminal);
    let _ = app.update(flush_failed());
    assert_eq!(reports(&app), 0);
    assert!(app.notices.entries.iter().any(|entry| {
        entry
            .notice
            .details
            .as_deref()
            .is_some_and(|details| details.contains("session flush: refused"))
    }));

    // The report names no pane or storage detail, and is withdrawn as soon
    // as a flush saves the return, even if the daemon refuses the receipt.
    app.terminal_recovery
        .unsaved_chat_returns
        .insert(terminal.id, card.id);
    let _ = app.update(flush_failed());
    assert_eq!(reports(&app), 1);
    let details = app
        .notices
        .entries
        .iter()
        .find(|entry| entry.notice.message == UNSAVED)
        .and_then(|entry| entry.notice.details.clone())
        .unwrap();
    assert!(!details.contains("flush") && !details.contains(&card.id.to_string()));
    let _ = app.update(Message::TerminalHandoffsCommitted {
        result: Ok(vec![(terminal.id, Err("receipt refused".into()))]),
    });
    assert_eq!(reports(&app), 0);
    assert!(app.terminal_recovery.unsaved_chat_returns.is_empty());

    // Closing the pane ends what the report was about.
    app.terminal_recovery
        .unsaved_chat_returns
        .insert(terminal.id, card.id);
    let _ = app.update(flush_failed());
    assert_eq!(reports(&app), 1);
    Arc::make_mut(&mut app.durable)
        .cards
        .iter_mut()
        .find(|state| state.id == card.id)
        .unwrap()
        .existence = Existence::Closed {
        tombstone: crate::model::Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: Some("closed by user".into()),
        },
    };
    let _ = app.update(flush_failed());
    assert_eq!(reports(&app), 0);
}

#[test]
fn terminal_handoff_flush_failure_keeps_all_receipts_pending() {
    let mut app = context_inspector_test_app(false);
    let CardKind::Terminal(terminal) = terminal_card_state().kind else {
        unreachable!()
    };
    app.terminal_recovery.owe_handoff(&terminal);
    app.terminal_recovery.handoff_commit_inflight = true;
    app.terminal_recovery.owe_handoff(&terminal);
    let _ = app.update(Message::TerminalHandoffsCommitted {
        result: Err("session flush: unavailable".into()),
    });
    assert!(!app.terminal_recovery.handoff_commit_inflight);
    assert!(
        app.terminal_recovery
            .pending_handoffs
            .contains_key(&terminal.id)
    );

    // The next flush covers what was recorded during the failed one.
    assert!(app.terminal_recovery.handoffs_since_commit.is_empty());
    let _ = app.update(Message::TerminalHandoffsCommitted {
        result: Ok(vec![(terminal.id, Ok(()))]),
    });
    assert!(app.terminal_recovery.pending_handoffs.is_empty());
}

// The flush behind an acknowledgement may predate a return to terminal made
// while it was under way, so the return isn't saved yet.
#[test]
fn a_return_to_terminal_during_an_acknowledgement_stays_unsaved() {
    let mut app = context_inspector_test_app(false);
    let card = terminal_card_state();
    let CardKind::Terminal(terminal) = card.kind else {
        unreachable!()
    };
    app.terminal_recovery.owe_handoff(&terminal);
    app.terminal_recovery.handoff_commit_inflight = true;
    app.terminal_recovery.owe_handoff(&terminal);
    app.terminal_recovery
        .unsaved_chat_returns
        .insert(terminal.id, card.id);
    let acknowledged = || Message::TerminalHandoffsCommitted {
        result: Ok(vec![(terminal.id, Ok(()))]),
    };

    let _ = app.update(acknowledged());
    assert!(
        app.terminal_recovery
            .unsaved_chat_returns
            .contains_key(&terminal.id)
    );

    let _ = app.update(acknowledged());
    assert!(app.terminal_recovery.unsaved_chat_returns.is_empty());
    assert!(app.terminal_recovery.pending_handoffs.is_empty());
}

#[test]
fn refused_writes_keep_save_health_visible_beside_a_healthy_lane() {
    let refused = |subject| QuarantinedWrite {
        subject,
        category: crate::session::SaveFailureCategory::InvalidData,
        check: crate::diagnostics::Check::new(
            "chat card … changed conversation identity (identity)",
        ),
        refused_at_unix_ms: 20,
        held_back: 0,
    };
    let mut state = SaveHealthState::new(PathBuf::from("/exact/session.sqlite3"));
    let mut event = health_event(1, SessionSaveHealth::Healthy, Some(10));
    event.quarantined = vec![refused(WriteSubject::Project {
        id: ProjectId::new(),
        name: "poisoned".into(),
    })];
    assert!(state.apply(event));
    assert!(
        state.is_visible(),
        "a healthy lane still reports what it refused"
    );
    assert!(state.offers_retry());
    assert!(
        !state.window_state_refused(),
        "a refused catalog row leaves terminal handoffs free to commit"
    );
    assert_eq!(save_health_views(&state, |_| None, None).len(), 1);

    let mut event = health_event(
        2,
        SessionSaveHealth::RetryExhausted {
            category: crate::session::SaveFailureCategory::Busy,
            first_failed_at_unix_ms: 30,
            attempts: 4,
        },
        Some(10),
    );
    event.quarantined = vec![refused(WriteSubject::Workspace { card: None })];
    assert!(state.apply(event));
    assert!(state.window_state_refused());
    assert_eq!(
        save_health_views(&state, |_| None, None).len(),
        2,
        "the lane's failure and the refusal are separate notices"
    );

    state.retry_requested = true;
    assert!(!state.offers_retry(), "one retry at a time");
    assert!(state.apply(health_event(3, SessionSaveHealth::Healthy, Some(40))));
    assert!(
        !state.is_visible(),
        "a superseded refusal leaves nothing to show"
    );
    assert!(!state.offers_retry());

    let mut event = health_event(4, SessionSaveHealth::WriterUnavailable, Some(40));
    event.quarantined = vec![refused(WriteSubject::Workspace { card: None })];
    assert!(state.apply(event));
    assert!(
        !state.offers_retry(),
        "a stopped writer cannot answer a retry"
    );
}

#[test]
fn a_refused_card_is_named_with_its_remedy() {
    let card = CardId::new();
    let write = |subject| QuarantinedWrite {
        subject,
        category: crate::session::SaveFailureCategory::InvalidData,
        check: crate::diagnostics::Check::new(
            "chat card … changed conversation identity (identity)",
        ),
        refused_at_unix_ms: 20,
        held_back: 0,
    };
    let titled = |id| (id == card).then_some("build");
    let untitled = |_| None;

    let snapshot = write(WriteSubject::Workspace { card: Some(card) });
    let line = quarantined_write_line(&snapshot, &titled);
    assert!(
        line.starts_with("Window layout and panes (pane “build” was refused)"),
        "{line}"
    );
    assert!(
        line.contains("closing the pane clears this, without saving"),
        "{line}"
    );
    let line = quarantined_write_line(&snapshot, &untitled);
    assert!(line.contains("(one pane was refused)"), "{line}");

    let pane = write(WriteSubject::Pane { card });
    let line = quarantined_write_line(&pane, &titled);
    assert!(
        line.starts_with("Latest changes to pane “build” (its last saved state is kept) —"),
        "{line}"
    );
    assert!(
        line.contains("closing the pane clears this, without saving"),
        "{line}"
    );
    let line = quarantined_write_line(&pane, &untitled);
    assert!(line.starts_with("Latest changes to a pane ("), "{line}");
    assert!(
        line.contains("— storage refused the change · since"),
        "{line}"
    );
    assert!(
        line.ends_with("\nRule: chat card … changed conversation identity (identity)"),
        "the rule storage refused it for is named on its own line: {line}"
    );

    let relaunch = write(WriteSubject::CardIdentity {
        card,
        kind: ReplacedIdentity::Terminal,
    });
    let line = quarantined_write_line(&relaunch, &titled);
    assert!(line.starts_with("Relaunched terminal “build”"), "{line}");
    assert!(
        line.contains("closing the pane clears this, without saving"),
        "{line}"
    );

    let line = quarantined_write_line(&write(WriteSubject::Workspace { card: None }), &titled);
    assert!(line.starts_with("Window layout and panes —"), "{line}");
    assert!(!line.contains("closing the pane"), "{line}");
}

pub(super) fn launch_recipe(working_directory: impl Into<PathBuf>) -> LaunchRecipe {
    LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/sh".into(),
        arguments: Vec::new(),
        working_directory: working_directory.into(),
        environment: Default::default(),
    }
}

#[test]
fn first_pane_width_uses_current_empty_window_and_preserves_measured_panes() {
    // The cases below specify window widths with a client resize border.
    // Adjust the native window width so each platform tests the same content
    // width, including the exact threshold in the third case.
    // Each pane carries its own inspector, so an open one takes nothing
    // from the window's width.
    for (window, seed, with_project, expected, measured) in [
        (1280.0, 1340.0, false, 1.0, 1020.0),
        (1600.0, 600.0, false, 0.5, 1340.0),
        (1368.0, 1340.0, false, 0.5, 1100.0),
        (1600.0, 1340.0, true, 0.5, 960.0),
        (1360.0, 1340.0, true, 1.0, 960.0),
        (2000.0, 600.0, true, 0.5, 1360.0),
        (900.0, 1340.0, true, 1.0, 640.0),
    ] {
        let border = if cfg!(target_os = "macos") {
            0.0
        } else {
            design::WINDOW_RESIZE_BORDER
        };
        let window = window - design::WINDOW_RESIZE_BORDER + border;
        let mut app = context_inspector_test_app(false);
        app.settings.default_column_fraction = 0.5;
        if with_project {
            app.sidebar_model = sidebar::test_support::panel_model();
        }
        app.workspace.resize_viewport(seed);
        drop(app.resize_main_window(window, 900.0));
        assert!(app.workspace.cards().is_empty());
        assert_eq!(app.window_geometry.width, window);
        assert_eq!(app.workspace.viewport_width(), seed);
        assert_eq!(app.sidebar_model.projects.is_empty(), !with_project);

        // This is a real insertion, not a full-width singleton rendering
        // assertion: the stored preference must survive adding a neighbour.
        drop(app.add_utility_card(CardKind::Settings));
        let first = app.workspace.focused().unwrap();
        assert_eq!(app.card_state(first).unwrap().width_fraction, expected);
        assert_eq!(
            app.workspace.card(first).unwrap().width,
            CardWidth::Fraction(expected)
        );
        drop(app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event: WorkspaceViewportEvent::Resized(measured),
        }));
        drop(app.add_utility_card(CardKind::Accounts));
        assert_eq!(app.card_state(first).unwrap().width_fraction, expected);
        assert_eq!(
            app.workspace.card(first).unwrap().width,
            CardWidth::Fraction(expected)
        );
    }

    // Once mounted, the measured strip remains authoritative even if the
    // outer window has resized and its next native width event is pending.
    let mut app = context_inspector_test_app(true);
    let first = app.workspace.focused().unwrap();
    app.card_state_mut(first).unwrap().width_fraction = 0.375;
    app.workspace
        .set_card_width(first, CardWidth::Fraction(0.375))
        .unwrap();
    app.workspace.resize_viewport(600.0);
    drop(app.resize_main_window(2000.0, 900.0));
    assert_eq!(app.workspace.viewport_width(), 600.0);
    drop(app.add_utility_card(CardKind::Settings));
    let second = app.workspace.focused().unwrap();
    assert_eq!(app.card_state(second).unwrap().width_fraction, 1.0);
    assert_eq!(app.card_state(first).unwrap().width_fraction, 0.375);
    assert_eq!(
        app.workspace.card(first).unwrap().width,
        CardWidth::Fraction(0.375)
    );
}

#[test]
fn new_pane_width_adapts_without_rewriting_existing_panes() {
    let mut app = context_inspector_test_app(true);
    let existing = app.workspace.focused().unwrap();
    let width = app.card_state(existing).unwrap().width_fraction;
    for (viewport, expected) in [(900.0, 1.0), (1100.0, 0.5), (1600.0, 0.5)] {
        app.workspace.resize_viewport(viewport);
        assert_eq!(app.new_pane_fraction(0.5), expected);
        drop(app.add_utility_card(CardKind::Settings));
        let added = app.workspace.focused().unwrap();
        assert_eq!(
            app.card_state(added).unwrap().width_fraction,
            app.new_pane_fraction(app.settings.default_column_fraction)
        );
        assert_eq!(app.card_state(existing).unwrap().width_fraction, width);
    }
}

#[test]
fn browser_chrome_uses_one_sanitized_location_for_visible_and_accessible_text() {
    let url =
        Url::parse("https://alice:password@EXAMPLE.test:443/private%20path?oauth=secret#token")
            .unwrap();
    let kind = CardKind::Browser(crate::model::BrowserSession {
        id: crate::model::BrowserId::new(),
        current_url: url.clone(),
        history: vec![url],
        history_index: 0,
        scroll_x: 0.0,
        scroll_y: 0.0,
        fidelity: crate::model::BrowserRestoreFidelity::HistoryAndScroll,
    });
    let caption = card_kind_caption(&kind);
    assert_eq!(caption, "https://example.test/private%20path");

    let chrome = CardChrome::new(CardId::new(), "Browser", "Example", &caption);
    assert_eq!(chrome.caption, caption);
    assert_eq!(chrome.resize_name, "Resize Browser pane Example");
    assert_eq!(
        chrome.accessible_name(true),
        "Browser pane Example, https://example.test/private%20path, focused"
    );
    for presented in [chrome.caption.as_str(), chrome.accessible_name(true)] {
        assert!(!presented.contains("alice"));
        assert!(!presented.contains("password"));
        assert!(!presented.contains("oauth"));
        assert!(!presented.contains("secret"));
        assert!(!presented.contains("token"));
    }
}

#[test]
fn system_opener_failure_redaction_contract() {
    let raw = "https://alice:password@example.test:8443/private%20path?oauth=secret#access-token";
    let url = Url::parse(raw).unwrap();
    // Execute a stable interpreter, not a newly written executable whose
    // write descriptor a parallel test's fork may still hold (ETXTBSY).
    // The URL stays a separate argument; the failing opener receives its
    // authoritative contents even though presentation must redact them.
    let mut opener = tokio::process::Command::new("/bin/sh");
    opener
        .args([
            "-c",
            "[ \"$1\" = \"$EXPECTED_URI\" ] || exit 43; printf '%s\\n' \"$1\" >&2; exit 42",
            "test-opener",
        ])
        .env("EXPECTED_URI", raw);
    let runtime = current_thread_runtime();
    let error = runtime
        .block_on(open_system_url_with_opener(&url, opener))
        .unwrap_err();

    assert!(
        error.contains("https://example.test:8443/private%20path"),
        "{error}"
    );
    assert!(error.contains("system opener exited"), "{error}");
    assert!(error.contains("42"), "{error}");
    for sensitive in [
        "alice",
        "password",
        "oauth",
        "secret",
        "access-token",
        "?",
        "#",
    ] {
        assert!(!error.contains(sensitive), "leaked {sensitive:?}: {error}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn the_browser_answers_the_chords_its_toolbar_shows() {
    use keyboard::key::Named;
    for (chord, _) in browser_chords() {
        assert!(
            settings::parse_shortcut(&chord).is_ok(),
            "{chord} would show in a tooltip and never fire"
        );
    }
    let card = CardId::new();
    let press = |key, modifiers| KeyPress::new(key).modifiers(modifiers).event();
    let primary = if cfg!(target_os = "macos") {
        keyboard::Modifiers::LOGO
    } else {
        keyboard::Modifiers::CTRL
    };
    let alt = keyboard::Modifiers::ALT;
    let left = keyboard::Key::Named(Named::ArrowLeft);
    let right = keyboard::Key::Named(Named::ArrowRight);
    assert!(matches!(
        browser_shortcut(card, &press(left.clone(), alt)),
        Some(Message::BrowserBack(answered)) if answered == card
    ));
    assert!(matches!(
        browser_shortcut(card, &press(right, alt)),
        Some(Message::BrowserForward(_))
    ));
    assert!(matches!(
        browser_shortcut(card, &press(keyboard::Key::Character("r".into()), primary)),
        Some(Message::BrowserReload(_))
    ));
    assert!(matches!(
        browser_shortcut(
            card,
            &press(
                keyboard::Key::Named(Named::F5),
                keyboard::Modifiers::empty()
            )
        ),
        Some(Message::BrowserReload(_))
    ));
    for (key, modifiers) in [
        (keyboard::Key::Character("R".into()), primary),
        (
            keyboard::Key::Named(Named::F5),
            keyboard::Modifiers::empty(),
        ),
    ] {
        assert!(matches!(
            browser_shortcut(card, &press(key, modifiers | keyboard::Modifiers::SHIFT)),
            Some(Message::BrowserReloadPastCache(_))
        ));
    }
    assert!(matches!(
        browser_shortcut(card, &press(keyboard::Key::Character("l".into()), primary)),
        Some(Message::FocusBrowserAddress(_))
    ));
    for (typed, step) in [("=", 1), ("+", 1), ("-", -1), ("0", 0)] {
        assert!(matches!(
            browser_shortcut(card, &press(keyboard::Key::Character(typed.into()), primary)),
            Some(Message::BrowserView(_, browser_view::Action::Zoom(zoomed))) if zoomed == step
        ));
    }
    // Shift selects by word in the address field and is not a browser chord.
    assert!(browser_shortcut(card, &press(left, alt | keyboard::Modifiers::SHIFT)).is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn reported_navigation_preserves_draft_until_submission() {
    let current = Url::parse("https://example.test/redirect").unwrap();
    let destination = Url::parse("https://destination.test/next").unwrap();
    let mut address = BrowserAddress::user_input(destination.to_string());
    address.report_location(&current);
    assert_eq!(address.as_str(), destination.as_str());
    assert_eq!(address.submit(), Ok(destination));
    address.report_location(&current);
    assert_eq!(address.submit(), Ok(current));
}

#[cfg(target_os = "linux")]
#[test]
fn unchanged_sanitized_address_submits_the_authoritative_location() {
    let url = Url::parse("https://alice:password@example.test:8443/path?api_key=hunter2#fragment")
        .unwrap();
    let mut address = BrowserAddress::location(&url);
    assert_eq!(address.as_str(), "https://example.test:8443/path");
    assert_eq!(address.submit(), Ok(url.clone()));
    assert_eq!(address.as_str(), "https://example.test:8443/path");
}

#[cfg(target_os = "linux")]
#[test]
fn submitted_user_input_keeps_navigation_authority_but_redacts_presentation() {
    let url = Url::parse("https://alice:password@example.test:8443/path?api_key=hunter2#fragment")
        .unwrap();
    let mut typed = BrowserAddress::user_input(url.as_str().to_owned());
    assert_eq!(typed.as_str(), url.as_str());
    assert_eq!(typed.submit(), Ok(url));
    assert_eq!(typed.as_str(), "https://example.test:8443/path");
    for sensitive in ["alice", "password", "api_key", "hunter2", "fragment"] {
        assert!(!typed.as_str().contains(sensitive));
    }

    let mut malformed =
        BrowserAddress::user_input("https://alice:password@example .test/path?token=secret".into());
    assert_eq!(malformed.submit(), Err(()));
    assert_eq!(
        malformed.as_str(),
        "https://alice:password@example .test/path?token=secret"
    );
}
#[test]
fn application_close_sequence_visits_every_unresolved_repository_card() {
    let origin = CardId::new();
    let first = CardId::new();
    let second = CardId::new();
    let third = CardId::new();
    let window = window::Id::unique();
    let mut close = DirtyRepositoryClose {
        card: first,
        remaining: VecDeque::from([second, third]),
        intent: DirtyCloseIntent::Application(window),
    };
    assert_eq!(close.next_unresolved(|card| card == second), Some(second));
    assert_eq!(close.next_unresolved(|card| card == third), Some(third));
    assert_eq!(close.next_unresolved(|_| true), None);
    assert_eq!(close.intent, DirtyCloseIntent::Application(window));
    let replacement = CardId::new();
    assert_eq!(
        resolve_restore_card(Some(origin), Some(replacement), |card| card == origin),
        Some(origin)
    );
    assert_eq!(
        resolve_restore_card(Some(origin), Some(replacement), |_| false),
        Some(replacement)
    );
}

#[tokio::test]
async fn popup_close_callbacks_and_requests_preserve_the_main_window() {
    let mut app = context_inspector_test_app(true);
    let storage = tempfile::tempdir().unwrap();
    window_close::attach_writer(&mut app, storage.path());
    let main = window::Id::unique();
    let popup = window::Id::unique();
    app.core.set_main_window_id(Some(main));
    let order = app.workspace.order().collect::<Vec<_>>();
    let focused = app.workspace.focused();
    let activation_closed = app.activation_rx.is_closed();

    // The real libcosmic SurfaceClosed path calls this callback for
    // popups too; the raw event subscription can also report a close.
    if let Some(message) = app.on_close_requested(popup) {
        drop(app.update(message));
    }
    drop(app.update(Message::WindowCloseRequested(popup)));

    assert!(app.window_exit.exit.is_none());
    assert!(app.dialogs.dirty_repository_close.is_none());
    assert!(app.dialogs.transient_work_close.is_none());
    assert_eq!(app.core.main_window_id(), Some(main));
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), order);
    assert_eq!(app.workspace.focused(), focused);
    assert_eq!(app.activation_rx.is_closed(), activation_closed);

    let close = app
        .on_close_requested(main)
        .expect("main close is admitted");
    let reply = window_close::close_save_reply(app.update(close)).await;
    drop(app.update(reply));
    assert_eq!(
        app.window_exit.exit,
        Some(ApplicationExit {
            closing: Some(main),
            servers_reaped: false,
            chats_closed: true,
            permission_changes_finished: true,
        })
    );
    assert_eq!(app.core.main_window_id(), None);
}

#[test]
fn popup_close_preserves_unsaved_work_without_opening_application_confirmation() {
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let main = window::Id::unique();
    let popup = window::Id::unique();
    app.core.set_main_window_id(Some(main));
    insert_dirty_repository(&mut app, card);

    if let Some(message) = app.on_close_requested(popup) {
        drop(app.update(message));
    }
    drop(app.update(Message::WindowCloseRequested(popup)));

    assert!(app.window_exit.exit.is_none());
    assert!(app.dialogs.dirty_repository_close.is_none());
    assert!(app.dialogs.transient_work_close.is_none());
    assert_eq!(app.core.main_window_id(), Some(main));
    assert!(
        matches!(app.cards.get(&card), Some(CardRuntime::Repository(runtime))
        if runtime.blocks_navigation())
    );

    let close = app
        .on_close_requested(main)
        .expect("main close is admitted");
    drop(app.update(close));
    assert!(app.window_exit.exit.is_none());
    assert_eq!(app.core.main_window_id(), Some(main));
    let confirmation = app.dialogs.dirty_repository_close.as_ref().unwrap();
    assert_eq!(confirmation.card, card);
    assert_eq!(confirmation.intent, DirtyCloseIntent::Application(main));
    assert!(
        matches!(app.cards.get(&card), Some(CardRuntime::Repository(runtime))
        if runtime.blocks_navigation())
    );
}

/// The window is the only part of an exit anyone sees, so it closes as
/// soon as the exit is committed; the language-server reap, the final
/// session flush and the process teardown all happen after it has gone.
#[test]
fn committed_exit_closes_the_window_before_the_process_exits() {
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let window = window::Id::unique();
    app.core.set_main_window_id(Some(window));

    let _ = app.commit_application_exit(None);

    let closing = Some(ApplicationExit {
        closing: Some(window),
        servers_reaped: false,
        chats_closed: true,
        permission_changes_finished: true,
    });
    assert_eq!(app.window_exit.exit, closing);
    // Released, so libcosmic's report of the closed window cannot end the
    // application under the reap the exit is still waiting on, and the
    // frames iced may draw before it removes the window must not panic.
    assert_eq!(app.core.main_window_id(), None);
    let _ = app.view_window(window);

    // That report arrives as another close request. It must not start the
    // exit again or raise a dialog in a window that no longer exists.
    insert_dirty_repository(&mut app, card);
    let _ = app.update(Message::WindowCloseRequested(window));
    assert!(app.dialogs.dirty_repository_close.is_none());
    assert_eq!(app.window_exit.exit, closing);
}

#[tokio::test]
async fn termination_persists_window_state_without_waiting_for_a_close_confirmation() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("window.sqlite3");
    let boot = crate::model::BootId::new("termination-test");
    let (session, _) = SessionRuntime::open(&path, boot.clone()).unwrap();
    let window = window::Id::unique();
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    app.core.set_main_window_id(Some(window));
    app.session = Some(session);
    writable_settings(&mut app, directory.path());
    app.chrome_ui.projects_collapsed = true;
    insert_dirty_repository(&mut app, card);

    drop(app.update(Message::WindowCloseRequested(window)));
    assert!(app.dialogs.dirty_repository_close.is_some());
    assert!(app.window_exit.exit.is_none());

    drop(app.update(Message::TerminationRequested));
    assert_eq!(app.window_exit.exit.unwrap().closing, Some(window));
    drop(app);

    let store = crate::persistence::StateStore::open(&path, boot).unwrap();
    let view: WindowView =
        serde_json::from_str(&store.load_window_view().unwrap().unwrap()).unwrap();
    assert!(view.projects_sidebar_collapsed);
    assert!(!store.recovery_report().dirty_shutdown);
}

#[test]
fn termination_can_commit_exit_with_a_retained_file_operation() {
    let mut app = context_inspector_test_app(true);
    let window = window::Id::unique();
    app.core.set_main_window_id(Some(window));
    let directory = tempfile::tempdir().unwrap();
    let root = Arc::new(crate::fs_safety::Root::open(directory.path()).unwrap());
    let _operation = crate::operation_recovery::begin_operation(
        &app.operation_recovery,
        directory.path().to_path_buf(),
        root,
    )
    .unwrap();
    assert!(app.operation_recovery_pending());

    drop(app.update(Message::WindowCloseRequested(window)));
    assert!(app.window_exit.exit.is_none());
    drop(app.update(Message::TerminationRequested));
    assert_eq!(app.window_exit.exit.unwrap().closing, Some(window));
}

#[test]
fn prepared_pr_checkout_rechecks_original_branch_source_and_update_admission() {
    for changed in ["none", "branch", "source", "update", "closing"] {
        let (mut app, project) = pull_request_test_app(&[]);
        let (card, task) = app.add_pull_requests_card("/repo".into());
        drop(task);
        let mut loaded = crate::pull_request_review::test_support::loaded(Vec::new(), Vec::new());
        loaded.pull_request.head_repository =
            Some(crate::github::GitHubHeadRepository { name: "r".into() });
        loaded.pull_request.head_repository_owner = Some(crate::github::GitHubActor {
            login: "o".into(),
            name: None,
            is_bot: false,
        });
        let mut review = crate::pull_request_review::test_support::target(1);
        review.pull_request = Arc::new(loaded.pull_request.clone());
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&card) else {
            panic!("review card")
        };
        drop(
            pane.review
                .update(pull_request_review::Action::Open(review)),
        );
        let generation = pane.review.selection_generation();
        drop(pane.review.update(pull_request_review::Action::Loaded {
            generation,
            load: 1,
            result: Ok(Arc::new(loaded.clone())),
        }));
        drop(pane.review.take_effects());
        drop(pane.review.update(pull_request_review::Action::Checkout));
        let effects = pane.review.take_effects();
        let [pull_request_review::Effect::Checkout(target)] = effects.as_slice() else {
            panic!("checkout effect")
        };
        let target = target.clone();
        assert_eq!(target.head_ref_name, "feature");
        assert_eq!(target.head_repository.as_ref().unwrap().owner, "o");
        if changed == "branch" {
            loaded.pull_request.head_ref_name = "renamed".into();
        }
        if changed == "source" {
            loaded
                .pull_request
                .head_repository_owner
                .as_mut()
                .unwrap()
                .login = "other".into();
        }
        drop(pane.review.update(pull_request_review::Action::Loaded {
            generation,
            load: 1,
            result: Ok(Arc::new(loaded)),
        }));
        // Only forge preparation is substituted. Deliver the original
        // completed message through the actual App guard and dialog path.
        let mut prepared = pull_request_review::checkout::prepare(
            &pull_request_review::CheckoutTarget::read_only(
                target.repository.clone(),
                target.number,
                target.head.clone(),
            ),
            &CancellationToken::new(),
        )
        .unwrap();
        prepared.branch_input = "origin/feature".into();
        prepared.base.clear();
        prepared.creation_consent = Some(
            crate::repository::PrWorktreeCreationConsent::new(
                target.head_repository.clone().unwrap(),
                crate::repository::ValidatedBranchName::parse(&target.head_ref_name).unwrap(),
                target.head.clone(),
                "origin".into(),
                true,
            )
            .unwrap(),
        );
        app.window_exit.update_prepared = changed == "update";
        let preparation = crate::model::OperationId::new();
        app.preparing_pr_checkouts.insert(card, preparation);
        app.report_notice(TransientNotice::progress(
            Raised::Background,
            NoticeKey::PrCheckout(card),
            "Preparing PR checkout…",
        ));
        if changed == "closing" {
            drop(app.update(Message::CloseCard(card)));
            assert_eq!(
                app.workspace.pending_close().map(|close| close.unmounting),
                Some(card)
            );
            assert!(matches!(
                app.cards.get(&card),
                Some(CardRuntime::PullRequests(_))
            ));
        }
        drop(app.update(Message::PullRequestCheckoutReady {
            card,
            preparation,
            project,
            generation,
            target: Box::new(target),
            result: Ok(Box::new(prepared)),
        }));
        assert!(!app.notices.has(NoticeKey::PrCheckout(card)));
        assert!(!app.preparing_pr_checkouts.contains_key(&card));
        assert_eq!(
            app.dialogs.worktree.is_some(),
            changed == "none",
            "{changed}"
        );
    }
}

#[test]
fn pending_pull_request_checkout_fences_actual_window_close_and_update_dispatch() {
    let mut app = context_inspector_test_app(false);
    let (card, task) = app.add_pull_requests_card("/fixture".into());
    drop(task);
    let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&card) else {
        panic!("review card")
    };
    let ticket = pane.review.fixture_existing_checkout_pending();
    let generation = pane.review.selection_generation();
    for message in [Message::CloseCard(card), Message::CloseCardUnasked(card)] {
        app.notices.clear();
        drop(app.update(message));
        assert!(app.cards.contains_key(&card));
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert!(app.workspace.pending_close().is_none());
        assert!(
            app.notices
                .recent()
                .any(|entry| entry.notice.message.contains("still being checked out"))
        );
    }
    app.workspace.request_close(card).unwrap();
    drop(app.update(Message::CommitClose(card)));
    assert!(app.cards.contains_key(&card));
    assert!(
        app.workspace.pending_close().is_none(),
        "a new accepted operation must retire an earlier close reservation without removing the card"
    );
    let window = window::Id::unique();
    app.core.set_main_window_id(Some(window));
    assert!(
        app.window_update_blocker()
            .unwrap()
            .contains("still being checked out")
    );
    drop(app.update_update_ui(update_ui::Action::StartApply));
    assert!(
        app.status
            .as_ref()
            .unwrap()
            .message
            .contains("still being checked out")
    );
    drop(app.update(Message::WindowCloseRequested(window)));
    assert!(app.window_exit.exit.is_none());
    assert_eq!(app.core.main_window_id(), Some(window));
    assert_eq!(app.dialogs.transient_work_close, Some(window));
    assert!(app.cards.contains_key(&card));
    drop(app.update(Message::CancelTransientWorkClose));
    drop(app.update(Message::PullRequestReview {
        card,
        action: pull_request_review::Action::ExistingCheckout(
            pull_request_review::checkout_ui::Action::Finished {
                generation,
                ticket,
                result: Err("Reconciliation refused; checkout preserved.".into()),
            },
        ),
    }));
    assert!(app.window_close_transient_blocker().is_none());
    assert!(app.window_update_blocker().is_none());
}

/// Its question promises no such close, and the refusal is for the person to
/// read.
#[test]
fn a_window_held_by_a_pull_request_stays_when_that_is_refused() {
    let mut app = context_inspector_test_app(false);
    let storage = tempfile::tempdir().unwrap();
    window_close::attach_writer(&mut app, storage.path());
    let (card, task) = app.add_pull_requests_card("/fixture".into());
    drop(task);
    let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&card) else {
        panic!("review card")
    };
    let ticket = pane.review.fixture_existing_checkout_pending();
    let generation = pane.review.selection_generation();
    let window = window::Id::unique();
    app.core.set_main_window_id(Some(window));
    drop(app.update(Message::WindowCloseRequested(window)));
    assert_eq!(app.dialogs.transient_work_close, Some(window));

    drop(app.update(Message::PullRequestReview {
        card,
        action: pull_request_review::Action::ExistingCheckout(
            pull_request_review::checkout_ui::Action::Finished {
                generation,
                ticket,
                result: Err("Reconciliation refused; checkout preserved.".into()),
            },
        ),
    }));
    assert!(app.window_close_transient_blocker().is_none());
    assert!(app.window_exit.window_close_save.is_none());
    assert!(app.window_exit.exit.is_none());
}

#[test]
fn automation_draft_reopen_keeps_editor_responsive_without_foreground_refresh() {
    let mut app = context_inspector_test_app(false);
    app.automation_ui.update(crate::automation_ui::Action::New);
    app.automation_ui
        .update(crate::automation_ui::Action::Field(
            crate::automation_ui::Field::Name,
            "Retained draft".into(),
        ));
    assert!(app.automation_ui.draft_dirty());
    drop(app.open_automations());
    drop(
        app.update(Message::AutomationUi(crate::automation_ui::Action::Field(
            crate::automation_ui::Field::Name,
            String::new(),
        ))),
    );
    assert!(app.automation_ui.has_draft());
    assert!(
        !app.automation_ui.draft_dirty(),
        "the first edit after reopening must reach the editor"
    );
}

#[tokio::test]
async fn automation_draft_window_close_keeps_work_and_restarts_close_after_discard() {
    let mut app = context_inspector_test_app(false);
    let storage = tempfile::tempdir().unwrap();
    window_close::attach_writer(&mut app, storage.path());
    let window = window::Id::unique();
    app.core.set_main_window_id(Some(window));
    app.automation_ui.update(crate::automation_ui::Action::New);
    app.automation_ui
        .update(crate::automation_ui::Action::Field(
            crate::automation_ui::Field::Name,
            "Unsaved automation".into(),
        ));
    drop(app.update(Message::WindowCloseRequested(window)));
    assert!(app.window_exit.exit.is_none());
    assert_eq!(app.dialogs.transient_work_close, Some(window));
    assert!(app.modal_is_open());
    assert!(app.dialog().is_some());
    drop(app.update(Message::CancelTransientWorkClose));
    assert!(app.automation_ui.draft_dirty());
    assert!(app.dialogs.transient_work_close.is_none());
    drop(app.update(Message::WindowCloseRequested(window)));
    drop(app.update(Message::DiscardAutomationAndClose(
        app.dialogs.automation_close_generation,
    )));
    assert!(!app.automation_ui.has_draft());
    // The discard schedules a fresh close request so device/repository/chat
    // blockers are checked again instead of entering exit directly.
    assert!(app.window_exit.exit.is_none());
    let reply =
        window_close::close_save_reply(app.update(Message::WindowCloseRequested(window))).await;
    drop(app.update(reply));
    assert!(app.window_exit.exit.is_some());
}
/// An update restarts every window, so it waits for what is written only in
/// one, wherever it was started.
#[test]
fn an_update_waits_for_automation_and_command_drafts() {
    use crate::automation_ui;
    let mut app = context_inspector_test_app(false);
    let prepare = |app: &mut Cagents| {
        let (response, answer) = std::sync::mpsc::sync_channel(1);
        drop(app.update(Message::UiUpdate(instance::UiUpdateRequest {
            action: instance::UiUpdateAction::Prepare,
            response,
        })));
        answer.try_recv().ok()
    };
    app.automation_ui.update(automation_ui::Action::New);
    assert!(app.window_update_blocker().is_none(), "nothing typed yet");
    app.automation_ui.update(automation_ui::Action::Field(
        automation_ui::Field::Name,
        "Unsaved automation".into(),
    ));
    let answer = prepare(&mut app).expect("the update hears why it waits");
    assert!(
        answer.contains("automation has unsaved changes"),
        "{answer}"
    );
    // The update asks twice a second; the window says it once.
    let answer = prepare(&mut app).expect("the update hears it again");
    assert!(answer.starts_with("error:"), "{answer}");
    let waiting = app
        .notices
        .recent()
        .filter(|entry| entry.notice.key == Some(NoticeKey::UpdateWaiting))
        .map(|entry| entry.repeats)
        .collect::<Vec<_>>();
    assert_eq!(waiting, [1]);
    assert!(app.automation_ui.discard_draft_before_close());

    let pane = |action| Message::Commands(command_ui::Action::Pane(action));
    drop(app.update(pane(crate::command_ui::Action::New)));
    drop(app.update(pane(crate::command_ui::Action::Field(
        crate::command_ui::Field::Name,
        "Unsaved command".into(),
    ))));
    let answer = prepare(&mut app).expect("the update hears why it waits");
    assert!(answer.contains("command has unsaved changes"), "{answer}");
}
#[test]
fn automation_draft_window_close_rejects_discard_from_an_older_prompt() {
    let mut app = context_inspector_test_app(false);
    let window = window::Id::unique();
    app.core.set_main_window_id(Some(window));
    app.automation_ui.update(crate::automation_ui::Action::New);
    app.automation_ui
        .update(crate::automation_ui::Action::Field(
            crate::automation_ui::Field::Name,
            "First draft".into(),
        ));
    drop(app.update(Message::WindowCloseRequested(window)));
    let old = app.dialogs.automation_close_generation;
    drop(app.update(Message::CancelTransientWorkClose));
    assert!(app.automation_ui.discard_draft_before_close());
    app.automation_ui.update(crate::automation_ui::Action::New);
    app.automation_ui
        .update(crate::automation_ui::Action::Field(
            crate::automation_ui::Field::Name,
            "Second draft".into(),
        ));
    drop(app.update(Message::WindowCloseRequested(window)));
    assert_ne!(old, app.dialogs.automation_close_generation);
    drop(app.update(Message::DiscardAutomationAndClose(old)));
    assert!(app.automation_ui.draft_dirty());
    assert_eq!(app.dialogs.transient_work_close, Some(window));
    assert!(app.window_exit.exit.is_none());
}
#[test]
fn automation_draft_modal_blocks_workspace_messages_and_keep_preserves_the_draft() {
    let mut app = context_inspector_test_app(false);
    app.automation_ui.update(crate::automation_ui::Action::New);
    app.automation_ui
        .update(crate::automation_ui::Action::Field(
            crate::automation_ui::Field::Name,
            "Draft".into(),
        ));
    drop(app.update(Message::AutomationUi(
        crate::automation_ui::Action::CancelEdit,
    )));
    assert!(app.modal_is_open());
    assert!(app.dialog().is_some());
    let before = app.pane_inspectors.visible().count();
    drop(app.update(Message::ToggleContextInspector));
    assert_eq!(app.pane_inspectors.visible().count(), before);
    let keep = app.automation_ui.keep_draft_action().unwrap();
    drop(app.update(Message::AutomationUi(keep)));
    assert!(!app.modal_is_open());
    assert!(app.automation_ui.draft_dirty());
}

/// Once the window is gone, an activation must be refused rather than
/// acknowledged, so `cagents ui` opens a new window instead of reporting
/// one that is already running.
#[test]
fn committed_exit_stops_accepting_activations() {
    let mut app = context_inspector_test_app(false);
    let (activations, receiver) = async_channel::unbounded();
    app.activation_rx = receiver;
    let window = window::Id::unique();
    app.core.set_main_window_id(Some(window));
    assert!(!activations.is_closed());

    let _ = app.commit_application_exit(None);

    assert!(activations.is_closed());
    assert!(
        activations
            .send_blocking(instance::UiActivation {
                token: None,
                session: None,
                notice: None,
                update: None,
                held: None,
            })
            .is_err()
    );
}

/// Neither half of the exit may end the process alone: servers reaped
/// before the window is destroyed would tear iced down with the window
/// still on screen, and a destroyed window before the reap would take the
/// runtime away from servers still stopping.
#[test]
fn exit_waits_for_both_the_window_and_the_language_servers() {
    for window_first in [true, false] {
        let mut app = context_inspector_test_app(false);
        let window = window::Id::unique();
        app.core.set_main_window_id(Some(window));
        let _ = app.commit_application_exit(None);

        let (first, second) = if window_first {
            (
                Message::WindowClosed(window),
                Message::LanguageServersReaped,
            )
        } else {
            (
                Message::LanguageServersReaped,
                Message::WindowClosed(window),
            )
        };
        let _ = app.update(first);
        assert!(!app.window_exit.exit.unwrap().is_complete());
        let _ = app.update(second);
        assert!(app.window_exit.exit.unwrap().is_complete());
    }
}

/// Only the window the exit closed can finish it.
#[test]
fn another_window_closing_does_not_finish_the_exit() {
    let mut app = context_inspector_test_app(false);
    let window = window::Id::unique();
    app.core.set_main_window_id(Some(window));
    let _ = app.commit_application_exit(None);

    let _ = app.update(Message::LanguageServersReaped);
    let _ = app.update(Message::WindowClosed(window::Id::unique()));

    assert!(!app.window_exit.exit.unwrap().is_complete());
}

/// iced reports every window it removes; outside an exit that is not half
/// of one.
#[test]
fn window_closed_outside_an_exit_is_ignored() {
    let mut app = context_inspector_test_app(false);
    let _ = app.update(Message::WindowClosed(window::Id::unique()));
    let _ = app.update(Message::LanguageServersReaped);
    assert_eq!(app.window_exit.exit, None);
}

#[test]
fn unresolved_repository_keeps_the_window_open_on_close() {
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let window = window::Id::unique();
    app.core.set_main_window_id(Some(window));
    insert_dirty_repository(&mut app, card);

    let _ = app.update(Message::WindowCloseRequested(window));

    assert!(app.dialogs.dirty_repository_close.is_some());
    assert_eq!(app.window_exit.exit, None);
    assert_eq!(app.core.main_window_id(), Some(window));
}

/// Discard cannot close a buffer edited back after a post-persist warning,
/// whether a window close or a card close asked for it.
#[test]
fn close_rejects_discard_for_post_persist_edit_back_fence() {
    for window_close in [true, false] {
        let mut app = context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let window = window::Id::unique();
        if window_close {
            app.core.set_main_window_id(Some(window));
        }
        let runtime = RepositoryRuntime::post_persist_warning_fixture(card);
        assert!(runtime.is_dirty(), "the buffer has edited back from B to A");
        assert!(runtime.has_durability_warning());
        assert!(!runtime.can_abandon_unsaved_changes());
        app.cards
            .insert(card, CardRuntime::Repository(Box::new(runtime)));

        let intent = if window_close {
            let _ = app.update(Message::WindowCloseRequested(window));
            DirtyCloseIntent::Application(window)
        } else {
            let _ = app.update(Message::CloseCard(card));
            DirtyCloseIntent::Card(card)
        };
        let _ = app.update(Message::DiscardAndCloseRepository(card));

        assert!(
            app.dialogs
                .dirty_repository_close
                .as_ref()
                .is_some_and(|close| close.card == card && close.intent == intent),
            "window close: {window_close}"
        );
        assert!(
            app.workspace.order().any(|candidate| candidate == card),
            "window close: {window_close}"
        );
        let runtime = repository_runtime(&app, card);
        assert!(runtime.blocks_navigation(), "window close: {window_close}");
        assert!(
            runtime.has_durability_warning(),
            "window close: {window_close}"
        );
        assert!(
            !runtime.can_abandon_unsaved_changes(),
            "window close: {window_close}"
        );
    }
}

/// The repository runtime installed on `card`.
pub(super) fn repository_runtime(app: &Cagents, card: CardId) -> &RepositoryRuntime {
    let Some(CardRuntime::Repository(runtime)) = app.cards.get(&card) else {
        panic!("card {card:?} must hold a repository runtime")
    };
    runtime
}

/// The repository runtime installed on `card`, for editing.
pub(super) fn repository_runtime_mut(app: &mut Cagents, card: CardId) -> &mut RepositoryRuntime {
    let Some(CardRuntime::Repository(runtime)) = app.cards.get_mut(&card) else {
        panic!("card {card:?} must hold a repository runtime")
    };
    runtime
}

/// Makes `cards` the whole durable workspace, focused on `focused`, and
/// rebuilds the workspace from it.
pub(super) fn install_workspace(
    app: &mut Cagents,
    cards: impl IntoIterator<Item = CardState>,
    focused: Option<CardId>,
) {
    app.durable = Arc::new(WorkspaceState {
        focused,
        cards: cards.into_iter().collect(),
        ..WorkspaceState::default()
    });
    app.workspace = Cagents::rebuild_workspace(&app.durable);
}

/// Shows the sidebar's panel fixture and returns its active worktree.
pub(super) fn install_panel(app: &mut Cagents) -> ActiveWorktreeKey {
    app.sidebar_model = sidebar::test_support::panel_model();
    app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
    app.sidebar_state.active_worktree().unwrap().clone()
}

/// The sidebar's source-control model, which must be bound.
pub(in crate::app) fn source_control(app: &Cagents) -> &SourceControlModel {
    app.sidebar_model.source_control.as_ref().unwrap()
}

/// Completes the source-control `operation` on `key`.
fn source_control_mutated(
    app: &mut Cagents,
    key: &ActiveWorktreeKey,
    operation: uuid::Uuid,
    report: Option<MutationReport>,
    committed: bool,
) {
    drop(app.update(Message::SourceControlMutated {
        key: key.clone(),
        operation,
        report,
        committed,
    }));
}

/// Installs a repository runtime with unsaved edits on `card`.
pub(super) fn insert_dirty_repository(app: &mut Cagents, card: CardId) {
    app.cards.insert(
        card,
        CardRuntime::Repository(Box::new(RepositoryRuntime::dirty_fixture(card))),
    );
}

/// An app whose focused card is a repository with unsaved edits.
fn dirty_repository_app() -> (Cagents, CardId) {
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    insert_dirty_repository(&mut app, card);
    (app, card)
}

/// Turns on the experiment that lists checkouts in the sidebar, leaving the
/// modes the test gave the sidebar as they are.
pub(super) fn offer_sidebar_checkouts(app: &mut Cagents) {
    app.settings
        .set_experiment(settings::Experiment::SidebarCheckouts, true);
    app.sidebar_state.withhold_checkouts(false);
}

/// Lets `app` save its settings to `settings.toml` in `directory`, and
/// returns that path.
fn writable_settings(app: &mut Cagents, directory: &Path) -> PathBuf {
    let path = directory.join("settings.toml");
    app.settings_path = Some(path.clone());
    app.settings_write_blocked = false;
    path
}

/// A key press for tests. Until a setter says otherwise, `modified_key` is
/// `key`, the physical key is unidentified, and there are no modifiers,
/// text or repeat.
#[derive(Clone)]
pub(in crate::app) struct KeyPress {
    key: keyboard::Key,
    modified_key: keyboard::Key,
    physical_key: keyboard::key::Physical,
    modifiers: keyboard::Modifiers,
    repeat: bool,
}

impl KeyPress {
    pub(in crate::app) fn new(key: keyboard::Key) -> Self {
        Self {
            modified_key: key.clone(),
            key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            modifiers: keyboard::Modifiers::empty(),
            repeat: false,
        }
    }

    pub(in crate::app) fn named(named: keyboard::key::Named) -> Self {
        Self::new(keyboard::Key::Named(named))
    }

    pub(in crate::app) fn character(character: &str) -> Self {
        Self::new(keyboard::Key::Character(character.into()))
    }

    /// The key the layout produces with the modifiers held, when it differs.
    pub(in crate::app) fn modified(mut self, character: &str) -> Self {
        self.modified_key = keyboard::Key::Character(character.into());
        self
    }

    pub(in crate::app) fn code(mut self, code: keyboard::key::Code) -> Self {
        self.physical_key = keyboard::key::Physical::Code(code);
        self
    }

    pub(in crate::app) fn modifiers(mut self, modifiers: keyboard::Modifiers) -> Self {
        self.modifiers = modifiers;
        self
    }

    /// Shift held when `shift`, nothing otherwise.
    pub(in crate::app) fn shift(self, shift: bool) -> Self {
        self.modifiers(if shift {
            keyboard::Modifiers::SHIFT
        } else {
            keyboard::Modifiers::empty()
        })
    }

    pub(in crate::app) fn repeat(mut self, repeat: bool) -> Self {
        self.repeat = repeat;
        self
    }

    pub(in crate::app) fn event(self) -> keyboard::Event {
        keyboard::Event::KeyPressed {
            key: self.key,
            modified_key: self.modified_key,
            physical_key: self.physical_key,
            location: keyboard::Location::Standard,
            modifiers: self.modifiers,
            text: None,
            repeat: self.repeat,
        }
    }

    /// The press of a character key with the text it types.
    pub(in crate::app) fn typing_event(self) -> keyboard::Event {
        let typed = match &self.modified_key {
            keyboard::Key::Character(character) => Some(character.clone()),
            _ => None,
        };
        let mut event = self.event();
        if let keyboard::Event::KeyPressed { text, .. } = &mut event {
            *text = typed;
        }
        event
    }

    pub(in crate::app) fn message(self, captured: bool) -> Message {
        Message::KeyEvent {
            event: self.event(),
            captured,
        }
    }
}

/// A headless `cosmic::Renderer`. With no graphics device it falls back
/// to tiny-skia, which needs neither a device nor a surface.
pub(super) fn headless_renderer() -> cosmic::Renderer {
    use cosmic::iced::advanced::renderer::Headless;
    use cosmic::iced::{Font, Pixels};

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("executor")
        .block_on(cosmic::Renderer::new(
            Font::default(),
            Pixels(14.0),
            Some("tiny-skia"),
        ))
        .expect("a headless renderer")
}

/// Every accessibility node `element` exposes when laid out within `size`.
pub(super) fn accessible_nodes<M>(
    element: &mut cosmic::Element<'_, M>,
    renderer: &cosmic::Renderer,
    size: iced::Size,
) -> Vec<iced_accessibility::A11yNode> {
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        renderer,
        &layout::Limits::new(iced::Size::ZERO, size),
    );
    let nodes =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    nodes
        .root()
        .iter()
        .chain(nodes.children())
        .cloned()
        .collect()
}

/// A screen reader, which hears what the frames of a view say by themselves.
pub(super) struct Listener {
    cache: cosmic::iced::runtime::user_interface::Cache,
    renderer: cosmic::Renderer,
    now: Instant,
}

impl Listener {
    pub(super) fn new() -> Self {
        Self {
            cache: Default::default(),
            renderer: headless_renderer(),
            now: Instant::now(),
        }
    }

    /// What it has been given to say once `element`, drawn over what came
    /// before it, has stood for `time`.
    pub(super) fn hears<M>(
        &mut self,
        element: cosmic::Element<'_, M>,
        time: Duration,
    ) -> Vec<String> {
        use cosmic::iced::{advanced::clipboard, mouse};
        let mut ui = cosmic::iced::runtime::UserInterface::build(
            element,
            CLICK_WINDOW,
            std::mem::take(&mut self.cache),
            &mut self.renderer,
        );
        let drawn = self.now;
        self.now += time;
        for frame in [drawn, self.now] {
            let _ = ui.update(
                &[iced::Event::Window(iced::window::Event::RedrawRequested(
                    frame,
                ))],
                mouse::Cursor::Unavailable,
                &mut self.renderer,
                &mut clipboard::Null,
                &mut Vec::new(),
            );
        }
        let nodes = ui.a11y_nodes(mouse::Cursor::Unavailable);
        self.cache = ui.into_cache();
        nodes
            .root()
            .iter()
            .chain(nodes.children())
            .map(|node| node.node())
            .filter(|node| node.live().is_some())
            .filter_map(|node| node.label().map(str::to_owned))
            .collect()
    }
}

/// Each focusable widget's bounds, by id.
struct FocusableBounds(HashMap<String, iced::Rectangle>);

impl cosmic::iced::advanced::widget::Operation for FocusableBounds {
    fn traverse(
        &mut self,
        visit: &mut dyn FnMut(&mut dyn cosmic::iced::advanced::widget::Operation),
    ) {
        visit(self);
    }

    fn focusable(
        &mut self,
        id: Option<&widget::Id>,
        bounds: iced::Rectangle,
        _: &mut dyn cosmic::iced::advanced::widget::operation::Focusable,
    ) {
        if let Some(id) = id {
            self.0.insert(id.to_string(), bounds);
        }
    }
}

/// Finds where the container with this ID is.
struct RegionBounds(widget::Id, Option<iced::Rectangle>);

impl cosmic::iced::advanced::widget::Operation for RegionBounds {
    fn traverse(
        &mut self,
        visit: &mut dyn FnMut(&mut dyn cosmic::iced::advanced::widget::Operation),
    ) {
        visit(self);
    }

    fn container(&mut self, id: Option<&widget::Id>, bounds: iced::Rectangle) {
        if id == Some(&self.0) {
            self.1 = Some(bounds);
        }
    }
}

/// The focused pane and a second pane copied from it, in a viewport wide
/// enough for both tabs.
fn two_tab_app() -> (Cagents, CardId, CardId) {
    let mut app = context_inspector_test_app(true);
    let first = app.workspace.focused().unwrap();
    let mut second = app.card_state(first).unwrap().clone();
    second.id = CardId::new();
    second.title = "Second".into();
    let second_id = second.id;
    Arc::make_mut(&mut app.durable).cards.push(second);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.workspace.resize_viewport(1600.0);
    app.cards.insert(second_id, CardRuntime::Loading);
    (app, first, second_id)
}

/// Delivers one pointer event to a fresh 1600 by 1200 frame of `app`,
/// reconciled against `tree` as `UserInterface::build` does. `pointer`
/// picks the event and cursor from the frame's focusable bounds, which are
/// returned with the app messages the frame published.
fn pointer_event(
    app: &Cagents,
    tree: &mut cosmic::iced::advanced::widget::Tree,
    renderer: &cosmic::Renderer,
    pointer: impl FnOnce(&HashMap<String, iced::Rectangle>) -> (iced::mouse::Event, iced::mouse::Cursor),
) -> (HashMap<String, iced::Rectangle>, Vec<Message>) {
    use cosmic::iced::advanced::{Layout, Shell, clipboard, layout, widget::tree::NAMED};
    use cosmic::iced::{Rectangle, Size};
    let window = Size::new(1600.0, 1200.0);
    let mut element = frame(app);
    NAMED.with(|named| *named.borrow_mut() = tree.take_all_named());
    tree.diff(element.as_widget_mut());
    iced::runtime::user_interface::restore_cached_named_states(tree);
    let node =
        element
            .as_widget_mut()
            .layout(tree, renderer, &layout::Limits::new(Size::ZERO, window));
    NAMED.with(|named| named.borrow_mut().clear());
    let mut bounds = FocusableBounds(HashMap::new());
    element
        .as_widget_mut()
        .operate(tree, Layout::new(&node), renderer, &mut bounds);
    let (event, cursor) = pointer(&bounds.0);
    let mut messages = Vec::new();
    element.as_widget_mut().update(
        tree,
        &iced::Event::Mouse(event),
        Layout::new(&node),
        cursor,
        renderer,
        &mut clipboard::Null,
        &mut Shell::new(&mut messages),
        &Rectangle::with_size(window),
    );
    let messages = messages
        .into_iter()
        .filter_map(|message| match message {
            cosmic::Action::App(message) => Some(message),
            _ => None,
        })
        .collect();
    (bounds.0, messages)
}

const CLICK_WINDOW: iced::Size = iced::Size::new(1600.0, 1200.0);

/// The start of `field` in the real window frame, popups included: a point
/// clear of the palette, which opens in the middle.
pub(super) fn field_start(app: &Cagents, field: &widget::Id) -> iced::Point {
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    let mut renderer = headless_renderer();
    let mut ui = UserInterface::build(frame(app), CLICK_WINDOW, Cache::new(), &mut renderer);
    let mut bounds = FocusableBounds(HashMap::new());
    ui.operate(&renderer, &mut bounds);
    let bounds = bounds
        .0
        .get(&field.to_string())
        .copied()
        .unwrap_or_else(|| panic!("{field} is in the window"));
    iced::Point::new(bounds.x + 6.0, bounds.center_y())
}

/// Clicks `at` in the real window frame, as the runtime delivers the
/// pointer, and applies what the click published, which it returns.
pub(super) fn click_at(app: &mut Cagents, at: iced::Point) -> Vec<Message> {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, mouse};
    let mut renderer = headless_renderer();
    let mut published = Vec::new();
    UserInterface::build(frame(app), CLICK_WINDOW, Cache::new(), &mut renderer).update(
        &[
            Event::Mouse(mouse::Event::CursorMoved { position: at }),
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ],
        mouse::Cursor::Available(at),
        &mut renderer,
        &mut clipboard::Null,
        &mut published,
    );
    let published: Vec<Message> = published
        .into_iter()
        .filter_map(|message| match message {
            cosmic::Action::App(message) => Some(message),
            _ => None,
        })
        .collect();
    for message in published.iter().cloned() {
        drop(app.update(message));
    }
    published
}

/// Clicks the start of `field`, first beneath the open palette and then
/// with it closed. Beneath the palette the click only closes it: the field
/// takes no focus, so nothing `reports` its focus, and `held` checks what
/// the app made of the click; with the palette closed the same click
/// reaches the field and does report it, which shows the first click
/// landed on it (#7397, #7895).
fn click_field_beneath_the_palette(
    app: &mut Cagents,
    field: &widget::Id,
    reports: impl Fn(&Message) -> bool,
    held: impl FnOnce(&Cagents),
) {
    let at = field_start(app, field);
    drop(app.update_palette(palette_ui::Action::Open));
    assert!(app.palette.is_open());
    let published = click_at(app, at);
    assert!(
        !published.iter().any(&reports),
        "{field} beneath the palette reported a focus it doesn't keep: {published:?}"
    );
    assert!(
        matches!(
            published.as_slice(),
            [Message::Palette(palette_ui::Action::Dismiss)]
        ),
        "the click beneath only closes the palette: {published:?}"
    );
    assert!(!app.palette.is_open(), "the click closes the palette");
    held(app);
    drop(app.update_palette(palette_ui::Action::Close));
    let published = click_at(app, at);
    assert!(
        published.iter().any(&reports),
        "the click reaches {field}: {published:?}"
    );
}

#[test]
fn repository_find_and_replace_beneath_the_palette_take_no_focus() {
    let (mut app, pane) = editing_repository_app();
    drop(app.workspace.resize_viewport(1600.0));
    drop(app.update(Message::Repository(RepositoryAction::OpenFind {
        card: pane,
    })));
    drop(
        app.update(Message::Repository(RepositoryAction::ToggleReplace {
            card: pane,
        })),
    );
    let find = repository_widget::find_focus_id(pane);
    let replace = repository_widget::replace_focus_id(pane);
    // A loaded file restores the keyboard to the last field used: Find,
    // which Open focused, not Replace, which no click under the palette
    // reached.
    click_field_beneath_the_palette(
        &mut app,
        &replace,
        |message| {
            matches!(
                message,
                Message::Repository(RepositoryAction::ReplaceInputFocus { .. })
            )
        },
        |app| {
            assert_eq!(
                repository_runtime(app, pane).loaded_focus_target(pane),
                Some(find.clone())
            )
        },
    );
    click_field_beneath_the_palette(
        &mut app,
        &find,
        |message| {
            matches!(
                message,
                Message::Repository(RepositoryAction::FindInputFocus { focused: true, .. })
            )
        },
        |app| assert!(!repository_runtime(app, pane).find_input_is_focused()),
    );
}

#[test]
fn a_checkouts_filter_beneath_the_palette_neither_opens_nor_takes_focus() {
    use crate::ui_controls::search_toggle::Event as Filter;
    let mut app = context_inspector_test_app(false);
    drop(app.open_worktrees());
    drop(app.workspace.resize_viewport(1600.0));
    drop(app.run_workspace_command(
        workspace_widget::GlobalShortcut::FindInPane,
        keyboard::Modifiers::empty(),
    ));
    // Left holding text, the filter shows as a field without being open.
    for event in [Filter::Input("fix".into()), Filter::Left] {
        drop(
            app.update(Message::WorktreesUi(crate::worktrees_ui::Action::Filter(
                event,
            ))),
        );
    }
    assert!(app.worktrees_ui.filter_shown());
    click_field_beneath_the_palette(
        &mut app,
        &widget::Id::new(crate::worktrees_ui::FILTER_ID),
        |message| {
            matches!(
                message,
                Message::WorktreesUi(crate::worktrees_ui::Action::Filter(Filter::Open))
            )
        },
        |_| {},
    );
}

/// An app whose focused pane is a browser, laid out in the window's frame.
#[cfg(target_os = "linux")]
pub(super) fn app_showing_a_page() -> (Cagents, CardId) {
    let (mut app, card) = super::browser_menu::tests::app_with_page();
    let page = Url::parse("https://example.test/").unwrap();
    app.card_state_mut(card).unwrap().kind = CardKind::Browser(crate::model::BrowserSession {
        id: crate::model::BrowserId::new(),
        current_url: page.clone(),
        history: vec![page],
        history_index: 0,
        scroll_x: 0.0,
        scroll_y: 0.0,
        fidelity: crate::model::BrowserRestoreFidelity::HistoryAndScroll,
    });
    drop(app.workspace.resize_viewport(1600.0));
    (app, card)
}

/// Gives the sidebar a project, which its search needs to be drawn.
#[cfg(target_os = "linux")]
pub(super) fn with_a_project(app: &mut Cagents) {
    app.sidebar_model
        .projects
        .push(sidebar::SidebarProject::new(
            crate::model::ProjectId::new(),
            crate::repository::RepositoryId(uuid::Uuid::new_v4()),
            "Project".into(),
            "/repo".into(),
            Vec::new(),
            Vec::new(),
        ));
}

/// Draws the window's frame with the keyboard in `control`, as a focus
/// operation leaves it, and applies what the frame's widgets report.
#[cfg(target_os = "linux")]
pub(super) fn draw_focused(app: &mut Cagents, control: Option<&widget::Id>) {
    use cosmic::iced::advanced::{clipboard, widget::operation::focusable};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, mouse, window};
    let mut renderer = headless_renderer();
    let mut published = Vec::new();
    let mut ui = UserInterface::build(frame(app), CLICK_WINDOW, Cache::new(), &mut renderer);
    if let Some(control) = control {
        ui.operate(&renderer, &mut focusable::focus::<()>(control.clone()));
    }
    let _ = ui.update(
        &[Event::Window(window::Event::RedrawRequested(
            std::time::Instant::now(),
        ))],
        mouse::Cursor::Unavailable,
        &mut renderer,
        &mut clipboard::Null,
        &mut published,
    );
    drop(ui);
    for message in published {
        if let cosmic::Action::App(
            message @ (Message::BrowserTyping { .. }
            | Message::BrowserDialog(_, browser_dialog::Action::Focused(_))),
        ) = message
        {
            drop(app.update(message));
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn the_browser_address_beneath_the_palette_takes_no_focus() {
    let (mut app, card) = app_showing_a_page();
    click_field_beneath_the_palette(
        &mut app,
        &card_control_id(card, "browser.address"),
        |message| {
            matches!(
                message,
                Message::BrowserTyping {
                    control: Some(ChromeControl::Address),
                    ..
                }
            )
        },
        |app| {
            assert!(matches!(
                app.cards.get(&card),
                Some(CardRuntime::Browser(browser)) if browser.typing.is_none()
            ));
        },
    );
}

#[test]
fn real_tab_header_drag_survives_repaint_and_cannot_activate_destination_close() {
    use cosmic::iced::advanced::widget::Tree;
    use cosmic::iced::{Point, mouse};
    let (mut app, first, second_id) = two_tab_app();
    drop(app.update_chrome(chrome_ui::Action::HoverTab(Some(second_id))));
    assert!(!app.workspace_inputs_blocked());
    let renderer = headless_renderer();
    let mut tree = Tree::empty();
    let mut origin = Point::ORIGIN;
    let mut destination = Point::ORIGIN;
    let mut dropped = false;
    for phase in 0..3 {
        let (_, messages) = pointer_event(&app, &mut tree, &renderer, |bounds| {
            if phase == 0 {
                origin = bounds[&app.card_header_widget_id(first).to_string()].center();
                destination = bounds[&card_control_id(second_id, "close").to_string()].center();
            }
            let point = if phase == 0 { origin } else { destination };
            let event = match phase {
                0 => mouse::Event::ButtonPressed(mouse::Button::Left),
                1 => mouse::Event::CursorMoved { position: point },
                _ => mouse::Event::ButtonReleased(mouse::Button::Left),
            };
            (event, mouse::Cursor::Available(point))
        });
        for message in messages {
            assert!(
                !matches!(message, Message::CloseCard(_)),
                "a title drag must not reach the destination close button"
            );
            dropped |= matches!(message, Message::Viewport { event: WorkspaceViewportEvent::Reordered { card, before: None }, .. } if card == first);
            drop(app.update(message));
        }
    }
    assert!(
        dropped,
        "actual title/tooltip/header composition must intercept the drag"
    );
    assert_eq!(
        app.workspace.order().collect::<Vec<_>>(),
        vec![second_id, first]
    );
}

/// Moving onto a neighbouring tab can deliver its entry before the old tab's
/// exit; that exit must not end the neighbour's hover.
#[test]
fn a_tab_exit_ends_only_its_own_hover() {
    let mut app = context_inspector_test_app(true);
    let (left, right) = (CardId::new(), CardId::new());
    drop(app.update_chrome(chrome_ui::Action::HoverTab(Some(left))));
    drop(app.update_chrome(chrome_ui::Action::UnhoverTab(right)));
    assert_eq!(app.chrome_ui.hovered_tab, Some(left));
    drop(app.update_chrome(chrome_ui::Action::UnhoverTab(left)));
    assert_eq!(app.chrome_ui.hovered_tab, None);
}

/// A pane tab hovered on its way down into the pane must not stay hovered:
/// the strip is a scrollable that withholds the cursor once it leaves, and a
/// stale hover drew the tab like the selected one, close button and all.
#[test]
fn tab_hover_ends_when_the_pointer_leaves_the_strip() {
    use cosmic::iced::advanced::widget::Tree;
    use cosmic::iced::{Point, mouse};
    let (mut app, first, second_id) = two_tab_app();
    assert_eq!(app.workspace.focused(), Some(first));
    let renderer = headless_renderer();
    let mut tree = Tree::empty();
    // Delivers one pointer event to a fresh frame, applies what it
    // publishes, and returns the centre of the second tab's title.
    let mut send = |app: &mut Cagents, event: mouse::Event, cursor: mouse::Cursor| {
        let (bounds, messages) = pointer_event(app, &mut tree, &renderer, |_| (event, cursor));
        let tab = bounds[&app.card_header_widget_id(second_id).to_string()].center();
        for message in messages {
            drop(app.update(message));
        }
        tab
    };
    let nowhere = mouse::Cursor::Unavailable;
    let over = send(&mut app, mouse::Event::CursorLeft, nowhere);
    let below = Point::new(over.x, over.y + 400.0);
    for (leave, cursor, how) in [
        (
            mouse::Event::CursorMoved { position: below },
            mouse::Cursor::Available(below),
            "moving down into the pane",
        ),
        (mouse::Event::CursorLeft, nowhere, "leaving the window"),
    ] {
        send(
            &mut app,
            mouse::Event::CursorMoved { position: over },
            mouse::Cursor::Available(over),
        );
        assert_eq!(app.chrome_ui.hovered_tab, Some(second_id));
        send(&mut app, leave, cursor);
        assert_eq!(app.chrome_ui.hovered_tab, None, "after {how}");
    }
}

/// The custom `widget::Id`s that name more than one node in `element`.
///
/// A custom id may name at most one node per frame: the pinned runtime
/// lifts every named node's state into one thread-local map keyed by name
/// before it diffs, gives it to the first widget that asks for that name,
/// and leaves any later claimant holding the `State::None` the lift left
/// behind. Nothing downstream can recover from that - the tag still
/// matches, so the node is never rebuilt, and the first draw downcasts a
/// stateless state and aborts the process.
///
/// A retained pane lifts its own named states into a private map, so a name
/// repeated across retained panes would not abort today. This still counts
/// every mounted node, retained or not: operations such as focus reach into
/// retained panes by id, where a repeated name is ambiguous.
///
/// Shared rather than written per surface, because every surface that
/// mounts ids from a list is exposed to the same invariant and a per-test
/// copy of the walk would drift from the runtime it is modelling.
fn widget_id_counts(element: &mut Element<'_, Message>) -> HashMap<String, usize> {
    use cosmic::iced::advanced::widget::Tree;
    use iced_accessibility::id::Internal;

    fn tally(tree: &Tree, out: &mut HashMap<String, usize>) {
        if let Some(widget::Id(Internal::Custom(_, name))) = &tree.id {
            *out.entry(name.to_string()).or_default() += 1;
        }
        for child in &tree.children {
            tally(child, out);
        }
    }

    let mut counts = HashMap::new();
    let mut tree = Tree::new(element.as_widget_mut());
    // Responsive constructs its descendants during layout. Counting only
    // Tree::new silently misses those controls and duplicate named states.
    let renderer = headless_renderer();
    let _layout = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &cosmic::iced::advanced::layout::Limits::new(
            cosmic::iced::Size::ZERO,
            cosmic::iced::Size::new(1600.0, 1200.0),
        ),
    );
    tally(&tree, &mut counts);
    counts
}

/// Lays out and draws `frames` frames of `app` the way the pinned runtime
/// does - lifting every named node's state, diffing, laying out, drawing -
/// asserting before each that no custom `widget::Id` names two nodes, and
/// applying `between(app, frame)` once the frame is drawn so the next one
/// sees a transition. The abort a duplicate id causes lives in `draw`, so
/// inspecting the view alone proves nothing; this is the one place every
/// surface that can mount two subtrees at once is driven through it.
fn draw_frames(app: &mut Cagents, frames: usize, mut between: impl FnMut(&mut Cagents, usize)) {
    use cosmic::iced::advanced::widget::{Tree, tree};
    use cosmic::iced::advanced::{Layout, layout, mouse, renderer};
    use cosmic::iced::{Rectangle, Size};

    let renderer = headless_renderer();
    let bounds = Size::new(1600.0, 1000.0);
    let mut state = Tree::empty();
    for frame in 0..frames {
        {
            let mut repeated = widget_id_counts(&mut app.view())
                .into_iter()
                .filter(|(_, count)| *count > 1)
                .map(|(name, _)| name)
                .collect::<Vec<_>>();
            repeated.sort();
            assert!(
                repeated.is_empty(),
                "frame {frame} mounts {repeated:?} more than once",
            );
        }

        let mut element = app.view();
        tree::NAMED.with(|named| {
            *named.borrow_mut() = state.take_all_named();
        });
        state.diff(element.as_widget_mut());
        iced::runtime::user_interface::restore_cached_named_states(&mut state);
        let node = element.as_widget_mut().layout(
            &mut state,
            &renderer,
            &layout::Limits::new(Size::ZERO, bounds),
        );
        tree::NAMED.with(|named| named.borrow_mut().clear());
        element.as_widget().draw(
            &state,
            &mut headless_renderer(),
            &cosmic::theme::active(),
            &renderer::Style::default(),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &Rectangle::with_size(bounds),
        );
        drop(node);
        drop(element);

        between(app, frame);
    }
}

/// Each pane's inspector toggle carries an id the application focuses it
/// by, and it moves between the floating corner and the open
/// inspector's header; the source-control and file panels carry
/// `sidebar.*` ids and are drawn by one inspector at a time. The pinned
/// runtime lifts every named node's state into one thread-local map keyed
/// by name before it diffs, gives it to the first widget that asks for
/// that name, and leaves any later claimant holding the `State::None` the
/// lift left behind, which the first draw downcasts, aborting the
/// process. So this lays out and draws every frame of two panes opening,
/// trading source control and collapsing, rather than only inspecting
/// the view.
#[test]
fn toggling_pane_inspectors_leaves_every_widget_id_naming_one_node() {
    let (mut app, card) = dirty_repository_app();
    install_panel(&mut app);
    app.context_sections
        .set_open(context_sections::Section::Workspace, true);
    // A second pane with an inspector of its own.
    drop(app.clone_focused_pane());
    let other = app.workspace.focused().unwrap();
    assert_ne!(card, other);
    draw_frames(&mut app, 7, |app, frame| match frame {
        0 => {
            let _ = app.update(Message::TogglePaneInspector(card));
        }
        1 => {
            let _ = app.update(Message::TogglePaneInspector(other));
        }
        2 => {
            app.settle_pane_inspectors();
            assert!(app.pane_shows_source_control(other));
            let _ = app.update(Message::FocusCard(card));
            assert!(app.pane_shows_source_control(card));
        }
        3 => {
            let _ = app.update(Message::TogglePaneInspector(card));
            assert!(
                !app.pane_inspectors.is_open(card) && app.pane_inspectors.is_visible(card),
                "the collapse leaves the panel mounted while the toggle waits to float"
            );
        }
        4 => app.settle_pane_inspectors(),
        _ => {
            let _ = app.update(Message::TogglePaneInspector(other));
        }
    });
}

/// The inspector's Files and Changes tabs mount the same file and source
/// control panels the rail mounts for the worktree it is bound to, with
/// the same `sidebar.*` ids on their controls. The rail and the inspector
/// are on screen together the whole time, so every tab switch is a frame
/// in which two subtrees could claim one id. Drawn rather than reasoned
/// about, because the abort is in `draw` and points at the wrong widget.
#[test]
fn inspector_sections_leave_every_widget_id_naming_one_node() {
    let (mut app, card) = dirty_repository_app();
    install_panel(&mut app);
    app.open_pane_inspector_now(card);
    assert!(
        sidebar::bound_source_control(&app.sidebar_model, &app.sidebar_state).is_some(),
        "the fixture binds a worktree, or the panels draw their empty chrome and prove nothing"
    );
    use context_sections::{Action, Section, WorkspaceView};
    let steps = [
        Action::Show(WorkspaceView::Files),
        Action::Show(WorkspaceView::SourceControl),
        Action::Toggle(Section::Work),
        Action::Toggle(Section::Workspace),
        Action::Show(WorkspaceView::Files),
        Action::Toggle(Section::Work),
    ];
    draw_frames(&mut app, steps.len(), |app, frame| {
        let _ = app.update(Message::ContextSection(steps[frame]));
    });
}

/// Channel rows carry a custom `widget::Id` keyed on the channel, and they
/// now appear, disappear and change rank from a daemon edge rather than
/// from a local click. Every such frame must still leave each id naming one
/// node, or the pinned runtime aborts the process on the next draw.
///
/// Two ways this could go wrong are worth drawing rather than reasoning
/// about: a row arriving while another leaves in the same frame, and a
/// reorder that moves a row past one already mounted. Both are laid out and
/// drawn here, because the failure is a panic inside `draw` that inspecting
/// the view cannot see.
#[test]
fn shared_channel_edges_leave_every_channel_id_naming_one_node() {
    let mut app = context_inspector_test_app(true);
    let project = crate::model::ProjectId::new();
    let repository = std::path::PathBuf::from("/repo/.git");
    app.sidebar_model
        .projects
        .push(sidebar::SidebarProject::new(
            project,
            crate::repository::RepositoryId(uuid::Uuid::new_v4()),
            "repo".into(),
            repository.clone(),
            Vec::new(),
            Vec::new(),
        ));
    app.sidebar_state.reveal_project(project);
    let older = crate::model::ChannelId::new();
    let newer = crate::model::ChannelId::new();
    let identity = uuid::Uuid::new_v4();
    let shared = |id, title: &str, ordinal| crate::workspace_model::ModelChannel {
        title_source: Default::default(),
        id,
        repository: repository.clone(),
        title: title.to_owned(),
        ordinal,
        checkout: None,
        internal: false,
        agent_title: None,
    };

    draw_frames(&mut app, 4, |app, frame| {
        let model = |channels| crate::workspace_model::WorkspaceModel {
            project_order: Vec::new(),
            browser_agents: Vec::new(),
            navigation_orders: Vec::new(),
            identity,
            sequence: frame as u64 + 1,
            projects: Vec::new(),
            channels,
            closed_projects: Vec::new(),
            views: Vec::new(),
            agents: Vec::new(),
        };
        match frame {
            // One adopted row.
            0 => {
                let _ =
                    app.apply_workspace_model_update(workspace_model_sync::test_server::connected(
                        model(vec![shared(older, "older", 1)]),
                    ));
            }
            // A second row arrives above the first, so the mounted row is
            // pushed down past a newly mounted one.
            1 => {
                let _ = app.apply_workspace_model_update(workspace_model_sync::ModelUpdate::Read(
                    model(vec![shared(older, "older", 1), shared(newer, "newer", 2)]),
                ));
            }
            // One leaves while the other is reranked past where it was, in
            // a single update.
            _ => {
                let _ = app.apply_workspace_model_update(workspace_model_sync::ModelUpdate::Read(
                    model(vec![shared(newer, "newer", 9)]),
                ));
            }
        }
        app.refresh_sidebar_channels();
    });

    // The rows really were mounted, or the walk above proved nothing.
    assert_eq!(
        app.sidebar_model.projects[0]
            .channels
            .iter()
            .map(|row| row.id)
            .collect::<Vec<_>>(),
        vec![newer],
        "the departed channel is gone and the survivor kept its identity"
    );
}

pub(super) fn settle_settings_task(app: &mut Cagents, task: Task<Message>) {
    current_thread_runtime().block_on(async {
        let mut pending = VecDeque::from([task]);
        while let Some(task) = pending.pop_front() {
            let Some(mut stream) = iced::runtime::task::into_stream(task) else {
                continue;
            };
            while let Some(action) = stream.next().await {
                match action {
                    iced::runtime::Action::Output(cosmic::Action::App(
                        message @ Message::SettingsSaved { .. },
                    )) => drop(app.update(message)),
                    // A reset goes on from here to its own save.
                    iced::runtime::Action::Output(cosmic::Action::App(
                        message @ Message::SettingsCopyKept(_),
                    )) => pending.push_back(app.update(message)),
                    _ => {}
                }
            }
        }
    });
}

#[test]
fn a_window_view_saves_each_open_inspector_and_reads_one_from_before_them() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(true);
    writable_settings(&mut app, directory.path());
    let card = app.workspace.focused().unwrap();
    app.open_pane_inspector_now(card);
    let view = app.capture_window_view();
    assert_eq!(view.open_inspectors, Some(vec![card]));
    assert!(
        view.context_inspector_open,
        "an older version reads the focused pane's as the window's"
    );

    assert_eq!(
        view.inspector_choices,
        Some(pane_inspector::Choices {
            opened: vec![card],
            closed: Vec::new(),
        })
    );

    let mut json = serde_json::to_value(&view).unwrap();
    let read: WindowView = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(read.open_inspectors, Some(vec![card]));
    assert_eq!(read.inspector_choices, view.inspector_choices);
    // A view saved while inspectors were closed until opened keeps no
    // choices; its open ones read back as opened.
    json.as_object_mut().unwrap().remove("inspector_choices");
    let unchosen: WindowView = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(unchosen.inspector_choices, None);
    assert_eq!(unchosen.open_inspectors, Some(vec![card]));
    // A view saved before each pane had its own inspector.
    json.as_object_mut().unwrap().remove("open_inspectors");
    let legacy: WindowView = serde_json::from_value(json).unwrap();
    assert_eq!(legacy.open_inspectors, None);
    let mut inspectors = pane_inspector::PaneInspectors::restore(
        legacy.open_inspectors,
        legacy.context_inspector_open,
    );
    inspectors.sync(
        &[card],
        Some(card),
        |_| pane_inspector::Availability::Available,
        |_| false,
        |_| true,
    );
    assert!(inspectors.is_open(card));
}

#[test]
fn out_of_order_settings_saves_and_acknowledgments_preserve_latest_edits() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let path = writable_settings(&mut app, directory.path());
    app.settings.terminal_font_size = 18.0;
    let older = app.capture_settings_save().unwrap();
    app.settings.terminal_font_size = 20.0;
    let newer = app.capture_settings_save().unwrap();
    let newer_ack = newer.run().unwrap();
    let older_ack = older.run().unwrap();
    app.acknowledge_settings_save(newer_ack);
    app.settings.terminal_font_size = 22.0;
    app.acknowledge_settings_save(older_ack);
    assert_eq!(settings::load(&path).unwrap().terminal_font_size, 20.0);
    assert_eq!(app.settings.terminal_font_size, 22.0);
    app.save_settings_now().unwrap();
    assert_eq!(settings::load(&path).unwrap().terminal_font_size, 22.0);
}

#[test]
fn reverting_an_edit_before_save_acknowledgment_persists_the_revert() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let path = writable_settings(&mut app, directory.path());
    let original = app.settings.terminal_font_size;
    app.settings.terminal_font_size = 18.0;
    let first = app.capture_settings_save().unwrap();
    app.settings.terminal_font_size = original;
    let second = app.capture_settings_save().unwrap();
    let first_ack = first.run().unwrap();
    let second_ack = second.run().unwrap();
    app.acknowledge_settings_save(second_ack);
    app.acknowledge_settings_save(first_ack);
    assert_eq!(settings::load(&path).unwrap().terminal_font_size, original);
}

#[test]
fn settings_autosave_rejects_stale_debounce_and_flushes_each_valid_field() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let path = writable_settings(&mut app, directory.path());
    let field = SettingsField::TerminalFontFamily;
    let _ = app.queue_setting_input(field, "Fira".into());
    let stale = app.settings_ui.generation;
    let _ = app.queue_setting_input(field, "Fira Code".into());
    let latest = app.settings_ui.generation;
    let _ = app.autosave_setting(field, stale);
    assert!(!path.exists());
    assert!(app.settings.terminal_font_family.is_empty());
    let task = app.autosave_setting(field, latest);
    settle_settings_task(&mut app, task);
    assert_eq!(
        settings::load(&path).unwrap().terminal_font_family,
        "Fira Code"
    );
    let _ = app.update(Message::Sidebar(SidebarAction::OpenSettings));
    let pane = app.utility_card(&CardKind::Settings).unwrap();
    let _ = app.queue_setting_input(SettingsField::ManagedWorktreeDirectory, "../trees/".into());
    // Closing the pane commits the draft still waiting out its debounce.
    let _ = app.update(Message::CloseCard(pane));
    let task = app.update(Message::CommitClose(pane));
    assert!(app.settings_ui.pending.is_empty());
    settle_settings_task(&mut app, task);
    assert_eq!(
        settings::load(&path).unwrap().managed_worktree_directory,
        "../trees/"
    );
}

#[test]
fn settings_releasing_a_conflict_retries_the_other_rows_refused_draft() {
    let mut app = context_inspector_test_app(false);
    let chord = app.settings.keyboard_shortcuts.command_palette[0].clone();
    let field = SettingsField::ShortcutToggleProjects;
    drop(app.apply_setting_input(field, chord.clone()));
    assert!(app.settings_ui.invalid.contains_key(&field));
    drop(app.apply_setting_input(SettingsField::ShortcutCommandPalette, String::new()));
    assert!(app.settings_ui.invalid.is_empty());
    assert_eq!(app.settings.keyboard_shortcuts.toggle_projects, [chord]);
    assert!(app.settings.keyboard_shortcuts.command_palette.is_empty());
}

#[test]
fn invalid_autosaved_draft_survives_dismissal_and_other_valid_edits() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let path = writable_settings(&mut app, directory.path());
    app.save_settings_now().unwrap();
    let before = std::fs::read(&path).unwrap();
    let field = SettingsField::ShortcutNewTerminal;
    let _ = app.queue_setting_input(field, "Ctrl+".into());
    let _ = app.autosave_setting(field, app.settings_ui.generation);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let task = app.apply_setting_input(SettingsField::TerminalFontSize, "18".into());
    settle_settings_task(&mut app, task);
    assert!(matches!(
        app.settings_ui.feedback,
        Some(SettingsFeedback::Invalid)
    ));
    let _ = app.update(Message::Sidebar(SidebarAction::OpenSettings));
    let pane = app.utility_card(&CardKind::Settings).unwrap();
    let _ = app.update(Message::CloseCard(pane));
    let _ = app.update(Message::CommitClose(pane));
    let _ = app.update(Message::Sidebar(SidebarAction::OpenSettings));
    assert_ne!(app.utility_card(&CardKind::Settings), Some(pane));
    assert_eq!(
        app.settings_ui
            .draft
            .shortcut_value(workspace_widget::GlobalShortcut::NewTerminal)
            .unwrap(),
        "Ctrl+"
    );
    assert_eq!(
        settings::load(&path).unwrap().keyboard_shortcuts,
        KeyboardShortcuts::default()
    );
    assert_eq!(settings::load(&path).unwrap().terminal_font_size, 18.0);
}

fn open_settings_panes(app: &Cagents) -> Vec<CardId> {
    app.durable
        .cards
        .iter()
        .filter(|card| card.existence.is_open() && card.kind == CardKind::Settings)
        .map(|card| card.id)
        .collect()
}

#[test]
fn settings_open_as_one_live_pane_that_reopening_focuses() {
    let mut app = context_inspector_test_app(true);
    let terminal = app.durable.cards[0].id;
    let _ = app.update(Message::Sidebar(SidebarAction::OpenSettings));
    let [pane] = open_settings_panes(&app)[..] else {
        panic!("opening settings adds exactly one pane");
    };
    assert_eq!(app.workspace.focused(), Some(pane));
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), [terminal, pane]);
    assert!(matches!(app.cards.get(&pane), Some(CardRuntime::Settings)));
    let state = app.card_state(pane).unwrap();
    assert_eq!(state.title, "Settings");
    assert_eq!(*app.residency(pane), Residency::Hot);
    assert!(
        app.lifecycle.state(pane).is_none(),
        "a settings pane never enters the hibernation budget"
    );
    // A pane, not a dialog: the terminal beside it keeps its keystrokes.
    assert!(!app.modal_is_open());
    assert!(!app.workspace_inputs_blocked());
    assert_eq!(
        app.card_keyboard_focus(pane).to_string(),
        crate::settings_widgets::search_id().to_string()
    );

    let _ = app.update(Message::FocusCard(terminal));
    assert_eq!(app.workspace.focused(), Some(terminal));
    let _ = app.update(Message::Sidebar(SidebarAction::OpenSettings));
    assert_eq!(open_settings_panes(&app), [pane]);
    assert_eq!(app.workspace.focused(), Some(pane));

    // Neither a clone nor a second request makes another copy.
    let _ = app.clone_focused_pane();
    assert_eq!(open_settings_panes(&app), [pane]);
    assert_eq!(app.workspace.order().count(), 2);
}

#[test]
fn leaving_the_settings_pane_commits_its_pending_drafts() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(true);
    let path = writable_settings(&mut app, directory.path());
    let terminal = app.durable.cards[0].id;
    let _ = app.update(Message::Sidebar(SidebarAction::OpenSettings));
    let _ = app.update(Message::SettingsDraftChanged {
        field: SettingsField::TerminalFontFamily,
        value: "Fira Code".into(),
    });
    assert!(!app.settings_ui.pending.is_empty());
    // Unrelated work while the pane keeps focus leaves the draft pending.
    let _ = app.update(Message::SelectSettingsCategory(SettingsCategory::Terminal));
    assert!(!app.settings_ui.pending.is_empty());

    let task = app.update(Message::FocusCard(terminal));
    assert!(app.settings_ui.pending.is_empty());
    assert_eq!(app.settings.terminal_font_family, "Fira Code");
    settle_settings_task(&mut app, task);
    assert_eq!(
        settings::load(&path).unwrap().terminal_font_family,
        "Fira Code"
    );
}

#[test]
fn dropping_the_window_saves_settings_drafts_still_debouncing() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let path = writable_settings(&mut app, directory.path());
    let _ = app.queue_setting_input(SettingsField::TerminalFontFamily, "Iosevka".into());
    drop(app);
    assert_eq!(
        settings::load(&path).unwrap().terminal_font_family,
        "Iosevka"
    );
}

#[test]
fn a_dialog_over_the_settings_pane_withholds_edits_behind_it() {
    let mut app = context_inspector_test_app(false);
    let _ = app.update(Message::Sidebar(SidebarAction::OpenSettings));
    app.settings_ui.reset_confirm = true;
    let before = app.settings_ui.draft.clone();
    let _ = app.update(Message::SettingsDraftChanged {
        field: SettingsField::TerminalFontFamily,
        value: "typed at the dialog".into(),
    });
    let _ = app.update(Message::SettingsSearchChanged("typed".into()));
    assert_eq!(app.settings_ui.draft, before);
    assert!(app.settings_ui.search.is_empty());
    assert!(app.settings_ui.pending.is_empty());
}

#[test]
fn asking_for_settings_while_its_pane_closes_brings_it_back() {
    let mut app = context_inspector_test_app(true);
    let _ = app.update(Message::Sidebar(SidebarAction::OpenSettings));
    let closing = app.utility_card(&CardKind::Settings).unwrap();
    let _ = app.request_card_removal(closing);
    let _ = app.update(Message::Sidebar(SidebarAction::OpenSettings));
    assert_eq!(open_settings_panes(&app), [closing], "still mid-close");
    let _ = app.update(Message::CommitClose(closing));
    let [reopened] = open_settings_panes(&app)[..] else {
        panic!("the request survives the close");
    };
    assert_ne!(reopened, closing);
    assert_eq!(app.workspace.focused(), Some(reopened));
    assert!(app.reopen_utility.is_none());
}

#[test]
fn a_restored_snapshot_keeps_one_settings_pane() {
    let panes: Vec<_> = (0..2)
        .map(|_| {
            let mut pane = terminal_card_state();
            pane.kind = CardKind::Settings;
            pane
        })
        .collect();
    let (first, second) = (panes[0].id, panes[1].id);
    let mut state = WorkspaceState {
        focused: Some(second),
        cards: panes.into(),
        ..WorkspaceState::default()
    };
    retire_duplicate_utility_cards(&mut state);
    assert!(state.cards[0].existence.is_open());
    assert!(!state.cards[1].existence.is_open());
    assert_eq!(state.focused, Some(first));
}

/// Only a change the person made is reported as saved, until they turn to
/// another page.
#[test]
fn settings_report_a_save_after_a_change_and_not_before() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    writable_settings(&mut app, directory.path());
    let task = app.save_settings_task(false);
    settle_settings_task(&mut app, task);
    assert!(app.settings_ui.feedback.is_none(), "window state was saved");

    let task = app.apply_setting_input(SettingsField::TerminalFontSize, "18".into());
    assert!(matches!(
        app.settings_ui.feedback,
        Some(SettingsFeedback::Pending)
    ));
    settle_settings_task(&mut app, task);
    assert!(matches!(
        app.settings_ui.feedback,
        Some(SettingsFeedback::Saved)
    ));

    drop(app.update(Message::SelectSettingsCategory(
        SettingsCategory::Appearance,
    )));
    assert!(app.settings_ui.feedback.is_none());

    // An answer about a project is a change like any other.
    let task = app.update(Message::TrustProject {
        project: "/cagents-fixture/project".into(),
        trusted: true,
    });
    settle_settings_task(&mut app, task);
    assert!(matches!(
        app.settings_ui.feedback,
        Some(SettingsFeedback::Saved)
    ));
}

#[test]
fn restored_settings_pane_is_live_without_a_lifecycle_slot() {
    let mut app = context_inspector_test_app(false);
    let mut pane = terminal_card_state();
    pane.kind = CardKind::Settings;
    pane.title = "Settings".into();
    let id = pane.id;
    install_workspace(&mut app, vec![pane], Some(id));
    let _ = app.initialize_runtimes();
    assert!(matches!(app.cards.get(&id), Some(CardRuntime::Settings)));
    assert_eq!(*app.residency(id), Residency::Hot);
    assert!(app.lifecycle.state(id).is_none());
    // Retrying a pane that cannot fail only reinstalls it.
    app.cards.insert(id, CardRuntime::Failed("fixture".into()));
    let _ = app.update(Message::RetryCard(id));
    assert!(matches!(app.cards.get(&id), Some(CardRuntime::Settings)));
    assert!(app.lifecycle.state(id).is_none());
}

#[test]
fn corrupt_settings_protection_retains_save_error_and_reset_cancels_pending_drafts() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.toml");
    std::fs::write(&path, "not valid toml").unwrap();
    let mut app = context_inspector_test_app(false);
    app.settings_path = Some(path.clone());
    let task = app.apply_setting_input(SettingsField::TerminalFontSize, "18".into());
    settle_settings_task(&mut app, task);
    assert!(matches!(
        app.settings_ui.feedback,
        Some(SettingsFeedback::Error(_))
    ));
    let _ = app.queue_setting_input(SettingsField::TerminalFontFamily, "Unfinished".into());
    let stale = app.settings_ui.generation;
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "not valid toml");
    assert!(matches!(
        app.settings_ui.feedback,
        Some(SettingsFeedback::Error(_))
    ));
    let task = app.reset_settings();
    settle_settings_task(&mut app, task);
    let _ = app.autosave_setting(SettingsField::TerminalFontFamily, stale);
    assert_eq!(settings::load(&path).unwrap(), AppSettings::default());
    let copy = settings_copies(directory.path());
    assert_eq!(copy.len(), 1, "{copy:?}");
    assert_eq!(
        std::fs::read_to_string(directory.path().join(&copy[0])).unwrap(),
        "not valid toml"
    );
}

/// The names of the copies of settings.toml kept in `directory`.
fn settings_copies(directory: &Path) -> Vec<String> {
    std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("settings.toml.bak-"))
        .collect()
}

#[test]
fn a_reset_says_where_the_replaced_settings_are_kept() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let path = writable_settings(&mut app, directory.path());
    let written = "schema_version = 3\nui_scale = 1.25\n# mine\n";
    std::fs::write(&path, written).unwrap();
    let task = app.reset_settings();
    settle_settings_task(&mut app, task);

    let copies = settings_copies(directory.path());
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert_eq!(
        std::fs::read_to_string(directory.path().join(&copies[0])).unwrap(),
        written
    );
    assert!(app.notices.has(NoticeKey::SettingsReset));
    assert!(
        app.notices
            .recent()
            .any(|logged| logged.notice.message.contains(&copies[0])),
        "the notice names the copy"
    );
}

#[test]
fn a_reset_that_cannot_keep_a_copy_changes_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let path = writable_settings(&mut app, directory.path());
    app.settings.terminal_font_size = 20.0;
    // A directory in the file's place can be neither copied nor replaced.
    std::fs::create_dir(&path).unwrap();
    let task = app.reset_settings();
    settle_settings_task(&mut app, task);
    assert_eq!(app.settings.terminal_font_size, 20.0);
    assert_eq!(app.settings_persistence.save_generation, 0);
    assert!(app.notices.has(NoticeKey::SettingsReset));
    assert!(path.is_dir());
}

/// Delivers what the window's watch reads from its settings file.
fn read_settings_file(app: &mut Cagents) -> Task<Message> {
    let read = settings::read_file(app.settings_path.as_ref().unwrap());
    let generation = app.settings_persistence.ack_generation;
    drop(app.update(Message::SettingsFileChecked {
        generation,
        problem: read.problem,
    }));
    read.settings.map_or_else(Task::none, |settings| {
        app.update(Message::SharedPreferencesObserved {
            generation,
            settings: Box::new(settings),
        })
    })
}

#[test]
fn a_hand_edit_reaches_an_open_window_and_survives_its_next_save() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let path = writable_settings(&mut app, directory.path());
    app.save_settings_now().unwrap();
    // Text waiting in the pane is not lost to the file.
    drop(app.queue_setting_input(SettingsField::TerminalFontFamily, "Half ty".into()));

    let mut edited = settings::load(&path).unwrap();
    edited.terminal_font_size = 18.0;
    edited.keyboard_shortcuts.new_terminal = vec!["Ctrl+Alt+T".into()];
    settings::save(&path, &edited).unwrap();
    let saves = app.settings_persistence.save_generation;
    drop(read_settings_file(&mut app));
    assert_eq!(app.settings.terminal_font_size, 18.0);
    assert_eq!(
        app.settings_persistence.save_generation, saves,
        "taking the file's settings saves nothing back"
    );
    assert_eq!(
        app.settings_ui
            .draft
            .shortcut_value(workspace_widget::GlobalShortcut::NewTerminal),
        Some("Ctrl+Alt+T")
    );
    assert!(
        app.settings_ui
            .pending
            .contains_key(&SettingsField::TerminalFontFamily)
    );

    let task = app.apply_setting_input(SettingsField::PanesSideBySide, "4".into());
    settle_settings_task(&mut app, task);
    let saved = settings::load(&path).unwrap();
    assert_eq!(saved.terminal_font_size, 18.0);
    assert_eq!(saved.panes_side_by_side, 4);
    assert_eq!(
        saved.keyboard_shortcuts.new_terminal,
        edited.keyboard_shortcuts.new_terminal
    );
}

#[test]
fn a_broken_hand_edit_changes_nothing_is_said_once_and_clears_when_mended() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let path = writable_settings(&mut app, directory.path());
    app.settings.terminal_font_size = 20.0;
    app.save_settings_now().unwrap();
    let before = app.settings.clone();
    let good = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, format!("{good}\nbroken =\n")).unwrap();
    drop(read_settings_file(&mut app));
    assert_eq!(app.settings, before);
    let line = format!("Line {}: ", good.lines().count() + 2);
    let standing: Vec<_> = app
        .notices
        .recent()
        .filter(|logged| logged.notice.key == Some(NoticeKey::SettingsFile))
        .map(|logged| logged.notice.details.clone().unwrap())
        .collect();
    assert_eq!(standing.len(), 1);
    assert!(standing[0].starts_with(&line), "{standing:?}");

    // Read again unchanged, it is not said again to someone who put it away.
    app.notices.resolve(NoticeKey::SettingsFile);
    drop(read_settings_file(&mut app));
    assert!(!app.notice_stands(NoticeKey::SettingsFile));

    // A change made meanwhile can't be saved, and is once the file is mended.
    let task = app.apply_setting_input(SettingsField::PanesSideBySide, "4".into());
    settle_settings_task(&mut app, task);
    assert!(app.settings_ui.save_error.is_some());
    let mended = settings::AppSettings {
        ui_scale: 1.25,
        ..Default::default()
    };
    std::fs::remove_file(&path).unwrap();
    settings::save(&path, &mended).unwrap();
    let task = read_settings_file(&mut app);
    settle_settings_task(&mut app, task);
    assert!(app.settings_ui.save_error.is_none());
    assert_eq!(app.settings.ui_scale, 1.25);
    assert_eq!(app.settings.panes_side_by_side, 4);
    let saved = settings::load(&path).unwrap();
    assert_eq!(saved.ui_scale, 1.25);
    assert_eq!(saved.panes_side_by_side, 4);
}

/// A window that started on a file it could not read shows defaults and saves
/// nothing, until the file is mended.
#[test]
fn mending_the_file_a_window_could_not_start_from_brings_its_settings_back() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let path = writable_settings(&mut app, directory.path());
    app.settings_write_blocked = true;
    std::fs::write(&path, "broken").unwrap();
    drop(read_settings_file(&mut app));
    assert!(app.settings_write_blocked);
    assert!(app.notice_stands(NoticeKey::SettingsFile));
    std::fs::write(&path, "schema_version = 3\nterminal_font_size = 18.0\n").unwrap();
    drop(read_settings_file(&mut app));
    assert!(!app.settings_write_blocked);
    assert!(!app.notice_stands(NoticeKey::SettingsFile));
    assert_eq!(app.settings.terminal_font_size, 18.0);
}

/// One value that can't be used costs that setting alone, which keeps what
/// the window had rather than falling to its default.
#[test]
fn a_value_that_cannot_be_used_leaves_that_setting_as_the_window_has_it() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let path = writable_settings(&mut app, directory.path());
    app.settings.panes_side_by_side = 4;
    app.save_settings_now().unwrap();
    std::fs::write(
        &path,
        "schema_version = 3\npanes_side_by_side = 12\nterminal_font_size = 18.0\n",
    )
    .unwrap();
    drop(read_settings_file(&mut app));
    assert_eq!(app.settings.panes_side_by_side, 4);
    assert_eq!(app.settings.terminal_font_size, 18.0);
    assert!(app.notice_stands(NoticeKey::SettingsFile));
}

/// What agents may do reaches a window from the file exactly as a window
/// started on it would read it, and opens no way around a refused value.
#[test]
fn a_reload_gives_agents_no_more_than_a_start_does() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let path = writable_settings(&mut app, directory.path());
    app.save_settings_now().unwrap();
    std::fs::write(
        &path,
        "schema_version = 3\n\n[chat_permission_modes]\nclaude = \"bypassPermissions\"\n\n\
         [new_agents.permission_modes]\nclaude = \"bypassPermissions\"\n",
    )
    .unwrap();
    drop(read_settings_file(&mut app));
    let started = settings::load(&path).unwrap();
    assert_eq!(
        app.settings.chat_permission_modes,
        started.chat_permission_modes
    );
    assert_eq!(app.settings.new_agents, started.new_agents);

    // A mode no agent has is refused by both, and grants nothing.
    std::fs::write(
        &path,
        "schema_version = 3\n\n[chat_permission_modes]\nclaude = 7\n",
    )
    .unwrap();
    let held = app.settings.chat_permission_modes.clone();
    drop(read_settings_file(&mut app));
    assert_eq!(app.settings.chat_permission_modes, held);
    assert!(app.notice_stands(NoticeKey::SettingsFile));
    assert!(
        settings::load(&path)
            .unwrap()
            .chat_permission_modes
            .is_empty()
    );
}

/// A default that skips approvals and was made at the desk is for this
/// computer's windows alone. Read from the file, taken into another window
/// with changes of its own and saved again, it reaches no further.
#[test]
fn a_reload_keeps_a_default_that_skips_approvals_with_this_computers_windows() {
    use crate::agent::Provider;
    use cagents::new_agents::Defaults;
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let path = writable_settings(&mut app, directory.path());
    app.save_settings_now().unwrap();
    let mut other = settings::load(&path).unwrap();
    other.make_default_permission_mode(Provider::Claude, "bypassPermissions");
    other.sidebar_titles = settings::SidebarTitles::OneLine;
    settings::save(&path, &other).unwrap();

    // Not saved yet when the file is read.
    app.settings.make_default_model(Provider::Codex, None, None);
    app.settings
        .make_default_permission_mode(Provider::Codex, "readOnly");
    drop(read_settings_file(&mut app));
    assert_eq!(
        app.settings.sidebar_titles,
        settings::SidebarTitles::OneLine
    );
    app.save_settings_now().unwrap();
    for settings in [&app.settings, &settings::load(&path).unwrap()] {
        assert_eq!(
            Defaults::of(settings).chosen_permission_mode(Provider::Claude),
            Some("bypassPermissions")
        );
        let elsewhere = Defaults::elsewhere(settings);
        assert_eq!(elsewhere.chosen_permission_mode(Provider::Claude), None);
        assert!(!elsewhere.sets_permission_mode(Provider::Claude));
        assert_eq!(
            elsewhere.chosen_permission_mode(Provider::Codex),
            Some("readOnly")
        );
    }
}

/// Saves asked for by a new window or an update report elsewhere than a
/// changed setting does, and their failure must not stop the window from
/// following its file.
#[test]
fn a_failed_save_leaves_the_window_following_its_file_and_drops_its_reset() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let path = writable_settings(&mut app, directory.path());
    app.save_settings_now().unwrap();
    std::fs::write(&path, "broken").unwrap();
    assert!(app.capture_settings_save().unwrap().run().is_err());
    drop(read_settings_file(&mut app));
    assert!(app.notice_stands(NoticeKey::SettingsFile));

    // A reset that could not be written is over; what is saved next goes into
    // the mended file rather than replacing it.
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    app.settings.terminal_font_size = 20.0;
    let task = app.reset_settings_keeping(None);
    settle_settings_task(&mut app, task);
    assert_eq!(app.settings.terminal_font_size, 20.0, "nothing was reset");
    assert!(app.settings_ui.feedback.is_none(), "nothing is being saved");
    app.settings.terminal_font_size = AppSettings::default().terminal_font_size;
    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, "schema_version = 3\nterminal_font_size = 18.0\n").unwrap();
    app.settings.ui_scale = 1.25;
    app.save_settings_now().unwrap();
    let saved = settings::load(&path).unwrap();
    assert_eq!(saved.terminal_font_size, 18.0);
    assert_eq!(saved.ui_scale, 1.25);
    assert!(settings_copies(directory.path()).is_empty());
}

/// A setting changed after a reset failed, but before the window heard so, is
/// saved among the settings the person had, not among defaults.
#[test]
fn a_save_that_overtakes_a_failed_reset_writes_no_defaults() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let path = writable_settings(&mut app, directory.path());
    app.settings.terminal_font_size = 20.0;
    app.save_settings_now().unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    drop(app.reset_settings_keeping(None));
    // The reset's own save, whose answer the window has yet to hear.
    app.settings_persistence.mark_reset_pending();
    let reset = app.capture_settings_save().unwrap();
    let generation = reset.generation;
    let failed = reset.run();
    assert!(failed.is_err());

    std::fs::remove_dir(&path).unwrap();
    app.settings.ui_scale = 1.25;
    let overtaking = app.capture_settings_save().unwrap();
    let overtaking = Message::SettingsSaved {
        generation: overtaking.generation,
        result: overtaking.run(),
    };
    let saved = settings::load(&path).unwrap();
    assert_eq!((saved.terminal_font_size, saved.ui_scale), (20.0, 1.25));

    drop(app.update(overtaking));
    drop(app.update(Message::SettingsSaved {
        generation,
        result: failed,
    }));
    assert_eq!(app.settings.terminal_font_size, 20.0);
    assert_eq!(app.settings.ui_scale, 1.25);
    app.save_settings_now().unwrap();
    assert_eq!(settings::load(&path).unwrap().terminal_font_size, 20.0);
}

#[test]
fn a_reset_that_was_made_is_not_undone_when_the_save_after_it_fails() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let path = writable_settings(&mut app, directory.path());
    app.settings.terminal_font_size = 20.0;
    app.save_settings_now().unwrap();
    let default = AppSettings::default().terminal_font_size;
    drop(app.reset_settings_keeping(None));
    app.settings_persistence.mark_reset_pending();
    let reset = app.capture_settings_save().unwrap();
    app.settings.ui_scale = 1.25;
    let later = app.capture_settings_save().unwrap();
    let reset = Message::SettingsSaved {
        generation: reset.generation,
        result: reset.run(),
    };
    assert_eq!(settings::load(&path).unwrap().terminal_font_size, default);
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    let later = Message::SettingsSaved {
        generation: later.generation,
        result: later.run(),
    };

    // Both answers reach the window only now.
    drop(app.update(reset));
    let said = app
        .status
        .iter()
        .chain(app.notices.recent().map(|entry| &entry.notice))
        .map(|notice| notice.message.to_string())
        .collect::<Vec<_>>();
    assert!(
        said.iter().any(|said| said.starts_with("Settings reset.")),
        "{said:?}"
    );
    drop(app.update(later));
    assert_eq!(app.settings.terminal_font_size, default);
    assert_eq!(app.settings.ui_scale, 1.25);
}

#[test]
fn a_custom_terminal_theme_added_by_hand_can_be_chosen_without_a_restart() {
    use crate::terminal::TerminalTheme;
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let path = writable_settings(&mut app, directory.path());
    app.save_settings_now().unwrap();
    let palette = TerminalTheme::Dracula.palette();
    let mut edited = settings::load(&path).unwrap();
    edited.custom_terminal_theme = Some(palette);
    settings::save(&path, &edited).unwrap();
    drop(read_settings_file(&mut app));
    drop(app.apply_setting_input(SettingsField::TerminalTheme, "custom".into()));
    assert!(app.settings_ui.invalid.is_empty());
    assert_eq!(app.settings.terminal_theme, TerminalTheme::Custom(palette));
}

#[test]
fn resetting_settings_sends_restored_notification_preferences_to_the_daemon() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    writable_settings(&mut app, directory.path());
    app.settings.notifications.enabled = false;
    app.settings.notifications.while_focused = true;
    assert_eq!(app.notification_ui.pending_preferences(), None);

    let task = app.reset_settings();
    settle_settings_task(&mut app, task);

    // The daemon, not the pane, decides which alerts arrive; a reset that
    // only redraws the toggles leaves it applying the old policy.
    assert_eq!(
        app.notification_ui.pending_preferences(),
        Some(crate::notifications::Preferences::default())
    );
}

#[test]
fn resetting_unchanged_notification_preferences_sends_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    writable_settings(&mut app, directory.path());
    app.settings.terminal_font_size = 20.0;

    let task = app.reset_settings();
    settle_settings_task(&mut app, task);

    assert_eq!(app.notification_ui.pending_preferences(), None);
    assert_eq!(app.settings, AppSettings::default());
}

/// A palette, font family or whitespace change drops comparisons built the old
/// way; whichever settings path makes it must request them again, or
/// the diff on screen reads "Nothing to compare".
#[test]
fn presentation_settings_request_the_comparison_on_screen_again() {
    let fields = [
        (SettingsField::EditorSyntaxTheme, "mocha"),
        (SettingsField::EditorFontFamily, "DejaVu Serif"),
        (SettingsField::DiffIgnoreWhitespace, "true"),
    ];
    for (field, value) in fields {
        let mut app = context_inspector_test_app(false);
        let card = CardId::new();
        app.cards.insert(
            card,
            CardRuntime::Repository(Box::new(RepositoryRuntime::shown_diff_fixture(card))),
        );
        let runtime = repository_runtime(&app, card);
        assert!(
            !runtime.requests_shown_diff(),
            "already requested: {field:?}"
        );
        drop(app.apply_setting_input(field, value.into()));
        let runtime = repository_runtime(&app, card);
        assert!(runtime.requests_shown_diff(), "{field:?}");
    }
}

/// A diff's own button is the setting: it is kept, and every open diff
/// follows it.
#[test]
fn ignoring_whitespace_in_one_diff_is_remembered_for_them_all() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    app.settings_path = Some(directory.path().join("settings.toml"));
    app.settings_write_blocked = false;
    let cards = [CardId::new(), CardId::new()];
    for card in cards {
        app.cards.insert(
            card,
            CardRuntime::Repository(Box::new(RepositoryRuntime::shown_diff_fixture(card))),
        );
    }
    let saves = app.settings_persistence.save_generation;
    drop(app.update(Message::Repository(
        RepositoryAction::SetDiffIgnoreWhitespace {
            card: cards[0],
            ignore: true,
        },
    )));
    assert!(app.settings.diff_ignore_whitespace);
    assert!(app.settings_persistence.save_generation > saves);
    for card in cards {
        let runtime = repository_runtime(&app, card);
        assert!(runtime.diff_ignore_whitespace());
        assert!(runtime.requests_shown_diff());
    }
}

#[test]
fn resetting_settings_restores_autosave_for_an_already_open_editor() {
    if crate::repository_widget::test_support::isolated_test(
        "app::tests::resetting_settings_restores_autosave_for_an_already_open_editor",
    ) {
        return;
    }

    #[derive(Debug, Default)]
    struct SaveDiagnostics {
        auto_save_due_delivered: usize,
        events: Vec<String>,
    }

    fn editor_state(app: &Cagents, card: CardId) -> String {
        let editor = match app.cards.get(&card) {
            Some(CardRuntime::Repository(runtime)) => {
                let context = runtime.inspector_context();
                format!(
                    "document={:?}, document_error={:?}, text={:?}, dirty={}, saving={}, save_error={:?}, editor_recovery={}, blocks_navigation={}",
                    context.document,
                    context.document_error,
                    runtime.editor_text(),
                    runtime.is_dirty(),
                    runtime.is_saving(),
                    runtime.save_error(),
                    runtime.has_editor_recovery(),
                    runtime.blocks_navigation(),
                )
            }
            Some(_) => "non-repository runtime".into(),
            None => "runtime missing".into(),
        };
        format!(
            "{editor}, window_custody_pending={}",
            app.operation_recovery_pending(),
        )
    }

    impl SaveDiagnostics {
        fn before_message(&mut self, app: &Cagents, card: CardId, phase: &str, message: &Message) {
            let detail = match message {
                Message::Repository(RepositoryAction::FileLoadedAt { identity, result }) => {
                    let disposition = match result {
                        Err(error) => format!("Err({error:?})"),
                        Ok(read) => {
                            let same_worktree = read.worktree() == identity.worktree;
                            // Inspect a clone of this fixture's actual read
                            // result; leave the original message/root intact.
                            // Cloning performs no new file read or admission.
                            let (_, loaded) = read.clone().into_parts();
                            let content = match loaded {
                                Err(error) => format!("inner Err({error:?})"),
                                Ok(loaded) => match loaded.content {
                                    crate::editor::FileContent::Editable { text, .. } => {
                                        format!("Editable {{ bytes: {} }}", text.len())
                                    }
                                    crate::editor::FileContent::Image { width, height, .. } => {
                                        format!("Image {{ width: {width}, height: {height} }}")
                                    }
                                    crate::editor::FileContent::Pdf { pages, .. } => {
                                        format!("Pdf {{ pages: {pages} }}")
                                    }
                                    crate::editor::FileContent::ReadOnly(reason) => {
                                        format!("ReadOnly({reason:?})")
                                    }
                                },
                            };
                            format!(
                                "Ok(FileRead {{ same_worktree: {same_worktree}, content: {content} }})"
                            )
                        }
                    };
                    Some(format!(
                        "FileLoadedAt card_matches={}, generation={}, disposition={disposition}",
                        identity.card == card,
                        identity.generation,
                    ))
                }
                Message::Repository(RepositoryAction::AutoSaveDue {
                    identity,
                    revision,
                    ticket,
                }) => {
                    self.auto_save_due_delivered += 1;
                    Some(format!(
                        "AutoSaveDue delivered={} card_matches={}, generation={}, revision={revision}, ticket={ticket}",
                        self.auto_save_due_delivered,
                        identity.card == card,
                        identity.generation,
                    ))
                }
                Message::Repository(RepositoryAction::RetainedSaveFinished {
                    identity,
                    ticket,
                    revision,
                    saved_text,
                    result,
                }) => {
                    // Match before the runtime flattens retained errors.
                    // Never Debug-print a live recovery authority/owner.
                    let disposition = match result {
                        Ok(outcome) => format!(
                            "Ok({:?}), recovery_present={}",
                            outcome.outcome(),
                            outcome.recovery_authority().is_some(),
                        ),
                        Err(crate::editor::retained_save::RetainedSaveError::Missing(error)) => {
                            format!("Err(Missing({error:?})), recovery_present=false")
                        }
                        Err(crate::editor::retained_save::RetainedSaveError::Io(error)) => {
                            format!("Err(Io({error:?})), recovery_present=false")
                        }
                        Err(crate::editor::retained_save::RetainedSaveError::Recovery {
                            message,
                            ..
                        }) => {
                            format!("Err(Recovery({message:?})), recovery_present=true")
                        }
                        Err(crate::editor::retained_save::RetainedSaveError::WriteProtected) => {
                            "Err(WriteProtected), recovery_present=false".into()
                        }
                    };
                    Some(format!(
                        "RetainedSaveFinished card_matches={}, generation={}, ticket={ticket}, revision={revision}, saved_text={saved_text:?}, result={disposition}",
                        identity.card == card,
                        identity.generation,
                    ))
                }
                Message::SettingsSaved { result, .. } => Some(format!(
                    "SettingsSaved success={}, error={:?}",
                    result.is_ok(),
                    result.as_ref().err(),
                )),
                _ => None,
            };
            if let Some(detail) = detail {
                self.events.push(format!(
                    "{phase}: before consumption: {detail}; {}",
                    editor_state(app, card),
                ));
            }
        }

        fn checkpoint(&mut self, app: &Cagents, card: CardId, phase: &str) {
            self.events
                .push(format!("{phase}: {}", editor_state(app, card)));
        }
    }

    async fn settle_repository_tasks(
        app: &mut Cagents,
        task: Task<Message>,
        diagnostics: &mut SaveDiagnostics,
        card: CardId,
        phase: &str,
    ) {
        let mut pending = VecDeque::from([task]);
        while let Some(task) = pending.pop_front() {
            let Some(mut stream) = iced::runtime::task::into_stream(task) else {
                continue;
            };
            while let Some(action) = stream.next().await {
                if let iced::runtime::Action::Output(cosmic::Action::App(
                    message @ (Message::Repository(_)
                    | Message::SettingsCopyKept(_)
                    | Message::SettingsSaved { .. }),
                )) = action
                {
                    diagnostics.before_message(app, card, phase, &message);
                    pending.push_back(app.update(message));
                    diagnostics.checkpoint(app, card, "after message consumption");
                }
            }
        }
        diagnostics.checkpoint(app, card, phase);
    }

    current_thread_runtime().block_on(async {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("notes.txt");
        std::fs::write(&path, "").unwrap();
        let mut app = context_inspector_test_app(false);
        writable_settings(&mut app, directory.path());
        let card = CardId::new();
        let mut diagnostics = SaveDiagnostics::default();
        app.cards.insert(
            card,
            CardRuntime::Repository(Box::new(RepositoryRuntime::file_list_fixture(
                RepositoryView {
                    selected_file: None,
                    project: ProjectId::new(),
                    repository: directory.path().to_path_buf(),
                    worktree: directory.path().to_path_buf(),
                    reveal: None,
                },
                &["notes.txt"],
            ))),
        );
        let task = app.update(Message::Repository(RepositoryAction::OpenFile {
            card,
            path: PathBuf::from("notes.txt"),
        }));
        settle_repository_tasks(&mut app, task, &mut diagnostics, card, "after open").await;

        let task = app.apply_setting_input(SettingsField::EditorAutoSave, "false".into());
        settle_repository_tasks(
            &mut app,
            task,
            &mut diagnostics,
            card,
            "after disabling autosave",
        )
        .await;
        let task = app.update(Message::Repository(RepositoryAction::EditorAction {
            card,
            action: cosmic::widget::text_editor::Action::Edit(
                cosmic::widget::text_editor::Edit::Insert('a'),
            ),
        }));
        settle_repository_tasks(&mut app, task, &mut diagnostics, card, "after typing a").await;
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "",
            "save diagnostics: {diagnostics:#?}",
        );

        // Reset schedules the dirty buffer without requiring another edit.
        let task = app.reset_settings();
        settle_repository_tasks(&mut app, task, &mut diagnostics, card, "after reset").await;
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "a",
            "save diagnostics: {diagnostics:#?}",
        );
        assert!(
            settings::load(app.settings_path.as_ref().unwrap())
                .unwrap()
                .editor_auto_save,
            "save diagnostics: {diagnostics:#?}",
        );

        // The same open editor must keep saving subsequent changes.
        let task = app.update(Message::Repository(RepositoryAction::EditorAction {
            card,
            action: cosmic::widget::text_editor::Action::Edit(
                cosmic::widget::text_editor::Edit::Insert('b'),
            ),
        }));
        settle_repository_tasks(&mut app, task, &mut diagnostics, card, "after typing b").await;
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "ab",
            "save diagnostics: {diagnostics:#?}",
        );
    });
}

#[test]
fn modal_backdrop_dismisses_without_leaking_clicks_or_dismissing_surface_padding() {
    use cosmic::iced::advanced::{Layout, Shell, clipboard, layout, mouse, widget::Tree};
    use cosmic::iced::{Event, Point, Rectangle, Size};
    let renderer = headless_renderer();
    for (point, enabled, dismisses) in [
        (Point::new(4.0, 4.0), true, true),
        (Point::new(400.0, 300.0), true, false),
        (Point::new(4.0, 4.0), false, false),
    ] {
        let underlying: Element<'_, Message> = widget::mouse_area(
            widget::container(iced::widget::Space::new())
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .on_press(Message::NewTerminal)
        .into();
        let modal = dialog_ui::overlay(
            dialog_ui::surface(iced::widget::Space::new().height(120), 320.0),
            enabled.then_some(Message::CancelDialog),
            1.0,
        );
        let mut element: Element<'_, Message> = crate::interaction::layer(underlying, modal);
        let mut tree = Tree::new(element.as_widget());
        let viewport = Rectangle::with_size(Size::new(800.0, 600.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Layout::new(&node),
            mouse::Cursor::Available(point),
            &renderer,
            &mut clipboard::Null,
            &mut shell,
            &viewport,
        );
        drop(shell);
        assert_eq!(
            messages
                .iter()
                .filter(|message| matches!(message, Message::CancelDialog))
                .count(),
            usize::from(dismisses)
        );
        assert!(
            !messages
                .iter()
                .any(|message| matches!(message, Message::NewTerminal))
        );
    }
}

/// Work under way reads as under way, not done: it outranks a confirmation
/// for the header's control, which then turns instead of showing a check,
/// yields to anything that needs the person, and stays until its operation
/// resolves it.
#[test]
fn work_in_progress_waits_for_its_outcome_and_is_not_shown_as_done() {
    let now = Instant::now();
    let key = NoticeKey::DeviceFileOpen(uuid::Uuid::new_v4());
    let mut log = NoticeLog::default();
    log.record_at(TransientNotice::success(Raised::Background, "Copied."), now);
    log.record_at(
        TransientNotice::progress(
            Raised::Background,
            key.clone(),
            "Opening report.pdf from fw16… 10%",
        ),
        now,
    );
    assert_eq!(log.severity(), Some(NoticeSeverity::Progress));
    assert_eq!(
        NoticeSeverity::Progress.icon(),
        None,
        "work under way turns rather than showing a static mark"
    );

    log.expire(now + NOTICE_SUCCESS_LIFETIME * 10);
    let remaining = log
        .recent()
        .map(|entry| entry.notice.message.as_str())
        .collect::<Vec<_>>();
    assert_eq!(remaining, ["Opening report.pdf from fw16… 10%"]);

    log.record_at(
        TransientNotice::progress(
            Raised::Background,
            key.clone(),
            "Opening report.pdf from fw16… 10%",
        ),
        now,
    );
    assert_eq!(
        log.recent().next().map(|entry| entry.repeats),
        Some(1),
        "the same work raised again is not a repeat"
    );

    // A flood of failures pushes out older failures before the work.
    for n in 0..NOTICE_LOG_CAPACITY {
        log.record_at(
            TransientNotice::error(Raised::Background, format!("Failure {n}")),
            now,
        );
    }
    assert!(log.has(key.clone()), "work under way outlasts a flood");

    log.record_at(
        TransientNotice::warning(Raised::Background, "Saving is behind."),
        now,
    );
    assert_eq!(log.severity(), Some(NoticeSeverity::Error));

    let before = log.len();
    log.resolve(key.clone());
    assert_eq!(
        log.len(),
        before - 1,
        "resolving the work withdraws only its notice"
    );
    assert!(!log.has(key));
}

/// A key names one operation on one object: raising it again replaces
/// its report, a success replaces its failure, and resolving it withdraws
/// the report without touching anything else.
#[test]
fn keyed_notices_replace_and_resolve_their_own_report() {
    let card = CardId::new();
    let key = NoticeKey::ChatAttach(card);
    let mut log = NoticeLog::default();
    log.record(TransientNotice::warning(Raised::Background, "unrelated"));
    log.record(
        TransientNotice::error(Raised::Background, "Could not reopen “Fix parser”.")
            .with_details("Exact native chat not found")
            .with_key(key.clone()),
    );
    let first = log.recent().next().unwrap().id;
    log.record(
        TransientNotice::error(Raised::Background, "Could not reopen “Fix parser”.")
            .with_details("background service refused")
            .with_key(key.clone()),
    );
    assert_eq!(log.len(), 2, "re-raising a key replaces its report");
    let replaced = log.recent().next().unwrap();
    assert_eq!(
        replaced.notice.details.as_deref(),
        Some("background service refused")
    );
    assert_ne!(replaced.id, first, "a Dismiss for the old report is stale");
    // An identical report under the same key is a repeat, as unkeyed.
    log.record(
        TransientNotice::error(Raised::Background, "Could not reopen “Fix parser”.")
            .with_details("background service refused")
            .with_key(key.clone()),
    );
    assert_eq!(log.recent().next().unwrap().repeats, 2);

    // Another object's report under the same operation is its own.
    let other = NoticeKey::ChatAttach(CardId::new());
    log.record(
        TransientNotice::error(Raised::Background, "Could not reopen “Other”.")
            .with_key(other.clone()),
    );
    assert_eq!(log.len(), 3);

    log.record(TransientNotice::success(Raised::Background, "Reopened.").with_key(key.clone()));
    assert_eq!(log.len(), 3, "the success takes the failure's place");
    assert!(
        log.recent()
            .filter(|entry| entry.notice.key.as_ref() == Some(&key))
            .all(|entry| entry.notice.severity == NoticeSeverity::Success)
    );

    log.resolve(other);
    log.resolve(key);
    let remaining = log
        .recent()
        .map(|entry| entry.notice.message.as_str())
        .collect::<Vec<_>>();
    assert_eq!(remaining, ["unrelated"]);
}

/// Confirmations retire on their own; warnings and errors wait. With
/// nothing left to retire there is no deadline, so no timer runs.
#[test]
fn successes_expire_and_failures_remain() {
    let now = Instant::now();
    let mut log = NoticeLog::default();
    assert_eq!(log.next_expiry(), None);
    log.record_at(
        TransientNotice::error(Raised::Background, "Could not reopen"),
        now,
    );
    log.record_at(
        TransientNotice::warning(Raised::Background, "May be stale"),
        now,
    );
    assert_eq!(log.next_expiry(), None, "nothing here retires on a timer");
    log.record_at(
        TransientNotice::success(Raised::Background, "Account added."),
        now,
    );
    let later = now + Duration::from_secs(2);
    log.record_at(
        TransientNotice::success(Raised::Background, "Copied."),
        later,
    );
    assert_eq!(log.next_expiry(), Some(now + NOTICE_SUCCESS_LIFETIME));

    log.expire(now + NOTICE_SUCCESS_LIFETIME - Duration::from_millis(1));
    assert_eq!(log.len(), 4, "nothing retires early");
    log.expire(now + NOTICE_SUCCESS_LIFETIME);
    assert_eq!(log.len(), 3);
    assert_eq!(log.next_expiry(), Some(later + NOTICE_SUCCESS_LIFETIME));

    // A repeat of a confirmation is a fresh one, and waits afresh.
    log.record_at(
        TransientNotice::success(Raised::Background, "Copied."),
        later + Duration::from_secs(5),
    );
    log.expire(later + NOTICE_SUCCESS_LIFETIME);
    assert_eq!(log.len(), 3);

    log.expire(now + Duration::from_secs(3600));
    assert_eq!(log.len(), 2);
    assert_eq!(log.severity(), Some(NoticeSeverity::Error));
    assert_eq!(log.next_expiry(), None);
}

/// A failure leads with what the reader can understand and keeps the raw
/// report beneath it, adding when to retry if the daemon connection broke.
#[test]
fn a_failure_keeps_the_raw_cause_out_of_its_headline() {
    let notice = TransientNotice::failure(
        Raised::Background,
        "Couldn't save settings. Try again.",
        "Permission denied (os error 13)",
    );
    assert_eq!(notice.severity, NoticeSeverity::Error);
    assert_eq!(notice.message, "Couldn't save settings. Try again.");
    assert_eq!(
        notice.details.as_deref(),
        Some("Permission denied (os error 13)")
    );

    let notice = TransientNotice::failure(
        Raised::Background,
        "Couldn't load Work.",
        DAEMON_OUTAGE_ERROR,
    );
    assert_eq!(notice.message, "Couldn't load Work.");
    assert_eq!(
        notice.details.as_deref(),
        Some(format!("Try again once cagents reconnects.\n{DAEMON_OUTAGE_ERROR}").as_str())
    );
    // The daemon banner still speaks for a transport failure nobody asked for.
    assert!(notice.replaced_by(&DAEMON_OUTAGE));
    // A message that already asks for a retry doesn't say it twice.
    let notice = TransientNotice::failure(
        Raised::Background,
        "Couldn't load Work. Try again.",
        DAEMON_OUTAGE_ERROR,
    );
    assert_eq!(notice.details.as_deref(), Some(DAEMON_OUTAGE_ERROR));
    assert!(notice.replaced_by(&DAEMON_OUTAGE));

    let notice = TransientNotice::warning(
        Raised::Background,
        "Local Git changes are checked once a minute.",
    )
    .with_cause("inotify watch limit reached");
    assert_eq!(notice.severity, NoticeSeverity::Warning);
    assert_eq!(
        notice.details.as_deref(),
        Some("inotify watch limit reached")
    );
}

/// The newest notice the app raised, whether or not it has been reported yet:
/// an update files what its handler said among the notices as it ends. A test
/// that expects none clears both places first.
pub(super) fn last_notice(app: &Cagents) -> Option<&TransientNotice> {
    app.status
        .as_ref()
        .or_else(|| app.notices.recent().map(|entry| &entry.notice).next())
}

fn latest_notice(app: &Cagents) -> &TransientNotice {
    last_notice(app).expect("a notice was raised")
}

/// Failures reported from the app's own handlers lead with what happened,
/// never with the component's error text, which stays beneath (#7763).
#[test]
fn handler_failures_lead_with_what_happened_not_the_raw_error() {
    let raw = "Permission denied (os error 13)";

    let mut app = context_inspector_test_app(false);
    app.settings_path = Some(PathBuf::from("/settings.toml"));
    app.settings_write_blocked = false;
    drop(app.update(Message::SettingsSaved {
        generation: app.settings_persistence.ack_generation,
        result: Err(raw.to_owned()),
    }));
    let notice = latest_notice(&app);
    assert_eq!(
        notice.message,
        "Couldn't save your settings. Change the setting again to retry."
    );
    assert_eq!(notice.details.as_deref(), Some(raw));
    // The settings page shows the same plain message rather than the raw error
    // or full settings path.
    assert_eq!(
        app.settings_ui.save_error.as_deref(),
        Some("Couldn't save your settings. Change the setting again to retry.")
    );
    assert!(!app.settings_ui.save_error.as_deref().unwrap().contains(raw));

    // Settings that couldn't be read aren't saved until they're reset, so
    // changing the setting again wouldn't help.
    let mut app = context_inspector_test_app(false);
    app.settings_path = Some(PathBuf::from("/settings.toml"));
    app.settings_write_blocked = true;
    drop(app.update(Message::SettingsSaved {
        generation: app.settings_persistence.ack_generation,
        result: Err(raw.to_owned()),
    }));
    assert_eq!(
        latest_notice(&app).message,
        "Couldn't read your settings, so changes aren't saved until settings.toml is fixed. Reset all settings in Settings > About starts over."
    );
    assert_eq!(
        app.settings_ui.save_error.as_deref(),
        Some(
            "Couldn't read your settings, so changes aren't saved until settings.toml is fixed. Reset all settings in Settings > About starts over."
        )
    );

    // Without a place to keep settings, neither retrying nor a reset helps.
    let mut app = context_inspector_test_app(false);
    app.settings_path = None;
    app.settings_write_blocked = true;
    drop(app.update(Message::SettingsSaved {
        generation: app.settings_persistence.ack_generation,
        result: Err(raw.to_owned()),
    }));
    assert_eq!(
        latest_notice(&app).message,
        "Couldn't find where to keep your settings, so changes won't be saved."
    );
    assert_eq!(
        app.settings_ui.save_error.as_deref(),
        Some("Couldn't find where to keep your settings, so changes won't be saved.")
    );
}

/// Opening a worktree that removal holds says so; any other failure to hold
/// it says to try again. Neither leads with the I/O error.
#[test]
fn a_worktree_that_cannot_be_held_open_says_why_in_plain_words() {
    let busy =
        worktree_ui::worktree_hold_notice(std::io::Error::from(std::io::ErrorKind::WouldBlock));
    assert_eq!(
        busy.message,
        "This worktree is being removed, so it can't be opened."
    );
    assert!(busy.details.is_some());

    let other = worktree_ui::worktree_hold_notice(std::io::Error::other("lease busy"));
    assert_eq!(other.message, "Couldn't open this worktree. Try again.");
    assert_eq!(other.details.as_deref(), Some("lease busy"));
}

/// A burst of confirmations stays bounded without evicting a failure or a
/// warning that nothing has resolved.
#[test]
fn a_success_flood_preserves_unresolved_failures() {
    let now = Instant::now();
    let mut log = NoticeLog::default();
    log.record_at(
        TransientNotice::error(Raised::Background, "Still disconnected"),
        now,
    );
    log.record_at(
        TransientNotice::warning(Raised::Background, "May be stale"),
        now,
    );
    for index in 0..NOTICE_LOG_CAPACITY * 2 {
        log.record_at(
            TransientNotice::success(Raised::Background, format!("Copied {index}.")),
            now,
        );
        assert!(log.len() <= NOTICE_LOG_CAPACITY);
    }
    log.expire(now + NOTICE_SUCCESS_LIFETIME);
    let remaining = log
        .recent()
        .map(|entry| entry.notice.message.as_str())
        .collect::<Vec<_>>();
    assert_eq!(remaining, ["May be stale", "Still disconnected"]);
}

/// Overflow never takes the notice that caused it: that is what the
/// reader is being told now, whatever is already waiting.
#[test]
fn the_newest_notice_survives_a_full_log_of_worse_ones() {
    let mut log = NoticeLog::default();
    for index in 0..NOTICE_LOG_CAPACITY {
        log.record(TransientNotice::error(
            Raised::Background,
            format!("error {index}"),
        ));
    }
    log.record(TransientNotice::warning(Raised::Background, "May be stale"));
    assert_eq!(log.len(), NOTICE_LOG_CAPACITY);
    let messages = log
        .recent()
        .map(|entry| entry.notice.message.as_str())
        .collect::<Vec<_>>();
    assert_eq!(messages[0], "May be stale");
    assert!(!messages.contains(&"error 0"), "the oldest error made room");
    assert!(messages.contains(&"error 1"));

    log.record(TransientNotice::success(Raised::Background, "Copied."));
    let messages = log
        .recent()
        .map(|entry| entry.notice.message.as_str())
        .collect::<Vec<_>>();
    assert_eq!(messages[0], "Copied.");
    // Once no longer newest, the warning is the lowest severity left.
    assert!(!messages.contains(&"May be stale"));
    assert!(messages.contains(&"error 1"));
}

/// A paused countdown neither retires anything nor arms a timer, and
/// resumes where it stopped: a confirmation gets its whole lifetime of
/// unpaused time, including one raised during the pause.
#[test]
fn a_paused_countdown_resumes_where_it_stopped() {
    let start = Instant::now();
    let at = |seconds| start + Duration::from_secs(seconds);
    let mut log = NoticeLog::default();
    log.record_at(
        TransientNotice::success(Raised::Background, "Account added."),
        start,
    );
    assert_eq!(log.next_expiry(), Some(at(6)));

    log.pause(at(2));
    log.pause(at(3));
    assert_eq!(log.next_expiry(), None, "no timer runs while paused");
    log.record_at(
        TransientNotice::success(Raised::Background, "Copied."),
        at(4),
    );
    log.expire(at(100));
    assert_eq!(log.len(), 2, "nothing retires while paused");

    // Paused from 2 s to 10 s: the first had 4 s left, the second all 6.
    log.resume(at(10));
    assert_eq!(log.next_expiry(), Some(at(14)));
    log.expire(at(14));
    assert_eq!(log.len(), 1);
    assert_eq!(log.next_expiry(), Some(at(16)));
    log.resume(at(20));
    assert_eq!(log.next_expiry(), Some(at(16)), "resuming twice is a no-op");
}

/// The log is what keeps a report from being overwritten by the next one,
/// and capacity is the only thing bounding it: the shell raises notices
/// from a per-poll path, so a repeating failure must not evict the history.
#[test]
fn the_notice_log_collapses_repeats_and_bounds_itself() {
    let mut log = NoticeLog::default();
    for message in ["first failure", "second failure"] {
        log.record(TransientNotice::error(
            Raised::Background,
            message.to_owned(),
        ));
    }
    // An identical message collapses onto the entry it repeats rather than
    // adding a second one, and it does so wherever that entry already sits:
    // a poll raising two failures in turn alternates them, which is exactly
    // the case a tail-only comparison got wrong.
    for _ in 0..5 {
        log.record(TransientNotice::error(Raised::Background, "first failure"));
        log.record(TransientNotice::error(Raised::Background, "second failure"));
    }
    assert_eq!(log.len(), 2);
    let mut recent = log.recent();
    // The collapse moves the repeat to the front, so the newest entry is
    // whichever message was raised last.
    let newest = recent.next().unwrap();
    assert_eq!(newest.notice.message, "second failure");
    assert_eq!(newest.repeats, 6);
    assert_eq!(recent.next().unwrap().repeats, 6);
    drop(recent);
    assert_eq!(log.severity(), Some(NoticeSeverity::Error));

    // A dismissed entry names exactly one; a stale id is a no-op.
    let newest = log.recent().next().unwrap().id;
    log.dismiss(newest);
    log.dismiss(newest);
    assert_eq!(log.len(), 1);

    // Distinct messages past capacity drop the oldest of the lowest
    // severity, never grow, and never push out the unresolved error.
    for index in 0..NOTICE_LOG_CAPACITY * 2 {
        log.record(TransientNotice::warning(
            Raised::Background,
            format!("failure {index}"),
        ));
    }
    assert_eq!(log.len(), NOTICE_LOG_CAPACITY);
    assert_eq!(log.severity(), Some(NoticeSeverity::Error));
    let messages = log
        .recent()
        .map(|entry| entry.notice.message.as_str())
        .collect::<Vec<_>>();
    assert!(messages.contains(&"first failure"));
    assert!(!messages.contains(&"failure 0"));
    assert_eq!(
        messages[0],
        format!("failure {}", NOTICE_LOG_CAPACITY * 2 - 1)
    );

    log.clear();
    assert!(log.is_empty());
    assert_eq!(log.severity(), None);
}

#[test]
fn modal_controls_remain_available_to_assistive_technology() {
    let mut element = dialog_ui::overlay(
        dialog_ui::surface(
            crate::ui_controls::button::quiet("Confirm").on_press(Message::CancelDialog),
            320.0,
        ),
        Some(Message::CancelDialog),
        1.0,
    );
    let accessible = accessible_nodes(
        &mut element,
        &headless_renderer(),
        iced::Size::new(800.0, 600.0),
    );
    assert!(accessible.iter().any(|node| {
        node.node().role() == iced_accessibility::accesskit::Role::Button
            && node.node().label() == Some("Confirm")
    }));
}

#[test]
fn review_file_panel_control_remains_accessible_across_pane_widths() {
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let view = crate::model::PullRequestView {
        repository: PathBuf::from("/repo"),
        selected_number: None,
        file_panel_width: None,
        file_panel_collapsed: None,
    };
    let mut pane = app.pull_request_pane(&view);
    let renderer = headless_renderer();
    // The panel holds the pull requests to choose from until one is chosen,
    // so only a review folds it away on a narrow card unasked: its
    // description, and then a file's diff, needs the room.
    #[derive(Clone, Copy)]
    enum Review {
        Browsing,
        Opened,
        FileChosen,
    }
    use crate::pull_request_review::discussion_ui::test_support::{ready, ready_unselected};
    for (width, collapsed, review, label) in [
        (260.0, None, Review::Browsing, "Hide pull requests"),
        (260.0, Some(true), Review::Browsing, "Show pull requests"),
        (500.0, None, Review::Browsing, "Hide pull requests"),
        (260.0, None, Review::Opened, "Show review files"),
        (260.0, Some(false), Review::Opened, "Hide review files"),
        (500.0, None, Review::Opened, "Show review files"),
        (900.0, None, Review::Opened, "Hide review files"),
        (900.0, Some(true), Review::Opened, "Show review files"),
        (260.0, None, Review::FileChosen, "Show review files"),
        (260.0, Some(false), Review::FileChosen, "Hide review files"),
        (500.0, None, Review::FileChosen, "Show review files"),
        (900.0, None, Review::FileChosen, "Hide review files"),
    ] {
        pane.file_panel_collapsed = collapsed;
        pane.review = match review {
            Review::Browsing => app.pull_request_pane(&view).review,
            Review::Opened => ready_unselected().with_descriptions(false),
            Review::FileChosen => ready(),
        };
        drop(app.workspace.resize_viewport(width));
        assert_eq!(
            app.pull_request_side_shown(card, &pane),
            label.starts_with("Hide"),
            "the panel is drawn exactly when its toggle offers to hide it, at width {width}"
        );
        let nodes = accessible_nodes(
            &mut app.pull_request_card_view(card, &pane),
            &renderer,
            iced::Size::new(width, 600.0),
        );
        let control = nodes
            .iter()
            .find(|node| {
                node.node().role() == iced_accessibility::accesskit::Role::Button
                    && node.node().label() == Some(label)
            })
            .unwrap_or_else(|| {
                panic!("the review panel toggle must remain named at width {width}")
            });
        assert!(
            control.node().bounds().unwrap().x1 <= f64::from(width),
            "the review panel toggle must remain visible at width {width}"
        );
    }
}

/// The frame the runtime actually builds: libcosmic composes the header,
/// the application's own view and any dialog into a single element, and
/// reconciles all of it against one tree.
///
/// Driving `Application::view` alone would miss the dialog entirely, and
/// driving `Application::dialog` alone would miss that a dialog *joins and
/// leaves* the popover that holds it - a membership change in the widest
/// list there is. libcosmic itself flags the hazard where it composes them
/// ("we have to use a popover even without a dialog to keep the tree from
/// changing"), and only stops the popover node from coming and going: the
/// popup beneath it still does.
fn frame(app: &Cagents) -> cosmic::Element<'_, cosmic::Action<Message>> {
    cosmic::ApplicationExt::view_main(app)
}

/// Presents one frame against a carried-over widget tree, exactly the way
/// `iced_runtime::UserInterface::build` does: the previous frame's named
/// widget states are lifted into the thread-local map that reconciliation
/// restores them from, then the tree is reconciled, laid out and drawn.
///
/// Reproduced here rather than driven through `UserInterface` because that
/// type keeps its reconciled tree private, and the tree is what these
/// tests are about.
fn present(
    app: &Cagents,
    renderer: &mut cosmic::Renderer,
    tree: &mut cosmic::iced::advanced::widget::Tree,
) {
    use cosmic::iced::advanced::widget::tree::NAMED;
    use cosmic::iced::advanced::{Layout, layout, mouse, renderer::Style};
    use cosmic::iced::{Rectangle, Size};

    let bounds = Size::new(1600.0, 1200.0);
    let mut element = frame(app);
    NAMED.with(|named| {
        *named.borrow_mut() = tree.take_all_named();
    });
    tree.diff(element.as_widget_mut());
    iced::runtime::user_interface::restore_cached_named_states(tree);
    let node =
        element
            .as_widget_mut()
            .layout(tree, renderer, &layout::Limits::new(Size::ZERO, bounds));
    NAMED.with(|named| named.borrow_mut().clear());
    element.as_widget().draw(
        tree,
        renderer,
        &cosmic::theme::active(),
        &Style::default(),
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &Rectangle::with_size(bounds),
    );
}

/// The name a node was given, if it was given one.
fn node_name(tree: &cosmic::iced::advanced::widget::Tree) -> Option<String> {
    let rendered = format!("{:?}", tree.id.as_ref()?);
    // `Id`'s debug carries a per-process counter that differs between two
    // builds of the same frame; the name does not.
    rendered
        .split_once("Custom(")
        .and_then(|(_, rest)| rest.split_once('"'))
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(name, _)| name.to_owned())
}

/// A reconciled tree must describe the frame it was reconciled against.
///
/// Naming a widget - `widget::Id::new(some_string)` - opts it into
/// libcosmic's named-state mechanism: every build lifts such a node's
/// state out of the tree into a thread-local map and puts it back only for
/// the names the new frame still asks for. Surviving children are then
/// claimed by name *in place* and never repositioned, so a list whose
/// membership changes leaves the departed nodes stranded at their old
/// indices with their state gone. Whichever widget now occupies such a
/// slot is then laid out and drawn against a stranger's state - and a
/// button drawn against emptied state aborts the process from inside
/// `draw`, where nothing can catch it.
///
/// Comparing against a tree built fresh for the same frame is the whole
/// invariant. Both halves of it matter, and each catches a failure the
/// other cannot see: the names must match, because a stranded node is a
/// name in the wrong place; and the shape must match, because a list that
/// lost an *unnamed* widget keeps its state at the wrong index without
/// renaming anything, and every container zips its children against their
/// trees - so the tail of that row is silently not laid out, not drawn and
/// not clickable for the frame.
fn assert_tree_is_faithful(
    reconciled: &cosmic::iced::advanced::widget::Tree,
    fresh: &cosmic::iced::advanced::widget::Tree,
) {
    fn walk(
        reconciled: &cosmic::iced::advanced::widget::Tree,
        fresh: &cosmic::iced::advanced::widget::Tree,
        path: &mut Vec<usize>,
    ) {
        assert_eq!(
            node_name(reconciled),
            node_name(fresh),
            "at {path:?}: the reconciled tree names a different widget than the frame it was reconciled against"
        );
        assert_eq!(
            reconciled.children.len(),
            fresh.children.len(),
            "at {path:?} ({:?}): the reconciled tree holds a different number of children than the frame it was reconciled against, so its parent zips widgets against strangers' state",
            node_name(fresh)
        );
        for (index, (reconciled, fresh)) in reconciled
            .children
            .iter()
            .zip(fresh.children.iter())
            .enumerate()
        {
            path.push(index);
            walk(reconciled, fresh, path);
            path.pop();
        }
    }

    walk(reconciled, fresh, &mut Vec::new());
}

fn assert_frame_is_faithful(app: &Cagents, tree: &cosmic::iced::advanced::widget::Tree) {
    // Responsive widgets construct their children during layout. Compare
    // two presented frames so their complete widget trees are available.
    let mut fresh = cosmic::iced::advanced::widget::Tree::empty();
    present(app, &mut headless_renderer(), &mut fresh);
    assert_tree_is_faithful(tree, &fresh);
}

/// A repository card whose durable state and runtime both say repository,
/// with an unsaved buffer and a language server reporting on it - the
/// state a user is in while editing a file.
pub(super) fn editing_repository_app() -> (Cagents, CardId) {
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().expect("a focused card");
    {
        let durable = Arc::make_mut(&mut app.durable);
        let state = durable
            .cards
            .iter_mut()
            .find(|state| state.id == card)
            .expect("the focused card is durable");
        state.kind = CardKind::Repository(RepositoryView {
            selected_file: None,
            project: ProjectId::new(),
            repository: PathBuf::from("/repo/.git"),
            worktree: PathBuf::from("/repo"),
            reveal: None,
        });
    }
    insert_dirty_repository(&mut app, card);
    let state = lsp_state(&mut app, card);
    state.context.attachment.document = Some(LspDocumentId(1));
    state.context.status = Some(crate::lsp::LspStatus::Ready);
    assert!(state.context.attachment.accept_diagnostics(
        vec![diagnostic("first"), diagnostic("second")],
        0,
        Some(0)
    ));
    app.lsp_ui.documents.insert(LspDocumentId(1), card);
    (app, card)
}

/// Own both the checkout and its private outside parent for every lazy Save.
struct CloseSaveFixture {
    _directory: tempfile::TempDir,
    path: PathBuf,
}

impl CloseSaveFixture {
    fn install(app: &mut Cagents, card: CardId) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let checkout = directory.path().join("checkout");
        std::fs::create_dir(&checkout).unwrap();
        let path = checkout.join("notes.txt");
        std::fs::write(&path, "A\n").unwrap();
        let descriptor = RepositoryView {
            project: ProjectId::new(),
            repository: checkout.clone(),
            worktree: checkout,
            selected_file: None,
            reveal: None,
        };
        let mut runtime = RepositoryRuntime::new_directory(descriptor.clone());
        runtime.set_auto_save(false);
        let open = runtime.update(RepositoryAction::OpenFile {
            card,
            path: "notes.txt".into(),
        });
        assert!(
            current_thread_runtime().block_on(runtime.settle_document_read(open)),
            "actual file read callback"
        );
        assert_eq!(runtime.editor_text().as_deref(), Some("A\n"));
        app.card_state_mut(card).unwrap().kind = CardKind::Repository(descriptor);
        app.cards
            .insert(card, CardRuntime::Repository(Box::new(runtime)));
        Self {
            _directory: directory,
            path,
        }
    }

    fn edit(app: &mut Cagents, card: CardId, text: &str) {
        let runtime = repository_runtime_mut(app, card);
        for action in [
            repository_widget::EditorAction::SelectAll,
            repository_widget::EditorAction::Edit(repository_widget::EditorEdit::Paste(Arc::new(
                text.to_owned(),
            ))),
        ] {
            drop(runtime.update(RepositoryAction::EditorAction { card, action }));
        }
        assert_eq!(runtime.editor_text().as_deref(), Some(text));
    }

    fn assert_saving(app: &Cagents, card: CardId) {
        assert!(
            matches!(app.cards.get(&card), Some(CardRuntime::Repository(runtime))
            if runtime.is_saving() && !runtime.can_abandon_unsaved_changes())
        );
        assert!(app.operation_recovery_pending());
    }

    fn post_persist_warning(&self, app: &mut Cagents, card: CardId) -> Message {
        Self::edit(app, card, "B\n");
        assert!(app.prepare_editor_save(card));
        let runtime = repository_runtime_mut(app, card);
        let task = repository_task(runtime.request_save_with_sync_warning_for_test(card));
        Self::assert_saving(app, card);
        let completed = task_app_message(task);
        assert!(matches!(&completed,
            Message::Repository(RepositoryAction::RetainedSaveFinished { result: Ok(outcome), .. })
                if matches!(outcome.outcome(), crate::editor::SaveOutcome::Saved {
                    durability: crate::editor::SaveDurability::Unconfirmed { .. }, ..
                }) && outcome.recovery_authority().is_none()));
        assert_eq!(std::fs::read_to_string(&self.path).unwrap(), "B\n");
        assert!(!app.operation_recovery_pending());
        // The callback must retain B as the disk baseline, while a newer
        // buffer A remains dirty and protected by the durability fence.
        Self::edit(app, card, "A\n");
        assert_eq!(std::fs::read_to_string(&self.path).unwrap(), "B\n");
        completed
    }

    fn failed_retry(&self, app: &mut Cagents, card: CardId) -> String {
        let task = app.update(Message::SaveAndCloseRepository(card));
        Self::assert_saving(app, card);
        assert_eq!(std::fs::read_to_string(&self.path).unwrap(), "B\n");
        std::fs::remove_file(&self.path).unwrap();
        let completed = task_app_message(task);
        let Message::Repository(RepositoryAction::RetainedSaveFinished {
            result: Err(error @ crate::editor::retained_save::RetainedSaveError::Missing(_)),
            ..
        }) = &completed
        else {
            panic!("removing the target causes an actual pre-publication failure");
        };
        let error = error.to_string();
        assert!(!self.path.exists(), "failed Save must not publish A");
        assert!(!app.operation_recovery_pending());
        drop(app.update(completed));
        assert!(
            matches!(app.cards.get(&card), Some(CardRuntime::Repository(runtime))
            if !runtime.is_saving() && runtime.is_dirty() && runtime.blocks_navigation()
                && runtime.editor_text().as_deref() == Some("A\n")
                && runtime.save_error().is_some_and(|message|
                    message.contains(&error) && message.contains("might not survive a power cut")))
        );
        let mut target = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.path)
            .unwrap();
        std::io::Write::write_all(&mut target, b"B\n").unwrap();
        drop(target);
        assert_eq!(std::fs::read_to_string(&self.path).unwrap(), "B\n");
        error
    }

    fn durable_retry(&self, app: &mut Cagents, card: CardId) -> Message {
        assert_eq!(std::fs::read_to_string(&self.path).unwrap(), "B\n");
        let task = app.update(Message::SaveAndCloseRepository(card));
        Self::assert_saving(app, card);
        let completed = task_app_message(task);
        assert!(matches!(&completed,
            Message::Repository(RepositoryAction::RetainedSaveFinished { result: Ok(outcome), .. })
                if matches!(outcome.outcome(), crate::editor::SaveOutcome::Saved {
                    durability: crate::editor::SaveDurability::Durable, ..
                }) && outcome.recovery_authority().is_none()));
        assert_eq!(std::fs::read_to_string(&self.path).unwrap(), "A\n");
        assert!(!app.operation_recovery_pending());
        completed
    }
}

#[tokio::test]
async fn reviewed_update_prepare_flushes_folder_editor_selection_before_handoff() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("window.sqlite3");
    let boot = crate::model::BootId::new("editor-update-test");
    let (writer, _) = SessionRuntime::open(&path, boot).unwrap();
    let store = writer.operation_store();
    let (mut app, card) = editing_repository_app();
    let (runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "saved");
    let expected = runtime.navigation().unwrap();
    app.card_state_mut(card).unwrap().kind = CardKind::Repository(runtime.descriptor.clone());
    app.cards
        .insert(card, CardRuntime::Repository(Box::new(runtime)));
    writable_settings(&mut app, directory.path());
    app.session = Some(writer);
    let (response, receiver) = std::sync::mpsc::sync_channel(1);
    let task = app.update(Message::UiUpdate(instance::UiUpdateRequest {
        action: instance::UiUpdateAction::Prepare,
        response,
    }));
    let mut stream = iced::runtime::task::into_stream(task).expect("update flush");
    let mut flushed = false;
    while let Some(action) = stream.next().await {
        if let iced::runtime::Action::Output(cosmic::Action::App(message)) = action {
            let finished = matches!(message, Message::UiUpdateFlushed { .. });
            drop(app.update(message));
            if finished {
                flushed = true;
                break;
            }
        }
    }
    assert!(flushed);
    assert_eq!(receiver.try_recv().unwrap(), "ok");
    let restored = store.load_workspace(app.durable.id, None).unwrap().unwrap();
    assert_eq!(restored.repository_navigation.get(&card), Some(&expected));
    assert!(
        matches!(&restored.cards.iter().find(|state| state.id == card).unwrap().kind, CardKind::Repository(view) if view.selected_file.is_none())
    );
    let (response, _) = std::sync::mpsc::sync_channel(1);
    drop(app.update(Message::UiUpdate(instance::UiUpdateRequest {
        action: instance::UiUpdateAction::Cancel,
        response,
    })));
    assert!(!app.window_exit.update_prepared);
}

/// Typing, caret moves and scrolling in an editor arrive once per key,
/// wheel notch or dragged pointer move. While they leave everything the
/// projection reads of the pane as it was they project nothing, rather than
/// walking every card for each one; the projection oracle checks each such
/// update. An action that changes what the pane shows still projects.
#[test]
fn editor_input_projects_only_when_it_changes_what_the_projection_reads() {
    use cosmic::widget::text_editor::{Action as Editor, Edit, Motion};
    let (mut app, card) = editing_repository_app();
    let projections = super::terminal_output_tests::projections;
    let edit = |action| Message::Repository(RepositoryAction::EditorAction { card, action });

    // The pane's card does not yet name the file its editor shows, so the
    // first action records it and projects.
    let before = projections();
    drop(app.update(edit(Editor::Move(Motion::Right))));
    assert_eq!(projections(), before + 1, "the card took the shown file");

    let before = projections();
    for message in [
        edit(Editor::Move(Motion::Right)),
        edit(Editor::Select(Motion::Down)),
        edit(Editor::Scroll { lines: 3 }),
        edit(Editor::Edit(Edit::Insert('a'))),
        edit(Editor::Edit(Edit::Insert('b'))),
        Message::Repository(RepositoryAction::DiffViewport {
            card,
            offset: 40.0,
            height: 400.0,
            horizontal: 0.0,
            user_initiated: true,
        }),
        Message::Repository(RepositoryAction::DiskComparisonViewport {
            card,
            offset: 40.0,
            height: 400.0,
            horizontal: 0.0,
        }),
        Message::Repository(RepositoryAction::Language {
            card,
            action: repository_widget::EditorLspAction::Hover(None),
        }),
        Message::Palette(palette_ui::Action::Query("note".into())),
        Message::ContextInspector(InspectorAction::Resize {
            card,
            width: app.pane_inspector_width(card) + 0.2,
        }),
    ] {
        drop(app.update(message));
    }
    assert_eq!(projections(), before, "pane-local input projects nothing");

    // A clean file's first edit makes it block navigation. The capture
    // treats that as projected state, though no stage reads it yet, so the
    // edit projects; a further edit does not.
    let (clean, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "saved\n");
    app.cards
        .insert(card, CardRuntime::Repository(Box::new(clean)));
    drop(app.update(edit(Editor::Move(Motion::Right))));
    let dirty = |app: &Cagents| matches!(&app.cards[&card], CardRuntime::Repository(runtime) if runtime.is_dirty());
    assert!(!dirty(&app));
    let before = projections();
    drop(app.update(edit(Editor::Edit(Edit::Insert('c')))));
    assert!(dirty(&app));
    assert_eq!(projections(), before + 1, "the first edit dirties the file");
    let before = projections();
    drop(app.update(edit(Editor::Edit(Edit::Insert('d')))));
    assert_eq!(projections(), before, "a further edit projects nothing");
}

#[test]
fn window_snapshots_capture_editor_selection_without_changing_shared_recipe() {
    let (mut app, card) = editing_repository_app();
    let runtime = repository_runtime(&app, card);
    let expected = runtime.navigation().unwrap();
    let descriptor = runtime.descriptor.clone();
    app.card_state_mut(card).unwrap().kind = CardKind::Repository(descriptor.clone());
    let saved = app.persistent_workspace();
    assert_eq!(saved.repository_navigation.get(&card), Some(&expected));
    let CardKind::Repository(view) = &saved
        .cards
        .iter()
        .find(|state| state.id == card)
        .unwrap()
        .kind
    else {
        panic!("repository");
    };
    assert!(
        view.selected_file.is_none(),
        "the shared pane remains a repository browser"
    );
    let mut second_window = (*saved).clone();
    second_window.id = crate::model::WorkspaceId::new();
    second_window
        .repository_navigation
        .get_mut(&card)
        .unwrap()
        .selected_file = Some("other.txt".into());
    assert_eq!(
        app.persistent_workspace().repository_navigation[&card],
        expected
    );
    let close = crate::model::Existence::Closed {
        tombstone: crate::model::Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: None,
        },
    };
    Arc::make_mut(&mut app.durable)
        .cards
        .iter_mut()
        .find(|state| state.id == card)
        .unwrap()
        .existence = close;
    assert!(
        !app.persistent_workspace()
            .repository_navigation
            .contains_key(&card)
    );
    assert!(!app.durable.repository_navigation.contains_key(&card));
    assert_eq!(
        app.released_repository_navigation.get(&card),
        Some(&expected),
        "the window keeps where the closed editor was"
    );
    // A shared view reopening the same pane attaches it there again.
    Arc::make_mut(&mut app.durable)
        .cards
        .iter_mut()
        .find(|state| state.id == card)
        .unwrap()
        .existence = crate::model::Existence::Open;
    app.cards.remove(&card);
    drop(app.attach_repository_pane(card, descriptor));
    assert!(!app.released_repository_navigation.contains_key(&card));
}

#[test]
fn reordered_panes_keep_runtime_focus_and_restore_the_saved_order() {
    let (mut app, editor) = editing_repository_app();
    let mut order = vec![editor];
    for _ in 0..2 {
        let card = terminal_card_state();
        order.push(card.id);
        app.workspace
            .add_card(
                WorkspaceCard::new(
                    card.id,
                    &card.title,
                    CardWidth::Fraction(card.width_fraction),
                )
                .unwrap(),
                order.len() - 1,
                false,
            )
            .unwrap();
        app.cards.insert(card.id, CardRuntime::Loading);
        Arc::make_mut(&mut app.durable).cards.push(card);
    }
    let runtime = match &app.cards[&editor] {
        CardRuntime::Repository(runtime) => &**runtime as *const RepositoryRuntime,
        _ => unreachable!(),
    };
    let event = WorkspaceViewportEvent::Reordered {
        card: editor,
        before: None,
    };
    drop(app.update(Message::Viewport {
        generation: app.workspace_view_generation + 1,
        event,
    }));
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), order);
    drop(app.update(Message::Viewport {
        generation: app.workspace_view_generation,
        event,
    }));
    let expected = vec![order[1], order[2], editor];
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), expected);
    assert_eq!(app.workspace.focused(), Some(editor));
    let current = repository_runtime(&app, editor);
    assert_eq!(current as *const RepositoryRuntime, runtime);
    assert!(current.is_dirty());
    let saved: WorkspaceState =
        serde_json::from_slice(&serde_json::to_vec(&*app.persistent_workspace()).unwrap()).unwrap();
    let restored = Cagents::rebuild_workspace(&saved);
    assert_eq!(restored.order().collect::<Vec<_>>(), expected);
    assert_eq!(restored.focused(), Some(editor));
    drop(app.reorder_pane(editor, Some(CardId::new())));
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), expected);
}

#[test]
fn card_display_title_preserves_plain_names_and_provider_status_semantics() {
    let mut app = context_inspector_test_app(false);
    let mut card = terminal_card_state();
    let mut codex = launch_recipe("/repo");
    codex.program = "codex".into();
    codex.arguments = vec![
        "resume".into(),
        "01234567-89ab-cdef-0123-456789abcdef".into(),
    ];
    let hint = crate::model::agent_recovery::hint_from_launch(&codex).unwrap();
    for via_hint in [false, true] {
        let CardKind::Terminal(session) = &mut card.kind else {
            unreachable!()
        };
        if via_hint {
            session.launch = launch_recipe("/repo");
            session.resume_hint = Some(hint.clone());
        } else {
            session.launch = codex.clone();
            session.resume_hint = None;
        }
        for (saved, expected) in [
            ("Fix parser", "Fix parser"),
            ("⠋ Fix parser", "Fix parser"),
            ("[ ! ] Action Required | Fix parser", "Fix parser"),
            ("[!] Action Required", "Codex"),
            ("", "Codex"),
        ] {
            card.title = saved.into();
            assert_eq!(app.card_display_title(&card), expected);
        }
    }
    let CardKind::Terminal(session) = &mut card.kind else {
        unreachable!()
    };
    session.launch = launch_recipe("/repo");
    session.resume_hint = None;
    for title in ["Fix parser", "⠋ Fix parser", "[!] Action Required", ""] {
        card.title = title.into();
        assert_eq!(app.card_display_title(&card), title);
    }
    app.chrome_ui
        .user_titles
        .insert(card.id, "⠋ My name".into());
    assert_eq!(app.card_display_title(&card), "⠋ My name");
}

#[test]
fn repository_tab_chrome_tracks_the_selected_file_and_restores_the_pane_name() {
    let (mut app, card) = editing_repository_app();
    app.card_state_mut(card).unwrap().title = "My editor".into();
    let (runtime, _) = RepositoryRuntime::open_fixture(card, "src/main.rs", "fn main() {}\n");
    app.cards
        .insert(card, CardRuntime::Repository(Box::new(runtime)));
    let _ = app.sync_chrome();

    let chrome = app.card_chrome.get(&card).unwrap();
    assert_eq!(chrome.title, "main.rs");
    assert_eq!(chrome.caption, "/repo/src/main.rs");
    assert!(chrome.accessible_name(true).contains("main.rs"));
    assert!(chrome.close_name.contains("main.rs"));
    assert_eq!(app.card_state(card).unwrap().title, "My editor");

    let _ = app.update(Message::Repository(RepositoryAction::OpenFile {
        card,
        path: PathBuf::from("other.txt"),
    }));
    let chrome = app.card_chrome.get(&card).unwrap();
    assert_eq!(chrome.title, "other.txt");
    assert_eq!(chrome.caption, "/repo/other.txt");
    assert!(chrome.accessible_name(false).contains("other.txt"));
    assert!(chrome.close_name.contains("other.txt"));

    let _ = app.update(Message::Repository(RepositoryAction::BackToFiles { card }));
    let chrome = app.card_chrome.get(&card).unwrap();
    assert_eq!(chrome.title, "My editor");
    assert_eq!(
        chrome.caption,
        card_kind_caption(&app.card_state(card).unwrap().kind)
    );
    assert!(chrome.close_name.contains("My editor"));
    assert_eq!(app.card_state(card).unwrap().title, "My editor");
}

/// Discarding retires the Discard and Save commands and offers Back to
/// files in their place. Before this was fixed that repaint aborted the
/// process: the contextual inspector's commands were named, so the two
/// departing buttons stranded their emptied nodes for the surviving
/// buttons to draw against.
#[test]
fn discarding_an_edit_repaints_the_window() {
    use cosmic::iced::advanced::widget::Tree;

    let (mut app, card) = editing_repository_app();
    let mut renderer = headless_renderer();
    let mut tree = Tree::empty();

    present(&app, &mut renderer, &mut tree);
    assert_frame_is_faithful(&app, &tree);

    let _ = app.update(Message::Repository(RepositoryAction::DiscardEdits { card }));
    present(&app, &mut renderer, &mut tree);
    assert_frame_is_faithful(&app, &tree);
}

/// The same reconciliation, over the transitions that move a repository
/// card between its surfaces. Each one changes which commands the
/// inspector offers, which is the condition that strands a named node.
#[test]
fn moving_between_repository_surfaces_repaints_the_window() {
    use cosmic::iced::advanced::widget::Tree;

    let (mut app, card) = editing_repository_app();
    let mut renderer = headless_renderer();
    let mut tree = Tree::empty();
    present(&app, &mut renderer, &mut tree);

    for action in [
        RepositoryAction::ApplySourceSurface { card, diff: true },
        RepositoryAction::ApplySourceSurface { card, diff: false },
        RepositoryAction::BackToFiles { card },
        RepositoryAction::DiscardEdits { card },
        RepositoryAction::RefreshFiles { card },
    ] {
        let _ = app.update(Message::Repository(action));
        present(&app, &mut renderer, &mut tree);
        assert_frame_is_faithful(&app, &tree);
    }
}

/// The dirty-close dialog's controls are named too, and the row they sit
/// in changes membership: Discard leaves while a save is in flight and
/// comes back when the save fails, which is exactly the transition a user
/// walks through by answering "Save and close" to a file the disk then
/// refuses.
///
/// The dialog itself joins and leaves the popover libcosmic composes the
/// frame from, so opening one is a membership change in the outermost list
/// there is - which is why this starts from a frame with no dialog on it.
#[test]
fn a_failed_save_repaints_the_dirty_close_dialog() {
    use cosmic::iced::advanced::widget::Tree;

    if crate::repository_widget::test_support::isolated_test(
        "app::tests::a_failed_save_repaints_the_dirty_close_dialog",
    ) {
        return;
    }
    let (mut app, card) = editing_repository_app();
    let fixture = CloseSaveFixture::install(&mut app, card);
    CloseSaveFixture::edit(&mut app, card, "unsaved\n");
    let mut renderer = headless_renderer();
    let mut tree = Tree::empty();

    present(&app, &mut renderer, &mut tree);
    assert_frame_is_faithful(&app, &tree);

    let _ = app.update(Message::CloseCard(card));
    assert!(
        app.dialogs.dirty_repository_close.is_some(),
        "closing a card with an unsaved buffer asks before destroying it"
    );
    present(&app, &mut renderer, &mut tree);
    assert_frame_is_faithful(&app, &tree);

    // The save starts: Discard leaves, because there is nothing coherent
    // to abandon while a write is in flight.
    let task = app.update(Message::SaveAndCloseRepository(card));
    CloseSaveFixture::assert_saving(&app, card);
    present(&app, &mut renderer, &mut tree);
    assert_frame_is_faithful(&app, &tree);

    // The save fails: the buffer is dirty again and Discard comes back,
    // in the middle of the row rather than at its end.
    std::fs::remove_file(&fixture.path).unwrap();
    let failed = task_app_message(task);
    assert!(matches!(
        &failed,
        Message::Repository(RepositoryAction::RetainedSaveFinished {
            result: Err(crate::editor::retained_save::RetainedSaveError::Missing(_)),
            ..
        })
    ));
    assert!(!fixture.path.exists());
    assert!(!app.operation_recovery_pending());
    let _ = app.update(failed);
    assert!(
        matches!(app.cards.get(&card), Some(CardRuntime::Repository(runtime))
        if runtime.is_dirty() && runtime.can_abandon_unsaved_changes())
    );
    assert!(
        app.dialogs.dirty_repository_close.is_some(),
        "a failed save leaves the dialog up"
    );
    present(&app, &mut renderer, &mut tree);
    assert_frame_is_faithful(&app, &tree);
}

#[test]
fn card_close_still_discards_ordinary_editor_dirtiness() {
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let runtime = RepositoryRuntime::dirty_fixture(card);
    assert!(runtime.can_abandon_unsaved_changes());
    app.cards
        .insert(card, CardRuntime::Repository(Box::new(runtime)));

    let _ = app.update(Message::CloseCard(card));
    drop(app.update(Message::DiscardAndCloseRepository(card)));

    assert!(app.dialogs.dirty_repository_close.is_none());
    assert!(matches!(
        app.cards.get(&card),
        Some(CardRuntime::Repository(runtime)) if !runtime.blocks_navigation()
    ));
    assert!(app.pane_close_owned(card));
}

#[test]
fn application_close_advances_only_after_current_durability_fence_resolves() {
    if crate::repository_widget::test_support::isolated_test(
        "app::tests::application_close_advances_only_after_current_durability_fence_resolves",
    ) {
        return;
    }
    let mut app = context_inspector_test_app(true);
    let first = app.workspace.focused().unwrap();
    let second_state = terminal_card_state();
    let second = second_state.id;
    Arc::make_mut(&mut app.durable)
        .cards
        .push(second_state.clone());
    app.workspace
        .add_card(
            WorkspaceCard::new(
                second,
                second_state.title,
                CardWidth::Fraction(second_state.width_fraction),
            )
            .unwrap(),
            1,
            false,
        )
        .unwrap();
    let fixture = CloseSaveFixture::install(&mut app, first);
    let warning = fixture.post_persist_warning(&mut app, first);
    drop(app.update(warning));
    assert!(
        matches!(app.cards.get(&first), Some(CardRuntime::Repository(runtime))
        if runtime.is_dirty() && !runtime.is_saving() && runtime.blocks_navigation()
            && runtime.save_error().is_some_and(|warning| warning.contains("might not survive a power cut")))
    );
    app.cards.insert(
        second,
        CardRuntime::Repository(Box::new(RepositoryRuntime::dirty_fixture(second))),
    );
    let window = window::Id::unique();
    app.core.set_main_window_id(Some(window));

    let _ = app.update(Message::WindowCloseRequested(window));
    let _ = app.update(Message::DiscardAndCloseRepository(first));
    assert!(
        app.dialogs
            .dirty_repository_close
            .as_ref()
            .is_some_and(|close| close.card == first && close.remaining == [second])
    );

    let completion = fixture.durable_retry(&mut app, first);
    let _ = app.update(completion);

    assert!(
        app.dialogs
            .dirty_repository_close
            .as_ref()
            .is_some_and(|close| close.card == second
                && close.remaining.is_empty()
                && close.intent == DirtyCloseIntent::Application(window))
    );
    assert!(matches!(
        app.cards.get(&first),
        Some(CardRuntime::Repository(runtime)) if !runtime.blocks_navigation()
    ));
    assert!(matches!(
        app.cards.get(&second),
        Some(CardRuntime::Repository(runtime)) if runtime.blocks_navigation()
    ));
}

/// A card or window close stays behind its dialog after a post-persist
/// failure and a failed retry, and proceeds once a retry is durable.
#[test]
fn close_stays_fenced_after_post_persist_failure_until_retry_succeeds() {
    if crate::repository_widget::test_support::isolated_test(
        "app::tests::close_stays_fenced_after_post_persist_failure_until_retry_succeeds",
    ) {
        return;
    }
    for window_close in [false, true] {
        let mut app = context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let fixture = CloseSaveFixture::install(&mut app, card);
        let failure = fixture.post_persist_warning(&mut app, card);
        app.dialogs.dirty_repository_close = Some(DirtyRepositoryClose {
            card,
            remaining: VecDeque::new(),
            intent: if window_close {
                DirtyCloseIntent::Application(window::Id::unique())
            } else {
                DirtyCloseIntent::Card(card)
            },
        });

        let _ = app.update(failure);

        assert!(
            app.dialogs.dirty_repository_close.is_some(),
            "window close: {window_close}"
        );
        let runtime = repository_runtime(&app, card);
        assert!(runtime.is_dirty(), "window close: {window_close}");
        assert!(!runtime.is_saving(), "window close: {window_close}");
        assert!(runtime.blocks_navigation(), "window close: {window_close}");
        assert!(
            runtime
                .save_error()
                .is_some_and(|warning| warning.contains("might not survive a power cut")),
            "window close: {window_close}"
        );

        let retry_error = fixture.failed_retry(&mut app, card);

        assert!(
            app.dialogs.dirty_repository_close.is_some(),
            "window close: {window_close}"
        );
        let runtime = repository_runtime(&app, card);
        let message = runtime.save_error().expect("close dialog shows the error");
        assert!(
            message.contains(&retry_error),
            "window close: {window_close}"
        );
        assert!(
            message.contains("might not survive a power cut"),
            "window close: {window_close}"
        );
        assert!(runtime.blocks_navigation(), "window close: {window_close}");
        let context = runtime.inspector_context();
        assert!(context.can_reload, "window close: {window_close}");
        assert!(context.can_save, "window close: {window_close}");

        let completion = fixture.durable_retry(&mut app, card);
        let _close = app.update(completion);

        assert!(
            app.dialogs.dirty_repository_close.is_none(),
            "window close: {window_close}"
        );
        // The runtime remains until the close is committed.
        let runtime = repository_runtime(&app, card);
        assert!(!runtime.blocks_navigation(), "window close: {window_close}");
        assert!(
            runtime.save_error().is_none(),
            "window close: {window_close}"
        );
    }
}

#[test]
fn active_save_fences_direct_adjacent_pan_and_wheel_navigation() {
    let focused = CardId::new();
    assert!(focused_save_in_flight(Some(focused), |card| card == focused));
    assert!(!focused_save_in_flight(None, |_| true));
    assert!(!focused_save_in_flight(Some(focused), |_| false));

    let messages = [
        Message::NewTerminal,
        Message::NewEditor,
        Message::NewBrowser,
        Message::OpenLink(
            focused,
            Url::parse("https://example.com").unwrap(),
            crate::settings::LinkOpenGesture::ControlShiftClick,
        ),
        Message::ChatUi(chat_ui::Action::OpenUrl("https://example.com".into())),
        Message::PullRequestUi(pull_request_ui::Action::Open {
            repository: GitHubRepoKey::new("github.com", None, "o", "r").unwrap(),
            number: 1,
            url: Url::parse("https://github.com/o/r/pull/1").unwrap(),
            changes: false,
        }),
        Message::PullRequestUi(pull_request_ui::Action::OpenChanges {
            card: focused,
            path: PathBuf::from("/worktree"),
        }),
        Message::PullRequestUi(pull_request_ui::Action::OpenCheck(
            Url::parse("https://example.com").unwrap(),
        )),
        Message::FocusCard(CardId::new()),
        Message::FocusAdjacent(crate::workspace::FocusDirection::Right),
        Message::ToggleContextInspector,
        Message::Repository(RepositoryAction::NewTerminal { card: focused }),
        // Opening in a new slot, from a sidebar row or the palette.
        Message::Sidebar(SidebarAction::OpenInNewSlot(sidebar::SelectionRow::Card(
            focused,
        ))),
        Message::Sidebar(SidebarAction::OpenPaletteResultInNewSlot(
            sidebar::SelectionRow::Card(focused),
        )),
    ];
    assert!(
        messages
            .iter()
            .all(workspace_navigation_blocked_during_save)
    );

    assert!(completion_navigates(&Message::OpenCreatedPullRequest(
        Url::parse("https://github.com/owner/repo/pull/45").unwrap(),
    )));
    assert!(!completion_navigates(&Message::ExternalLinkOpened(Ok(()))));
}

/// The application messages `task` has ready at once, as the runtime
/// delivers them on its next turn.
pub(super) fn ready_app_messages(task: Task<Message>) -> Vec<Message> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll, Wake, Waker};

    struct SelfWake(AtomicBool);
    impl Wake for SelfWake {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }

    let Some(mut stream) = iced::runtime::task::into_stream(task) else {
        return Vec::new();
    };
    let woken = Arc::new(SelfWake(AtomicBool::new(false)));
    let waker = Waker::from(Arc::clone(&woken));
    let mut cx = Context::from_waker(&waker);
    let mut messages = Vec::new();
    // Nested `Task::batch` (`SelectAll` / `FuturesUnordered`) cooperatively
    // yields after polling 32 empty sub-batches while self-waking; continue
    // draining those self-woken yields so genuinely ready outputs are seen.
    let mut yields = 0usize;
    loop {
        woken.0.store(false, Ordering::Release);
        match stream.as_mut().poll_next(&mut cx) {
            Poll::Ready(Some(iced::runtime::Action::Output(cosmic::Action::App(message)))) => {
                messages.push(message);
            }
            Poll::Ready(Some(_)) => {}
            Poll::Ready(None) => break,
            Poll::Pending if woken.0.load(Ordering::Acquire) && yields < 1024 => {
                yields += 1;
            }
            Poll::Pending => break,
        }
    }
    messages
}

/// A local open that completes while a dialog is open or the focused pane
/// is saving waits for exactly that, as a device project entry does. The
/// pane's unsaved edits or its durability warning don't hold it longer:
/// the window would then jump to the project much later, after other
/// navigation.
#[test]
fn a_deferred_local_open_waits_only_for_a_dialog_or_a_save() {
    let repository = PathBuf::from("/srv/demo/.git");
    let project_id = ProjectId::new();
    // The focused pane is a repository whose runtime `runtime` makes.
    let app_with = |runtime: fn(CardId) -> RepositoryRuntime| {
        let mut app = context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        app.cards
            .insert(card, CardRuntime::Repository(Box::new(runtime(card))));
        *app.sidebar_model.projects = vec![SidebarProject::new(
            project_id,
            RepositoryId(project_id.as_uuid()),
            "demo".into(),
            repository.clone(),
            Vec::new(),
            Vec::new(),
        )];
        (app, card)
    };
    let created = |path: &Path| Message::WorktreeCreated {
        project_id,
        repository: repository.clone(),
        worktree: WorktreeRecord {
            id: crate::repository::stable_worktree_id(path),
            path: path.to_path_buf(),
            branch: Some("refs/heads/feature".into()),
            head_oid: None,
            detached: false,
            bare: false,
            lock: Default::default(),
            prunable_reason: None,
            created_at_unix_ms: None,
        },
        warnings: Vec::new(),
    };
    // The one open `task` releases.
    let released = |task: Task<Message>| {
        let opens = ready_app_messages(task)
            .into_iter()
            .filter(completion_navigates)
            .collect::<Vec<_>>();
        <[Message; 1]>::try_from(opens).expect("the open is released once")
    };
    let feature = PathBuf::from("/srv/demo-feature");

    // A read of the repository can list the worktree before it is announced.
    let (mut app, _) = app_with(RepositoryRuntime::dirty_fixture);
    drop(app.update(created(&feature)));
    drop(app.update(created(&feature)));
    assert_eq!(app.sidebar_model.projects[0].worktrees.len(), 1);

    // Under a dialog the open waits, and the window stays where it is.
    let (mut app, card) = app_with(RepositoryRuntime::dirty_fixture);
    let workspace_before = app.active_workspace.clone();
    app.resume_ui.open = true;
    drop(app.update(created(&feature)));
    assert_eq!(app.active_workspace, workspace_before);
    assert_eq!(app.deferred_navigation.len(), 1);
    // Closing the dialog releases it, though the pane is still unsaved, and
    // the window moves to the new checkout then.
    let [open] = released(app.update(Message::CancelDialog));
    assert!(
        matches!(&app.cards[&card], CardRuntime::Repository(runtime) if runtime.blocks_navigation())
    );
    assert!(app.deferred_navigation.is_empty());
    drop(app.update(open));
    assert_eq!(app.active_workspace.as_deref(), Some(feature.as_path()));

    // A save in flight holds it, with no dialog, until the save settles,
    // which reloads the pane's diff on the runtime.
    let executor = current_thread_runtime();
    let _entered = executor.enter();
    // The save leaves a durability warning, which still guards the pane but
    // not the open.
    let (mut app, card) = app_with(|card| RepositoryRuntime::post_persist_failure_fixture(card).0);
    let saved = RepositoryRuntime::post_persist_failure_fixture(card).1;
    let workspace_before = app.active_workspace.clone();
    drop(app.update(created(&feature)));
    assert_eq!(app.active_workspace, workspace_before);
    assert_eq!(app.deferred_navigation.len(), 1);
    let [open] = released(app.update(Message::Repository(saved)));
    assert!(matches!(
        &app.cards[&card],
        CardRuntime::Repository(runtime) if !runtime.is_saving() && runtime.blocks_navigation()
    ));
    drop(app.update(open));
    assert_eq!(app.active_workspace.as_deref(), Some(feature.as_path()));
}

/// Both ways a pull request creation fails: `gh` reports it, or the
/// creator itself errors.
fn pull_request_failures() -> [Result<PullRequestCreationOutcome, PullRequestNotSent>; 2] {
    [
        not_created(),
        Err(PullRequestNotSent::Refused(
            "pull request creator failed".into(),
        )),
    ]
}

/// `gh` exited 4 without creating the pull request.
fn not_created() -> Result<PullRequestCreationOutcome, PullRequestNotSent> {
    Ok(PullRequestCreationOutcome::NotCreated {
        failure: pull_request_test_failure(4),
        existing: None,
    })
}

/// Submits the authorized test dialog, which hides it until it completes.
fn submitted_pull_request(app: &mut Cagents) -> PullRequestDialog {
    let dialog = pull_request_test_dialog();
    authorize_pull_request_test(app, &dialog);
    app.dialogs.pull_request = Some(dialog.clone());
    let _ = app.update(Message::SubmitPullRequest);
    assert!(app.dialogs.pull_request.is_none());
    dialog
}

/// The current submission of `dialog` completing with `result`.
pub(super) fn pull_request_completion(
    app: &Cagents,
    dialog: &PullRequestDialog,
    result: Result<PullRequestCreationOutcome, PullRequestNotSent>,
) -> Message {
    Message::PullRequestCreated {
        dialog: Box::new(dialog.clone()),
        submission: uuid::Uuid::new_v4(),
        generation: app.dialogs.pull_request_generation,
        result,
    }
}

pub(super) fn pull_request_test_dialog() -> PullRequestDialog {
    PullRequestDialog {
        project_id: ProjectId::new(),
        repository: GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap(),
        worktree: None,
        base: "release".into(),
        head: "topic/authored-change".into(),
        branch: "topic/authored-change".into(),
        title: "Keep the authored title".into(),
        body: "A carefully authored description.\n\nWith details for reviewers.".into(),
        draft: true,
        retry_confirmation: None,
        candidate: None,
        edited: false,
    }
}

pub(super) fn authorize_pull_request_test(app: &mut Cagents, dialog: &PullRequestDialog) {
    app.repository_load.github_availability.insert(
        dialog.project_id,
        GitHubAvailability::Ready {
            repository_key: dialog.repository.clone(),
            pull_requests: Vec::new(),
            read: None,
        },
    );
}

fn pull_request_test_failure(exit_code: i32) -> crate::repository::ProcessFailure {
    crate::repository::ProcessFailure {
        kind: crate::repository::ProcessFailureKind::Exit,
        program: "gh".into(),
        exit_code: Some(exit_code),
        signal: None,
        stdout: Vec::new(),
        stderr: b"pull request create failed".to_vec(),
        message: "pull request create failed".into(),
        started: true,
    }
}

#[test]
fn pull_request_single_line_fields_submit_on_enter() {
    let mut app = context_inspector_test_app(false);
    let dialog = pull_request_test_dialog();
    authorize_pull_request_test(&mut app, &dialog);
    app.dialogs.pull_request = Some(dialog);
    for id in [
        pull_request_dialog_focus_id(),
        widget::Id::new("dialog.pull-request.head"),
        widget::Id::new("dialog.pull-request.base"),
    ] {
        let (messages, _) = dialog_ui::tests::key_control(
            app.dialog().unwrap(),
            id,
            dialog_ui::tests::key_press(keyboard::key::Named::Enter),
        );
        assert_eq!(
            messages
                .iter()
                .filter(|message| matches!(message, Message::SubmitPullRequest))
                .count(),
            1
        );
        // Native text_editor::unfocus queues ClearSelection. Focusing any
        // single-line field flushes that pending edit on the next event.
        assert!(
            messages.iter().all(|message| matches!(
                message,
                Message::SubmitPullRequest
                    | Message::PullRequestBodyChanged(widget::text_editor::Action::ClearSelection)
            )),
            "unexpected Enter callbacks: {messages:?}"
        );
    }
}

#[test]
fn pull_request_enter_and_reducer_refuse_blank_fields_without_creator_task() {
    for field in 0..3 {
        for value in ["", "   ", "\t"] {
            let mut app = context_inspector_test_app(false);
            let mut dialog = pull_request_test_dialog();
            authorize_pull_request_test(&mut app, &dialog);
            match field {
                0 => dialog.title = value.into(),
                1 => dialog.head = value.into(),
                _ => dialog.base = value.into(),
            }
            app.dialogs.pull_request = Some(dialog.clone());
            assert!(!app.pull_request_submission_allowed());
            for id in [
                pull_request_dialog_focus_id(),
                widget::Id::new("dialog.pull-request.head"),
                widget::Id::new("dialog.pull-request.base"),
            ] {
                let (messages, _) = dialog_ui::tests::key_control(
                    app.dialog().unwrap(),
                    id,
                    dialog_ui::tests::key_press(keyboard::key::Named::Enter),
                );
                assert!(
                    !messages
                        .iter()
                        .any(|message| matches!(message, Message::SubmitPullRequest))
                );
            }
            let task = app.update(Message::SubmitPullRequest);
            assert_eq!(task.units(), 0, "invalid form must schedule no creator");
            assert_eq!(app.dialogs.pull_request.as_ref(), Some(&dialog));
        }
    }
}

#[test]
fn pull_request_editor_preserves_multiline_markdown_on_rejection() {
    let mut app = context_inspector_test_app(false);
    let mut dialog = pull_request_test_dialog();
    authorize_pull_request_test(&mut app, &dialog);
    dialog.title.clear();
    app.dialogs.pull_request = Some(dialog);
    let markdown = "Summary\n\n- [ ] First task\n- [x] Second task\n\n~~~rust\nlet value = 1;\n~~~";
    let _ = app.update(Message::PullRequestBodyChanged(
        iced::widget::text_editor::Action::SelectAll,
    ));
    let _ = app.update(Message::PullRequestBodyChanged(
        iced::widget::text_editor::Action::Edit(iced::widget::text_editor::Edit::Paste(
            std::sync::Arc::new(markdown.into()),
        )),
    ));
    let _ = app.update(Message::SubmitPullRequest);
    assert_eq!(
        app.dialogs.pull_request.as_ref().unwrap().body.0.text(),
        markdown
    );
}

#[test]
fn pull_request_local_rejection_preserves_authored_draft() {
    let mut app = context_inspector_test_app(false);
    let mut dialog = pull_request_test_dialog();
    authorize_pull_request_test(&mut app, &dialog);
    dialog.title.clear();
    app.dialogs.pull_request = Some(dialog.clone());

    let _ = app.update(Message::SubmitPullRequest);

    assert_eq!(app.dialogs.pull_request.as_ref(), Some(&dialog));
}

/// GitHub couldn't be read while the form was open. That says nothing against
/// the repository it was opened for, so its pull request can still be created
/// there, and only there.
#[test]
fn a_failed_github_read_leaves_the_pull_request_form_creating() {
    for unread in [
        GitHubAvailability::Failed {
            detail: "error connecting to api.github.com".into(),
        },
        GitHubAvailability::RateLimited {
            limit: crate::github::polling::RateLimit::secondary(1),
        },
    ] {
        let mut app = context_inspector_test_app(false);
        let dialog = pull_request_test_dialog();
        authorize_pull_request_test(&mut app, &dialog);
        app.repository_load
            .review_repositories
            .insert(dialog.project_id, dialog.repository.clone());
        app.dialogs.pull_request = Some(dialog.clone());
        app.repository_load
            .github_availability
            .insert(dialog.project_id, unread);
        assert!(app.pull_request_submission_allowed());

        // The project's remotes name another repository since.
        app.repository_load.review_repositories.insert(
            dialog.project_id,
            GitHubRepoKey::new("github.com", None, "owner", "fork").unwrap(),
        );
        assert!(!app.pull_request_submission_allowed());
        drop(app.update(Message::SubmitPullRequest));
        assert_eq!(app.dialogs.pull_request.as_ref(), Some(&dialog));

        app.repository_load
            .review_repositories
            .insert(dialog.project_id, dialog.repository.clone());
        drop(app.update(Message::SubmitPullRequest));
        assert!(app.dialogs.pull_request.is_none(), "it is being created");
    }
}

/// What still refuses a pull request is said beside Create, and reading
/// GitHub again, by the button or by coming back to the window, lets it be
/// created with everything as it was typed.
#[test]
fn a_pull_request_form_that_cannot_create_says_why_and_reads_github_again() {
    fn words(app: &Cagents) -> Vec<String> {
        chat_ui::tests::texts(app.dialog().unwrap(), iced::Size::new(900.0, 900.0))
    }
    let window = window::Id::RESERVED;
    let ways_back = [
        Message::PullRequestReadAgain,
        Message::RefreshUi(refresh_ui::Action::Focused(window, true)),
    ];
    for read_again in ways_back {
        let mut app = context_inspector_test_app(false);
        app.core.set_main_window_id(Some(window));
        let dialog = pull_request_test_dialog();
        let project = dialog.project_id;
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "repo".into(),
            PathBuf::from("/unaccessed"),
            Vec::new(),
            Vec::new(),
        ));
        authorize_pull_request_test(&mut app, &dialog);
        app.dialogs.pull_request = Some(dialog.clone());
        let retry = |words: &[String]| words.iter().any(|text| text == "Try again");
        assert!(!retry(&words(&app)));

        let signed_out = GitHubAvailability::Unauthenticated;
        let why = signed_out.label();
        app.repository_load
            .github_availability
            .insert(project, signed_out);
        assert!(!app.pull_request_submission_allowed());
        let shown = words(&app);
        assert!(shown.iter().any(|text| text == why), "{shown:?}");
        assert!(retry(&shown), "{shown:?}");

        drop(app.update(read_again));
        assert!(app.sidebar_model.project(project).unwrap().reloading);
        assert!(app.repository_load.generations.contains_key(&project));
        assert!(!retry(&words(&app)), "it is being read");

        authorize_pull_request_test(&mut app, &dialog);
        assert!(app.pull_request_submission_allowed());
        assert!(!words(&app).iter().any(|text| text == why));
        assert_eq!(app.dialogs.pull_request.as_ref(), Some(&dialog));

        // Reading again can't help once the project is another repository.
        app.repository_load.github_availability.insert(
            project,
            GitHubAvailability::Ready {
                repository_key: GitHubRepoKey::new("github.com", None, "owner", "fork").unwrap(),
                pull_requests: Vec::new(),
                read: None,
            },
        );
        assert!(!app.pull_request_submission_allowed());
        let shown = words(&app);
        assert!(
            shown.iter().any(|text| text.contains("owner/fork")),
            "{shown:?}"
        );
        assert!(!retry(&shown), "{shown:?}");
    }
}

/// Someone can sign in to GitHub from a terminal beside the window, which then
/// stays in view. Coming back reads GitHub once, and only for a form that
/// can't create without it.
#[test]
fn coming_back_from_a_terminal_beside_the_window_reads_github_for_the_form() {
    let window = window::Id::RESERVED;
    let mut app = context_inspector_test_app(false);
    app.core.set_main_window_id(Some(window));
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Occluded(
        window, false,
    ))));
    let dialog = pull_request_test_dialog();
    let project = dialog.project_id;
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "repo".into(),
        PathBuf::from("/unaccessed"),
        Vec::new(),
        Vec::new(),
    ));
    authorize_pull_request_test(&mut app, &dialog);
    app.dialogs.pull_request = Some(dialog);
    let leave_and_return = |app: &mut Cagents| {
        for focused in [false, true] {
            drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
                window, focused,
            ))));
        }
    };
    let before = app.repository_load.sequence;
    leave_and_return(&mut app);
    assert_eq!(app.repository_load.sequence, before, "it can create");

    app.repository_load
        .github_availability
        .insert(project, GitHubAvailability::Unauthenticated);
    leave_and_return(&mut app);
    assert!(app.sidebar_model.project(project).unwrap().reloading);
    assert_eq!(app.repository_load.sequence, before + 1);
    leave_and_return(&mut app);
    assert_eq!(app.repository_load.sequence, before + 1, "it is being read");
}

/// What a person wrote for a pull request is saved as they write it, comes
/// back when they create one from the same branch, and goes once it exists.
#[test]
fn a_pull_request_that_is_not_created_is_saved_with_the_window() {
    fn open(app: &mut Cagents, dialog: &PullRequestDialog) -> PullRequestDialog {
        drop(app.open_pull_request_dialog(PullRequestDialog {
            title: String::new(),
            body: String::new().into(),
            draft: false,
            ..dialog.clone()
        }));
        app.dialogs.pull_request.clone().unwrap()
    }
    let blank = PullRequestDialog {
        body: "Why.\n\nHow.".into(),
        ..pull_request_test_dialog()
    };
    let mut app = context_inspector_test_app(false);
    authorize_pull_request_test(&mut app, &blank);
    open(&mut app, &blank);
    assert!(app.unsent_text().is_empty(), "nothing is written yet");
    app.navigation_save = None;
    drop(app.update(Message::PullRequestTitleChanged("Fix startup".into())));
    assert!(app.navigation_save.is_some(), "typing alone saves it");
    drop(app.update(Message::PullRequestBodyChanged(
        iced::widget::text_editor::Action::Edit(iced::widget::text_editor::Edit::Paste(
            std::sync::Arc::new(blank.body.0.text()),
        )),
    )));
    let saved = app.persistent_workspace().unsent_text.clone();
    assert_eq!(saved.pull_requests.len(), 1);

    // After a crash, or a dismissed dialog, for that branch only.
    drop(app.update(Message::CancelDialog));
    let mut restarted = context_inspector_test_app(false);
    authorize_pull_request_test(&mut restarted, &blank);
    restarted.restore_unsent_text(saved.clone());
    assert_eq!(restarted.unsent_text(), saved);
    for app in [&mut app, &mut restarted] {
        let other = PullRequestDialog {
            branch: "other".into(),
            ..blank.clone()
        };
        assert_eq!(open(app, &other).title, "");
        let back = open(app, &blank);
        assert_eq!(back.title, "Fix startup");
        assert_eq!(back.body, blank.body);
        assert_eq!(back.retry_confirmation, None);
    }

    // Cut off while GitHub is asked, it may exist: it asks before a second.
    let dialog = app.dialogs.pull_request.clone().unwrap();
    drop(app.update(Message::SubmitPullRequest));
    let sent = app.durable.unsent_text.clone();
    assert!(sent.pull_requests[0].sent, "saved before gh runs");
    restarted.restore_unsent_text(sent);
    assert_eq!(open(&mut restarted, &blank).retry_confirmation, Some(false));

    // Refused, it is only text again; created, it is gone.
    let refused = Err(PullRequestNotSent::Refused("rate limited".into()));
    drop(app.update(pull_request_completion(&app, &dialog, refused)));
    assert!(!app.unsent_text().pull_requests[0].sent);
    let created = || {
        Ok(PullRequestCreationOutcome::Created {
            key: crate::github::PullRequestKey::new(blank.repository.clone(), 1).unwrap(),
            url: Url::parse("https://github.com/owner/repo/pull/1").unwrap(),
            pull_request: None,
            normalization_warning: None,
        })
    };
    // Changed in a dialog opened again meanwhile, it stays, and no longer asks.
    drop(app.update(Message::SubmitPullRequest));
    assert_eq!(open(&mut app, &blank).retry_confirmation, Some(false));
    drop(app.update(Message::PullRequestTitleChanged("Follow up".into())));
    drop(app.update(pull_request_completion(&app, &dialog, created())));
    assert!(
        app.deferred_navigation.is_empty(),
        "the answer doesn't wait"
    );
    let changed = app.dialogs.pull_request.clone().unwrap();
    assert_eq!(changed.title, "Follow up");
    let url = Url::parse("https://github.com/owner/repo/pull/1").unwrap();
    drop(app.update(Message::OpenCreatedPullRequest(url)));
    assert_eq!(app.deferred_navigation.len(), 1, "its page does");
    assert_eq!(changed.retry_confirmation, None);
    assert!(!app.unsent_text().pull_requests[0].sent);
    // Opened again and left as it was sent, it goes with its dialog.
    drop(app.update(Message::SubmitPullRequest));
    open(&mut app, &blank);
    drop(app.update(pull_request_completion(&app, &changed, created())));
    assert!(app.dialogs.pull_request.is_none());
    assert!(app.persistent_workspace().unsent_text.is_empty());

    // Cleared by hand, nothing is kept either.
    open(&mut app, &blank);
    drop(app.update(Message::PullRequestTitleChanged("Again".into())));
    drop(app.update(Message::PullRequestTitleChanged(String::new())));
    assert!(app.unsent_text().is_empty());
}

/// A pull request that was there already ends what was written for it only
/// when it says the same, and is the candidate's only when it is from the
/// checkout's branch, where that is pushed.
#[test]
fn a_pull_request_that_was_there_already_drops_only_text_it_says() {
    let mut app = context_inspector_test_app(false);
    let dialog = PullRequestDialog {
        worktree: Some("/repo/topic".into()),
        ..pull_request_test_dialog()
    };
    authorize_pull_request_test(&mut app, &dialog);
    let mut existing = crate::github::fixture_pull_request(7);
    existing.title = dialog.title.clone();
    existing.body = Some(dialog.body.0.text().replace('\n', "\r\n"));
    let answer = |existing: Option<&crate::github::PullRequest>| {
        let mut failure = pull_request_test_failure(1);
        failure.stderr = b"a pull request for branch \"topic\" into branch \"main\" already exists:\nhttps://github.com/o/r/pull/7\n".to_vec();
        Ok(PullRequestCreationOutcome::NotCreated {
            failure,
            existing: existing.cloned().map(Box::new),
        })
    };

    // It says something else, or nobody knows what it says: all is kept.
    let mut other = existing.clone();
    other.body = Some("Somebody else's.".into());
    let mut retitled = existing.clone();
    retitled.title = "Another title".into();
    let mut unread = existing.clone();
    unread.body = None;
    for there in [Some(&other), Some(&retitled), Some(&unread), None] {
        app.dialogs.pull_request = Some(dialog.clone());
        drop(app.update(Message::SubmitPullRequest));
        drop(app.update(pull_request_completion(&app, &dialog, answer(there))));
        assert_eq!(app.dialogs.pull_request.as_ref(), Some(&dialog));
        let kept = app.unsent_text().pull_requests;
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].body, dialog.body.0.text());
        assert!(!kept[0].sent);
        let said = &latest_notice(&app).message;
        assert!(said.starts_with("Your text is kept."), "{said}");
    }

    // It says the same: it is what was sent before, and nothing is kept.
    drop(app.update(Message::SubmitPullRequest));
    drop(app.update(pull_request_completion(
        &app,
        &dialog,
        answer(Some(&existing)),
    )));
    assert!(app.dialogs.pull_request.is_none());
    assert!(app.unsent_text().is_empty());

    // Whose it is doesn't depend on what it says.
    let pushed = GitHubRepoKey::new("github.com", None, "me", "r").unwrap();
    let mut row = SidebarWorktree::from_durable(
        WorktreeId::new(),
        "/repo/topic".into(),
        Some("topic".into()),
    );
    row.head_repository = Some(pushed);
    app.sidebar_model.projects.push(SidebarProject::new(
        dialog.project_id,
        RepositoryId::new(),
        "repo".into(),
        "/repo".into(),
        vec![row],
        Vec::new(),
    ));
    let from = |owner: &str, branch: &str| {
        let mut found = other.clone();
        found.head_ref_name = branch.into();
        found.head_repository = Some(crate::github::GitHubHeadRepository { name: "r".into() });
        found.head_repository_owner = Some(crate::github::GitHubActor {
            login: owner.into(),
            name: None,
            is_bot: false,
        });
        found
    };
    assert!(app.is_from_checkout(&dialog, &from("me", "topic")));
    assert!(!app.is_from_checkout(&dialog, &from("me", "another")));
    assert!(!app.is_from_checkout(&dialog, &from("someone", "topic")));
    assert!(!app.is_from_checkout(&dialog, &other), "it doesn't say");
    let elsewhere = PullRequestDialog {
        worktree: None,
        ..dialog.clone()
    };
    assert!(!app.is_from_checkout(&elsewhere, &from("me", "topic")));
}

/// Escape, Cancel and a click outside all leave what was written for the
/// next time.
#[test]
fn a_pull_request_form_closed_any_way_comes_back_as_it_was() {
    let ways_out: [fn(&mut Cagents); 3] = [
        |app| Keyboard::new(app).press(keyboard::key::Named::Escape),
        |app| drop(app.update(Message::CancelDialog)),
        |app| {
            click_at(app, iced::Point::new(60.0, 600.0));
        },
    ];
    for (way, close) in ways_out.into_iter().enumerate() {
        let mut app = context_inspector_test_app(false);
        let blank = PullRequestDialog {
            title: String::new(),
            body: String::new().into(),
            ..pull_request_test_dialog()
        };
        drop(app.open_pull_request_dialog(blank.clone()));
        drop(app.update(Message::PullRequestTitleChanged("Fix startup".into())));
        drop(app.update(Message::PullRequestBodyChanged(
            iced::widget::text_editor::Action::Edit(iced::widget::text_editor::Edit::Paste(
                Arc::new("Why.\n\nHow.".into()),
            )),
        )));
        let written = app.dialogs.pull_request.clone().unwrap();
        close(&mut app);
        assert!(app.dialogs.pull_request.is_none(), "way {way}");
        drop(app.open_pull_request_dialog(blank));
        let back = app.dialogs.pull_request.as_ref().unwrap();
        assert_eq!(back.title, "Fix startup", "way {way}");
        assert_eq!(back.body, written.body, "way {way}");
    }
}

#[test]
fn pull_request_remote_failure_restores_hidden_draft_for_retry() {
    for result in pull_request_failures() {
        let mut app = context_inspector_test_app(false);
        // Dropping the task avoids invoking gh; the update transition itself
        // must remove the draft until its asynchronous completion arrives.
        let dialog = submitted_pull_request(&mut app);
        let _ = app.update(pull_request_completion(&app, &dialog, result));

        assert_eq!(app.dialogs.pull_request.as_ref(), Some(&dialog));
        let _ = app.update(Message::SubmitPullRequest);
        assert!(app.dialogs.pull_request.is_none(), "retry should submit");
    }
}

#[test]
fn pull_request_failure_leaves_focus_with_a_dialog_opened_meanwhile() {
    for result in pull_request_failures() {
        let mut app = context_inspector_test_app(false);
        let dialog = submitted_pull_request(&mut app);
        app.resume_ui.open = true;
        let mut frames = AppFrames::new();
        frames.settle(
            &mut app,
            iced::widget::operation::focus(resume_ui::focus_id()).map(cosmic::Action::App),
        );
        let failed = app.update(pull_request_completion(&app, &dialog, result));
        frames.settle(&mut app, failed);
        assert_eq!(app.dialogs.pull_request.as_ref(), Some(&dialog));
        assert!(app.resume_ui.open);
        assert!(frames.contains("conversation-resume.search"));
        assert!(!frames.contains("dialog.pull-request.title"));
        assert_eq!(frames.focused, Some(resume_ui::focus_id()));
        let close = app.update(Message::ResumeConversation(resume_ui::Action::Close));
        frames.settle(&mut app, close);
        assert!(!frames.contains("conversation-resume.search"));
        assert!(frames.contains("dialog.pull-request.title"));
        assert_eq!(frames.focused, Some(pull_request_dialog_focus_id()));
        assert_eq!(app.dialogs.pull_request, Some(dialog));
    }
}

#[test]
fn pull_request_failure_leaves_focus_with_the_command_palette() {
    for result in pull_request_failures() {
        let (mut app, _) = dirty_repository_app();
        let dialog = submitted_pull_request(&mut app);
        let mut frames = AppFrames::new();
        let open = app.update(Message::Palette(palette_ui::Action::Open));
        frames.settle(&mut app, open);
        let query = app.update(Message::Palette(palette_ui::Action::Query("res".into())));
        frames.settle(&mut app, query);
        assert_eq!(frames.focused, Some(widget::Id::new("palette.query")));
        let failed = app.update(pull_request_completion(&app, &dialog, result));
        frames.settle(&mut app, failed);
        assert!(frames.contains("palette.query"));
        assert!(!frames.contains("dialog.pull-request.title"));
        assert_eq!(frames.focused, Some(widget::Id::new("palette.query")));

        frames.press(&mut app, keyboard::key::Named::Escape);
        assert!(!frames.contains("palette.query"));
        assert!(frames.contains("dialog.pull-request.title"));
        assert_eq!(frames.focused, Some(pull_request_dialog_focus_id()));
        assert_eq!(app.dialogs.pull_request.as_ref(), Some(&dialog));
    }
}

/// The new-tab menu opens on its first row, and the arrow keys and Tab step
/// from wherever its keyboard is, round from the last row to the first, so
/// a row the pointer moved the keyboard to is where the next key starts.
#[test]
fn new_tab_menu_keys_step_from_the_row_the_keyboard_is_on() {
    use keyboard::key::Named;
    let mut app = context_inspector_test_app(false);
    let mut frames = AppFrames::new();
    let open = app.update(Message::ChromeUi(chrome_ui::Action::ToggleNewTab));
    frames.settle(&mut app, open);
    let rows: Vec<_> = chrome_ui::new_tab_choices()
        .map(|(_, _, _, id)| widget::Id::new(id))
        .collect();
    assert_eq!(frames.focused.as_ref(), Some(&rows[0]));
    frames.press(&mut app, Named::ArrowDown);
    assert_eq!(frames.focused.as_ref(), Some(&rows[1]));
    frames.press(&mut app, Named::ArrowUp);
    frames.press(&mut app, Named::ArrowUp);
    assert_eq!(frames.focused.as_ref(), rows.last(), "round to the last");
    frames.press(&mut app, Named::Tab);
    assert_eq!(
        frames.focused.as_ref(),
        Some(&rows[0]),
        "round to the first"
    );
    // The pointer took the keyboard to the third row.
    let third = iced::widget::operation::focus(rows[2].clone());
    frames.settle(&mut app, third);
    frames.press(&mut app, Named::ArrowDown);
    assert_eq!(frames.focused.as_ref(), Some(&rows[3]));
    assert_eq!(app.chrome_ui.open_popup(), Some(chrome_ui::Popup::NewTab));

    // Editor is unavailable with no project: Enter does nothing and keys step past it.
    frames.press(&mut app, Named::Enter);
    assert_eq!(app.chrome_ui.open_popup(), Some(chrome_ui::Popup::NewTab));
    assert_eq!(frames.focused.as_ref(), Some(&rows[3]));
    assert!(
        app.notices.is_empty(),
        "pressing Enter on unavailable Editor must not flash a warning notice"
    );
    assert!(app.workspace.cards().is_empty());
    frames.press(&mut app, Named::ArrowDown);
    assert_eq!(frames.focused.as_ref(), Some(&rows[4]));
    frames.press(&mut app, Named::ArrowUp);
    assert_eq!(frames.focused.as_ref(), Some(&rows[3]));
    frames.press(&mut app, Named::ArrowUp);
    assert_eq!(frames.focused.as_ref(), Some(&rows[2]));
}

/// A project with its main checkout at `/repo` and a `feature` worktree.
fn editor_scope_project(app: &mut Cagents) -> (ProjectId, PathBuf, PathBuf) {
    let project = ProjectId::new();
    let main = PathBuf::from("/repo");
    let feature = PathBuf::from("/repo/.worktrees/feature");
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "repo".into(),
        main.clone(),
        vec![
            SidebarWorktree::from_durable(WorktreeId::new(), main.clone(), Some("main".into())),
            SidebarWorktree::from_durable(
                WorktreeId::new(),
                feature.clone(),
                Some("feature".into()),
            ),
        ],
        Vec::new(),
    ));
    (project, main, feature)
}

fn launch_editor(app: &mut Cagents, frames: &mut AppFrames) {
    let launch = app.update(Message::ChromeUi(chrome_ui::Action::Launch(
        chrome_ui::NewTab::Editor,
    )));
    frames.settle(app, launch);
}

/// The new-tab menu's Editor opens where New terminal would start: in the
/// worktree holding the focused terminal's directory, even one nested in
/// another checkout and not the one the sidebar shows. It lands after the
/// focused pane, focused, at its file list. With no project, nothing opens
/// and the notice says what to do.
#[test]
fn new_tab_editor_opens_where_a_new_terminal_would() {
    let mut app = context_inspector_test_app(true);
    let opener = app.workspace.focused().unwrap();
    let mut frames = AppFrames::new();

    launch_editor(&mut app, &mut frames);
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![opener]);
    assert!(
        app.notices
            .entries
            .iter()
            .any(|entry| entry.notice.message == "Open a project to browse its files"),
        "the person learns why no editor opened"
    );

    let (project, main, feature) = editor_scope_project(&mut app);
    app.active_workspace = Some(feature.clone());
    assert!(app.sidebar_state.sync_active_worktree(
        &app.sidebar_model,
        &SidebarFocus::Repository {
            worktree: main.clone(),
        },
    ));
    // The terminal's shell moved into the nested worktree.
    app.terminal_ui
        .working_directories
        .insert(opener, feature.join("src"));
    assert_eq!(
        app.editor_worktree().map(|key| key.canonical_path),
        Some(feature.clone()),
        "the menu row names the worktree a terminal would start in"
    );
    launch_editor(&mut app, &mut frames);

    let editor = app.workspace.focused().expect("the editor is focused");
    assert_ne!(editor, opener);
    let order: Vec<_> = app.workspace.order().collect();
    let at = |card| order.iter().position(|&shown| shown == card);
    assert_eq!(
        at(editor),
        at(opener).map(|index| index + 1),
        "the editor joins right after the pane it was opened from"
    );
    let Some(CardKind::Repository(view)) = app.card_state(editor).map(|card| &card.kind) else {
        panic!("the new pane is an editor");
    };
    assert_eq!(view.project, project);
    assert_eq!(view.worktree, feature);
    assert_eq!(view.selected_file, None);
    assert!(
        app.pane_inspectors.is_open(editor),
        "its pane lists no files, so its inspector opens to list them"
    );
    assert_eq!(
        app.workspace_view_shown(),
        Some(context_sections::WorkspaceView::Files),
        "the inspector shows Files, not source control"
    );
    assert_eq!(
        app.workspace_view_for(opener),
        context_sections::WorkspaceView::SourceControl,
        "opening an editor keeps other panes' inspectors on Source control"
    );
    assert_eq!(
        app.context_sections.workspace_view,
        context_sections::WorkspaceView::SourceControl,
        "opening an editor does not overwrite the window's saved Workspace view"
    );
}

#[test]
fn opening_a_new_editor_does_not_expand_a_collapsed_workspace_section_for_other_panes() {
    let mut app = context_inspector_test_app(true);
    let mut frames = AppFrames::new();
    let (_, main, _) = editor_scope_project(&mut app);
    app.active_workspace = Some(main);
    app.context_sections
        .set_open(context_sections::Section::Workspace, false);
    launch_editor(&mut app, &mut frames);
    let editor = app.workspace.focused().expect("the editor is focused");
    assert!(
        app.workspace_open(editor),
        "the new editor still shows its own Files tree"
    );
    assert_eq!(
        app.workspace_view_for(editor),
        context_sections::WorkspaceView::Files
    );
    assert!(
        !app.context_sections
            .is_open(context_sections::Section::Workspace),
        "opening an editor leaves a collapsed Workspace section collapsed for chats"
    );
    assert_eq!(
        app.context_sections.workspace_view,
        context_sections::WorkspaceView::SourceControl
    );
}

/// In a pane too narrow to dock its inspector, the new editor's Files cover
/// its empty content, and a file picked there opens in sight: the list
/// steps aside as Escape would put it away.
#[test]
fn new_editor_in_a_narrow_pane_lists_its_files_over_it_until_one_is_picked() {
    let mut app = context_inspector_test_app(true);
    let mut frames = AppFrames::new();
    let (_, main, _) = editor_scope_project(&mut app);
    app.active_workspace = Some(main);
    drop(app.update(Message::Viewport {
        generation: app.workspace_view_generation,
        event: WorkspaceViewportEvent::Resized(500.0),
    }));
    launch_editor(&mut app, &mut frames);
    app.settle_pane_inspectors();
    let editor = app.workspace.focused().expect("the editor is focused");
    assert!(app.pane_too_narrow(editor));
    assert_eq!(
        app.pane_inspector_layout(editor),
        Some(InspectorLayout::Overlay)
    );
    assert_eq!(
        app.workspace_view_shown(),
        Some(context_sections::WorkspaceView::Files)
    );

    let key = app.editor_worktree().expect("the editor's worktree");
    let pick = app.route_panel_open_in(&key, &RepoPath::parse("README.md").unwrap(), Some(editor));
    frames.settle(&mut app, pick);
    let slid = app.advance_pane_inspector_transitions(Instant::now() + DIALOG_TRANSITION_DURATION);
    frames.settle(&mut app, slid);
    assert_eq!(
        frames.focused,
        Some(app.card_keyboard_focus(editor)),
        "the keyboard follows the file into the editor, not to the inspector's toggle"
    );
    assert_ne!(
        frames.focused,
        Some(card_control_id(editor, "inspector.toggle"))
    );
    assert_eq!(
        app.pending_panel_open.as_ref().map(|open| open.card),
        Some(editor),
        "the file opens in the editor whose list it was picked from"
    );
    assert!(!app.pane_inspectors.is_open(editor));
    assert!(
        app.pane_inspectors.is_deferred(editor),
        "picking a file defers the narrow inspector rather than closing it"
    );
    assert!(
        !app.pane_inspectors
            .choices(|_| true)
            .closed
            .contains(&editor),
        "picking a file must not record the inspector as closed by choice"
    );
    assert_eq!(
        app.pane_inspector_layout(editor),
        None,
        "nothing covers the file it opens"
    );

    // Widening the pane brings the deferred inspector back docked.
    drop(app.update(Message::Viewport {
        generation: app.workspace_view_generation,
        event: WorkspaceViewportEvent::Resized(1400.0),
    }));
    app.settle_pane_inspectors();
    assert!(
        app.pane_inspectors.is_open(editor),
        "widening the pane restores the deferred inspector"
    );
    assert_eq!(
        app.pane_inspector_layout(editor),
        Some(InspectorLayout::Docked)
    );
}

/// Where New terminal's directory is in no listed worktree, the editor
/// opens on the worktree the sidebar shows, or, with no worktree shown and
/// one project open, on that project's main checkout. The palette offers
/// New editor, unbound, only while there is one to open on.
#[test]
fn new_editor_falls_back_to_the_sidebar_worktree_or_the_only_project() {
    let mut app = context_inspector_test_app(true);
    let opener = app.workspace.focused().unwrap();
    assert!(app.settings.keyboard_shortcuts.new_editor.is_empty());
    let offered = |app: &mut Cagents| {
        let _ = app.update_palette(palette_ui::Action::Open);
        let _ = app.update_palette(palette_ui::Action::Query("new editor".into()));
        let offered = app.palette_entries().iter().any(|(label, _, message)| {
            label == "New editor"
                && matches!(
                    message,
                    Message::RunCommand(workspace_widget::GlobalShortcut::NewEditor)
                )
        });
        let _ = app.update_palette(palette_ui::Action::Close);
        offered
    };
    assert!(!offered(&mut app), "nothing to open on, so not offered");

    app.terminal_ui
        .working_directories
        .insert(opener, "/elsewhere".into());
    let (_, main, _) = editor_scope_project(&mut app);
    assert_eq!(
        app.editor_worktree().map(|key| key.canonical_path),
        Some(main.clone()),
        "a lone project with no channel open still has files to browse"
    );
    assert!(offered(&mut app));

    // With two projects and none shown, which one is the person's to say.
    let other = ProjectId::new();
    app.sidebar_model.projects.push(SidebarProject::new(
        other,
        RepositoryId::new(),
        "other".into(),
        PathBuf::from("/other"),
        vec![SidebarWorktree::from_durable(
            WorktreeId::new(),
            PathBuf::from("/other"),
            Some("main".into()),
        )],
        Vec::new(),
    ));
    assert_eq!(app.editor_worktree(), None);
    assert_eq!(
        app.editor_unavailable_reason(),
        "Open a channel in the project you want to browse"
    );
    assert!(!offered(&mut app));

    assert!(app.sidebar_state.sync_active_worktree(
        &app.sidebar_model,
        &SidebarFocus::Repository {
            worktree: main.clone(),
        },
    ));
    assert!(offered(&mut app));
    let mut frames = AppFrames::new();
    let run = app.update(Message::RunCommand(
        workspace_widget::GlobalShortcut::NewEditor,
    ));
    frames.settle(&mut app, run);
    let editor = app.workspace.focused().expect("the editor is focused");
    assert!(matches!(
        app.card_state(editor).map(|card| &card.kind),
        Some(CardKind::Repository(view)) if view.worktree == main
    ));
}

#[test]
fn pull_request_failure_closes_chrome_popup_and_focuses_the_visible_form() {
    for (action, popup_control) in [
        (chrome_ui::Action::ToggleNewTab, "chrome.new-tab.thread"),
        (chrome_ui::Action::ToggleNotices, "chrome.notices.close"),
    ] {
        for result in pull_request_failures() {
            let mut app = context_inspector_test_app(false);
            let dialog = submitted_pull_request(&mut app);
            app.status = Some(TransientNotice::error(
                Raised::Background,
                "another failure",
            ));
            let mut frames = AppFrames::new();
            let open = app.update(Message::ChromeUi(action.clone()));
            frames.settle(&mut app, open);
            assert!(app.chrome_ui.is_open(), "{action:?}");
            assert!(frames.contains(popup_control), "{action:?}");
            let failed = app.update(pull_request_completion(&app, &dialog, result));
            frames.settle(&mut app, failed);
            assert!(!app.chrome_ui.is_open(), "{action:?}");
            assert!(!frames.contains(popup_control), "{action:?}");
            assert!(frames.contains("dialog.pull-request.title"), "{action:?}");
            assert_eq!(
                frames.focused,
                Some(pull_request_dialog_focus_id()),
                "{action:?}"
            );
            assert_eq!(app.dialogs.pull_request.as_ref(), Some(&dialog));
        }
    }
}

#[test]
fn pull_request_failure_waits_for_the_modal_opened_by_a_palette_command() {
    for result in pull_request_failures() {
        let (mut app, card) = dirty_repository_app();
        let dialog = submitted_pull_request(&mut app);

        let mut frames = AppFrames::new();
        let open = app.update(Message::Palette(palette_ui::Action::Open));
        frames.settle(&mut app, open);
        let query = app.update(Message::Palette(palette_ui::Action::Query(
            "close focused pane".into(),
        )));
        frames.settle(&mut app, query);
        let failed = app.update(pull_request_completion(&app, &dialog, result));
        frames.settle(&mut app, failed);
        assert!(frames.contains("palette.query"));
        assert!(!frames.contains("dialog.pull-request.title"));
        assert_eq!(frames.focused, Some(widget::Id::new("palette.query")));

        frames.press(&mut app, keyboard::key::Named::Enter);
        assert!(!frames.contains("palette.query"));
        assert!(app.dialogs.dirty_repository_close.is_some());
        let cancel = dirty_close_control_id(card, DirtyCloseControl::Cancel);
        assert!(frames.contains(&cancel.to_string()));
        assert_eq!(frames.focused, Some(cancel));
        assert!(!frames.contains("dialog.pull-request.title"));

        let cancel = app.update(Message::CancelRepositoryClose);
        frames.settle(&mut app, cancel);
        assert!(app.dialogs.dirty_repository_close.is_none());
        assert!(frames.contains("dialog.pull-request.title"));
        assert_eq!(frames.focused, Some(pull_request_dialog_focus_id()));
        assert_eq!(app.dialogs.pull_request.as_ref(), Some(&dialog));
    }
}

/// Drives the runtime's complete composed frame, including its popover, with
/// retained native widget state. Only ready application and widget effects are
/// delivered; fixture background timers and platform window requests are dropped.
pub(super) struct AppFrames {
    renderer: cosmic::Renderer,
    cache: iced::runtime::user_interface::Cache,
    pub(super) focused: Option<widget::Id>,
    controls: std::collections::HashSet<String>,
}

impl AppFrames {
    pub(super) fn new() -> Self {
        Self {
            renderer: headless_renderer(),
            cache: iced::runtime::user_interface::Cache::new(),
            focused: None,
            controls: Default::default(),
        }
    }

    fn contains(&self, id: &str) -> bool {
        self.controls.contains(id)
    }

    pub(super) fn settle(&mut self, app: &mut Cagents, task: Task<Message>) {
        use cosmic::iced::advanced::widget::operation;
        use cosmic::iced::futures::Stream;
        use cosmic::iced::runtime::{Action, UserInterface, user_interface::Cache};
        use cosmic::iced::{Size, mouse};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::task::{Context, Poll, Wake, Waker};

        #[derive(Default)]
        struct ReadyWake(AtomicBool);

        impl Wake for ReadyWake {
            fn wake(self: Arc<Self>) {
                self.wake_by_ref();
            }

            fn wake_by_ref(self: &Arc<Self>) {
                self.0.store(true, Ordering::Relaxed);
            }
        }

        struct Controls {
            focused: Option<widget::Id>,
            ids: std::collections::HashSet<String>,
        }
        impl iced::advanced::widget::Operation for Controls {
            fn traverse(
                &mut self,
                visit: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation),
            ) {
                visit(self);
            }
            fn focusable(
                &mut self,
                id: Option<&widget::Id>,
                _: iced::Rectangle,
                state: &mut dyn operation::Focusable,
            ) {
                if let Some(id) = id {
                    self.ids.insert(id.to_string());
                    if state.is_focused() {
                        self.focused = Some(id.clone());
                    }
                }
            }
        }

        let runtime = current_thread_runtime();
        let mut tasks = std::collections::VecDeque::from([task]);
        let mut delivered = 0;
        while let Some(task) = tasks.pop_front() {
            delivered += 1;
            assert!(delivered < 64, "fixture effects must settle");
            let mut ui = UserInterface::build(
                frame(app),
                Size::new(1600.0, 1200.0),
                std::mem::replace(&mut self.cache, Cache::new()),
                &mut self.renderer,
            );
            let mut messages = Vec::new();
            runtime.block_on(async {
                if let Some(mut stream) = iced::runtime::task::into_stream(task) {
                    let wake = Arc::new(ReadyWake::default());
                    let waker = Waker::from(Arc::clone(&wake));
                    let mut context = Context::from_waker(&waker);
                    loop {
                        // Iced defers delivery of a mapped widget result for
                        // one executor turn. Poll that self-wake without
                        // waiting on a real timer or background request.
                        let mut yields = 0;
                        let action = loop {
                            wake.0.store(false, Ordering::Relaxed);
                            match Stream::poll_next(stream.as_mut(), &mut context) {
                                Poll::Ready(action) => break action,
                                Poll::Pending if wake.0.load(Ordering::Relaxed) => {
                                    yields += 1;
                                    assert!(yields < 64, "fixture task must make progress");
                                }
                                Poll::Pending => break None,
                            }
                        };
                        let Some(action) = action else { break };
                        match action {
                            Action::Widget(mut operation) => loop {
                                ui.operate(&self.renderer, operation.as_mut());
                                match operation.finish() {
                                    operation::Outcome::Chain(next) => operation = next,
                                    _ => break,
                                }
                            },
                            Action::Output(cosmic::Action::App(message)) => messages.push(message),
                            _ => {}
                        }
                    }
                }
            });
            let mut controls = Controls {
                focused: None,
                ids: Default::default(),
            };
            ui.operate(&self.renderer, &mut controls);
            ui.draw(
                &mut self.renderer,
                &cosmic::theme::active(),
                &iced::advanced::renderer::Style::default(),
                mouse::Cursor::Unavailable,
            );
            self.focused = controls.focused;
            self.controls = controls.ids;
            self.cache = ui.into_cache();
            for message in messages {
                tasks.push_back(app.update(message));
            }
        }
    }

    fn press(&mut self, app: &mut Cagents, key: keyboard::key::Named) {
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Event, Size, mouse};

        let event = dialog_ui::tests::key_press(key);
        let mut ui = UserInterface::build(
            frame(app),
            Size::new(1600.0, 1200.0),
            std::mem::replace(&mut self.cache, Cache::new()),
            &mut self.renderer,
        );
        let mut messages = Vec::new();
        let (_, statuses) = ui.update(
            &[Event::Keyboard(event.clone())],
            mouse::Cursor::Unavailable,
            &mut self.renderer,
            &mut iced::advanced::clipboard::Null,
            &mut messages,
        );
        self.cache = ui.into_cache();
        for message in messages {
            if let cosmic::Action::App(message) = message {
                let task = app.update(message);
                self.settle(app, task);
            }
        }
        let task = app.update(Message::KeyEvent {
            event,
            captured: statuses.first() == Some(&iced::event::Status::Captured),
        });
        self.settle(app, task);
    }
}

/// The palette, a rename and a dialog each open over a control outside the
/// panes and give the keyboard back to it, not to the pane in front.
#[test]
fn what_opened_over_a_control_gives_the_keyboard_back_to_it() {
    use keyboard::key::Named;

    let toolbar = widget::Id::new(TOOLBAR_FOCUS_ID);
    let focus = |id: &widget::Id| -> Task<Message> {
        iced::widget::operation::focus(id.clone()).map(cosmic::Action::App)
    };
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let mut frames = AppFrames::new();
    frames.settle(&mut app, focus(&toolbar));
    assert_eq!(frames.focused, Some(toolbar.clone()));

    let open = app.update(Message::Palette(palette_ui::Action::Open));
    frames.settle(&mut app, open);
    assert_eq!(frames.focused, Some(widget::Id::new("palette.query")));
    frames.press(&mut app, Named::Escape);
    assert!(!app.palette.is_open());
    assert_eq!(frames.focused, Some(toolbar.clone()), "the palette");

    let open = app.update(Message::ChromeUi(chrome_ui::Action::Rename(card)));
    frames.settle(&mut app, open);
    assert_ne!(frames.focused, Some(toolbar.clone()));
    frames.press(&mut app, Named::Escape);
    assert_eq!(frames.focused, Some(toolbar.clone()), "a rename");

    app.resume_ui.open = true;
    frames.settle(&mut app, focus(&resume_ui::focus_id()));
    assert_eq!(frames.focused, Some(resume_ui::focus_id()));
    frames.press(&mut app, Named::Escape);
    assert!(!app.resume_ui.open);
    assert_eq!(frames.focused, Some(toolbar), "a dialog");
}

#[test]
fn pull_request_failure_refocuses_the_form_when_nothing_covers_it() {
    for result in pull_request_failures() {
        let mut app = context_inspector_test_app(false);
        let dialog = submitted_pull_request(&mut app);
        let failed = app.update(pull_request_completion(&app, &dialog, result));
        assert_eq!(app.dialogs.pull_request.as_ref(), Some(&dialog));
        let mut frames = AppFrames::new();
        frames.settle(&mut app, failed);
        assert!(frames.contains("dialog.pull-request.title"));
        assert_eq!(frames.focused, Some(pull_request_dialog_focus_id()));
        assert_eq!(app.dialogs.pull_request, Some(dialog));
    }
}

#[test]
fn pull_request_unknown_outcome_keeps_edits_but_requires_reconciliation() {
    let mut app = context_inspector_test_app(false);
    let dialog = submitted_pull_request(&mut app);

    let _ = app.update(pull_request_completion(
        &app,
        &dialog,
        Ok(PullRequestCreationOutcome::OutcomeUnknown {
            failure: pull_request_test_failure(1),
        }),
    ));
    let mut expected = dialog;
    expected.retry_confirmation = Some(false);
    assert_eq!(app.dialogs.pull_request.as_ref(), Some(&expected));

    let revised_body = "Revised description after checking the remote".to_owned();
    let _ = app.update(Message::PullRequestBodyChanged(
        iced::widget::text_editor::Action::SelectAll,
    ));
    let _ = app.update(Message::PullRequestBodyChanged(
        iced::widget::text_editor::Action::Edit(iced::widget::text_editor::Edit::Paste(
            std::sync::Arc::new(revised_body.clone()),
        )),
    ));
    let _ = app.update(Message::SubmitPullRequest);
    expected.body = revised_body.into();
    expected.edited = true;
    assert_eq!(app.dialogs.pull_request.as_ref(), Some(&expected));

    let _ = app.update(Message::PullRequestRetryConfirmed(true));
    let _ = app.update(Message::SubmitPullRequest);
    assert!(app.dialogs.pull_request.is_none());
}

#[test]
fn pull_request_success_does_not_reopen_submitted_draft() {
    let mut app = context_inspector_test_app(false);
    let dialog = submitted_pull_request(&mut app);
    let key = crate::github::PullRequestKey::new(dialog.repository.clone(), 45).unwrap();

    let _ = app.update(pull_request_completion(
        &app,
        &dialog,
        Ok(PullRequestCreationOutcome::Created {
            key,
            url: Url::parse("https://github.com/owner/repo/pull/45").unwrap(),
            pull_request: None,
            normalization_warning: None,
        }),
    ));

    assert!(app.dialogs.pull_request.is_none());
}

/// The dialog is gone while GitHub answers, so a notice says what goes on
/// until each creation has its own answer, whatever that is.
#[test]
fn creating_a_pull_request_shows_until_its_own_answer() {
    let running = |app: &Cagents| {
        app.notices
            .recent()
            .filter_map(|entry| match &entry.notice.key {
                Some(NoticeKey::PullRequestCreation(submission)) => {
                    assert_eq!(entry.notice.severity, NoticeSeverity::Progress);
                    assert_eq!(entry.notice.message, "Creating the pull request…");
                    Some(*submission)
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let outcomes: [fn() -> Result<PullRequestCreationOutcome, PullRequestNotSent>; 4] = [
        || {
            Ok(PullRequestCreationOutcome::Created {
                key: crate::github::PullRequestKey::new(
                    GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap(),
                    7,
                )
                .unwrap(),
                url: Url::parse("https://github.com/owner/repo/pull/7").unwrap(),
                pull_request: None,
                normalization_warning: None,
            })
        },
        not_created,
        || {
            Ok(PullRequestCreationOutcome::OutcomeUnknown {
                failure: pull_request_test_failure(1),
            })
        },
        || Err(PullRequestNotSent::Refused("refused".into())),
    ];
    for outcome in outcomes {
        let mut app = context_inspector_test_app(false);
        let first_dialog = submitted_pull_request(&mut app);
        let [first] = running(&app)[..] else {
            panic!("one is being created");
        };
        let second_dialog = submitted_pull_request(&mut app);
        let submissions = running(&app);
        assert_eq!(submissions.len(), 2);
        let second = *submissions.iter().find(|id| **id != first).unwrap();
        let generation = app.dialogs.pull_request_generation;
        for (dialog, submission, left) in [
            (second_dialog, second, vec![first]),
            (first_dialog, first, Vec::new()),
        ] {
            let _ = app.update(Message::PullRequestCreated {
                dialog: Box::new(dialog),
                submission,
                generation,
                result: outcome(),
            });
            assert_eq!(running(&app), left);
        }
    }
}

#[test]
fn pull_request_stale_failure_does_not_replace_a_newer_draft() {
    let mut app = context_inspector_test_app(false);
    let dialog = submitted_pull_request(&mut app);
    let generation = app.dialogs.pull_request_generation;
    let project_id = ProjectId::new();
    app.repository_load.generations.insert(project_id, 0);
    app.repository_load.github_availability.insert(
        project_id,
        GitHubAvailability::Ready {
            repository_key: dialog.repository.clone(),
            pull_requests: Vec::new(),
            read: None,
        },
    );
    let _ = app.update(Message::Sidebar(SidebarAction::CreatePullRequest {
        project_id,
        worktree: None,
    }));
    let _ = app.update(Message::PullRequestTitleChanged("Newer PR".into()));
    let _ = app.update(Message::PullRequestHeadChanged("new-topic".into()));
    let _ = app.update(Message::PullRequestBaseChanged("trunk".into()));
    let _ = app.update(Message::PullRequestBodyChanged(
        iced::widget::text_editor::Action::Edit(iced::widget::text_editor::Edit::Paste(
            std::sync::Arc::new("Newer description".into()),
        )),
    ));
    let newer = app.dialogs.pull_request.clone().unwrap();
    let failure = Message::PullRequestCreated {
        dialog: Box::new(dialog),
        submission: uuid::Uuid::new_v4(),
        generation,
        result: not_created(),
    };

    let _ = app.update(failure.clone());
    assert_eq!(app.dialogs.pull_request.as_ref(), Some(&newer));

    let _ = app.update(Message::SubmitPullRequest);
    assert!(app.dialogs.pull_request.is_none());
    let _ = app.update(failure.clone());
    assert!(
        app.dialogs.pull_request.is_none(),
        "newer request is in flight"
    );

    let _ = app.update(Message::CancelDialog);
    let _ = app.update(failure);
    assert!(
        app.dialogs.pull_request.is_none(),
        "dismissed drafts stay closed"
    );
}

#[test]
fn pull_request_recovery_survives_cancelling_an_unrelated_worktree_dialog() {
    for complete_before_cancel in [false, true] {
        let mut app = context_inspector_test_app(false);
        let dialog = submitted_pull_request(&mut app);
        let completion = pull_request_completion(&app, &dialog, not_created());
        let _ = app.update(Message::Sidebar(SidebarAction::NewWorktree {
            project_id: ProjectId::new(),
            repository: PathBuf::from("/repo"),
        }));
        assert!(app.dialogs.worktree.is_some());
        if complete_before_cancel {
            let _ = app.update(completion.clone());
        }
        let _ = app.update(Message::CancelDialog);
        if !complete_before_cancel {
            let _ = app.update(completion);
        }
        assert!(app.dialogs.worktree.is_none());
        assert_eq!(app.dialogs.pull_request.as_ref(), Some(&dialog));
        let _ = app.update(Message::CancelDialog);
        assert!(app.dialogs.pull_request.is_none());
    }
}

#[test]
fn surfaces_and_rules_reach_a_free_right_edge_while_controls_keep_out_of_its_border() {
    use cosmic::iced::Size;
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
    use iced_accessibility::accesskit::Role;

    fn rules(node: &layout::Node, origin: iced::Point, out: &mut Vec<iced::Rectangle>) {
        let bounds = node.bounds() + iced::Vector::new(origin.x, origin.y);
        if node.children().is_empty() && bounds.height == design::BORDER_WIDTH {
            out.push(bounds);
        }
        for child in node.children() {
            rules(child, bounds.position(), out);
        }
    }

    let width = 1500.0;
    let border = if cfg!(target_os = "macos") {
        0.0
    } else {
        design::WINDOW_RESIZE_BORDER
    };
    for inspector in [false, true] {
        let mut app = context_inspector_test_app(true);
        app.settings.ui_scale = 1.0;
        app.window_geometry.width = width;
        assert_eq!(app.trailing_edge_inset(), border);
        if inspector {
            // A pane measured wide enough to dock its inspector, as the
            // strip beside the sidebar measures itself inside the resize
            // border's inset, so the inspector ends where the strip does
            // rather than past it.
            let sidebar =
                sidebar::effective_width(app.projects_sidebar_mode(), app.settings.sidebar_width);
            drop(app.workspace.resize_viewport(width - sidebar - border));
            let card = app.workspace.focused().unwrap();
            app.open_pane_inspector_now(card);
            assert_eq!(
                app.pane_inspector_layout(card),
                Some(InspectorLayout::Docked)
            );
        }
        let renderer = headless_renderer();
        let mut element = app.view();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(width, 900.0)),
        );
        let mut found = Vec::new();
        rules(&node, iced::Point::ORIGIN, &mut found);
        // Every rule that runs toward the edge reaches it, rather than
        // stopping where the resize border begins: the header rule of the
        // rightmost surface and the status bar rule, at least.
        let toward_edge: Vec<_> = found
            .iter()
            .filter(|rule| rule.x + rule.width > width - border - 1.0)
            .collect();
        assert!(
            toward_edge.len() >= 2,
            "inspector {inspector}: expected the header and status bar rules: {found:?}"
        );
        for rule in toward_edge {
            assert_eq!(
                rule.x + rule.width,
                width,
                "inspector {inspector}: a rule stops short of the window edge: {rule:?}"
            );
        }
        let nodes =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let controls: Vec<_> = nodes
            .root()
            .iter()
            .chain(nodes.children())
            .filter(|node| {
                matches!(
                    node.node().role(),
                    Role::Button | Role::Splitter | Role::ScrollBar | Role::Slider
                )
            })
            .filter_map(|node| node.node().bounds())
            .collect();
        assert!(!controls.is_empty());
        for bounds in controls {
            assert!(
                bounds.x1 <= f64::from(width - border) + 0.5,
                "inspector {inspector}: a control reaches into the resize border: {bounds:?}"
            );
        }
    }
}

// Window states are Wayland events.
#[cfg(target_os = "linux")]
#[test]
fn content_stays_out_of_the_resize_border_of_a_free_right_edge() {
    use cosmic::cctk::sctk::reexports::csd_frame::WindowState;
    use iced::event::{PlatformSpecific, wayland};

    let state = |state| {
        iced::Event::PlatformSpecific(PlatformSpecific::Wayland(wayland::Event::Window(
            wayland::WindowEvent::WindowState(state),
        )))
    };
    let mut app = context_inspector_test_app(false);
    let main = window::Id::unique();
    app.core.set_main_window_id(Some(main));
    app.settings.ui_scale = 1.0;
    assert_eq!(app.window_edge_inset(), design::WINDOW_RESIZE_BORDER);
    // The border is in compositor pixels; the interface scale enlarges
    // every interface pixel.
    app.settings.ui_scale = 1.25;
    assert_eq!(app.window_edge_inset(), design::WINDOW_RESIZE_BORDER / 1.25);
    app.settings.ui_scale = 1.0;

    // Another window's state does not move the main window's content.
    let other = window_edge_message(&state(WindowState::TILED), window::Id::unique())
        .expect("window state event");
    let _ = app.update(other);
    assert_eq!(app.window_edge_inset(), design::WINDOW_RESIZE_BORDER);

    // A tiled right edge has no border, so content returns to the edge.
    // Other tiled edges leave the right border in place.
    for (flags, inset) in [
        (
            WindowState::TILED_LEFT | WindowState::TILED_TOP,
            design::WINDOW_RESIZE_BORDER,
        ),
        (WindowState::TILED_RIGHT | WindowState::ACTIVATED, 0.0),
        (WindowState::ACTIVATED, design::WINDOW_RESIZE_BORDER),
    ] {
        let message = window_edge_message(&state(flags), main).expect("window state event");
        let _ = app.update(message);
        assert_eq!(app.window_edge_inset(), inset, "{flags:?}");
    }

    // A maximized or fullscreen window has no border at all, whether the
    // Wayland state or the backend query reports it.
    let maximized =
        window_edge_message(&state(WindowState::MAXIMIZED), main).expect("window state event");
    let _ = app.update(maximized);
    assert_eq!(app.window_edge_inset(), 0.0);
    let _ = app.update(Message::WindowFilled(main, false));
    assert_eq!(app.window_edge_inset(), design::WINDOW_RESIZE_BORDER);
    let _ = app.update(Message::WindowFilled(window::Id::unique(), true));
    assert_eq!(app.window_edge_inset(), design::WINDOW_RESIZE_BORDER);
    let _ = app.update(Message::WindowFilled(main, true));
    assert_eq!(app.window_edge_inset(), 0.0);
    assert!(window_edge_message(&iced::Event::Window(window::Event::Focused), main).is_none());
}

// Window states are Wayland events.
#[cfg(target_os = "linux")]
#[test]
fn resizes_query_the_window_state_only_until_wayland_reports_it() {
    use cosmic::cctk::sctk::reexports::csd_frame::WindowState;
    use iced::event::{PlatformSpecific, wayland};

    let mut app = context_inspector_test_app(false);
    let main = window::Id::unique();
    app.core.set_main_window_id(Some(main));
    let resize = |app: &mut Cagents, window| {
        app.update(Message::WindowResized {
            window,
            size: iced::Size::new(1600.0, 900.0),
        })
        .units()
    };
    // A popup's size asks nothing of the main window.
    let without_query = resize(&mut app, window::Id::unique());
    // X11 sends no window states, so every resize asks the backend.
    assert!(resize(&mut app, main) > without_query);
    assert!(resize(&mut app, main) > without_query);

    let state = iced::Event::PlatformSpecific(PlatformSpecific::Wayland(wayland::Event::Window(
        wayland::WindowEvent::WindowState(WindowState::ACTIVATED),
    )));
    let _ = app.update(window_edge_message(&state, main).expect("window state event"));
    assert_eq!(resize(&mut app, main), without_query);
}

#[test]
fn initial_native_window_size_replaces_the_estimated_geometry() {
    for event in [
        window::Event::Opened {
            size: iced::Size::new(960.0, 600.0),
            position: None,
        },
        window::Event::Resized(iced::Size::new(960.0, 600.0)),
    ] {
        let mut app = context_inspector_test_app(true);
        let main = window::Id::unique();
        app.core.set_main_window_id(Some(main));
        let message = window_geometry_message(&event, main).expect("native geometry event");
        let _ = app.update(message);
        assert_eq!(app.window_geometry.width, 960.0);
        assert_eq!(app.window_geometry.height, 600.0);
        // No window-wide inspector covers the workspace any more.
        assert!(!app.workspace_inputs_blocked());
    }
    assert!(window_geometry_message(&window::Event::Focused, window::Id::unique()).is_none());
}

#[test]
fn reset_settings_dialog_starts_on_reset_cycles_within_and_escape_restores_origin() {
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    app.cards.insert(card, CardRuntime::Settings);
    app.card_state_mut(card).unwrap().kind = CardKind::Settings;
    app.settings_ui.category = SettingsCategory::About;
    app.core.set_keyboard_nav(true);
    let task = app.update(Message::ResetSettings);
    assert_eq!(
        focused_element(cosmic::Application::dialog(&app).unwrap(), task),
        Some(widget::Id::new("dialog.reset-settings.confirm"))
    );
    assert!(!app.core.keyboard_nav());
    let press = |key, backwards| {
        KeyPress::named(key)
            .code(if key == keyboard::key::Named::Tab {
                keyboard::key::Code::Tab
            } else {
                keyboard::key::Code::Escape
            })
            .shift(backwards)
            .event()
    };
    // Resetting is what was asked for, so Enter on the opening focus does
    // it, and Cancel is one Tab, Shift+Tab or arrow away. Either way focus
    // wraps within the two actions rather than reaching the window.
    let cancel = widget::Id::new("dialog.reset-settings.cancel");
    let reset = widget::Id::new("dialog.reset-settings.confirm");
    assert!(matches!(
        dialog_ui::tests::enter_control(cosmic::Application::dialog(&app).unwrap(), cancel.clone()),
        Message::CancelResetSettings
    ));
    for (from, backwards, to) in [
        (&cancel, false, &reset),
        (&reset, false, &cancel),
        (&cancel, true, &reset),
        (&reset, true, &cancel),
    ] {
        let (focused, captured) = dialog_ui::tests::focus_after_key(
            cosmic::Application::dialog(&app).unwrap(),
            from.clone(),
            press(keyboard::key::Named::Tab, backwards),
        );
        assert_eq!(focused.as_ref(), Some(to));
        assert!(captured);
    }
    let task = dialog_ui::tests::press(&mut app, reset, press(keyboard::key::Named::Escape, false));
    assert!(!app.settings_ui.reset_confirm);
    assert!(app.core.keyboard_nav());
    assert_eq!(focused(&app, task), Some(widget::Id::new("settings.reset")));
    // Backdrop and Cancel dispatch the same message and restore the same
    // origin; closing an already closed dialog cannot disturb focus.
    let _ = app.update(Message::ResetSettings);
    let task = app.update(Message::CancelResetSettings);
    assert_eq!(focused(&app, task), Some(widget::Id::new("settings.reset")));
    assert!(app.settings_ui.reset_keyboard_nav.is_none());
}

#[test]
fn dirty_editor_confirmation_starts_on_cancel_and_enter_preserves_edits() {
    let (mut app, card) = editing_repository_app();
    let opening = app.update(Message::CloseCard(card));
    let cancel = dirty_close_control_id(card, DirtyCloseControl::Cancel);
    assert_eq!(
        focused_element(app.dialog().unwrap(), opening),
        Some(cancel.clone())
    );
    let message = dialog_ui::tests::enter_control(app.dialog().unwrap(), cancel);
    assert!(matches!(message, Message::CancelRepositoryClose));
    drop(app.update(message));
    assert!(app.dialogs.dirty_repository_close.is_none());
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert!(
        matches!(&app.cards[&card],CardRuntime::Repository(runtime) if runtime.is_dirty() && !runtime.is_saving())
    );
}

/// Tab and the arrows step through the question's answers and around its
/// ends, as they do every other question's.
#[test]
fn dirty_editor_confirmation_steps_through_its_answers() {
    use dialog_ui::tests::{focus_after_key, key_press, shift_tab};
    use keyboard::key::Named;
    let (mut app, card) = editing_repository_app();
    drop(app.update(Message::CloseCard(card)));
    let cancel = dirty_close_control_id(card, DirtyCloseControl::Cancel);
    let save = dirty_close_control_id(card, DirtyCloseControl::Save);
    for (from, event, to) in [
        (&cancel, key_press(Named::ArrowLeft), &save),
        (&save, key_press(Named::ArrowRight), &cancel),
        (&cancel, shift_tab(), &save),
        (&save, key_press(Named::Tab), &cancel),
    ] {
        let (focused, captured) =
            focus_after_key(app.dialog().unwrap(), from.clone(), event.clone());
        assert_eq!(focused.as_ref(), Some(to), "{event:?}");
        assert!(captured, "{event:?}");
    }
}

#[test]
fn pending_browser_navigation_waits_for_the_queued_file_list_refresh() {
    for ignored in [false, true] {
        let mut app = context_inspector_test_app(false);
        let card = CardId::new();
        let worktree = PathBuf::from("/repo");
        let mut runtime = RepositoryRuntime::file_list_fixture(
            RepositoryView {
                project: ProjectId::new(),
                repository: worktree.clone(),
                worktree: worktree.clone(),
                selected_file: None,
                reveal: None,
            },
            &["tracked.rs"],
        );
        drop(runtime.initial_load(card));
        drop(runtime.update(RepositoryAction::RefreshFiles { card }));
        app.cards
            .insert(card, CardRuntime::Repository(Box::new(runtime)));
        let pending = PendingPanelOpen {
            card,
            path: PathBuf::from("tracked.rs"),
            ignored,
            found: None,
        };
        app.pending_panel_open = Some(pending.clone());
        let completion = |generation| {
            Message::Repository(RepositoryAction::FilesLoaded {
                identity: repository_widget::AsyncIdentity {
                    card,
                    worktree: worktree.clone(),
                    path: PathBuf::from("."),
                    generation,
                },
                result: Ok(vec![repository_widget::RepositoryFile {
                    path: PathBuf::from("tracked.rs"),
                    staged: true,
                    ..Default::default()
                }]),
            })
        };
        drop(app.update(completion(0)));
        assert_eq!(app.pending_panel_open.as_ref(), Some(&pending));
        drop(app.update(completion(1)));
        assert_eq!(
            app.pending_panel_open.as_ref(),
            Some(&pending),
            "the queued refresh must finish before browser navigation"
        );
        drop(app.update(completion(2)));
        assert!(app.pending_panel_open.is_none());
        let runtime = repository_runtime(&app, card);
        assert!(runtime.listed_files()[0].staged);
    }
}

#[test]
fn modal_rejects_editor_input_but_accepts_async_repository_completions() {
    let card = CardId::new();
    assert!(
        RepositoryAction::FindReplacementLoaded {
            card,
            ticket: card.as_uuid(),
            result: Ok(None)
        }
        .allowed_while_modal()
    );
    assert!(
        RepositoryAction::FindLoaded {
            card,
            ticket: card.as_uuid(),
            result: Ok(Some(Default::default())),
        }
        .allowed_while_modal()
    );
    let editor = RepositoryAction::EditorAction {
        card,
        action: cosmic::widget::text_editor::Action::Edit(
            cosmic::widget::text_editor::Edit::Paste(Arc::new("blocked".into())),
        ),
    };
    assert!(!editor.allowed_while_modal());
    let identity = repository_widget::AsyncIdentity {
        card,
        worktree: PathBuf::from("/repo"),
        path: PathBuf::from("file.txt"),
        generation: 1,
    };
    assert!(
        RepositoryAction::FileLoaded {
            identity: identity.clone(),
            result: Err(crate::editor::FileIoError::Io("fixture".into())),
        }
        .allowed_while_modal()
    );
    assert!(
        RepositoryAction::DirectoryListed {
            identity: identity.clone(),
            result: Ok(Vec::new()),
        }
        .allowed_while_modal()
    );
    assert!(
        RepositoryAction::DirectorySearchLoaded {
            card,
            generation: 1,
            query: "main".into(),
            result: Ok(repository_widget::FileMatches::default()),
        }
        .allowed_while_modal()
    );
    assert!(
        RepositoryAction::DiskComparisonLoaded {
            identity: identity.clone(),
            revision: 1,
            disk_hash: blake3::hash(b""),
            result: Err("fixture".into()),
        }
        .allowed_while_modal()
    );
    assert!(RepositoryAction::FileListUnchanged { identity }.allowed_while_modal());
    // A dropped page render is not a lost frame: the viewer reads
    // "Rendering page" until the result lands, so refusing it while an
    // inspector or a dialog is open would strand the document viewer on a
    // page it never draws.
    assert!(
        RepositoryAction::PdfPageRendered {
            card,
            request: 1,
            result: Err("fixture".into()),
        }
        .allowed_while_modal()
    );
    for message in [
        Message::NewTerminal,
        Message::NewEditor,
        Message::NewBrowser,
        Message::FocusCard(card),
        Message::ResizeCard { card, width: 640.0 },
        Message::ResizeCardFinished(card),
        Message::FocusAdjacent(crate::workspace::FocusDirection::Right),
        Message::Repository(RepositoryAction::NewTerminal { card }),
        Message::ToggleContextInspector,
    ] {
        assert!(user_workspace_message_blocked_while_modal(&message));
    }
    assert!(!user_workspace_message_blocked_while_modal(
        &Message::Repository(RepositoryAction::FileLoaded {
            identity: repository_widget::AsyncIdentity {
                card,
                worktree: PathBuf::from("/repo"),
                path: PathBuf::from("file.txt"),
                generation: 1,
            },
            result: Err(crate::editor::FileIoError::Io("fixture".into())),
        })
    ));
}

/// A wrapped comparison asks for its lines to be measured on every frame until
/// they are, so a question dropped under what is open over it would redraw the
/// window without end.
#[test]
fn a_wrapped_diff_is_measured_whatever_is_open_over_it() {
    let measured = |task: Task<Message>| {
        let mut stream = iced::runtime::task::into_stream(task)?;
        current_thread_runtime().block_on(async {
            while let Some(action) = stream.next().await {
                if let iced::runtime::Action::Output(cosmic::Action::App(
                    message @ Message::Repository(RepositoryAction::DiffWrapMeasured { .. }),
                )) = action
                {
                    return Some(message);
                }
            }
            None
        })
    };
    let open: [fn(&mut Cagents); 3] = [
        |app| app.settings_ui.reset_confirm = true,
        |app| {
            let card = app.workspace.focused().unwrap();
            drop(app.update_chrome(chrome_ui::Action::Rename(card)));
        },
        |app| app.window_exit.update_prepared = true,
    ];
    for open in open {
        let mut app = context_inspector_test_app(true);
        let card = CardId::new();
        app.cards.insert(
            card,
            CardRuntime::Repository(Box::new(RepositoryRuntime::shown_diff_fixture(card))),
        );
        if !repository_runtime(&app, card).wraps_diff() {
            let wrap = RepositoryAction::ToggleDiffWrap { card };
            drop(app.update(Message::Repository(wrap)));
        }
        open(&mut app);
        let ask = || {
            Message::Repository(RepositoryAction::MeasureDiffWrap {
                card,
                available: 240.0,
            })
        };
        let answer = measured(app.update(ask())).expect("the lines are measured");
        drop(app.update(answer));
        assert!(
            measured(app.update(ask())).is_none(),
            "what was measured is kept"
        );
    }
}

/// The strip reports its width on every frame until the app has it, so an
/// update being prepared holds the person's own scrolling and not that.
#[test]
fn the_window_keeps_its_width_while_an_update_is_prepared() {
    let mut app = context_inspector_test_app(true);
    app.window_exit.update_prepared = true;
    drop(app.update(Message::Viewport {
        generation: app.workspace_view_generation,
        event: WorkspaceViewportEvent::Resized(777.0),
    }));
    assert_eq!(app.workspace.viewport_width(), 777.0);
}

/// Where `task` asks the tab strip to scroll to, if it asks at all.
fn tab_strip_scroll(task: Task<Message>) -> Option<f32> {
    use cosmic::iced::advanced::widget::operation::scrollable::{
        AbsoluteOffset, RelativeOffset, Scrollable,
    };

    struct Strip(Option<f32>);
    impl Scrollable for Strip {
        fn snap_to(&mut self, _offset: RelativeOffset<Option<f32>>) {}
        fn scroll_to(&mut self, offset: AbsoluteOffset<Option<f32>>) {
            self.0 = offset.x;
        }
        fn scroll_by(
            &mut self,
            _offset: AbsoluteOffset,
            _bounds: cosmic::iced::Rectangle,
            _content_bounds: cosmic::iced::Rectangle,
        ) {
        }
    }

    let mut strip = Strip(None);
    let tabs = widget::Id::new("workspace.tabs");
    let runtime = current_thread_runtime();
    runtime.block_on(async {
        let Some(mut stream) = iced::runtime::task::into_stream(task) else {
            return;
        };
        // The task also carries timers that outlive the test. A scroll is
        // ready at once, so a short quiet spell means none is coming.
        while let Ok(Some(action)) =
            tokio::time::timeout(Duration::from_millis(250), stream.next()).await
        {
            if let iced::runtime::Action::Widget(mut operation) = action {
                let bounds = cosmic::iced::Rectangle::default();
                operation.scrollable(
                    Some(&tabs),
                    bounds,
                    bounds,
                    cosmic::iced::Vector::ZERO,
                    &mut strip,
                );
            }
        }
    });
    runtime.shutdown_background();
    strip.0
}

/// Reordering does not change which pane is focused, and the tab strip
/// only followed focus, so moving the active pane along the strip could
/// carry its tab out of sight.
#[test]
fn moving_the_active_pane_keeps_its_tab_in_view() {
    let mut app = context_inspector_test_app(false);
    let cards: Vec<_> = (0..24).map(|_| terminal_card_state()).collect();
    let active = cards[0].id;
    install_workspace(&mut app, cards, Some(active));
    app.workspace.resize_viewport(900.0);
    app.chrome_ui.tabs_focus = Some(active);
    assert_eq!(
        tab_strip_scroll(app.reveal_active_tab()),
        None,
        "the first tab starts in view"
    );

    let task = app.reorder_pane(active, None);
    assert_eq!(app.workspace.order().last(), Some(active));
    assert_eq!(app.workspace.focused(), Some(active));
    assert!(
        tab_strip_scroll(task).is_some_and(|offset| offset > 0.0),
        "the tab moved to the far end of the strip and was not followed"
    );
}

#[test]
fn reordering_an_inactive_pane_preserves_the_users_tab_scroll() {
    let mut app = context_inspector_test_app(false);
    let cards: Vec<_> = (0..24).map(|_| terminal_card_state()).collect();
    let active = cards[0].id;
    let moved = cards[12].id;
    install_workspace(&mut app, cards, Some(active));
    app.workspace.resize_viewport(900.0);
    app.chrome_ui.tabs_focus = Some(active);
    let _ = app.update_chrome(chrome_ui::Action::TabsScrolled(1000.0));
    assert!(tab_strip_scroll(app.reveal_active_tab()).is_some());
    let task = app.reorder_pane(moved, None);
    assert_eq!(app.workspace.order().last(), Some(moved));
    assert_eq!(app.workspace.focused(), Some(active));
    assert_eq!(tab_strip_scroll(task), None);
    assert!(tab_strip_scroll(app.reveal_active_tab()).is_some());
}

#[test]
fn a_sweep_that_left_a_passing_pane_cold_is_repeated_when_the_camera_rests_or_turns() {
    let mut app = context_inspector_test_app(false);
    let cards: Vec<_> = std::iter::repeat_with(terminal_card_state)
        .take(8)
        .collect();
    let origin = cards[0].id;
    let target = cards[7].id;
    let retarget = cards[5].id;
    install_workspace(&mut app, cards, Some(origin));
    app.workspace.resize_viewport(600.0);
    app.workspace.native_scroll(0.0, 600.0);
    let _ = app.update(Message::LifecycleSweep);
    assert!(!app.take_passing_sweep());

    app.workspace.focus(target).unwrap();
    assert!(app.workspace.is_passing(origin));
    let _ = app.update(Message::LifecycleSweep);
    assert!(!app.take_passing_sweep());

    // Heading somewhere else may make a destination of a pane passed.
    app.workspace.focus(retarget).unwrap();
    assert!(app.take_passing_sweep());
    assert!(!app.take_passing_sweep());

    let _ = app.update(Message::LifecycleSweep);
    for _ in 0..240 {
        assert!(!app.take_passing_sweep());
        app.workspace.tick(Duration::from_millis(16));
        if !app.workspace.camera().is_animating() {
            break;
        }
    }
    assert!(!app.workspace.camera().is_animating());
    assert!(app.take_passing_sweep());
    assert!(!app.take_passing_sweep());
}

#[test]
fn a_new_camera_animation_does_not_consume_the_previous_idle_interval() {
    let mut app = context_inspector_test_app(false);
    let cards = vec![
        terminal_card_state(),
        terminal_card_state(),
        terminal_card_state(),
    ];
    let (focused, target) = (cards[0].id, cards[2].id);
    install_workspace(&mut app, cards, Some(focused));
    app.workspace.resize_viewport(600.0);
    app.workspace.native_scroll(0.0, 600.0);
    // The last frame of whatever animated before, two idle seconds ago.
    let previous_frame = Instant::now() - Duration::from_secs(2);
    app.frame_clock.start(previous_frame);

    let _ = app.update(Message::FocusCard(target));
    // Read back rather than taken before the update, which a stalled
    // thread would put a frame or more behind the clock's own start.
    let navigated = app
        .frame_clock
        .frame()
        .expect("navigation starts the clock");
    // The first frame already moves the camera, by the time since the
    // navigation and not since that earlier frame.
    let _ = app.update(Message::Frame(navigated + Duration::from_millis(16)));
    let first = app.workspace.camera().offset();
    assert!(first > 0.0);
    assert!(first < app.workspace.camera().target() / 2.0);
    let _ = app.update(Message::Frame(navigated + Duration::from_millis(32)));
    assert!(app.workspace.camera().offset() > first);
}

#[test]
fn switching_inactive_codex_terminal_reveals_and_focuses_its_card() {
    use crate::model::{BootId, HostIncarnation, HostSessionId};

    for window_focused in [false, true] {
        let mut app = context_inspector_test_app(false);
        let mut cards: Vec<_> = (0..4).map(|_| terminal_card_state()).collect();
        let first = cards[0].id;
        let unrelated = cards[1].id;
        let target = cards[3].id;
        let CardKind::Terminal(terminal) = &mut cards[3].kind else {
            unreachable!();
        };
        terminal.launch.program = "codex".into();
        terminal.launch.arguments = vec!["--remote".into(), "unix://".into()];
        terminal.continuity = TerminalContinuity::Live {
            host_session_id: HostSessionId::new("codex-host"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        };
        let source = terminal.clone();
        install_workspace(&mut app, cards, Some(first));
        app.workspace.resize_viewport(600.0);
        app.workspace.native_scroll(0.0, 600.0);
        let window = window::Id::RESERVED;
        app.core.set_main_window_id(Some(window));
        drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
            window,
            window_focused,
        ))));
        assert_eq!(app.refresh_ui.focused, window_focused);
        app.observe_agent_update_for_card(target);
        app.observe_agent_update_for_card(unrelated);
        assert_eq!(app.workspace.focused(), Some(first));
        assert_eq!(
            app.workspace.visibility(target),
            Some(VisibilityClass::Offscreen)
        );
        assert!(app.sidebar_state.has_card_update(target));

        let _ = app.update(Message::ChatUi(chat_ui::Action::Switch(target)));

        assert_eq!(app.workspace.focused(), Some(target));
        assert_eq!(app.durable.focused, Some(target));
        assert!(app.workspace.camera().target() > app.workspace.camera().offset());
        // Navigation reveals the card even in an unfocused window, but only
        // viewing it in the focused window acknowledges its unread update.
        assert_eq!(app.sidebar_state.has_card_update(target), !window_focused);
        assert!(app.sidebar_state.has_card_update(unrelated));
        let update = app.workspace.tick(Duration::from_secs(1));
        let _ = app.apply_viewport(update, true, DurableChange::None);
        assert_eq!(
            app.workspace.visibility(target),
            Some(VisibilityClass::Visible)
        );
        assert_eq!(app.sidebar_state.has_card_update(target), !window_focused);
        assert!(app.sidebar_state.has_card_update(unrelated));

        // The source is preserved until the daemon confirms its exact identity.
        assert_eq!(
            app.card_state(target).unwrap().kind,
            CardKind::Terminal(source)
        );
        assert!(app.chat_start_pending(target));
    }
}

/// A focused live terminal running Codex as the CLI view of a thread the
/// daemon serves, which is how a Codex terminal can switch to native chat.
pub(super) fn live_codex_view_app() -> (Cagents, CardId, tempfile::TempDir) {
    let (mut app, card, directory) = live_agent_app("codex");
    let CardKind::Terminal(terminal) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!();
    };
    terminal.launch.arguments = vec!["--remote".into(), "unix://".into()];
    (app, card, directory)
}

pub(super) fn live_agent_app(program: &str) -> (Cagents, CardId, tempfile::TempDir) {
    use crate::model::{BootId, HostIncarnation, HostSessionId};

    let mut app = context_inspector_test_app(false);
    app.window_geometry.width = 1600.0;
    let mut card = terminal_card_state();
    let id = card.id;
    let CardKind::Terminal(terminal) = &mut card.kind else {
        unreachable!();
    };
    terminal.launch.program = program.into();
    terminal.continuity = TerminalContinuity::Live {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    };
    let terminal_id = terminal.id;
    install_workspace(&mut app, vec![card], Some(id));
    app.workspace.resize_viewport(1600.0);
    let directory = tempfile::tempdir().unwrap();
    let handle = HostedTerminalHandle::connect_at(
        directory.path().join("missing.sock"),
        terminal_id,
        None,
        |_| {},
    )
    .expect("terminal client starts before the socket accepts");
    app.cards
        .insert(id, CardRuntime::Terminal(TerminalSurface::from(handle)));
    (app, id, directory)
}

/// A terminal whose daemon connection has ended for good - its client
/// gives up once a killed daemon stays gone - says so in its own pane,
/// and the attachment that replaces it applies visibility as it starts,
/// so telling it whether it is on screen cannot fail in a way worth a
/// notice.
#[test]
fn a_terminal_whose_connection_ended_raises_no_visibility_notice() {
    let (mut app, card, _directory) = live_agent_app("sh");
    let Some(CardRuntime::Terminal(surface)) = app.cards.get(&card) else {
        unreachable!();
    };
    surface.stop_for_test();
    assert!(matches!(
        surface.hide(),
        Err(crate::terminal::TerminalSendError::Closed)
    ));
    app.set_workspace_surfaces_visible(false);
    app.set_workspace_surfaces_visible(true);
    assert!(
        app.status.is_none(),
        "{:?}",
        app.status.as_ref().map(|notice| &notice.message)
    );
}

/// Hiding the panes for another strip hides every terminal still shown,
/// whether or not the strip counts it as on screen, as the switcher's preview
/// isn't, and leaves one already hidden as it was. Showing the strip
/// again shows only its own pane.
#[test]
fn hiding_for_another_strip_hides_every_terminal_still_shown() {
    use crate::terminal_ipc::TerminalVisibility;

    let (mut app, on_screen, directory) = live_agent_app("sh");
    let mut others = Vec::new();
    for _ in 0..2 {
        let state = terminal_card_state();
        let card = state.id;
        let CardKind::Terminal(session) = &state.kind else {
            unreachable!();
        };
        app.cards.insert(
            card,
            CardRuntime::Terminal(unconnected_surface(directory.path(), session.id)),
        );
        Arc::make_mut(&mut app.durable).cards.push(state);
        others.push(card);
    }
    app.index_cards();
    app.register_presence(on_screen, Exposure::Visible, Residency::Hot);
    let [previewed, hidden] = others[..] else {
        unreachable!();
    };
    let Some(CardRuntime::Terminal(surface)) = app.cards.get(&hidden) else {
        unreachable!();
    };
    surface.hide().unwrap();
    for card in [on_screen, previewed] {
        assert_eq!(surface_visibility(&app, card), TerminalVisibility::Visible);
    }

    app.apply_workspace_surface_visibility(false);
    for card in [on_screen, previewed, hidden] {
        assert_eq!(surface_visibility(&app, card), TerminalVisibility::Hidden);
    }
    assert!(app.status.is_none());

    app.apply_workspace_surface_visibility(true);
    assert_eq!(
        surface_visibility(&app, on_screen),
        TerminalVisibility::Visible
    );
    for card in [previewed, hidden] {
        assert_eq!(surface_visibility(&app, card), TerminalVisibility::Hidden);
    }
}

/// A visibility failure names the same pane however the runtimes happen
/// to be stored, says how many others failed with it, and reports the
/// panes left showing stale content ahead of those left updating.
#[test]
fn a_visibility_notice_names_panes_in_card_order() {
    let mut app = context_inspector_test_app(false);
    let cards = ["Build", "Logs", "Shell"].map(|title| {
        let mut card = terminal_card_state();
        card.title = title.into();
        card
    });
    let [a, b, c] = cards.each_ref().map(|card| card.id);
    app.durable = Arc::new(WorkspaceState {
        cards: cards.into(),
        ..WorkspaceState::default()
    });
    let name = |app: &Cagents, card| app.notice_pane_name(card).unwrap();
    let reported = |app: &Cagents| {
        let notice = app.status.as_ref().expect("a visibility notice");
        assert_eq!(notice.key, Some(NoticeKey::SurfaceVisibility));
        (notice.message.clone(), notice.details.clone().unwrap())
    };

    for failures in [
        vec![(c, true, "c"), (a, false, "a"), (b, true, "b")],
        vec![(b, true, "b"), (c, true, "c"), (a, false, "a")],
    ] {
        app.report_surface_visibility(
            failures
                .into_iter()
                .map(|(card, visible, error)| (card, visible, error.to_owned()))
                .collect(),
        );
        assert_eq!(
            reported(&app),
            (
                format!(
                    "{} and 1 other pane may not show their latest content.",
                    name(&app, b)
                ),
                "b".to_owned()
            )
        );
    }

    app.report_surface_visibility(vec![
        (c, true, "c".into()),
        (b, true, "b".into()),
        (a, true, "a".into()),
    ]);
    assert_eq!(
        reported(&app).0,
        format!(
            "{} and 2 other panes may not show their latest content.",
            name(&app, a)
        )
    );
    app.report_surface_visibility(vec![(c, true, "c".into())]);
    assert_eq!(
        reported(&app).0,
        format!("{} may not show its latest content.", name(&app, c))
    );
    app.report_surface_visibility(vec![(a, false, "a".into())]);
    assert_eq!(
        reported(&app).0,
        format!("{} may keep updating while hidden.", name(&app, a))
    );
    app.report_surface_visibility(Vec::new());
    assert!(app.status.is_none(), "a clean pass withdraws the notice");
}

#[test]
fn terminal_review_revision_acknowledges_same_card_cancellation_and_focus_switch() {
    let (mut app, card, _directory) = live_agent_app("owned-review-fixture");
    let terminal = match app.cards.get(&card).unwrap() {
        CardRuntime::Terminal(handle) => handle.terminal_id(),
        _ => unreachable!(),
    };
    let initial = app.terminal_ui.review_revision;
    drop(app.update(Message::TerminalReviewMode {
        card,
        terminal,
        active: true,
    }));
    assert_eq!(app.terminal_ui.review_card, Some(card));
    assert_eq!(app.terminal_ui.review_revision, initial + 1);
    // Entry and same-card activation can be coalesced before any widget view
    // observes the intermediate true owner. The final false revision differs.
    drop(app.update(Message::FocusCard(card)));
    assert_eq!(app.workspace.focused(), Some(card));
    assert_eq!(app.terminal_ui.review_card, None);
    assert_eq!(app.terminal_ui.review_revision, initial + 2);
    drop(app.update(Message::TerminalReviewMode {
        card,
        terminal,
        active: true,
    }));
    let acknowledged = app.terminal_ui.review_revision;
    let other =
        WorkspaceCard::new(CardId::new(), "Owned other pane", CardWidth::Fraction(0.5)).unwrap();
    let other_id = other.id;
    app.workspace.add_card(other, 1, false).unwrap();
    let update = app.workspace.focus(other_id).unwrap();
    drop(app.apply_viewport(update, true, DurableChange::None));
    assert_eq!(app.terminal_ui.review_card, None);
    assert_eq!(app.terminal_ui.review_revision, acknowledged + 1);
}

#[test]
fn terminal_review_owner_is_revoked_when_its_runtime_identity_changes() {
    let (mut app, card, _directory) = live_agent_app("owned-review-fixture");
    let terminal = match app.cards.get(&card).unwrap() {
        CardRuntime::Terminal(handle) => handle.terminal_id(),
        _ => unreachable!(),
    };
    drop(app.update(Message::TerminalReviewMode {
        card,
        terminal,
        active: true,
    }));
    let revision = app.terminal_ui.review_revision;
    let identity = app.terminal_ui.review_identity;
    let (mut replacement, replacement_card, _replacement_directory) =
        live_agent_app("owned-replacement-fixture");
    app.cards
        .insert(card, replacement.cards.remove(&replacement_card).unwrap());
    app.reconcile_terminal_review_owner();
    assert!(identity.is_some());
    assert_eq!(app.terminal_ui.review_card, None);
    assert_eq!(app.terminal_ui.review_identity, None);
    assert_eq!(app.terminal_ui.review_revision, revision + 1);
}

#[test]
fn queued_review_requests_cannot_claim_or_cancel_a_replacement_terminal() {
    let (mut app, card, _directory) = live_agent_app("owned-old-fixture");
    let old_terminal = match app.cards.get(&card).unwrap() {
        CardRuntime::Terminal(handle) => handle.terminal_id(),
        _ => unreachable!(),
    };
    let (mut replacement, replacement_card, _replacement_directory) =
        live_agent_app("owned-new-fixture");
    let replacement_runtime = replacement.cards.remove(&replacement_card).unwrap();
    let new_terminal = match &replacement_runtime {
        CardRuntime::Terminal(handle) => handle.terminal_id(),
        _ => unreachable!(),
    };
    app.cards.insert(card, replacement_runtime);
    let revision = app.terminal_ui.review_revision;
    drop(app.update(Message::TerminalReviewMode {
        card,
        terminal: old_terminal,
        active: true,
    }));
    assert_eq!(app.terminal_ui.review_card, None);
    assert_eq!(app.terminal_ui.review_revision, revision);
    drop(app.update(Message::TerminalReviewMode {
        card,
        terminal: new_terminal,
        active: true,
    }));
    let accepted_revision = app.terminal_ui.review_revision;
    assert_eq!(app.terminal_ui.review_card, Some(card));
    assert_eq!(app.terminal_ui.review_identity, Some(new_terminal));
    drop(app.update(Message::TerminalReviewMode {
        card,
        terminal: old_terminal,
        active: false,
    }));
    assert_eq!(app.terminal_ui.review_card, Some(card));
    assert_eq!(app.terminal_ui.review_identity, Some(new_terminal));
    assert_eq!(app.terminal_ui.review_revision, accepted_revision);
    drop(app.update(Message::TerminalReviewMode {
        card,
        terminal: new_terminal,
        active: false,
    }));
    assert_eq!(app.terminal_ui.review_card, None);
    assert_eq!(app.terminal_ui.review_revision, accepted_revision + 1);
}

fn busy_chat_snapshot() -> crate::chat::Snapshot {
    use crate::chat::{
        Capabilities, Choice, Field, Item, ItemContent, Phase, Request, Role, Snapshot, ToolStatus,
    };

    Snapshot {
        generation: 2,
        busy: true,
        waiting: true,
        capabilities: Capabilities {
            steer: true,
            queue: true,
            ..Capabilities::default()
        },
        items: vec![
            Item {
                id: "user-1".into(),
                role: Role::User,
                content: ItemContent::Text {
                    text: "Inspect the switch".into(),
                    thinking: false,
                    phase: Phase::Final,
                },
                started_at: None,
                at: None,
            }
            .into(),
            Item {
                id: "tool-1".into(),
                role: Role::Assistant,
                content: ItemContent::Tool {
                    name: "shell".into(),
                    input: "ls".into(),
                    output: String::new(),
                    status: ToolStatus::Running,
                },
                started_at: None,
                at: None,
            }
            .into(),
            Item {
                id: "assistant-1".into(),
                role: Role::Assistant,
                content: ItemContent::Text {
                    text: "Still working.".into(),
                    thinking: false,
                    phase: Phase::Commentary,
                },
                started_at: None,
                at: None,
            }
            .into(),
        ],
        requests: vec![Request {
            kind: crate::chat::RequestKind::Approval,
            id: "request-1".into(),
            title: "Allow this command?".into(),
            description: "ls".into(),
            fields: vec![Field {
                id: "note".into(),
                label: "Note".into(),
                description: String::new(),
                choices: Vec::new(),
                multiple: false,
                secret: false,
                initial: String::new(),
                choices_only: false,
            }],
            actions: vec![
                Choice {
                    id: "deny".into(),
                    label: "Deny".into(),
                    description: String::new(),
                },
                Choice {
                    id: "allow".into(),
                    label: "Allow".into(),
                    description: String::new(),
                },
            ],
            subject: None,
        }],
        ..Snapshot::default()
    }
}

#[test]
fn switching_a_live_terminal_to_native_chat_draws_the_swap() {
    let (mut app, card, _socket) = live_codex_view_app();
    let focus_id = workspace_widget::card_focus_id(card).to_string();
    let composer_id = card_control_id(card, "chat-composer").to_string();
    assert!(
        widget_id_counts(&mut app.view()).contains_key(&focus_id),
        "the terminal surface has to be mounted before the swap, or the swap is not exercised"
    );

    draw_frames(&mut app, 3, |app, frame| match frame {
        0 => {
            let _connect = app.update(Message::ChatUi(chat_ui::Action::Switch(card)));
            let ready = chat_ui::ready_message_for_pending_switch(
                app,
                card,
                crate::chat::Snapshot {
                    generation: 1,
                    title: Some("Live thread".into()),
                    ..crate::chat::Snapshot::default()
                },
            );
            let _focus = app.update(ready);
            assert!(
                matches!(
                    app.card_state(card).map(|state| &state.kind),
                    Some(CardKind::Chat(_))
                ),
                "a confirmed switch replaces the terminal card with native chat"
            );
            assert!(
                matches!(app.cards.get(&card), Some(CardRuntime::Chat(_))),
                "the chat runtime is what the next frame draws"
            );
        }
        1 => {
            assert_eq!(
                chat_ui::show_chat_snapshot_for_test(app, card, busy_chat_snapshot()),
                1,
                "the busy frame has to include the in-progress request"
            );
        }
        _ => {}
    });

    let mounted = widget_id_counts(&mut app.view());
    assert!(
        mounted.contains_key(&composer_id),
        "native chat keeps its composer: {mounted:?}"
    );
    // The retained terminal pane's named states are private to it, so today
    // a chat reusing this id could not inherit its state; this keeps that true
    // once chat panes are retained too.
    assert!(
        !mounted.contains_key(&focus_id),
        "chat must not adopt the terminal focus id that still holds terminal widget state"
    );
}

#[test]
fn a_refused_switch_keeps_the_terminal_on_screen() {
    let (mut app, card, _socket) = live_agent_app("claude");
    draw_frames(&mut app, 2, |app, frame| {
        if frame == 0 {
            let _connect = app.update(Message::ChatUi(chat_ui::Action::Switch(card)));
            let _ = app.update(chat_ui::refused_switch_message(
                app,
                card,
                "fixture: provider refused the handoff",
            ));
        }
    });
    assert!(
        matches!(
            app.card_state(card).map(|state| &state.kind),
            Some(CardKind::Terminal(_))
        ),
        "a refused handoff leaves the terminal card in place"
    );
    assert!(
        matches!(app.cards.get(&card), Some(CardRuntime::Terminal(_))),
        "the terminal surface is still what the card draws"
    );
    assert!(
        app.notices.entries.iter().any(|entry| entry
            .notice
            .details
            .as_deref()
            .is_some_and(|details| details.contains("refused the handoff"))),
        "the refusal is recorded as a notice, not a process abort: {:?}",
        app.notices.entries
    );
}

#[test]
fn dirty_close_restores_the_actual_underlying_modal_focus_target() {
    let mut app = context_inspector_test_app(true);
    let project = ProjectId::new();
    app.dialogs.worktree = Some(WorktreeDialog::new(
        project,
        PathBuf::from("/repo"),
        WorktreeDraft {
            base: "main".into(),
            destination: "/worktrees".into(),
            ..WorktreeDraft::default()
        },
    ));
    assert_eq!(
        app.nested_modal_focus_target().unwrap().to_string(),
        worktree_dialog_focus_id().to_string()
    );

    app.dialogs.worktree = None;
    app.dialogs.pull_request = Some(PullRequestDialog {
        project_id: ProjectId::new(),
        repository: GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap(),
        worktree: None,
        base: "main".into(),
        head: "topic".into(),
        branch: "topic".into(),
        title: String::new(),
        body: String::new().into(),
        draft: false,
        retry_confirmation: None,
        candidate: None,
        edited: false,
    });
    assert_eq!(
        app.nested_modal_focus_target().unwrap().to_string(),
        pull_request_dialog_focus_id().to_string()
    );

    app.dialogs.pull_request = None;
    app.window_geometry.width = 900.0;
    assert!(app.nested_modal_focus_target().is_none());
}

#[test]
fn a_narrow_pane_defers_its_inspector_and_shows_it_over_the_content_until_escape() {
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let escape = || {
        KeyPress::named(keyboard::key::Named::Escape)
            .code(keyboard::key::Code::Escape)
            .message(false)
    };
    let resize = |app: &mut Cagents, width: f32| {
        drop(app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event: WorkspaceViewportEvent::Resized(width),
        }));
    };
    resize(&mut app, 1600.0);
    assert!(!app.pane_too_narrow(card));
    let _ = app.update(Message::ToggleContextInspector);
    app.settle_pane_inspectors();
    assert_eq!(
        app.pane_inspector_layout(card),
        Some(InspectorLayout::Docked)
    );
    // Docked, Escape is the pane content's, not the inspector's.
    let _ = app.update(escape());
    assert!(app.pane_inspectors.is_open(card));

    // Too narrow for both, the pane defers it by itself.
    resize(&mut app, 500.0);
    assert!(app.pane_too_narrow(card));
    assert!(!app.pane_inspectors.is_open(card));
    assert!(app.pane_inspectors.is_deferred(card));
    assert_eq!(app.pane_inspector_layout(card), None);
    assert!(!app.workspace_inputs_blocked());

    // Shown there, it covers the pane's content and Escape defers it again.
    let _ = app.update(Message::TogglePaneInspector(card));
    app.settle_pane_inspectors();
    assert_eq!(
        app.pane_inspector_layout(card),
        Some(InspectorLayout::Overlay)
    );
    assert!(
        !app.card_holds_keyboard(card),
        "covered content cannot take input"
    );
    assert!(!app.workspace_inputs_blocked(), "other panes stay usable");
    assert_eq!(
        app.card_keyboard_focus(card),
        card_control_id(card, "inspector.toggle"),
        "a pane focus request lands in the inspector, not its hidden content"
    );
    assert_eq!(app.focus_pane_keyboard_after_press(card).units(), 0);
    assert_eq!(app.focus_pane_keyboard_after_entry(card).units(), 0);
    resize(&mut app, 520.0);
    assert!(
        app.pane_inspectors.is_open(card),
        "narrowness does not close it again"
    );
    let _ = app.update(escape());
    assert!(!app.pane_inspectors.is_open(card));
    assert_eq!(
        app.pane_inspector_layout(card),
        Some(InspectorLayout::Overlay),
        "the closing panel must not squeeze the content into a docked row"
    );
    assert!(
        app.pane_content_inputs_blocked(card),
        "the slide still covers content"
    );
    app.settle_pane_inspectors();
    assert_eq!(app.pane_inspector_layout(card), None);
    assert!(!app.pane_content_inputs_blocked(card));
    assert!(app.pane_inspectors.is_deferred(card), "deferred again");
    resize(&mut app, 1600.0);
    assert!(app.pane_inspectors.is_open(card), "and docked once wide");
}

#[test]
fn the_inspector_shortcut_toggles_the_focused_pane_and_honors_bindings_and_modals() {
    let press = |key: &str, modifiers, repeat| {
        KeyPress::character(key)
            .code(keyboard::key::Code::KeyI)
            .modifiers(modifiers)
            .repeat(repeat)
            .event()
    };
    let default = match settings::ShortcutPlatform::CURRENT {
        settings::ShortcutPlatform::Linux => keyboard::Modifiers::ALT,
        settings::ShortcutPlatform::MacOs => keyboard::Modifiers::LOGO | keyboard::Modifiers::ALT,
    };
    for captured in [false, true] {
        for custom in [false, true] {
            let mut app = context_inspector_test_app(true);
            let card = app.workspace.focused().unwrap();
            let modifiers = if custom {
                app.settings.keyboard_shortcuts.toggle_inspector = vec!["Ctrl+Alt+I".into()];
                keyboard::Modifiers::CTRL | keyboard::Modifiers::ALT
            } else {
                default
            };
            if custom {
                // The retired default no longer toggles it.
                let _ = app.update(Message::KeyEvent {
                    event: press("i", default, false),
                    captured,
                });
                assert!(!app.pane_inspectors.is_open(card));
            }
            let _ = app.update(Message::KeyEvent {
                event: press("i", modifiers, false),
                captured,
            });
            assert!(app.pane_inspectors.is_open(card));
            let _ = app.update(Message::KeyEvent {
                event: press("i", modifiers, true),
                captured,
            });
            assert!(
                app.pane_inspectors.is_open(card),
                "repeat must not toggle twice"
            );

            // A form dialog owns keyboard input.
            app.device_ui.open = true;
            assert!(app.modal_is_open());
            let _ = app.update(Message::KeyEvent {
                event: press("i", modifiers, false),
                captured,
            });
            assert!(app.device_ui.open);
            assert!(app.pane_inspectors.is_open(card));
            app.device_ui.open = false;

            let _ = app.update(Message::KeyEvent {
                event: press("i", modifiers, false),
                captured,
            });
            assert!(!app.pane_inspectors.is_open(card));
            assert_eq!(app.workspace.focused(), Some(card));
        }
    }
}

#[test]
fn context_inspector_resize_persists_only_when_the_gesture_finishes() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(true);
    let path = writable_settings(&mut app, directory.path());

    let card = app.workspace.focused().unwrap();
    // Wide enough for the drag to set the widest an inspector gets.
    drop(app.workspace.resize_viewport(2400.0));
    let _live_resize = app.update(Message::ContextInspector(InspectorAction::Resize {
        card,
        width: 384.0,
    }));
    assert_eq!(app.settings.inspector_width, 384.0);
    assert!(!path.exists(), "live key repeats must not persist settings");

    let finished = app.update(Message::ContextInspector(InspectorAction::ResizeFinished));
    settle_settings_task(&mut app, finished);
    assert_eq!(settings::load(&path).unwrap().inspector_width, 384.0);
}

#[test]
fn embedded_application_icon_is_valid_rgba() {
    let (rgba, size) = application_window_icon().into_raw();
    assert_eq!(size.width, APPLICATION_ICON_SIZE);
    assert_eq!(size.height, APPLICATION_ICON_SIZE);
    assert_eq!(
        rgba.len(),
        (APPLICATION_ICON_SIZE * APPLICATION_ICON_SIZE * 4) as usize
    );
}

#[test]
fn proof_backed_continuity_is_attach_only() {
    use crate::model::{BootId, HostIncarnation, HostSessionId};

    let launch = launch_recipe("/tmp");
    let mut session = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: launch.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::Live {
            host_session_id: HostSessionId::new("host"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        },
    };
    assert!(matches!(
        terminal_start_mode(&session),
        Ok(TerminalStartMode::Attach(_))
    ));

    session.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: launch,
        last_exit: None,
    };
    assert!(matches!(
        terminal_start_mode(&session),
        Ok(TerminalStartMode::Spawn(_))
    ));
    assert_eq!(
        restored_runtime_residency(
            &CardKind::Terminal(session),
            Exposure::Visible,
            &Residency::Cold,
        ),
        Residency::Hibernated
    );
}

#[test]
fn opening_a_terminal_cannot_spawn_without_workspace_write_admission() {
    let root = tempfile::tempdir().unwrap();
    let launch = launch_recipe(root.path().to_str().unwrap());
    let session = fresh_terminal_session(launch.clone());
    let recovered = daemon_recovery::RecoveredTerminal {
        session,
        expected_host: None,
        attach_completed: false,
        recovery_lease: None,
        socket: Some(root.path().join("no-daemon.sock")),
    };
    let (sender, _) = async_channel::unbounded();
    let result = open_terminal(
        crate::device::DeviceEndpoint::LOCAL,
        None,
        CardId::new(),
        recovered,
        TerminalStartMode::Spawn(launch),
        TerminalConfig::default(),
        sender,
        false,
        None,
    );
    assert_eq!(
        result.err().as_deref(),
        Some(chat_ui::WAITING_FOR_WORKSPACE)
    );
}

#[test]
fn terminal_retry_explains_the_workspace_hold_and_can_retry_afterward() {
    let mut app = context_inspector_test_app(false);
    let pane = terminal_card_state();
    let card = pane.id;
    let source = pane.kind.clone();
    install_workspace(&mut app, [pane], Some(card));
    app.cards
        .insert(card, CardRuntime::Failed("fixture".into()));
    app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));

    drop(app.update(Message::RetryCard(card)));
    assert_eq!(app.card_state(card).unwrap().kind, source);
    assert!(matches!(app.cards.get(&card), Some(CardRuntime::Failed(_))));
    assert!(!app.terminal_start_in_flight(card));
    assert_eq!(
        app.notices.recent().next().unwrap().notice.message,
        chat_ui::WAITING_FOR_WORKSPACE
    );

    app.set_workspace_reopening(None);
    drop(app.update(Message::RetryCard(card)));
    assert_ne!(app.card_state(card).unwrap().kind, source);
    assert!(app.terminal_start_in_flight(card));
}

#[test]
fn daemon_rejection_preserves_identity_until_safe_recovery() {
    use crate::{
        model::{BootId, HostIncarnation, HostSessionId},
        terminal::ipc::{
            ClientEnvelope, PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode, ServerEnvelope,
            ServerMessage, read_frame, write_frame,
        },
    };
    use std::os::unix::net::UnixListener;

    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let old_proof = HostSessionProof {
        host_session_id: HostSessionId::new("old-session"),
        boot_id: BootId::new("same-boot"),
        host_incarnation: HostIncarnation::new("old-incarnation"),
    };
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        write_frame(
            &mut stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request.request_id),
                proof: HostSessionProof {
                    host_session_id: HostSessionId::new("new-session"),
                    boot_id: BootId::new("same-boot"),
                    host_incarnation: HostIncarnation::new("new-incarnation"),
                },
                message: ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::ProofMismatch,
                    "background service was replaced",
                    false,
                )),
            },
        )
        .unwrap();
    });

    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let state = app.card_state_mut(card).unwrap();
    let CardKind::Terminal(session) = &mut state.kind else {
        panic!("expected terminal fixture");
    };
    let old_id = session.id;
    session.continuity = TerminalContinuity::DetachedSameBoot {
        host_session_id: old_proof.host_session_id.clone(),
        boot_id: old_proof.boot_id.clone(),
        host_incarnation: old_proof.host_incarnation.clone(),
    };
    let original = session.clone();
    app.lifecycle.register(
        card,
        Exposure::Visible,
        Residency::Hydrating { epoch: 1 },
        Instant::now(),
    );
    let (wake_tx, wake_rx) = std::sync::mpsc::channel();
    let handle = HostedTerminalHandle::connect_at(socket, old_id, Some(old_proof), move |wake| {
        let _ = wake_tx.send(wake);
    })
    .unwrap();
    let wake = wake_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    server.join().unwrap();
    // A rejected handshake wakes its consumer before it queues the error,
    // so the wake alone does not mean there is anything to drain yet.
    let events = handle.events();
    let deadline = Instant::now() + Duration::from_secs(5);
    while events.is_empty() {
        assert!(Instant::now() < deadline, "the rejection was never queued");
        std::thread::sleep(Duration::from_millis(1));
    }
    // The subscription can deliver this edge before the start task returns.
    let _ = app.update(Message::TerminalWake {
        card,
        generation: wake.generation,
    });
    let _ = app.update(Message::TerminalStarted {
        intent: TerminalStartIntent::Background,
        card,
        terminal: old_id,
        result: Ok(Box::new(StartedTerminal {
            handle: TerminalSurface::from(handle),
            session: original.clone(),
            spawned: false,
            save_failure: None,
        })),
    });
    assert_eq!(
        &app.card_state(card).unwrap().kind,
        &CardKind::Terminal(original.clone())
    );
    // Discovery has been scheduled, but no unauthenticated replacement
    // identity or replay recipe may enter the durable state.
    assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));
    let _ = app.update(Message::TerminalStarted {
        intent: TerminalStartIntent::Background,
        card,
        terminal: old_id,
        result: Err("replacement ownership cannot be established".into()),
    });
    assert!(matches!(app.cards.get(&card), Some(CardRuntime::Failed(_))));
    let _ = app.retry_card(card);
    assert_eq!(
        &app.card_state(card).unwrap().kind,
        &CardKind::Terminal(original)
    );
}

#[test]
fn recovered_live_terminal_identity_survives_save_exit_and_reload() {
    use crate::model::{BootId, HostIncarnation, HostSessionId};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("recovered.sqlite3");
    let boot = BootId::new("recovered-terminal-test");
    let (writer, _) = SessionRuntime::open(&path, boot.clone()).unwrap();
    let store = writer.operation_store();
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let CardKind::Terminal(original) = app.card_state(card).unwrap().kind.clone() else {
        panic!("expected terminal");
    };
    writer.snapshot(app.durable.clone());
    writer.flush(Duration::from_secs(5)).unwrap();
    app.session = Some(writer);
    app.cards.insert(card, CardRuntime::Loading);
    app.lifecycle.register(
        card,
        Exposure::Visible,
        Residency::Hydrating { epoch: 1 },
        Instant::now(),
    );
    let recovered = TerminalSession {
        id: TerminalId::new(),
        recovery_origin: Some(original.id),
        predecessor: None,
        continuity: TerminalContinuity::Live {
            host_session_id: HostSessionId::new("replacement-host"),
            boot_id: boot.clone(),
            host_incarnation: HostIncarnation::new("replacement-incarnation"),
        },
        ..original.clone()
    };
    drop(app.terminal_started(
        card,
        TerminalStartIntent::Background,
        original.id,
        Ok(Box::new(StartedTerminal {
            handle: unconnected_surface(directory.path(), recovered.id),
            session: recovered.clone(),
            spawned: false,
            save_failure: None,
        })),
    ));
    let writer = app.session.as_ref().unwrap();
    writer.flush(Duration::from_secs(5)).unwrap();
    let saved = store
        .load_card(card, recovered.continuity.live_proof().as_ref())
        .unwrap()
        .unwrap();
    assert_eq!(saved.kind, CardKind::Terminal(recovered.clone()));

    // The installed window remained blocked even after its recovered
    // process exited. Its next save and the update flush must succeed too.
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!();
    };
    transition_terminal_to_relaunchable(
        session,
        TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 42,
        },
    );
    app.persist();
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    let saved = store.load_card(card, None).unwrap().unwrap();
    let CardKind::Terminal(saved) = saved.kind else {
        unreachable!()
    };
    assert_eq!(saved.id, recovered.id);
    assert_eq!(saved.recovery_origin, Some(original.id));
    assert!(matches!(
        saved.continuity,
        TerminalContinuity::RelaunchAvailable {
            last_exit: Some(_),
            ..
        }
    ));
}

#[test]
fn exited_terminal_retries_with_fresh_spawn_identity_and_exit_metadata() {
    use crate::model::{BootId, HostIncarnation, HostSessionId};

    let launch = launch_recipe("/worktree");
    let mut session = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: launch.clone(),
        transcript_path: None,
        resume_hint: Some("stale-provider-session".into()),
        continuity: TerminalContinuity::Live {
            host_session_id: HostSessionId::new("host"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        },
    };
    let exited_id = session.id;
    let last_exit = TerminalExit {
        code: Some(17),
        signal: None,
        occurred_at_unix_ms: 42,
    };

    transition_terminal_to_relaunchable(&mut session, last_exit.clone());
    assert_eq!(
        session.continuity,
        TerminalContinuity::RelaunchAvailable {
            recipe: launch.clone(),
            last_exit: Some(last_exit.clone()),
        }
    );

    let relaunched = fresh_terminal_relaunch(&session).unwrap();
    assert_ne!(relaunched.id, exited_id);
    // It succeeds exactly the session it replaces.
    assert_eq!(relaunched.predecessor, Some(exited_id));
    assert_eq!(relaunched.launch, launch.clone());
    assert_eq!(relaunched.resume_hint, None);
    assert!(matches!(
        terminal_start_mode(&relaunched),
        Ok(TerminalStartMode::Spawn(recipe)) if recipe == launch
    ));
    assert!(matches!(
        relaunched.continuity,
        TerminalContinuity::RelaunchAvailable {
            last_exit: Some(exit),
            ..
        } if exit == last_exit
    ));
}

mod cleared_conversation {
    use super::*;

    fn session() -> TerminalSession {
        let mut card = restored_live_terminal("claude");
        let CardKind::Terminal(session) = &mut card.kind else {
            unreachable!();
        };
        session.launch.arguments = vec![
            "--resume".into(),
            "a1b2c3d4-1111-4111-8111-123456789abc".into(),
            "--model".into(),
            "sonnet".into(),
        ];
        session.resume_hint =
            Some(serde_json::json!({"version": 2, "recipe": session.launch}).to_string());
        session.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: session.launch.clone(),
            last_exit: None,
        };
        session.clone()
    }

    #[test]
    fn relaunch_and_start_open_the_picker_after_exact_identity_was_withheld() {
        let session = session();
        let picker = crate::model::agent_recovery::picker_recipe(&session.launch).unwrap();
        assert!(matches!(
            terminal_start_mode(&session),
            Ok(TerminalStartMode::Spawn(recipe)) if recipe == picker
        ));
        let relaunched = fresh_terminal_relaunch(&session).unwrap();
        assert_ne!(relaunched.id, session.id);
        assert_eq!(relaunched.predecessor, Some(session.id));
        assert_eq!(relaunched.launch, picker);
        assert!(matches!(
            terminal_start_mode(&relaunched),
            Ok(TerminalStartMode::Spawn(recipe)) if recipe == picker
        ));
    }

    #[test]
    fn missing_or_legacy_hints_keep_the_exact_saved_resume() {
        let mut session = session();
        let exact = crate::model::agent_recovery::resume_recipe(&session.launch).unwrap();
        for hint in [None, Some("legacy-provider-session".into())] {
            session.resume_hint = hint;
            assert_eq!(session.agent_resume_recipe(), Some(exact.clone()));
            assert!(matches!(
                terminal_start_mode(&session),
                Ok(TerminalStartMode::Spawn(recipe)) if recipe == exact
            ));
        }
        let mut current = session.launch.clone();
        current.arguments[1] = "a1b2c3d4-2222-4111-8111-123456789abc".into();
        session.resume_hint = crate::model::agent_recovery::hint_from_launch(&current);
        let current = crate::model::agent_recovery::resume_recipe(&current).unwrap();
        assert_eq!(session.agent_resume_recipe(), Some(current.clone()));
        assert!(matches!(
            terminal_start_mode(&session),
            Ok(TerminalStartMode::Spawn(recipe)) if recipe == current
        ));
    }

    #[test]
    fn recognition_only_uses_saved_picker_configuration_or_refuses_unsafe_replay() {
        let mut session = session();
        let picker = crate::model::agent_recovery::picker_recipe(&session.launch).unwrap();
        let mut observed = session.launch.clone();
        observed.arguments.push("--unknown-option".into());
        session.resume_hint =
            Some(serde_json::json!({"version": 2, "recipe": observed}).to_string());
        assert!(matches!(
            terminal_start_mode(&session),
            Ok(TerminalStartMode::Spawn(recipe)) if recipe == picker
        ));
        assert_eq!(fresh_terminal_relaunch(&session).unwrap().launch, picker);

        session.launch = observed.clone();
        session.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: observed,
            last_exit: None,
        };
        assert!(session.agent_resume_recipe().is_none());
        assert!(terminal_start_mode(&session).is_err());
        assert!(fresh_terminal_relaunch(&session).is_err());
    }
}

/// However it ended, a restored terminal is presented the same way it was
/// left: an ended card that states its outcome and offers a relaunch, not
/// a failed runtime.
#[test]
fn restored_child_exit_stays_retryable_without_starting_the_stale_identity() {
    let launch = launch_recipe("/worktree");
    let session = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: launch.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: launch,
            last_exit: Some(TerminalExit {
                code: Some(17),
                signal: None,
                occurred_at_unix_ms: 42,
            }),
        },
    };

    assert_eq!(
        restored_runtime_residency(
            &CardKind::Terminal(session),
            Exposure::Visible,
            &Residency::Hot,
        ),
        Residency::Hibernated
    );
}

fn restored_live_terminal(program: &str) -> CardState {
    use crate::model::{BootId, HostIncarnation, HostSessionId};

    let mut card = terminal_card_state();
    let CardKind::Terminal(session) = &mut card.kind else {
        unreachable!("terminal fixture");
    };
    session.launch.program = program.into();
    session.continuity = TerminalContinuity::Live {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    };
    card
}

#[test]
fn an_older_device_can_only_attach_an_exact_live_terminal_on_its_original_daemon() {
    use crate::terminal::ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
        ServerResponse, TerminalDescriptor, read_frame, write_frame,
    };
    use std::os::unix::net::UnixStream;

    for (original_daemon, live) in [(true, true), (true, false), (false, true)] {
        let CardKind::Terminal(source) = restored_live_terminal("/bin/sh").kind else {
            unreachable!()
        };
        let mut proof = source.continuity.live_proof().unwrap();
        if !original_daemon {
            proof.host_incarnation = "another-daemon".into();
        }
        let mut terminal = TerminalDescriptor::relaunchable(source.id, source.launch.clone(), None);
        if live {
            terminal.session = source.clone();
        }
        let (stream, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let server_proof = proof.clone();
        let server = std::thread::spawn(move || {
            let connect: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
            assert!(matches!(connect.request, ClientRequest::Connect { .. }));
            let respond = |peer: &mut UnixStream, request_id, response| {
                write_frame(
                    peer,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(request_id),
                        proof: server_proof.clone(),
                        message: ServerMessage::Response { response },
                    },
                )
                .unwrap();
            };
            respond(
                &mut peer,
                connect.request_id,
                ServerResponse::Connected {
                    proof: server_proof.clone(),
                    resumed: Vec::new(),
                },
            );
            if original_daemon {
                let list: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
                assert!(matches!(
                    list.request,
                    ClientRequest::ListPage { after: None }
                ));
                respond(
                    &mut peer,
                    list.request_id,
                    ServerResponse::ListedPage {
                        terminals: vec![terminal],
                        complete: true,
                    },
                );
            }
            assert!(read_frame::<ClientEnvelope>(&mut peer).unwrap().is_none());
        });
        let client = crate::control::ControlClient::from_stream(stream).unwrap();
        let socket = PathBuf::from("/device/legacy-daemon.sock");
        let selected = recover_device_terminal_on(
            crate::terminal::ReadyDaemon {
                socket: socket.clone(),
                client,
            },
            source.clone(),
            Some(crate::terminal::ipc::named::TerminalRecoveryOpen {
                explicit_retry: true,
                options: Default::default(),
                capture: None,
            }),
        );
        if original_daemon && live {
            let Ok(Some((recovered, TerminalStartMode::Attach(attached)))) = selected else {
                panic!("an exact live terminal should keep its legacy attach path");
            };
            assert_eq!(recovered.session, source);
            assert_eq!(recovered.socket, Some(socket));
            assert_eq!(attached, proof);
        } else {
            assert!(matches!(selected, Err(message) if message.contains("Update cagents")));
        }
        server.join().unwrap();
    }
}

/// A Restart refused for an ended terminal leaves a failed pane over the
/// final screen. The failure view draws Copy details and Open transcript
/// folder under their named ids, and the ended footer used to draw the same
/// diagnostics again: the duplicate named ids shared one widget state, which
/// left a button stateless and panicked the next draw. The footer under a
/// failed pane keeps only how the process ended and its saved output.
#[test]
fn a_refused_restart_draws_the_failed_pane_and_its_footer() {
    let mut app = context_inspector_test_app(true);
    let card = app.durable.cards[0].id;
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.continuity = TerminalContinuity::Exited {
        last_exit: TerminalExit {
            code: Some(3),
            signal: None,
            occurred_at_unix_ms: 1,
        },
    };
    app.set_exposure(card, Exposure::Visible);
    app.cards.insert(card, CardRuntime::Completed);
    let diagnostics = card_control_id(card, "failure.copy").to_string();
    assert!(
        widget_id_counts(&mut app.view()).contains_key(&diagnostics),
        "the ended footer has to draw its diagnostics before the refusal"
    );
    draw_frames(&mut app, 2, |app, frame| {
        if frame == 0 {
            app.fail_runtime(card, "The device refused the Restart".into());
        }
    });
    let mounted = widget_id_counts(&mut app.view());
    assert_eq!(mounted.get(&diagnostics), Some(&1), "{mounted:?}");
    assert!(
        !mounted.contains_key(&card_control_id(card, "ended.relaunch").to_string()),
        "the failure view offers the next attempt: {mounted:?}"
    );
}

#[test]
fn a_shared_device_retry_captures_its_source_on_both_routes() {
    use crate::workspace_model::views::{CapturedTerminalSource, Pane, Scope, View};

    let live_card = restored_live_terminal("/bin/sh");
    let card = live_card.id;
    let CardKind::Terminal(live) = &live_card.kind else {
        unreachable!()
    };
    let mut ended_card = live_card.clone();
    let CardKind::Terminal(ended) = &mut ended_card.kind else {
        unreachable!()
    };
    ended.continuity = TerminalContinuity::Exited {
        last_exit: TerminalExit {
            code: Some(3),
            signal: None,
            occurred_at_unix_ms: 1,
        },
    };
    let replacement = fresh_terminal_relaunch(ended).unwrap();
    assert!(matches!(
        terminal_start_mode(&replacement),
        Ok(TerminalStartMode::Spawn(_))
    ));

    let mut app = context_inspector_test_app(false);
    app.workspace_model.identity = uuid::Uuid::new_v4();
    app.workspace_model.sequence = 12;
    app.shared_views.snapshot_sequence = 12;
    let repository = PathBuf::from("/repo/.git");
    let scope = Scope::Worktree {
        repository: repository.clone(),
        path: "/repo".into(),
    };
    let mut view = View::empty(scope.clone());
    view.revision = 7;

    // A pane can already be shared in the registry before this window attaches it.
    for attached in [false, true] {
        if attached {
            app.shared_views.attached.insert(card);
        }
        for (source, session, device_route) in [
            (&live_card, live, TerminalStartRoute::Device),
            (&ended_card, &replacement, TerminalStartRoute::Reconcile),
        ] {
            let pane = Pane::from_card(source, None).unwrap();
            view.panes = vec![pane.clone()];
            app.workspace_model.views = vec![view.clone()];

            for (device, route) in [(true, device_route), (false, TerminalStartRoute::Reconcile)] {
                let plan = app
                    .plan_terminal_start(card, session, TerminalStartIntent::Retry, None, device)
                    .unwrap();
                assert_eq!(plan.route, route);
                assert_eq!(plan.terminal, live.id);
                assert_eq!(
                    plan.retry_source,
                    Some(CapturedTerminalSource {
                        registry: app.workspace_model.identity,
                        repository: repository.clone(),
                        scope: scope.clone(),
                        view_revision: view.revision,
                        model_sequence: 12,
                        before: Box::new(pane.clone()),
                    })
                );
            }
        }

        // An ordinary Open follows the attachment state and carries no Retry source.
        view.panes = vec![Pane::from_card(&live_card, None).unwrap()];
        app.workspace_model.views = vec![view.clone()];
        let open = app
            .plan_terminal_start(card, live, TerminalStartIntent::Open, None, true)
            .unwrap();
        let route = if attached {
            TerminalStartRoute::Shared
        } else {
            TerminalStartRoute::Device
        };
        assert_eq!(open.route, route);
        assert!(open.retry_source.is_none());
    }

    view.panes[0].pending_terminal_start = true;
    app.workspace_model.views = vec![view];
    let reservation = app.terminal_save_reservation(card).unwrap();
    for device in [false, true] {
        let plan = app
            .plan_terminal_start(
                card,
                live,
                TerminalStartIntent::Retry,
                Some(&reservation),
                device,
            )
            .unwrap();
        assert_eq!(plan.route, TerminalStartRoute::Shared);
        assert_eq!(plan.terminal, live.id);
        assert!(plan.retry_source.is_none());
    }

    // A shared Retry must fail closed when the pane's source disappears.
    app.workspace_model.views.clear();
    assert!(matches!(
        app.plan_terminal_start(card, &replacement, TerminalStartIntent::Retry, None, true),
        Err(terminal) if terminal == live.id
    ));
    app.shared_views.attached.remove(&card);

    for (device, route) in [
        (true, TerminalStartRoute::Device),
        (false, TerminalStartRoute::Reconcile),
    ] {
        let plan = app
            .plan_terminal_start(card, live, TerminalStartIntent::Retry, None, device)
            .unwrap();
        assert_eq!(plan.route, route);
        assert_eq!(plan.terminal, live.id);
        assert!(plan.retry_source.is_none());
    }
}

/// All saved owners, including plain shells, use one metadata-only lane.
#[test]
fn restored_agents_attach_one_at_a_time_after_visible_cards_start() {
    let mut app = context_inspector_test_app(false);
    let visible = restored_live_terminal("/bin/sh");
    let cards = [
        visible.clone(),
        restored_live_terminal("/bin/sh"),
        restored_live_terminal("/usr/bin/claude"),
        restored_live_terminal("/usr/bin/codex"),
    ];
    install_workspace(&mut app, cards.to_vec(), Some(visible.id));
    app.set_exposure(visible.id, Exposure::Visible);
    let focus = app.workspace.focused();
    let strip = app.workspace.order().collect::<Vec<_>>();
    drop(app.initialize_runtimes());
    let notices = app.notices.entries.len();
    for (index, card) in cards.iter().enumerate() {
        assert_eq!(app.terminal_starts_in_flight(), 1);
        assert!(app.terminal_start_in_flight(card.id));
        assert!(app.terminal_adoption.restored_agent_attaches.is_empty());
        assert_eq!(app.card_state(card.id).unwrap().kind, card.kind);
        let result = if index == cards.len() - 1 {
            Err("the background service is unavailable".into())
        } else {
            Ok(None)
        };
        saved_terminal::tests::complete_inspection(&mut app, card.id, result);
        assert_eq!(app.saved_terminal_ready(card.id), index != cards.len() - 1);
        assert_eq!(app.card_state(card.id).unwrap().kind, card.kind);
        assert!(matches!(
            app.cards.get(&card.id),
            Some(CardRuntime::Loading)
        ));
        assert!(app.lifecycle.state(card.id).is_none());
        assert_eq!(app.workspace.focused(), focus);
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), strip);
    }
    assert_eq!(app.terminal_starts_in_flight(), 0);
    assert_eq!(app.notices.entries.len(), notices);
}

#[test]
fn startup_qualification_attaches_offscreen_shell_omp_and_custom_terminal_owners_serially() {
    let mut app = context_inspector_test_app(false);
    let terminals =
        ["/bin/sh", "/usr/bin/omp", "/fixture/custom-wrapper"].map(restored_live_terminal);
    install_workspace(&mut app, terminals.to_vec(), None);
    drop(app.initialize_runtimes());
    for card in &terminals {
        assert_eq!(app.terminal_starts_in_flight(), 1);
        assert!(app.terminal_start_in_flight(card.id));
        assert!(app.terminal_adoption.restored_agent_attaches.is_empty());
        assert_ne!(
            app.startup_pane_check(),
            Ok(true),
            "pending inspection cannot qualify"
        );
        saved_terminal::tests::complete_inspection(&mut app, card.id, Ok(None));
        assert!(app.saved_terminal_ready(card.id));
        assert_eq!(app.card_state(card.id).unwrap().kind, card.kind);
    }
    assert_eq!(app.terminal_starts_in_flight(), 0);
    assert_eq!(app.startup_pane_check(), Ok(true));
}

#[test]
fn a_queued_agent_attach_yields_to_the_cards_own_start() {
    let mut app = context_inspector_test_app(false);
    let agent = restored_live_terminal("/usr/bin/claude");
    install_workspace(&mut app, vec![agent.clone()], None);
    app.cards.insert(agent.id, CardRuntime::Loading);
    app.lifecycle.register(
        agent.id,
        Exposure::Visible,
        Residency::Hydrating { epoch: 1 },
        Instant::now(),
    );
    app.terminal_adoption
        .restored_agent_attaches
        .push_back(agent.id);
    drop(app.attach_next_restored_agent());
    assert!(app.terminal_adoption.restored_agent_attaches.is_empty());
    assert_eq!(app.terminal_starts_in_flight(), 0);
}

/// A restored agent off screen, registered as the queue leaves it.
fn hibernated_agent_app(
    continuity: Option<TerminalContinuity>,
) -> (Cagents, CardId, TerminalSession) {
    let mut app = context_inspector_test_app(false);
    let mut agent = restored_live_terminal("/usr/bin/claude");
    let CardKind::Terminal(session) = &mut agent.kind else {
        unreachable!("terminal fixture");
    };
    if let Some(continuity) = continuity {
        session.continuity = continuity;
    }
    let session = session.clone();
    install_workspace(&mut app, vec![agent.clone()], None);
    app.cards.insert(agent.id, CardRuntime::Loading);
    app.lifecycle.register(
        agent.id,
        Exposure::Offscreen,
        Residency::Hibernated,
        Instant::now(),
    );
    (app, agent.id, session)
}

pub(super) fn unconnected_surface(directory: &Path, terminal: TerminalId) -> TerminalSurface {
    TerminalSurface::from(
        HostedTerminalHandle::connect_at(directory.join("missing.sock"), terminal, None, |_| {})
            .expect("terminal client starts before the socket accepts"),
    )
}

fn surface_visibility(app: &Cagents, card: CardId) -> crate::terminal_ipc::TerminalVisibility {
    match app.cards.get(&card) {
        Some(CardRuntime::Terminal(surface)) => surface.visibility(),
        _ => panic!("expected an attached terminal"),
    }
}

/// An agent in a worktree being deleted waits in the queue rather than
/// leaving it, so a deletion that fails still has its row attached.
#[test]
fn an_agent_waits_out_its_worktrees_deletion_for_its_row_attach() {
    let (mut app, card, session) = hibernated_agent_app(None);
    let target = app
        .project_ui
        .begin_deleting(session.launch.working_directory.clone());
    app.terminal_adoption
        .restored_agent_attaches
        .push_back(card);
    drop(app.attach_next_restored_agent());
    assert_eq!(app.terminal_starts_in_flight(), 0);
    assert_eq!(app.terminal_adoption.restored_agent_attaches, [card]);

    let _ = app.update(Message::ProjectUi(project_ui::Action::Deleted {
        capture: Box::new(app.capture_worktree_removal(&target)),
        target,
        result: Err(worktree_deletion::Failure::retry(
            "the worktree has changes",
        )),
    }));
    // The card is started, by the row attach or by the sweep hydrating it
    // outright, and no hibernated agent is left waiting on the deletion.
    assert_eq!(app.terminal_starts_in_flight(), 1);
    assert!(
        app.terminal_adoption
            .restored_agent_attaches
            .iter()
            .all(|queued| !matches!(
                app.lifecycle.state(*queued),
                Some((_, Residency::Hibernated))
            ))
    );
}

/// An attach for the row keeps the card hibernated, so it streams no
/// screen, and opening the card later reuses that connection.
#[test]
fn an_attached_agent_stays_hibernated_until_its_card_is_opened() {
    use crate::terminal_ipc::TerminalVisibility;

    let directory = tempfile::tempdir().unwrap();
    let (mut app, card, session) = hibernated_agent_app(None);
    app.terminal_adoption
        .restored_agent_attaches
        .push_back(card);
    drop(app.attach_next_restored_agent());
    assert_eq!(app.terminal_starts_in_flight(), 1);
    let _ = app.update(Message::RestoredAgentAttached {
        card,
        terminal: session.id,
        result: Ok(RestoredAgentAttachment::attached(StartedTerminal {
            handle: unconnected_surface(directory.path(), session.id),
            session: session.clone(),
            spawned: false,
            save_failure: None,
        })),
    });
    assert_eq!(app.terminal_starts_in_flight(), 0);
    assert_eq!(
        surface_visibility(&app, card),
        TerminalVisibility::Hibernated
    );
    assert_eq!(
        app.lifecycle.state(card).map(|(_, residency)| residency),
        Some(&Residency::Hibernated)
    );

    drop(app.reconcile_lifecycle(&HashSet::from([card]), &HashSet::new(), &HashSet::new()));
    assert_eq!(app.terminal_starts_in_flight(), 0);
    assert_ne!(
        surface_visibility(&app, card),
        TerminalVisibility::Hibernated
    );
    assert!(!matches!(
        app.lifecycle.state(card).map(|(_, residency)| residency),
        Some(Residency::Hibernated)
    ));
}

/// Opening the card while its row's attach is still under way starts the
/// card's own attach too; whichever lands first is kept, and the other is
/// let go without failing the card.
#[test]
fn an_agent_opened_during_its_row_attach_keeps_one_connection() {
    use crate::terminal_ipc::TerminalVisibility;

    let directory = tempfile::tempdir().unwrap();
    let (mut app, card, session) = hibernated_agent_app(None);
    app.terminal_adoption
        .restored_agent_attaches
        .push_back(card);
    drop(app.attach_next_restored_agent());
    drop(app.reconcile_lifecycle(&HashSet::from([card]), &HashSet::new(), &HashSet::new()));
    assert_eq!(app.terminal_starts_in_flight(), 2);
    let started = || StartedTerminal {
        handle: unconnected_surface(directory.path(), session.id),
        session: session.clone(),
        spawned: false,
        save_failure: None,
    };
    let _ = app.update(Message::RestoredAgentAttached {
        card,
        terminal: session.id,
        result: Ok(RestoredAgentAttachment::attached(started())),
    });
    assert_eq!(app.terminal_starts_in_flight(), 1);
    // The card is being opened, so the row's attach is not kept hibernated.
    assert_ne!(
        surface_visibility(&app, card),
        TerminalVisibility::Hibernated
    );
    let _ = app.update(Message::TerminalStarted {
        intent: TerminalStartIntent::Background,
        card,
        terminal: session.id,
        result: Ok(Box::new(started())),
    });
    assert_eq!(app.terminal_starts_in_flight(), 0);
    assert!(matches!(
        app.cards.get(&card),
        Some(CardRuntime::Terminal(_))
    ));
    assert!(app.notices.entries.is_empty(), "{:?}", app.notices.entries);
}

/// Losing the daemon connection of an agent attached only for its row
/// queues another attach, and never launches the agent again: that is the
/// user's decision, made by opening the card.
#[test]
fn a_hibernated_agent_that_loses_its_daemon_is_only_attached_again() {
    use crate::{
        model::{BootId, HostIncarnation, HostSessionId},
        terminal::ipc::{
            ClientEnvelope, PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode, ServerEnvelope,
            ServerMessage, read_frame, write_frame,
        },
    };
    use std::os::unix::net::UnixListener;

    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    };
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        write_frame(
            &mut stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request.request_id),
                proof: HostSessionProof {
                    host_session_id: HostSessionId::new("replacement"),
                    boot_id: BootId::new("boot"),
                    host_incarnation: HostIncarnation::new("replacement"),
                },
                message: ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::ProofMismatch,
                    "background service was replaced",
                    false,
                )),
            },
        )
        .unwrap();
    });
    let (mut app, card, session) = hibernated_agent_app(None);
    let (wake_tx, wake_rx) = std::sync::mpsc::channel();
    let handle = HostedTerminalHandle::connect_at(socket, session.id, Some(proof), move |wake| {
        let _ = wake_tx.send(wake);
    })
    .unwrap();
    app.cards
        .insert(card, CardRuntime::Terminal(TerminalSurface::from(handle)));
    server.join().unwrap();
    let notices = app.notices.entries.len();
    // Connecting can announce a repaint before the protocol error arrives.
    // Drive every wake as the application does, rather than assuming the
    // first notification already contains the failed attachment.
    let deadline = Instant::now() + Duration::from_secs(5);
    while matches!(app.cards.get(&card), Some(CardRuntime::Terminal(_))) {
        let wake = wake_rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("the failed attachment wakes the application");
        drop(app.update(Message::TerminalWake {
            card,
            generation: wake.generation,
        }));
    }
    // The attach-only path took it up again; a relaunch would have made
    // the card hydrate.
    assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));
    assert!(app.terminal_adoption.restored_agent_attaches.is_empty());
    assert_eq!(app.terminal_starts_in_flight(), 1);
    assert_eq!(
        app.lifecycle.state(card),
        Some((&Exposure::Offscreen, &Residency::Hibernated))
    );
    assert_eq!(
        app.card_state(card).map(|_| app.residency(card)),
        Some(&Residency::Hibernated)
    );
    assert_eq!(app.notices.entries.len(), notices);
}

#[test]
fn a_background_read_reselects_only_the_scope_its_project_holds() {
    use crate::model::{ChannelId, ProjectChannel, WorktreeId};
    use crate::sidebar::{SidebarProject, SidebarWorktree};

    let mut app = context_inspector_test_app(false);
    let [holding, other] = [ProjectId::new(), ProjectId::new()];
    for (project, root) in [(holding, "/repo"), (other, "/elsewhere")] {
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "project".into(),
            root.into(),
            vec![SidebarWorktree::from_durable(
                WorktreeId::new(),
                format!("{root}/worktrees/feature").into(),
                Some("feature".into()),
            )],
            Vec::new(),
        ));
    }
    let launch = Path::new("/repo/worktrees/feature/src");
    assert!(app.project_owns_active_scope(holding, launch));
    assert!(!app.project_owns_active_scope(other, launch));
    let channel = ChannelId::new();
    Arc::make_mut(&mut app.durable)
        .channels
        .push(ProjectChannel {
            title_source: Default::default(),
            id: channel,
            project_id: other,
            title: "channel".into(),
            ordinal: 0,
            shared: false,
            cards: Vec::new(),
            focused: None,
            checkout: None,
        });
    Arc::make_mut(&mut app.durable).active_channel = Some(channel);
    assert!(app.project_owns_active_scope(other, launch));
    assert!(!app.project_owns_active_scope(holding, launch));
}

#[test]
fn restored_successful_terminal_is_completed_without_automatic_relaunch() {
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        panic!("terminal fixture");
    };
    transition_terminal_to_relaunchable(session, terminal_exit(0, None));
    let identity = session.id;
    assert!(terminal_completed(session));
    drop(app.initialize_runtimes());
    assert!(matches!(app.cards.get(&card), Some(CardRuntime::Completed)));
    assert!(app.status.is_none());
    assert!(
        app.lifecycle
            .reconcile(&HashSet::from([card]), &HashSet::new(), Instant::now())
            .is_empty()
    );
    let session = app.ended_terminal(card).unwrap();
    assert_eq!(session.id, identity);
    // Relaunch remains an explicit action with a fresh host identity.
    assert_ne!(fresh_terminal_relaunch(session).unwrap().id, identity);
}

/// A channel and a repository with two worktrees, each holding a terminal.
pub(super) fn alt_tab_test_app() -> (Cagents, crate::model::ChannelId) {
    use crate::model::{ChannelId, ProjectChannel, WorktreeId};
    use crate::sidebar::{SidebarProject, SidebarWorktree};

    let mut app = context_inspector_test_app(false);
    let project = ProjectId::new();
    let channel = ChannelId::new();
    let cards: Vec<_> = ["/repo", "/repo/feature", "/repo"]
        .into_iter()
        .map(|path| {
            let mut card = terminal_card_state();
            let CardKind::Terminal(session) = &mut card.kind else {
                unreachable!()
            };
            session.launch.working_directory = path.into();
            card
        })
        .collect();
    let channel_card = cards[2].id;
    let durable = Arc::make_mut(&mut app.durable);
    durable.cards = cards.into();
    durable.channels.push(ProjectChannel {
        title_source: Default::default(),
        id: channel,
        project_id: project,
        title: "Migration".into(),
        ordinal: 0,
        shared: false,
        cards: vec![channel_card],
        focused: Some(channel_card),
        checkout: None,
    });
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "project".into(),
        "/repo".into(),
        vec![
            SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), Some("main".into())),
            SidebarWorktree::from_durable(
                WorktreeId::new(),
                "/repo/feature".into(),
                Some("feature".into()),
            ),
        ],
        Vec::new(),
    ));
    app.refresh_sidebar_channels();
    (app, channel)
}

/// Committing a switcher choice is navigation, saved within
/// [`NAVIGATION_SAVE_DELAY`] like a sidebar click rather than at once on
/// the UI thread, and the deferred save carries the visit order.
#[test]
fn committing_a_switcher_choice_saves_with_the_navigation_burst() {
    use super::terminal_output_tests::persists;
    use keyboard::key::{Code, Named};

    let (mut app, _) = alt_tab_test_app();
    let destinations = sidebar::workspace_cycle(&app.sidebar_model, &app.sidebar_state);
    for destination in &destinations {
        drop(app.update(Message::Sidebar(destination.clone())));
    }
    drop(app.update(Message::NavigationSaveDue(app.navigation_save_generation)));
    assert!(app.navigation_save.is_none());
    let saved = persists();
    let previous = app.active_workspace_destination();

    let alt = keyboard::Modifiers::ALT;
    drop(
        app.update(
            KeyPress::named(Named::Tab)
                .code(Code::Tab)
                .modifiers(alt)
                .message(true),
        ),
    );
    let since = app.chrome_ui.workspace_preview_since.unwrap();
    drop(app.update(Message::KeyEvent {
        event: keyboard::Event::ModifiersChanged(keyboard::Modifiers::empty()),
        captured: false,
    }));
    drop(app.update(Message::WorkspaceSwitcherReleased(since)));
    let chosen = app.active_workspace_destination();
    assert_ne!(chosen, previous, "the switcher opened its choice");
    assert_eq!(persists(), saved, "the switch waits for the burst's save");
    assert_eq!(app.navigation_save, Some(DeferredSave::Views));

    drop(app.update(Message::NavigationSaveDue(app.navigation_save_generation)));
    assert_eq!(persists(), saved + 1, "the burst is saved once");
    assert!(app.navigation_save.is_none());
    assert_eq!(
        app.durable.workspace_history.first().copied(),
        chosen,
        "the saved history leads with the workspace chosen"
    );
}

/// Workspace previews freeze visit order until Alt is released, including
/// channel identities that share their project's worktree directory.
#[test]
fn alt_tab_previews_workspace_history_and_commits_only_a_choice() {
    let (mut app, channel) = alt_tab_test_app();

    let destinations = sidebar::workspace_cycle(&app.sidebar_model, &app.sidebar_state);
    let root = workspace_destination(&destinations[1]).unwrap();
    let feature = workspace_destination(&destinations[2]).unwrap();
    let channel = WorkspaceDestination::Channel(channel);
    // Sidebar order is channel, root, feature; visit order deliberately differs.
    for index in [1, 2, 0, 1] {
        drop(app.update(Message::Sidebar(destinations[index].clone())));
    }
    use keyboard::key::{Code, Named};
    let key = |named, code, modifiers| {
        KeyPress::named(named)
            .code(code)
            .modifiers(modifiers)
            .message(true)
    };
    let next = |modifiers| key(Named::Tab, Code::Tab, modifiers);
    let released = || Message::KeyEvent {
        event: keyboard::Event::ModifiersChanged(keyboard::Modifiers::empty()),
        captured: false,
    };
    // The release is decided one message after it is seen.
    let release = |app: &mut Cagents| {
        let since = app.chrome_ui.workspace_preview_since;
        drop(app.update(released()));
        if let Some(since) = since {
            drop(app.update(Message::WorkspaceSwitcherReleased(since)));
        }
    };
    let preview = |app: &Cagents| {
        app.chrome_ui
            .workspace_preview
            .as_ref()
            .and_then(workspace_destination)
    };
    let alt = keyboard::Modifiers::ALT;
    drop(app.update(next(alt)));
    assert_eq!(app.active_workspace_destination(), Some(root));
    assert_eq!(
        app.chrome_ui
            .workspace_preview
            .as_ref()
            .and_then(workspace_destination),
        Some(channel)
    );
    drop(app.update(next(alt)));
    assert_eq!(app.active_workspace_destination(), Some(root));
    assert_eq!(
        app.chrome_ui
            .workspace_preview
            .as_ref()
            .and_then(workspace_destination),
        Some(feature)
    );
    drop(app.update(Message::KeyEvent {
        event: keyboard::Event::ModifiersChanged(alt | keyboard::Modifiers::SHIFT),
        captured: false,
    }));
    drop(app.update(next(alt | keyboard::Modifiers::SHIFT)));
    assert_eq!(app.active_workspace_destination(), Some(root));
    release(&mut app);
    assert_eq!(app.active_workspace_destination(), Some(channel));
    // Intermediate feature preview did not become more recent than root.
    drop(app.update(next(alt)));
    assert_eq!(app.active_workspace_destination(), Some(channel));
    assert_eq!(
        app.chrome_ui
            .workspace_preview
            .as_ref()
            .and_then(workspace_destination),
        Some(root)
    );
    drop(app.update(next(alt)));
    assert_eq!(preview(&app), Some(feature));
    // Losing the window is not a choice of workspace, although the seat
    // reports the modifiers released on the way out.
    app.core.set_main_window_id(Some(window::Id::RESERVED));
    let since = app.chrome_ui.workspace_preview_since.unwrap();
    drop(app.update(released()));
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
        window::Id::RESERVED,
        false,
    ))));
    drop(app.update(Message::WorkspaceSwitcherReleased(since)));
    assert_eq!(preview(&app), None);
    assert_eq!(app.active_workspace_destination(), Some(channel));
    // Nor is Escape, and neither disturbed the visit order.
    drop(app.update(next(alt)));
    assert_eq!(preview(&app), Some(root));
    drop(app.update(key(Named::Escape, Code::Escape, alt)));
    assert_eq!(preview(&app), None);
    assert_eq!(app.active_workspace_destination(), Some(channel));
    // The arrows walk the same list, and Enter opens the selection.
    drop(app.update(next(alt)));
    drop(app.update(key(Named::ArrowDown, Code::ArrowDown, alt)));
    assert_eq!(preview(&app), Some(feature));
    drop(app.update(key(Named::ArrowUp, Code::ArrowUp, alt)));
    assert_eq!(preview(&app), Some(root));
    drop(app.update(key(Named::ArrowDown, Code::ArrowDown, alt)));
    drop(app.update(key(Named::Enter, Code::Enter, alt)));
    assert_eq!(preview(&app), None);
    assert_eq!(app.active_workspace_destination(), Some(feature));
    drop(app.update(next(alt)));
    // Coming back round to the open workspace and releasing cancels.
    drop(app.update(next(alt)));
    drop(app.update(next(alt)));
    assert_eq!(preview(&app), Some(feature));
    release(&mut app);
    assert_eq!(preview(&app), None);
    assert_eq!(app.active_workspace_destination(), Some(feature));
    // A workspace opened by a click during the hold is the choice, and the
    // release that follows does not undo it.
    drop(app.update(next(alt)));
    assert_eq!(preview(&app), Some(channel));
    drop(app.update(Message::Sidebar(destinations[1].clone())));
    assert_eq!(preview(&app), None);
    assert_eq!(app.active_workspace_destination(), Some(root));
    release(&mut app);
    assert_eq!(app.active_workspace_destination(), Some(root));
    app.settings_ui.reset_confirm = true;
    drop(app.update(next(alt)));
    assert_eq!(preview(&app), None);
    assert_eq!(app.active_workspace_destination(), Some(root));
}

impl Cagents {
    /// One step right through the workspace switcher with Alt held.
    pub(super) fn cycle_right(&mut self) {
        drop(self.cycle_workspace(
            crate::workspace::FocusDirection::Right,
            keyboard::Modifiers::ALT,
        ));
    }

    /// The main window reporting its logical size, as its native event does.
    pub(super) fn resize_main_window(&mut self, width: f32, height: f32) -> Task<Message> {
        let window = self.core.main_window_id().unwrap_or(window::Id::RESERVED);
        self.core.set_main_window_id(Some(window));
        self.update(Message::WindowResized {
            window,
            size: iced::Size::new(width, height),
        })
    }
}

/// The switcher fixture still shows the first folder it starts on.
fn assert_on_first_folder(app: &Cagents) {
    assert_eq!(
        app.active_workspace.as_deref(),
        Some(Path::new("/folder-0"))
    );
}

pub(super) fn workspace_switcher_test_app(count: usize) -> Cagents {
    with_switcher_folders(context_inspector_test_app(false), count)
}

/// [`workspace_switcher_test_app`] with a focused pane, whose page the
/// switcher may cover.
#[cfg(target_os = "linux")]
pub(super) fn workspace_switcher_test_app_with_pane(count: usize) -> Cagents {
    with_switcher_folders(context_inspector_test_app(true), count)
}

fn with_switcher_folders(mut app: Cagents, count: usize) -> Cagents {
    *app.sidebar_model.projects = (0..count)
        .map(|index| {
            SidebarProject::new(
                ProjectId::new(),
                RepositoryId::new(),
                format!("Folder {index}"),
                format!("/folder-{index}").into(),
                Vec::new(),
                Vec::new(),
            )
            .with_kind(ProjectKind::Folder)
        })
        .collect();
    app.active_workspace = Some("/folder-0".into());
    app
}

/// Drawn in the window, the switcher hears of the pointer only once it
/// moves, so the first row the pointer enters is chosen.
#[test]
fn the_window_switchers_first_row_entered_is_chosen() {
    let mut app = workspace_switcher_test_app(5);
    app.cycle_right();
    let since = app.chrome_ui.workspace_preview_since.unwrap();
    drop(app.update(Message::WorkspaceSwitcherSelected { since, index: 3 }));
    assert_eq!(app.workspace_history.cycle_index(), Some(3));
}

#[test]
fn workspace_switcher_home_end_hover_and_stale_actions_use_the_frozen_hold() {
    let mut app = workspace_switcher_test_app(20);
    app.cycle_right();
    let first_hold = app.chrome_ui.workspace_preview_since.unwrap();
    assert_eq!(app.chrome_ui.workspace_switcher_rows.len(), 20);
    let key = |key| {
        KeyPress::named(key)
            .code(keyboard::key::Code::End)
            .modifiers(keyboard::Modifiers::ALT)
            .message(true)
    };
    drop(app.update(key(keyboard::key::Named::End)));
    assert_eq!(app.workspace_history.cycle_index(), Some(19));
    assert!(app.workspace_switcher_shows_row(19));
    assert!(app.workspace_switcher_row_clear_of_fades(19));
    assert!(!app.workspace_switcher_shows_row(0));
    drop(app.update(key(keyboard::key::Named::Home)));
    assert_eq!(app.workspace_history.cycle_index(), Some(0));
    assert_eq!(app.chrome_ui.workspace_switcher_scroll.current(), 0.0);
    drop(app.update(Message::WorkspaceSwitcherSelected {
        since: first_hold,
        index: 15,
    }));
    assert_eq!(app.workspace_history.cycle_index(), Some(15));
    assert!(app.chrome_ui.workspace_switcher_scroll.current() > 0.0);
    assert!(app.workspace_switcher_row_clear_of_fades(15));
    let current_scope = app.active_workspace_destination().unwrap();
    let saved_during_preview = app.persistent_workspace();
    assert_eq!(
        saved_during_preview.workspace_history.first(),
        Some(&current_scope)
    );
    assert_eq!(app.workspace_history.cycle_index(), Some(15));
    // Rows describe the same destinations throughout this hold, even if
    // an unrelated sidebar refresh updates their titles.
    app.sidebar_model.projects[15].name = "Changed during hold".into();
    app.cycle_right();
    assert_eq!(app.chrome_ui.workspace_switcher_rows[15].name, "Folder 15");
    app.cancel_workspace_preview();
    app.cycle_right();
    let current = app.chrome_ui.workspace_preview.clone();
    drop(app.update(Message::WorkspaceSwitcherActivate {
        since: first_hold,
        index: 15,
    }));
    assert_eq!(app.chrome_ui.workspace_preview, current);
    assert_on_first_folder(&app);
}

/// The wheel moves the drawn list, which tells the app where it is without
/// a message; a report comes only when other rows are needed, which a short
/// turn of the wheel doesn't need. The next step starts from there.
#[test]
fn workspace_switcher_steps_from_where_the_wheel_left_the_list() {
    use cosmic::iced::advanced::{clipboard, widget::Operation};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, mouse};
    struct ListBounds(Option<iced::Rectangle>);
    impl Operation for ListBounds {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn scrollable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            _: iced::Rectangle,
            _: iced::Vector,
            _: &mut dyn cosmic::iced::advanced::widget::operation::Scrollable,
        ) {
            if id == Some(&widget::Id::new(super::workspace_switcher::SCROLL_ID)) {
                self.0 = Some(bounds);
            }
        }
    }
    let mut app = workspace_switcher_test_app(20);
    app.cycle_right();
    let since = app.chrome_ui.workspace_preview_since.unwrap();
    let window = iced::Size::new(app.window_geometry.width, app.window_geometry.height);
    let mut renderer = headless_renderer();
    let mut ui = UserInterface::build(frame(&app), window, Cache::new(), &mut renderer);
    let mut list = ListBounds(None);
    ui.operate(&renderer, &mut list);
    let list = list.0.expect("the switcher's list is in the window");
    let mut published = Vec::new();
    // Drawn first, as the list always is before the wheel reaches it.
    ui.update(
        &[
            Event::Window(iced::window::Event::RedrawRequested(
                iced::time::Instant::now(),
            )),
            Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Pixels { x: 0.0, y: -40.0 },
            }),
        ],
        mouse::Cursor::Available(list.center()),
        &mut renderer,
        &mut clipboard::Null,
        &mut published,
    );
    drop(ui);
    for message in published {
        if let cosmic::Action::App(message) = message {
            drop(app.update(message));
        }
    }
    assert_eq!(app.chrome_ui.workspace_switcher_scroll.current(), 40.0);
    app.cycle_right();
    assert_eq!(app.workspace_history.cycle_index(), Some(2));
    assert!(app.workspace_switcher_shows_row(2));
    // Row 2 is in view where the wheel left the list, so it stays put.
    assert_eq!(app.chrome_ui.workspace_switcher_scroll.current(), 40.0);
    // A scroll reported for an earlier hold builds no other rows.
    let built = app.chrome_ui.workspace_switcher_scroll.offset();
    drop(app.update(Message::WorkspaceSwitcherScrolled {
        since: since - Duration::from_secs(1),
        offset: 400.0,
        viewport: 300.0,
    }));
    assert_eq!(app.chrome_ui.workspace_switcher_scroll.offset(), built);
    assert_eq!(app.chrome_ui.workspace_switcher_scroll.current(), 40.0);
}

#[test]
fn workspace_switcher_tab_steers_a_compositor_safe_fallback_hold() {
    let mut app = workspace_switcher_test_app(3);
    let event = |key, physical| {
        KeyPress::named(key)
            .code(physical)
            .modifiers(keyboard::Modifiers::COMMAND | keyboard::Modifiers::ALT)
            .message(true)
    };
    drop(app.update(event(
        keyboard::key::Named::PageDown,
        keyboard::key::Code::PageDown,
    )));
    assert_eq!(app.workspace_history.cycle_index(), Some(1));
    drop(app.update(event(keyboard::key::Named::Tab, keyboard::key::Code::Tab)));
    assert_eq!(app.workspace_history.cycle_index(), Some(2));
    assert_on_first_folder(&app);
}

#[test]
fn workspace_switcher_cannot_reopen_a_destination_retired_during_the_hold() {
    let mut app = workspace_switcher_test_app(2);
    app.cycle_right();
    assert_eq!(app.workspace_history.cycle_index(), Some(1));
    app.sidebar_model.projects.remove(1);
    drop(app.commit_workspace_preview());
    assert_on_first_folder(&app);
    assert!(
        app.durable.cards.is_empty(),
        "retired or current scopes must not acquire a default pane"
    );
    assert!(app.chrome_ui.workspace_preview.is_none());
    assert!(app.chrome_ui.workspace_switcher_rows.is_empty());
}

#[test]
fn workspace_switcher_does_not_commit_an_old_path_for_a_retargeted_identity() {
    let mut app = workspace_switcher_test_app(2);
    app.cycle_right();
    app.sidebar_model.projects[1].repository = "/new-folder-1".into();
    drop(app.commit_workspace_preview());
    assert_on_first_folder(&app);
    assert!(app.durable.cards.is_empty());
}

/// The switcher is drawn from the first press. Stepping moves only its
/// selection; the preview follows it once it rests, and a quick run of steps
/// arms a single timer.
#[test]
fn workspace_switcher_steps_leave_the_workspace_and_rest_before_previewing() {
    let mut app = workspace_switcher_test_app(4);
    app.cycle_right();
    let since = app.chrome_ui.workspace_preview_since.unwrap();
    assert!(app.workspace_switcher().is_some());
    // Its pane waits for the selection to rest, so a tap that goes straight
    // back to the last workspace brings nothing up.
    assert_eq!(app.chrome_ui.workspace_switcher_rested, None);
    let moved = app.chrome_ui.workspace_switcher_moved.unwrap();
    app.cycle_right();
    app.cycle_right();
    // The later steps reuse the timer the first armed.
    assert!(app.chrome_ui.workspace_switcher_moved.unwrap() >= moved);
    assert_eq!(app.chrome_ui.workspace_switcher_rested, None);
    assert_on_first_folder(&app);
    // A timer that fires before the dwell has passed waits out the rest.
    drop(app.update(Message::WorkspaceSwitcherRested(Some(since))));
    assert_eq!(app.chrome_ui.workspace_switcher_rested, None);
    app.chrome_ui.workspace_switcher_moved = Some(Instant::now() - Duration::from_secs(1));
    drop(app.update(Message::WorkspaceSwitcherRested(Some(since))));
    assert_eq!(
        app.chrome_ui.workspace_switcher_rested,
        app.workspace_switcher_selection()
    );
    // Clicking the scrim cancels, and nothing is left brought up.
    drop(app.update(Message::WorkspaceSwitcherDismissed(since)));
    assert!(app.chrome_ui.workspace_preview.is_none());
    assert_eq!(app.chrome_ui.workspace_switcher_rested, None);
    assert_eq!(app.chrome_ui.workspace_switcher_preview, None);
    assert_on_first_folder(&app);
}

#[test]
fn persisted_workspace_history_keeps_the_current_scope_and_bounds_old_visits() {
    let mut app = workspace_switcher_test_app(1);
    let active = app.active_workspace_destination().unwrap();
    app.workspace_history = crate::tab_history::TabHistory::from_recent(
        (0..300).map(|_| WorkspaceDestination::Folder(ProjectId::new())),
    );
    let saved = app.persistent_workspace();
    assert_eq!(saved.workspace_history.len(), WORKSPACE_HISTORY_LIMIT);
    assert_eq!(
        app.workspace_history.recent().len(),
        WORKSPACE_HISTORY_LIMIT
    );
    assert_eq!(saved.workspace_history[0], active);
    let restarted =
        crate::tab_history::TabHistory::from_recent(saved.workspace_history.iter().copied());
    assert_eq!(restarted.recent(), saved.workspace_history);
}

/// The switcher's keys move its selection while widget focus stays in the
/// workspace beneath, so its list holds a screen reader's focus as a modal
/// and names the selected workspace, each row an option that says whether
/// it is selected and where it is among them all.
#[test]
fn workspace_switcher_names_the_selected_workspace_to_assistive_technologies() {
    use iced_accessibility::accesskit::{Action, NodeId, Role};
    let mut app = workspace_switcher_test_app(3);
    app.cycle_right();
    let read = |app: &mut Cagents| {
        accessible_nodes(
            &mut app.workspace_switcher().unwrap(),
            &crate::ui_controls::accessibility_probe::headless_renderer(),
            iced::Size::new(600.0, 600.0),
        )
    };
    let check = |app: &mut Cagents| {
        let accessible = read(app);
        let selected = app.workspace_switcher_selection().unwrap();
        let lists = accessible
            .iter()
            .filter(|node| node.node().role() == Role::ListBox)
            .collect::<Vec<_>>();
        assert_eq!(lists.len(), 1);
        let list = lists[0].node();
        assert!(list.is_modal());
        assert_eq!(list.label(), Some("Workspaces"));
        let options = accessible
            .iter()
            .filter(|node| node.node().role() == Role::ListBoxOption)
            .collect::<Vec<_>>();
        assert_eq!(options.len(), 3);
        assert!(options.iter().all(|node| {
            node.node().supports_action(Action::Click) && node.node().size_of_set() == Some(3)
        }));
        let chosen = options
            .iter()
            .filter(|node| node.node().is_selected() == Some(true))
            .collect::<Vec<_>>();
        assert_eq!(chosen.len(), 1);
        let index = app
            .chrome_ui
            .workspace_switcher_rows
            .iter()
            .position(|row| row.destination == selected)
            .unwrap();
        assert_eq!(chosen[0].node().position_in_set(), Some(index));
        let active = NodeId::from(chosen[0].id().clone());
        assert_eq!(list.active_descendant(), Some(active));
        assert!(list.children().contains(&active));
        active
    };
    let first = check(&mut app);
    // The same row is the same node when the list is drawn again, and the
    // next step names another.
    assert_eq!(check(&mut app), first);
    app.cycle_right();
    assert_ne!(check(&mut app), first);
}

/// A killed session used to take its pane with it: `fail_runtime` replaced
/// the terminal runtime with a failure surface, so the scrollback that said
/// why the process died was discarded along with it.
#[test]
fn an_unclean_exit_keeps_the_terminal_surface_it_explains() {
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    app.lifecycle
        .register(card, Exposure::Visible, Residency::Hot, Instant::now());
    // A sentinel stands in for the live surface: the retirement must leave
    // whatever runtime the card holds exactly where it is.
    app.cards.insert(card, CardRuntime::Loading);

    app.retire_ended_terminal(card, 0, Some("SIGKILL"), false);

    assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));
    assert!(app.lifecycle.state(card).is_none());
    assert_eq!(
        app.card_state(card).map(|_| app.residency(card)),
        Some(&Residency::Hibernated)
    );
    assert!(app.status.is_some());
    let session = app.ended_terminal(card).expect("the terminal has ended");
    // A signalled exit is not a clean zero status, and it says so.
    assert!(!terminal_completed(session));
    assert_eq!(
        terminal_end_ui::terminal_end_report(session).status,
        "SIGKILL"
    );
    let recorded = session.continuity.clone();

    // A surface attached to the ended terminal later replays the same
    // end. The first report stands: neither its moment nor its outcome
    // moves, and it is not announced a second time.
    app.status = None;
    app.retire_ended_terminal(card, 3, None, false);
    let session = app.ended_terminal(card).expect("the terminal has ended");
    assert_eq!(session.continuity, recorded);
    assert!(app.status.is_none());

    // A relaunch carries the exit forward as metadata. While the card is
    // hydrating that is a starting terminal, not an ended one, and it must
    // not be read back as read-only scrollback with a Restart button.
    app.set_residency(card, Residency::Hydrating { epoch: 1 });
    assert!(app.ended_terminal(card).is_none());
    assert!(app.completed_terminal(card).is_none());
}

#[test]
fn only_success_without_a_signal_is_normal_completion() {
    let mut state = terminal_card_state();
    let CardKind::Terminal(session) = &mut state.kind else {
        panic!("terminal fixture");
    };
    for (code, signal, completed) in [
        (Some(0), None, true),
        (Some(1), None, false),
        (None, Some("Terminated"), false),
        (None, None, false),
    ] {
        transition_terminal_to_relaunchable(
            session,
            TerminalExit {
                code,
                signal: signal.map(str::to_owned),
                occurred_at_unix_ms: 0,
            },
        );
        assert_eq!(terminal_completed(session), completed);
        assert_eq!(
            terminal_end_ui::terminal_end_report(session).outcome
                == terminal_end_ui::TerminalOutcome::Clean,
            completed
        );
    }
}

#[test]
fn completed_managed_codex_reopens_its_native_owner_without_a_new_terminal_id() {
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        panic!("terminal fixture");
    };
    let identity = session.id;
    session.launch.program = "codex".into();
    let endpoint = std::path::PathBuf::from("/daemon-temporary-root")
        .join(format!("cagents-codex-{identity}"))
        .join("control.sock");
    session.launch.arguments = vec!["--remote".into(), format!("unix://{}", endpoint.display())];
    session.owned_codex_listener = Some(crate::chat::OwnedCodexListener {
        socket: endpoint,
        allocator: HostSessionProof {
            host_session_id: "allocator".into(),
            boot_id: "boot".into(),
            host_incarnation: "previous-host".into(),
        },
    });
    transition_terminal_to_relaunchable(session, terminal_exit(0, None));
    // The fixture starts a card mid-hydration; this one has finished.
    app.set_residency(card, Residency::Hibernated);
    app.cards.insert(card, CardRuntime::Completed);
    assert!(app.completed_terminal_has_native_owner(card));
    // Dropping the task never connects to or launches a real agent.
    drop(app.retry_card(card));
    assert!(app.chat_start_pending(card));
    assert!(matches!(app.cards.get(&card), Some(CardRuntime::Completed)));
    let CardKind::Terminal(session) = &app.card_state(card).unwrap().kind else {
        panic!("native attach has not completed yet");
    };
    assert_eq!(session.id, identity);
    assert_eq!(app.terminal_starts_in_flight(), 0);
}

#[test]
fn sidebar_refresh_targets_every_existing_project_without_opening_cards() {
    let first = ProjectId::new();
    let second = ProjectId::new();
    let projects = vec![
        SidebarProject::new(
            first,
            RepositoryId::new(),
            "first".into(),
            PathBuf::from("/repositories/first"),
            Vec::new(),
            Vec::new(),
        ),
        SidebarProject::new(
            second,
            RepositoryId::new(),
            "second".into(),
            PathBuf::from("/repositories/second"),
            Vec::new(),
            Vec::new(),
        ),
    ];

    assert_eq!(
        repository_refresh_targets(&projects),
        vec![
            (PathBuf::from("/repositories/first"), first),
            (PathBuf::from("/repositories/second"), second),
        ]
    );
}

/// A row for each project, as session restoration builds them before any
/// repository has been read.
fn restored_sidebar_project(id: ProjectId, name: &str, repository: &Path) -> SidebarProject {
    SidebarProject::new(
        id,
        RepositoryId::new(),
        name.to_owned(),
        repository.to_path_buf(),
        Vec::new(),
        Vec::new(),
    )
}

fn repository_load_result(
    project_id: ProjectId,
    result: Result<LoadedRepository, String>,
) -> Message {
    Message::RepositoryLoaded {
        open_cards: false,
        project_id,
        generation: 1,
        result: result.map(Box::new),
    }
}

/// A handler moved out of `update` keeps its early exits: a stale result
/// returns before the projection, as the inline arm did, while a current one
/// still reaches it.
#[test]
fn an_extracted_handler_returning_early_skips_the_projection() {
    let mut app = context_inspector_test_app(true);
    let project = ProjectId::new();
    app.repository_load.generations.insert(project, 2);
    let loaded = |generation| Message::RepositoryLoaded {
        open_cards: false,
        project_id: project,
        generation,
        result: Err("unreadable".into()),
    };
    drop(app.update(loaded(1)));
    assert!(
        !projection_oracle::projected(),
        "a superseded load returns before projecting"
    );
    assert_eq!(app.repository_load.generations.get(&project), Some(&2));
    drop(app.update(loaded(2)));
    assert!(
        projection_oracle::projected(),
        "the current load's failure is projected"
    );
}

#[test]
fn project_search_shortcut_does_not_redirect_to_focused_settings_find() {
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    app.cards.insert(card, CardRuntime::Settings);
    app.card_state_mut(card).unwrap().kind = CardKind::Settings;
    app.sidebar_model.projects.push(restored_sidebar_project(
        ProjectId::new(),
        "Fixture",
        Path::new("/fixture"),
    ));
    assert!(!app.sidebar_state.controls_expanded());
    drop(app.run_workspace_command(
        workspace_widget::GlobalShortcut::FindInPane,
        keyboard::Modifiers::empty(),
    ));
    assert!(!app.sidebar_state.controls_expanded());
    drop(app.run_workspace_command(
        workspace_widget::GlobalShortcut::FocusProjectSearch,
        keyboard::Modifiers::empty(),
    ));
    assert!(app.sidebar_state.controls_expanded());
    assert_eq!(app.workspace.focused(), Some(card));
}

/// Ctrl+F in a pane with nothing to find in searches projects, and the
/// palette, which offers Find only where it finds, still leaves it out.
#[test]
fn find_in_a_pane_without_find_searches_projects() {
    let mut app = context_inspector_test_app(true);
    app.sidebar_model.projects.push(restored_sidebar_project(
        ProjectId::new(),
        "Fixture",
        Path::new("/fixture"),
    ));
    let card = app.workspace.focused().unwrap();
    app.cards.remove(&card);
    assert!(!app.sidebar_state.controls_expanded());
    drop(app.run_workspace_command(
        workspace_widget::GlobalShortcut::FindInPane,
        keyboard::Modifiers::empty(),
    ));
    assert!(app.sidebar_state.controls_expanded());
    assert_eq!(app.workspace.focused(), Some(card));
}

/// Whether a focused terminal keeps the keys shells use follows the setting,
/// except while the terminal's own find field has the keyboard.
#[test]
fn a_focused_terminal_keeps_shell_keys_as_the_setting_says() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    app.cards.insert(
        card,
        CardRuntime::Terminal(unconnected_surface(directory.path(), TerminalId::new())),
    );
    let terminal = |keeps_shell_keys| workspace_widget::FocusedPane::Terminal { keeps_shell_keys };
    assert_eq!(app.focused_pane(), terminal(true));

    // The press closes the pane from the setting's other side only.
    #[cfg(target_os = "linux")]
    {
        let close = KeyPress::character("w")
            .code(keyboard::key::Code::KeyW)
            .modifiers(keyboard::Modifiers::CTRL)
            .event();
        assert_eq!(app.offered_global_shortcut(&close), None);
        app.settings.terminal_keeps_shell_keys = false;
        assert_eq!(
            app.offered_global_shortcut(&close),
            Some(workspace_widget::GlobalShortcut::CloseFocusedCard)
        );
        app.settings.terminal_keeps_shell_keys = true;
    }

    drop(app.update(Message::TerminalFind(terminal_ui::Action::Open(card))));
    drop(app.update(Message::TerminalFind(terminal_ui::Action::Focus(
        card, true,
    ))));
    assert_eq!(app.focused_pane(), terminal(false), "its find field");
    // The chord that opened the field finds there again.
    #[cfg(target_os = "linux")]
    for (character, code, modifiers, runs) in [
        (
            "f",
            keyboard::key::Code::KeyF,
            keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT,
            workspace_widget::GlobalShortcut::FindInPane,
        ),
        (
            "w",
            keyboard::key::Code::KeyW,
            keyboard::Modifiers::CTRL,
            workspace_widget::GlobalShortcut::CloseFocusedCard,
        ),
    ] {
        let press = KeyPress::character(character)
            .code(code)
            .modifiers(modifiers)
            .event();
        assert_eq!(app.offered_global_shortcut(&press), Some(runs));
    }
}

/// A shell that ends takes its chords with it only a moment later or once
/// something is pressed: Ctrl+W typed for it closes no pane, and Ctrl+P opens
/// no saved commands for the Enter that follows to run.
#[test]
fn a_terminal_that_has_just_ended_keeps_the_keys_its_shell_had() {
    use keyboard::{Modifiers, key::Named};

    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    app.set_residency(card, Residency::Hot);
    app.cards.insert(
        card,
        CardRuntime::Terminal(unconnected_surface(directory.path(), TerminalId::new())),
    );
    let press = |app: &mut Cagents, key: KeyPress| drop(app.update(key.message(false)));
    let control = |character| KeyPress::character(character).modifiers(Modifiers::CTRL);
    press(&mut app, KeyPress::named(Named::Shift));
    assert!(!app.shell_just_ended());

    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!("a terminal");
    };
    session.continuity = TerminalContinuity::Exited {
        last_exit: TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        },
    };
    press(&mut app, KeyPress::named(Named::Shift));
    assert!(app.shell_just_ended());
    let until = app.ended_shell_until();
    for character in ["w", "p"] {
        press(&mut app, control(character));
        assert!(!app.pane_close_owned(card), "Ctrl+{character}");
        assert!(!app.palette.is_open(), "Ctrl+{character}");
    }
    assert_eq!(
        app.ended_shell_until(),
        until,
        "pressing again doesn't put off the close"
    );

    drop(app.update(Message::Landing(keyboard_focus::LandingEvent::Pressed)));
    assert!(!app.shell_just_ended());
    press(&mut app, control("p"));
    assert!(app.palette.is_open(), "it is the window's again");
}

#[test]
fn find_in_pane_opens_the_focused_work_boards_card_filter() {
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    app.cards.insert(card, CardRuntime::Work);
    app.card_state_mut(card).unwrap().kind = CardKind::Work;
    let find = |app: &mut Cagents| {
        drop(app.run_workspace_command(
            workspace_widget::GlobalShortcut::FindInPane,
            keyboard::Modifiers::empty(),
        ));
    };
    // Until the board arrives there is nothing to filter, as the disabled
    // button says, so Find opens nothing.
    find(&mut app);
    assert!(!app.work_ui.filter_shown());
    let generation = app.work_ui.watch_generation();
    drop(app.update(Message::WorkUi(crate::work_ui::Action::Watched(
        generation,
        crate::work_ui::Watch::Board {
            version: crate::work_ui::BoardVersion {
                daemon: Arc::new(HostSessionProof {
                    host_session_id: crate::model::HostSessionId::new("host"),
                    boot_id: crate::model::BootId::new("boot"),
                    host_incarnation: crate::model::HostIncarnation::new("incarnation"),
                }),
                revision: 1,
            },
            board: Arc::new(crate::work::Board {
                generated_at_unix_ms: 1_000,
                stale_after_days: 7,
                projects: Vec::new(),
                items: Vec::new(),
                linear_unavailable: None,
            }),
            first: true,
        },
    ))));
    find(&mut app);
    assert!(app.work_ui.filter_shown());
    // Escape in the field clears it and folds it back into its button.
    drop(app.update(Message::WorkUi(crate::work_ui::Action::Filter(
        crate::ui_controls::search_toggle::Event::Close,
    ))));
    assert!(!app.work_ui.filter_shown());
    assert_eq!(app.workspace.focused(), Some(card));

    // On the checkouts, Find opens their own filter, and leaving for the
    // board folds it while it is empty.
    drop(app.update(Message::WorkUi(crate::work_ui::Action::Layout(
        crate::work_ui::Layout::Worktrees,
    ))));
    find(&mut app);
    assert!(app.worktrees_ui.filter_shown());
    assert!(!app.work_ui.filter_shown());
    drop(
        app.update(Message::WorktreesUi(crate::worktrees_ui::Action::Layout(
            crate::work_ui::Layout::Board,
        ))),
    );
    assert!(!app.work_ui.shows_worktrees());
    assert!(!app.worktrees_ui.filter_shown());

    // Opening the pane again on its checkouts folds an empty filter left
    // open, but one holding text stays in sight.
    drop(app.open_worktrees());
    find(&mut app);
    assert!(app.worktrees_ui.filter_shown());
    drop(app.open_worktrees());
    assert!(app.work_ui.shows_worktrees());
    assert!(!app.worktrees_ui.filter_shown());
    find(&mut app);
    drop(
        app.update(Message::WorktreesUi(crate::worktrees_ui::Action::Filter(
            crate::ui_controls::search_toggle::Event::Input("fix".into()),
        ))),
    );
    drop(app.open_worktrees());
    assert!(app.worktrees_ui.filter_shown());
}

#[test]
fn one_unreadable_project_keeps_every_other_project_listed() {
    let mut app = context_inspector_test_app(false);
    let broken = ProjectId::new();
    let healthy = ProjectId::new();
    let healthy_path = PathBuf::from("/repositories/healthy");
    *app.sidebar_model.projects = vec![
        restored_sidebar_project(broken, "broken", Path::new("/repositories/broken")),
        restored_sidebar_project(healthy, "healthy", &healthy_path),
    ];
    app.sidebar_model.data_state = SidebarDataState::Loading;
    app.repository_load.generations.insert(broken, 1);
    app.repository_load.generations.insert(healthy, 1);
    let loaded = LoadedRepository {
        name_from_checkout: true,
        project: ProjectState {
            kind: Default::default(),
            id: healthy,
            generation: 0,
            name: "healthy".into(),
            repository: healthy_path.clone(),
            existence: Existence::Open,
        },
        repository: Some(RepositoryInfo {
            id: RepositoryId::new(),
            selected_path: healthy_path.clone(),
            common_dir: healthy_path.join(".git"),
            git_dir: healthy_path.join(".git"),
            worktree_root: Some(healthy_path.clone()),
            is_bare: false,
        }),
        primary: None,
        worktrees: Vec::new(),
        canonical_paths: HashMap::new(),
        github: GitHubAvailability::NotAssociated,
        review_binding: None,
        head_repositories: HashMap::new(),
    };

    // The failure lands last on purpose. A failure followed by a success
    // would be rescued by the success setting the pane Ready, so only this
    // order can catch a failure that blanks the pane.
    drop(app.update(repository_load_result(healthy, Ok(loaded))));
    drop(app.update(repository_load_result(
        broken,
        Err("fatal: not a git repository".into()),
    )));

    assert_eq!(app.sidebar_model.data_state, SidebarDataState::Ready);
    assert_eq!(
        app.sidebar_model
            .projects
            .iter()
            .map(|project| (project.id, project.unreachable.clone()))
            .collect::<Vec<_>>(),
        vec![
            (broken, Some("fatal: not a git repository".to_owned())),
            (healthy, None),
        ]
    );
}

#[test]
fn failed_sidebar_refresh_finishes_loading_with_an_error() {
    let mut app = context_inspector_test_app(false);
    let picked = ProjectId::new();
    app.sidebar_model.data_state = SidebarDataState::Loading;
    app.repository_load.generations.insert(picked, 1);

    drop(app.update(repository_load_result(picked, Err("refresh failed".into()))));

    assert!(app.sidebar_model.projects.is_empty());
    assert_eq!(
        app.sidebar_model.data_state,
        SidebarDataState::Error("refresh failed".into())
    );
}

#[test]
fn layout_scroll_feedback_requests_camera_sync_without_cancelling_reveal() {
    let mut workspace = Workspace::default();
    for index in 0..4 {
        workspace
            .add_card(
                WorkspaceCard::new(CardId::new(), "Pane", CardWidth::Fixed(480.0)).unwrap(),
                index,
                index == 3,
            )
            .unwrap();
    }
    workspace.resize_viewport(600.0);
    workspace.tick(Duration::from_secs(1));
    let target = workspace.camera().target();
    let (_, synchronize) = update_workspace_viewport(
        &mut workspace,
        WorkspaceViewportEvent::Scrolled(crate::workspace_widget::ViewportSample {
            offset: 0.0,
            width: 600.0,
            user_input: false,
        }),
    );
    assert!(synchronize);
    assert_eq!(workspace.camera().target(), target);

    let (_, synchronize) = update_workspace_viewport(
        &mut workspace,
        WorkspaceViewportEvent::Scrolled(crate::workspace_widget::ViewportSample {
            offset: 0.0,
            width: 600.0,
            user_input: true,
        }),
    );
    assert!(!synchronize);
    assert_eq!(workspace.camera().target(), 0.0);
}

#[test]
fn viewport_resize_preserves_focused_card_reveal_and_requests_synchronization() {
    let config = WorkspaceConfig::default();
    let mut workspace = Workspace::new(config).unwrap();
    let cards = [CardId::new(), CardId::new(), CardId::new()];
    for (index, id) in cards.into_iter().enumerate() {
        workspace
            .add_card(
                WorkspaceCard::new(id, format!("card {index}"), CardWidth::Fixed(480.0)).unwrap(),
                index,
                false,
            )
            .unwrap();
    }
    workspace.focus(cards[2]).unwrap();

    let (_, synchronize_scroll) =
        update_workspace_viewport(&mut workspace, WorkspaceViewportEvent::Resized(600.0));
    let expected_target = workspace
        .geometry()
        .focus_offset(cards[2], 600.0, workspace.camera().offset())
        .unwrap();

    assert!(synchronize_scroll);
    assert_eq!(workspace.focused(), Some(cards[2]));
    assert_eq!(workspace.camera().target(), expected_target);
    assert!(workspace.camera().is_animating());
}

pub(super) fn terminal_card_state() -> CardState {
    let launch = launch_recipe("/tmp");
    CardState {
        id: CardId::new(),
        generation: 0,
        title: "Terminal".into(),
        width_fraction: 0.7,
        existence: Existence::Open,
        kind: CardKind::Terminal(TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: TerminalId::new(),
            launch: launch.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: launch,
                last_exit: None,
            },
        }),
    }
}

/// An older version could save a title with nothing to read in it.
#[test]
fn a_pane_with_an_unreadable_saved_title_can_be_duplicated() {
    let mut app = context_inspector_test_app(true);
    let source = app.durable.cards[0].id;
    app.card_state_mut(source).unwrap().title = "\u{7}".into();
    let _unpolled = app.clone_focused_pane();
    let cloned = app.workspace.focused().unwrap();
    assert_ne!(cloned, source);
    assert_eq!(app.workspace.cards()[1].accessible_name, "Pane");
}

#[test]
fn pane_clone_is_adjacent_and_never_shares_terminal_continuity() {
    let mut app = context_inspector_test_app(true);
    // The source is itself a relaunch, but its clone succeeds nothing.
    let source = app.durable.cards[0].id;
    if let CardKind::Terminal(session) = &mut app.card_state_mut(source).unwrap().kind {
        session.recovery_origin = Some(TerminalId::new());
        session.predecessor = Some(TerminalId::new());
    }
    let source = app.durable.cards[0].clone();
    let _unpolled = app.clone_focused_pane();
    let cloned = app.workspace.focused().unwrap();
    assert_ne!(cloned, source.id);
    assert_eq!(app.workspace.cards()[1].id, cloned);
    let original_state = app.card_state(source.id).unwrap();
    assert_eq!(original_state.id, source.id);
    assert_eq!(original_state.kind, source.kind);
    assert_eq!(original_state.width_fraction, source.width_fraction);
    assert_eq!(original_state.existence, source.existence);
    let copy = app.card_state(cloned).unwrap();
    assert_eq!(copy.width_fraction, source.width_fraction);
    let (CardKind::Terminal(original), CardKind::Terminal(copy)) = (&source.kind, &copy.kind)
    else {
        panic!("both panes must remain terminals");
    };
    assert_ne!(copy.id, original.id);
    assert_eq!(copy.launch, original.launch);
    assert!(copy.continuity.live_proof().is_none());
    assert!(copy.resume_hint.is_none());
    assert_eq!((copy.recovery_origin, copy.predecessor), (None, None));
}

mod repository_clone_navigation {
    use super::repository_runtime as runtime;
    use super::*;
    use crate::model::{ChannelId, ProjectChannel};

    struct Fixture {
        _directory: tempfile::TempDir,
        root: PathBuf,
        text: String,
    }

    impl Fixture {
        async fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().canonicalize().unwrap();
            let text = (0..100)
                .map(|line| format!("source line {line:03}\n"))
                .collect::<String>();
            std::fs::write(root.join("current.txt"), &text).unwrap();
            std::fs::write(root.join("other.txt"), "a different file\n").unwrap();
            for arguments in [
                vec!["init", "-q", "--template="],
                vec!["add", "current.txt", "other.txt"],
                vec![
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "commit",
                    "-qm",
                    "fixture",
                ],
            ] {
                let mut git = tokio::process::Command::new("/usr/bin/git");
                git.env_clear()
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .current_dir(&root)
                    .args([
                        "-c",
                        "core.hooksPath=/dev/null",
                        "-c",
                        "commit.gpgsign=false",
                    ])
                    .args(arguments)
                    .kill_on_drop(true);
                // Allow slow subprocess startup on a busy test host while
                // still bounding a stuck Git command.
                let output = tokio::time::timeout(Duration::from_secs(60), git.output())
                    .await
                    .expect("private Git fixture command did not finish within 60 seconds")
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            Self {
                _directory: directory,
                root,
                text,
            }
        }

        async fn app(&self, selected: bool, fixed_file: bool) -> (Cagents, CardId) {
            let mut app = context_inspector_test_app(true);
            app.settings.editor_auto_save = false;
            let card = app.workspace.focused().unwrap();
            let view = RepositoryView {
                project: ProjectId::new(),
                repository: self.root.join(".git"),
                worktree: self.root.clone(),
                selected_file: fixed_file.then(|| "current.txt".into()),
                reveal: None,
            };
            app.set_residency(card, Residency::Hot);
            let state = app.card_state_mut(card).unwrap();
            state.kind = CardKind::Repository(view.clone());
            let mut runtime = RepositoryRuntime::new(view.clone());
            runtime.set_auto_save(false);
            if selected {
                runtime.restore_navigation(&crate::model::RepositoryNavigation {
                    project: view.project,
                    worktree: view.worktree,
                    selected_file: Some("current.txt".into()),
                    editor: Some(crate::model::EditorNavigation {
                        caret: crate::model::EditorPosition {
                            line: 80,
                            column: 7,
                        },
                        selection: Some(crate::model::EditorPosition {
                            line: 79,
                            column: 2,
                        }),
                        scroll_line: 70,
                        scroll_vertical: 2.5,
                        scroll_horizontal: 7.0,
                    }),
                });
            }
            let load = repository_task(runtime.initial_load(card));
            app.cards
                .insert(card, CardRuntime::Repository(Box::new(runtime)));
            settle(&mut app, load).await;
            assert_eq!(
                self::runtime(&app, card).selected_path().is_some(),
                selected
            );
            (app, card)
        }
    }

    async fn settle(app: &mut Cagents, task: Task<Message>) {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut pending = VecDeque::from([task]);
            let mut tasks = 0;
            while let Some(task) = pending.pop_front() {
                tasks += 1;
                assert!(tasks < 64, "repository loads must settle");
                let Some(mut stream) = iced::runtime::task::into_stream(task) else {
                    continue;
                };
                while let Some(action) = stream.next().await {
                    if let iced::runtime::Action::Output(cosmic::Action::App(
                        message @ (Message::Repository(_)
                        | Message::FileSearch(..)
                        | Message::BranchUi(_)
                        | Message::CommitUi(_)),
                    )) = action
                    {
                        pending.push_back(app.update(message));
                    }
                }
            }
        })
        .await
        .expect("actual clone file worker and application callbacks finish");
    }

    /// Runs `task` on `card`'s runtime alone, without what the application
    /// does after each of its updates.
    async fn settle_runtime(app: &mut Cagents, card: CardId, task: iced::Task<RepositoryAction>) {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut pending = VecDeque::from([task]);
            while let Some(task) = pending.pop_front() {
                let Some(mut stream) = iced::runtime::task::into_stream(task) else {
                    continue;
                };
                while let Some(action) = stream.next().await {
                    if let iced::runtime::Action::Output(action) = action {
                        pending.push_back(repository_runtime_mut(app, card).update(action));
                    }
                }
            }
        })
        .await
        .expect("the pane's reads finish");
    }

    /// Binds the sidebar to the fixture worktree, as selecting it does.
    fn bind_sidebar(app: &mut Cagents, fixture: &Fixture, card: CardId) -> ActiveWorktreeKey {
        let project = runtime(app, card).descriptor.project;
        app.sidebar_model = SidebarModel::ready(
            sidebar::SidebarMode::Expanded,
            vec![SidebarProject::new(
                project,
                RepositoryId::new(),
                "clone navigation fixture".into(),
                fixture.root.join(".git"),
                vec![SidebarWorktree::from_durable(
                    WorktreeId::new(),
                    fixture.root.clone(),
                    None,
                )],
                Vec::new(),
            )],
        );
        assert!(app.sidebar_state.sync_active_worktree(
            &app.sidebar_model,
            &sidebar::SidebarFocus::Repository {
                worktree: fixture.root.clone(),
            },
        ));
        app.sidebar_state.active_worktree().unwrap().clone()
    }

    /// Works in a terminal of another worktree, beside the panes already open
    /// and in view with them, which takes the panel there. They keep their
    /// inspectors closed.
    fn work_elsewhere(app: &mut Cagents) {
        let elsewhere = PathBuf::from("/fixture/elsewhere");
        app.sidebar_model.projects[0]
            .worktrees
            .push(SidebarWorktree::from_durable(
                WorktreeId::new(),
                elsewhere.clone(),
                None,
            ));
        let mut terminal = terminal_card_state();
        if let CardKind::Terminal(session) = &mut terminal.kind {
            session.launch.working_directory = elsewhere.clone();
        }
        let id = terminal.id;
        let mut cards: Vec<CardState> = app.durable.cards.iter().cloned().collect();
        cards.push(terminal);
        let share = 1.0 / cards.len() as f32;
        for card in &mut cards {
            card.width_fraction = share;
        }
        install_workspace(app, cards, Some(id));
        app.cards.insert(id, CardRuntime::Loading);
        app.index_cards();
        app.workspace.resize_viewport(2400.0);
        drop(app.rebind_source_control());
        assert_eq!(
            app.sidebar_state
                .active_worktree()
                .map(|key| &key.canonical_path),
            Some(&elsewhere)
        );
    }

    fn edit(app: &mut Cagents, card: CardId) {
        drop(app.update(Message::FocusCard(card)));
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card,
                action: repository_widget::EditorAction::Edit(
                    repository_widget::EditorEdit::Insert('!'),
                ),
            })),
        );
        assert!(runtime(app, card).blocks_navigation());
    }

    /// A pane follows a tracked change to its checkout once the burst is
    /// over, with no panel open and no tick, and another checkout's never.
    #[tokio::test]
    async fn a_watched_change_refreshes_the_panes_on_its_checkout() {
        let fixture = Fixture::new().await;
        let (mut app, card) = fixture.app(false, false).await;
        app.workspace.resize_viewport(2400.0);
        let key = bind_sidebar(&mut app, &fixture, card);
        std::fs::write(fixture.root.join("other.txt"), "changed on disk\n").unwrap();
        let change = |worktree| crate::git_watch::Change {
            worktrees: std::collections::BTreeSet::from([worktree]),
            ..Default::default()
        };
        let lists_change = |app: &Cagents| {
            runtime(app, card)
                .listed_files()
                .iter()
                .any(|file| file.path == Path::new("other.txt") && file.unstaged)
        };

        app.apply_git_changes([(key.project_id, change(WorktreeId::new()))]);
        assert_eq!(app.refresh_ui.source_reload.due(), None);
        app.apply_git_changes([(key.project_id, change(key.worktree_id))]);
        let due = app.refresh_ui.source_reload.due().expect("a read is owed");
        assert!(!lists_change(&app));

        let task = app.update(Message::RefreshUi(refresh_ui::Action::SourceReload(due)));
        settle(&mut app, task).await;
        assert!(lists_change(&app));
    }

    /// What changed while a diff was scrolled out of view is read as it comes
    /// back, though moving the workspace projects nothing.
    #[tokio::test]
    async fn a_diff_scrolled_into_view_reads_what_changed_meanwhile() {
        let fixture = Fixture::new().await;
        let (mut app, card) = fixture.app(false, false).await;
        app.workspace.resize_viewport(2400.0);
        let key = bind_sidebar(&mut app, &fixture, card);
        std::fs::write(fixture.root.join("other.txt"), "changed\n").unwrap();
        read_again(&mut app, &fixture, &key, card).await;
        let task = open_change(&mut app, &key, "other.txt", ChangeArea::Unstaged);
        settle(&mut app, task).await;
        let card = app.workspace.focused().unwrap();
        assert!(app.source_control_on_screen());
        app.cancel_source_read();
        app.refresh_ui.source_reload = Default::default();

        for _ in 0..3 {
            drop(app.new_native_chat(crate::agent::Provider::Codex, Some(fixture.root.clone())));
        }
        app.workspace.resize_viewport(600.0);
        app.workspace.native_scroll(100_000.0, 600.0);
        assert_ne!(
            app.workspace.visibility(card),
            Some(VisibilityClass::Visible)
        );
        assert!(!app.source_control_on_screen());
        drop(app.catch_up_shown_changes());
        let change = crate::git_watch::Change {
            worktrees: std::collections::BTreeSet::from([key.worktree_id]),
            ..Default::default()
        };
        app.apply_git_changes([(key.project_id, change)]);
        assert!(app.refresh_ui.source_missed);
        app.refresh_ui.source_reload = Default::default();
        drop(app.catch_up_shown_changes());
        assert_eq!(app.refresh_ui.source_reload.due(), None);

        app.workspace.resize_viewport(2400.0);
        app.workspace.native_scroll(0.0, 2400.0);
        assert!(app.catch_up_shown_changes().is_some(), "it is shown again");
        let due = app.refresh_ui.source_reload.due().expect("a read is owed");
        drop(app.update_refresh(refresh_ui::Action::SourceReload(due)));
        assert!(app.refresh_ui.source_cancel.is_some());
        assert!(!app.refresh_ui.source_missed);

        // One the camera only passes is not read until it is headed for.
        app.cancel_source_read();
        app.workspace.resize_viewport(600.0);
        app.workspace.focus(card).unwrap();
        for _ in 0..240 {
            app.workspace.tick(Duration::from_millis(16));
        }
        assert!(app.source_control_on_screen());
        let last = app.workspace.order().last().unwrap();
        app.workspace.focus(last).unwrap();
        assert!(app.workspace.is_passing(card));
        assert!(!app.source_control_on_screen());
        let change = crate::git_watch::Change {
            worktrees: std::collections::BTreeSet::from([key.worktree_id]),
            ..Default::default()
        };
        app.apply_git_changes([(key.project_id, change)]);
        drop(app.catch_up_shown_changes());
        assert_eq!(app.refresh_ui.source_reload.due(), None);
        app.workspace.focus(card).unwrap();
        assert!(app.catch_up_shown_changes().is_some());
        assert!(app.refresh_ui.source_reload.due().is_some());
    }

    /// New files are watched for beside a diff that lists them, with no panel
    /// open, and not beside one that doesn't.
    #[tokio::test]
    async fn a_diff_of_an_untracked_file_has_new_ones_watched_for() {
        let fixture = Fixture::new().await;
        let (mut app, card) = fixture.app(false, false).await;
        app.workspace.resize_viewport(2400.0);
        let key = bind_sidebar(&mut app, &fixture, card);
        std::fs::write(fixture.root.join("other.txt"), "changed\n").unwrap();
        std::fs::write(fixture.root.join("new.txt"), "untracked\n").unwrap();
        read_again(&mut app, &fixture, &key, card).await;
        assert!(!app.workspace_shown());
        for (path, area, watched) in [
            ("other.txt", ChangeArea::Unstaged, false),
            ("new.txt", ChangeArea::Untracked, true),
        ] {
            let task = open_change(&mut app, &key, path, area);
            settle(&mut app, task).await;
            drop(app.refresh_git_interest());
            let interest = app
                .refresh_ui
                .git
                .work
                .get(&(key.project_id, key.worktree_id));
            assert_eq!(
                interest == Some(&crate::git_watch::Interest::Inspected),
                watched,
                "{path}"
            );
        }
    }

    /// They are watched for as soon as such a diff is scrolled into view,
    /// though moving the workspace projects nothing.
    #[tokio::test]
    async fn an_untracked_files_diff_scrolled_into_view_has_new_ones_watched_for() {
        let fixture = Fixture::new().await;
        let (mut app, card) = fixture.app(false, false).await;
        app.workspace.resize_viewport(2400.0);
        let key = bind_sidebar(&mut app, &fixture, card);
        std::fs::write(fixture.root.join("new.txt"), "untracked\n").unwrap();
        read_again(&mut app, &fixture, &key, card).await;
        let task = open_change(&mut app, &key, "new.txt", ChangeArea::Untracked);
        settle(&mut app, task).await;
        let watched = |app: &Cagents| {
            let work = &app.refresh_ui.git.work;
            work.get(&(key.project_id, key.worktree_id))
                == Some(&crate::git_watch::Interest::Inspected)
        };

        for _ in 0..3 {
            drop(app.new_native_chat(crate::agent::Provider::Codex, Some(fixture.root.clone())));
        }
        app.workspace.resize_viewport(600.0);
        app.workspace.native_scroll(100_000.0, 600.0);
        drop(app.catch_up_shown_changes());
        drop(app.refresh_git_interest());
        assert!(!watched(&app));

        app.workspace.resize_viewport(2400.0);
        app.workspace.native_scroll(0.0, 2400.0);
        assert!(app.catch_up_shown_changes().is_some(), "it is shown again");
        assert!(watched(&app));
    }

    /// Two browsers on the fixture: the first editing current.txt without
    /// saving and focused, the second clean. other.txt is modified and
    /// new.txt untracked on disk, and Source Control shows both.
    async fn dirty_first_browser(
        fixture: &Fixture,
    ) -> (Cagents, CardId, CardId, ActiveWorktreeKey) {
        let (mut app, first) = fixture.app(true, false).await;
        let task = app.clone_focused_pane();
        let second = app.workspace.focused().unwrap();
        settle(&mut app, task).await;
        assert_ne!(second, first);
        edit(&mut app, first);
        assert_eq!(app.workspace.focused(), Some(first));
        std::fs::write(fixture.root.join("other.txt"), "changed on disk\n").unwrap();
        std::fs::write(fixture.root.join("new.txt"), "untracked\n").unwrap();
        let key = bind_sidebar(&mut app, fixture, first);
        let snapshot = RepositoryService::system("git")
            .snapshot_with_options(
                &fixture.root,
                crate::repository::SnapshotOptions::default(),
                &CancellationToken::default(),
            )
            .unwrap();
        app.sidebar_model.source_control = Some(SourceControlModel::ready(key.clone(), &snapshot));
        (app, first, second, key)
    }

    fn open_change(
        app: &mut Cagents,
        key: &ActiveWorktreeKey,
        path: &str,
        area: ChangeArea,
    ) -> Task<Message> {
        app.update(Message::Sidebar(SidebarAction::OpenChange {
            key: key.clone(),
            path: RepoPath::parse(path).unwrap(),
            area,
        }))
    }

    fn open_file(app: &mut Cagents, key: &ActiveWorktreeKey, path: &str) -> Task<Message> {
        app.update(Message::Sidebar(SidebarAction::OpenFile {
            key: key.clone(),
            path: RepoPath::parse(path).unwrap(),
        }))
    }

    async fn edit_in_editor(app: &mut Cagents, card: CardId) {
        let task = app.update(Message::Repository(RepositoryAction::ApplySourceSurface {
            card,
            diff: false,
        }));
        settle(app, task).await;
        edit(app, card);
    }

    fn assert_shows(app: &Cagents, card: CardId, path: &str, basis: &DiffBasis) {
        let runtime = runtime(app, card);
        assert_eq!(runtime.selected_path(), Some(Path::new(path)));
        assert!(runtime.shows_diff(), "{path} is shown as a diff");
        assert_eq!(runtime.selected_diff_basis(), basis);
    }

    /// Source Control rows must reach a browser that can navigate. The first
    /// browser on the worktree refusing navigation used to take the click,
    /// focus itself and drop the request.
    #[tokio::test]
    async fn source_control_changes_skip_browsers_that_refuse_navigation() {
        let fixture = Fixture::new().await;
        let (mut app, first, second, key) = dirty_first_browser(&fixture).await;

        let task = open_change(&mut app, &key, "other.txt", ChangeArea::Unstaged);
        settle(&mut app, task).await;
        assert_eq!(app.workspace.focused(), Some(second));
        assert_shows(&app, second, "other.txt", &DiffBasis::IndexToWorktree);
        assert_eq!(
            runtime(&app, first).selected_path(),
            Some(Path::new("current.txt"))
        );
        assert!(runtime(&app, first).is_dirty());

        // A change to the file a browser is editing shows that browser's
        // live comparison rather than a second, stale copy of the file.
        edit_in_editor(&mut app, second).await;
        drop(app.update(Message::FocusCard(first)));
        let task = open_change(&mut app, &key, "other.txt", ChangeArea::Unstaged);
        settle(&mut app, task).await;
        assert_eq!(app.workspace.focused(), Some(second));
        assert_shows(&app, second, "other.txt", &DiffBasis::IndexToWorktree);
        assert!(runtime(&app, second).is_dirty());
        assert_eq!(app.repository_browsers(&fixture.root).count(), 2);

        // With every browser refusing navigation, another change opens in a
        // new browser rather than nowhere.
        let task = open_change(&mut app, &key, "new.txt", ChangeArea::Untracked);
        let third = app.workspace.focused().unwrap();
        settle(&mut app, task).await;
        assert_eq!(
            app.repository_browsers(&fixture.root).collect::<Vec<_>>(),
            [first, second, third]
        );
        assert_shows(&app, third, "new.txt", &DiffBasis::IndexToWorktree);
        for card in [first, second] {
            assert!(runtime(&app, card).is_dirty());
        }
    }

    /// The review shortcuts step a diff pane through its Changes group in
    /// place, in the panel's order: never into another group, and on from
    /// where a file was once staging has taken it out of the group.
    #[tokio::test]
    async fn review_steps_stay_in_the_group_and_go_on_from_a_staged_file() {
        let fixture = Fixture::new().await;
        let git = |arguments: &[&str]| {
            let output = std::process::Command::new("/usr/bin/git")
                .env_clear()
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .current_dir(&fixture.root)
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                ])
                .args(arguments)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        for name in ["a.txt", "m.txt", "z.txt"] {
            std::fs::write(fixture.root.join(name), "committed\n").unwrap();
        }
        git(&["add", "a.txt", "m.txt", "z.txt"]);
        git(&["commit", "-qm", "more"]);
        let (mut app, first) = fixture.app(false, false).await;
        for name in ["a.txt", "current.txt", "m.txt", "other.txt", "z.txt"] {
            std::fs::write(fixture.root.join(name), "changed\n").unwrap();
        }
        std::fs::write(fixture.root.join("new.txt"), "untracked\n").unwrap();
        let key = bind_sidebar(&mut app, &fixture, first);
        let read = |app: &mut Cagents| {
            let snapshot = RepositoryService::system("git")
                .snapshot_with_options(
                    &fixture.root,
                    crate::repository::SnapshotOptions::default(),
                    &CancellationToken::default(),
                )
                .unwrap();
            app.sidebar_model.source_control =
                Some(SourceControlModel::ready(key.clone(), &snapshot));
        };
        read(&mut app);
        let unstaged = DiffBasis::IndexToWorktree;

        let task = open_change(&mut app, &key, "m.txt", ChangeArea::Unstaged);
        settle(&mut app, task).await;
        let card = app.workspace.focused().unwrap();
        assert_shows(&app, card, "m.txt", &unstaged);
        let step = |app: &mut Cagents, forward: bool| app.step_review_file(card, forward);

        let task = step(&mut app, true);
        settle(&mut app, task).await;
        assert_eq!(app.workspace.focused(), Some(card), "the same pane steps");
        assert_shows(&app, card, "other.txt", &unstaged);
        let task = step(&mut app, true);
        settle(&mut app, task).await;
        assert_shows(&app, card, "z.txt", &unstaged);
        let position = app.review_position(card).unwrap().2;
        assert_eq!(
            position.at,
            Ok(4),
            "the last unstaged file, untracked apart"
        );
        assert!(position.neighbor(true).is_none());
        // New files come after the changed ones.
        for (forward, shows) in [(true, "new.txt"), (true, "new.txt"), (false, "z.txt")] {
            let task = step(&mut app, forward);
            settle(&mut app, task).await;
            assert_shows(&app, card, shows, &unstaged);
        }

        // m.txt is staged from elsewhere while the pane still shows it.
        for _ in 0..2 {
            let task = step(&mut app, false);
            settle(&mut app, task).await;
        }
        assert_shows(&app, card, "m.txt", &unstaged);
        git(&["add", "m.txt"]);
        read(&mut app);
        let (_, scope, position) = app.review_position(card).unwrap();
        assert_eq!(
            scope,
            crate::sidebar::ReviewScope::Changes(ChangeArea::Unstaged)
        );
        assert_eq!(position.at, Err(2), "where m.txt was");
        let task = step(&mut app, false);
        settle(&mut app, task).await;
        assert_shows(&app, card, "current.txt", &unstaged);

        // A file opened from Untracked steps through Untracked even once
        // staging it has moved it to Staged.
        let task = open_change(&mut app, &key, "new.txt", ChangeArea::Untracked);
        settle(&mut app, task).await;
        assert_shows(&app, card, "new.txt", &unstaged);
        git(&["add", "new.txt"]);
        read(&mut app);
        assert_eq!(
            app.review_position(card).unwrap().1,
            crate::sidebar::ReviewScope::Changes(ChangeArea::Untracked)
        );
    }

    fn git(fixture: &Fixture, arguments: &[&str]) -> String {
        let output = std::process::Command::new("/usr/bin/git")
            .env_clear()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .current_dir(&fixture.root)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(arguments)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn snapshot(fixture: &Fixture) -> crate::repository::RepositorySnapshot {
        RepositoryService::system("git")
            .snapshot_with_options(
                &fixture.root,
                crate::repository::SnapshotOptions::default(),
                &CancellationToken::default(),
            )
            .unwrap()
    }

    /// What the panel and the pane each read by themselves once Git has moved.
    async fn read_again(
        app: &mut Cagents,
        fixture: &Fixture,
        key: &ActiveWorktreeKey,
        card: CardId,
    ) {
        let snapshot = snapshot(fixture);
        let mut source = SourceControlModel::ready(key.clone(), &snapshot);
        if let Some(previous) = &app.sidebar_model.source_control {
            previous.carry_mutation_into(&mut source);
        }
        app.sidebar_model.source_control = Some(source);
        let task = app.refresh_branch_changes(&snapshot);
        settle(app, task).await;
        let task = repository_runtime_mut(app, card).refresh_visible(card);
        settle(app, repository_task(task)).await;
    }

    /// `text` of the fixture with other words on `lines`, counted from one.
    fn changed_lines(fixture: &Fixture, lines: &[usize]) -> String {
        (fixture.text.lines().enumerate())
            .map(|(index, line)| {
                if lines.contains(&(index + 1)) {
                    format!("changed {line}\n")
                } else {
                    format!("{line}\n")
                }
            })
            .collect()
    }

    fn position(app: &Cagents, card: CardId) -> String {
        let chords = crate::shortcut_hints::EditorChords::default();
        app.diff_review(card, &chords).stepper.unwrap().position
    }

    /// An agent stages and commits the file being read. The pane says so, stays
    /// on the line, and steps on through the list the file was opened from. The
    /// button that staged the file doesn't become one that unstages it.
    #[tokio::test]
    async fn a_file_an_agent_commits_stays_on_screen_and_in_its_list() {
        use crate::repository_widget::test_support::{read_line, top_line};

        let fixture = Fixture::new().await;
        for name in ["a.txt", "z.txt"] {
            std::fs::write(fixture.root.join(name), "committed\n").unwrap();
        }
        git(&fixture, &["add", "."]);
        git(&fixture, &["commit", "-qm", "more"]);
        let (mut app, first) = fixture.app(false, false).await;
        for name in ["a.txt", "other.txt", "z.txt"] {
            std::fs::write(fixture.root.join(name), "changed\n").unwrap();
        }
        let text = changed_lines(&fixture, &[20, 50, 80]);
        std::fs::write(fixture.root.join("current.txt"), text).unwrap();
        let key = bind_sidebar(&mut app, &fixture, first);
        read_again(&mut app, &fixture, &key, first).await;
        let task = open_change(&mut app, &key, "current.txt", ChangeArea::Unstaged);
        settle(&mut app, task).await;
        let card = app.workspace.focused().unwrap();
        read_line(repository_runtime_mut(&mut app, card), card, 50);
        assert_eq!(position(&app, card), "2 of 4 unstaged");

        git(&fixture, &["add", "current.txt"]);
        read_again(&mut app, &fixture, &key, card).await;
        assert_shows(&app, card, "current.txt", &DiffBasis::HeadToIndex);
        assert_eq!(top_line(runtime(&app, card)), Some(50));
        assert_eq!(position(&app, card), "Staged · 3 unstaged");
        let chords = crate::shortcut_hints::EditorChords::default();
        let action = app.diff_review(card, &chords).action.unwrap();
        assert_eq!(action.label, "Stage file");
        assert!(action.message.is_none());
        assert_eq!(
            action.disabled_reason.as_deref(),
            Some("These changes are staged now. To unstage them, open the file from Staged")
        );
        let task = app.update(Message::ReviewFinishFile { card });
        settle(&mut app, task).await;
        assert_eq!(
            git(&fixture, &["diff", "--cached", "--name-only"]),
            "current.txt"
        );

        git(&fixture, &["commit", "-qm", "an agent's"]);
        read_again(&mut app, &fixture, &key, card).await;
        let committed = DiffBasis::CommitToParent {
            oid: crate::repository::Oid::parse(git(&fixture, &["rev-parse", "HEAD"])).unwrap(),
            parent: crate::repository::Oid::parse(git(&fixture, &["rev-parse", "HEAD~1"])).ok(),
        };
        assert_shows(&app, card, "current.txt", &committed);
        assert_eq!(top_line(runtime(&app, card)), Some(50));
        assert_eq!(position(&app, card), "Committed · 3 unstaged");
        assert!(app.diff_review(card, &chords).action.is_none());

        let task = app.step_review_file(card, true);
        settle(&mut app, task).await;
        assert_shows(&app, card, "other.txt", &DiffBasis::IndexToWorktree);
        assert_eq!(position(&app, card), "2 of 3 unstaged");

        // Back is still in that list, and so is a commit `HEAD` has left.
        let task = app.travel(repository_widget::Travel::Back);
        settle(&mut app, task).await;
        assert_shows(&app, card, "current.txt", &committed);
        assert_eq!(position(&app, card), "Committed · 3 unstaged");
        git(&fixture, &["checkout", "-q", "--detach", "HEAD~1"]);
        read_again(&mut app, &fixture, &key, card).await;
        assert_shows(&app, card, "current.txt", &committed);
        assert_eq!(position(&app, card), "Not on this branch · 3 unstaged");
        let task = app.step_review_file(card, true);
        settle(&mut app, task).await;
        assert_shows(&app, card, "other.txt", &DiffBasis::IndexToWorktree);
    }

    /// A search for the commit being read that Git failed is made again with
    /// the next wake for changes, though its checkout has none: a device's pane
    /// reads its list only when there are some.
    #[tokio::test]
    async fn a_failed_search_is_made_again_without_a_change_to_the_checkout() {
        let fixture = Fixture::new().await;
        let (mut app, first) = fixture.app(false, false).await;
        app.workspace.resize_viewport(2400.0);
        let text = changed_lines(&fixture, &[50]);
        std::fs::write(fixture.root.join("current.txt"), text).unwrap();
        let key = bind_sidebar(&mut app, &fixture, first);
        read_again(&mut app, &fixture, &key, first).await;
        let task = open_change(&mut app, &key, "current.txt", ChangeArea::Unstaged);
        settle(&mut app, task).await;
        let card = app.workspace.focused().unwrap();
        let head_change = || DiffBasis::CommitToParent {
            oid: crate::repository::Oid::parse(git(&fixture, &["rev-parse", "HEAD"])).unwrap(),
            parent: crate::repository::Oid::parse(git(&fixture, &["rev-parse", "HEAD~1"])).ok(),
        };
        git(&fixture, &["commit", "-qam", "an agent's"]);
        read_again(&mut app, &fixture, &key, card).await;
        let committed = head_change();
        assert_shows(&app, card, "current.txt", &committed);

        git(&fixture, &["commit", "-qm", "reworded", "--amend"]);
        let task = repository_runtime_mut(&mut app, card).refresh_visible(card);
        let mut tasks = vec![repository_task(task)];
        let mut failed = 0;
        while let Some(task) = tasks.pop() {
            let Some(mut stream) = iced::runtime::task::into_stream(task) else {
                continue;
            };
            while let Some(action) = stream.next().await {
                if let iced::runtime::Action::Output(cosmic::Action::App(Message::Repository(
                    mut action,
                ))) = action
                {
                    if let RepositoryAction::DiffBasisRefreshed { result, .. } = &mut action {
                        *result = Err("Git didn't answer".into());
                        failed += 1;
                    }
                    tasks.push(app.update(Message::Repository(action)));
                }
            }
        }
        assert_eq!(failed, 1);
        assert_shows(&app, card, "current.txt", &committed);

        app.refresh_ui.source_reload = Default::default();
        app.refresh_ui
            .source_reload
            .owe_others(std::time::Instant::now(), false);
        let due = app.refresh_ui.source_reload.due().unwrap();
        assert!(!app.refresh_ui.changed_panes.contains(&card));
        let task = app.update(Message::RefreshUi(refresh_ui::Action::SourceReload(due)));
        settle(&mut app, task).await;
        assert_shows(&app, card, "current.txt", &head_change());
    }

    /// A new file an agent commits is still among the new ones, also when it is
    /// gone back to.
    #[tokio::test]
    async fn back_to_a_new_file_an_agent_committed_goes_on_through_the_new_files() {
        let fixture = Fixture::new().await;
        let (mut app, first) = fixture.app(false, false).await;
        for name in ["new-a.txt", "new-b.txt", "other.txt"] {
            std::fs::write(fixture.root.join(name), "changed\n").unwrap();
        }
        let key = bind_sidebar(&mut app, &fixture, first);
        read_again(&mut app, &fixture, &key, first).await;
        let task = open_change(&mut app, &key, "new-a.txt", ChangeArea::Untracked);
        settle(&mut app, task).await;
        let card = app.workspace.focused().unwrap();
        git(&fixture, &["add", "new-a.txt"]);
        git(&fixture, &["commit", "-qm", "an agent's"]);
        read_again(&mut app, &fixture, &key, card).await;
        assert_eq!(position(&app, card), "Committed · 1 untracked");

        let task = app.step_review_file(card, true);
        settle(&mut app, task).await;
        assert_shows(&app, card, "new-b.txt", &DiffBasis::IndexToWorktree);
        let task = app.travel(repository_widget::Travel::Back);
        settle(&mut app, task).await;
        assert_eq!(
            runtime(&app, card).selected_path(),
            Some(Path::new("new-a.txt"))
        );
        assert_eq!(position(&app, card), "Committed · 1 untracked");
    }

    /// A file of the branch goes on to the branch's new commits, on its line.
    /// Another branch checked out doesn't take its place.
    #[tokio::test]
    async fn a_file_of_the_branch_follows_its_new_commits() {
        use crate::repository_widget::test_support::{read_line, top_line};

        let fixture = Fixture::new().await;
        git(&fixture, &["remote", "add", "origin", "/nowhere"]);
        git(
            &fixture,
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        );
        git(
            &fixture,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );
        for branch in ["elsewhere", "topic"] {
            git(
                &fixture,
                &["checkout", "-q", "--no-track", "-b", branch, "origin/main"],
            );
            let text = changed_lines(&fixture, &[20, 50, 80]);
            std::fs::write(fixture.root.join("current.txt"), text).unwrap();
            std::fs::write(fixture.root.join("other.txt"), branch).unwrap();
            git(&fixture, &["commit", "-qam", branch]);
        }
        let (mut app, first) = fixture.app(false, false).await;
        let key = bind_sidebar(&mut app, &fixture, first);
        read_again(&mut app, &fixture, &key, first).await;
        let task = app.open_first_review_file(first);
        settle(&mut app, task).await;
        let card = app.workspace.focused().unwrap();
        let head = |app: &Cagents| match runtime(app, card).selected_diff_basis() {
            DiffBasis::MergeBaseToHead { head, .. } => head.to_string(),
            other => panic!("the branch is compared, not {other:?}"),
        };
        assert_eq!(
            runtime(&app, card).selected_path(),
            Some(Path::new("current.txt"))
        );
        assert_eq!(position(&app, card), "1 of 2 on branch");
        read_line(repository_runtime_mut(&mut app, card), card, 50);

        let text = changed_lines(&fixture, &[20, 50, 80]);
        std::fs::write(fixture.root.join("current.txt"), format!("top\n{text}")).unwrap();
        git(&fixture, &["commit", "-qam", "an agent's"]);
        read_again(&mut app, &fixture, &key, card).await;
        assert_eq!(head(&app), git(&fixture, &["rev-parse", "topic"]));
        assert_eq!(top_line(runtime(&app, card)), Some(51));
        assert_eq!(position(&app, card), "1 of 2 on branch");

        git(&fixture, &["checkout", "-q", "elsewhere"]);
        read_again(&mut app, &fixture, &key, card).await;
        assert_eq!(head(&app), git(&fixture, &["rev-parse", "topic"]));
        assert_eq!(position(&app, card), "Not the latest · 1 of 2 on branch");
        let task = app.step_review_file(card, true);
        settle(&mut app, task).await;
        assert_eq!(
            runtime(&app, card).selected_path(),
            Some(Path::new("other.txt"))
        );
        assert_eq!(head(&app), git(&fixture, &["rev-parse", "elsewhere"]));
        assert_eq!(position(&app, card), "2 of 2 on branch");
    }

    /// A diff steps through its own worktree's files while the panel shows
    /// another's, whose changes it takes over once it is worked in.
    #[tokio::test]
    async fn a_diff_steps_through_its_worktree_while_the_panel_shows_another() {
        let fixture = Fixture::new().await;
        let (mut app, first) = fixture.app(false, false).await;
        app.workspace.resize_viewport(2400.0);
        for name in ["current.txt", "other.txt"] {
            std::fs::write(fixture.root.join(name), "changed\n").unwrap();
        }
        let key = bind_sidebar(&mut app, &fixture, first);
        read_again(&mut app, &fixture, &key, first).await;
        let task = open_change(&mut app, &key, "current.txt", ChangeArea::Unstaged);
        settle(&mut app, task).await;
        let card = app.workspace.focused().unwrap();

        work_elsewhere(&mut app);
        assert!(app.inspector_sources.entries.contains_key(&key));
        assert_eq!(position(&app, card), "1 of 2 unstaged");
        let task = app.step_review_file(card, true);
        settle(&mut app, task).await;
        assert_shows(&app, card, "other.txt", &DiffBasis::IndexToWorktree);
        assert_eq!(position(&app, card), "2 of 2 unstaged");
        assert!(app.source_control_is_bound(&key));
    }

    /// A branch's files stay listed beside its diff when an agent commits
    /// while the panel shows another worktree, but not beside another branch.
    #[tokio::test]
    async fn a_file_of_the_branch_keeps_its_list_while_the_panel_shows_another() {
        let fixture = Fixture::new().await;
        for arguments in [
            &["remote", "add", "origin", "/nowhere"][..],
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
            &["checkout", "-q", "--no-track", "-b", "topic", "origin/main"],
        ] {
            git(&fixture, arguments);
        }
        for name in ["current.txt", "other.txt"] {
            std::fs::write(fixture.root.join(name), "changed\n").unwrap();
        }
        git(&fixture, &["commit", "-qam", "topic"]);
        let (mut app, first) = fixture.app(false, false).await;
        app.workspace.resize_viewport(2400.0);
        let key = bind_sidebar(&mut app, &fixture, first);
        read_again(&mut app, &fixture, &key, first).await;
        let task = app.open_first_review_file(first);
        settle(&mut app, task).await;
        let card = app.workspace.focused().unwrap();
        assert_eq!(position(&app, card), "1 of 2 on branch");

        work_elsewhere(&mut app);
        let read = |app: &mut Cagents| {
            let source = SourceControlModel::ready(key.clone(), &snapshot(&fixture));
            drop(app.secondary_source_snapshot_task(key.clone()));
            let request = app.inspector_sources.entries[&key].generation;
            let read = SourceControlRead::Changed(Box::new(source));
            drop(app.secondary_source_control_loaded(key.clone(), request, Ok(read)));
        };
        std::fs::write(fixture.root.join("current.txt"), "changed again\n").unwrap();
        git(&fixture, &["commit", "-qam", "an agent's"]);
        read(&mut app);
        assert_eq!(position(&app, card), "1 of 2 on branch");

        git(&fixture, &["checkout", "-q", "-b", "sideline"]);
        git(&fixture, &["commit", "-q", "--allow-empty", "-m", "more"]);
        read(&mut app);
        assert!(app.review_position(card).is_none());
    }

    /// A change the panel had yet to read as it went to another worktree is
    /// read for the diff that stays on screen.
    #[tokio::test]
    async fn a_diff_reads_what_the_panel_still_owed_as_it_left() {
        let fixture = Fixture::new().await;
        let (mut app, first) = fixture.app(false, false).await;
        app.workspace.resize_viewport(2400.0);
        std::fs::write(fixture.root.join("other.txt"), "changed\n").unwrap();
        let key = bind_sidebar(&mut app, &fixture, first);
        read_again(&mut app, &fixture, &key, first).await;
        let task = open_change(&mut app, &key, "other.txt", ChangeArea::Unstaged);
        settle(&mut app, task).await;
        app.cancel_source_read();
        app.refresh_ui.source_reload = Default::default();
        let change = crate::git_watch::Change {
            worktrees: std::collections::BTreeSet::from([key.worktree_id]),
            ..Default::default()
        };
        app.apply_git_changes([(key.project_id, change)]);

        work_elsewhere(&mut app);
        assert!(app.inspector_sources.entries[&key].cancel.is_some());
    }

    /// The panel, back on a worktree read meanwhile for another one's view,
    /// reads what it draws open there and that read left out.
    #[tokio::test]
    async fn the_panel_reads_what_its_restored_view_opens() {
        let target = || RepoPath::parse("target").unwrap();
        for open in [true, false] {
            let fixture = Fixture::new().await;
            let (mut app, first) = fixture.app(false, false).await;
            app.workspace.resize_viewport(2400.0);
            std::fs::write(fixture.root.join("other.txt"), "changed\n").unwrap();
            let key = bind_sidebar(&mut app, &fixture, first);
            let model = || {
                let mut snapshot = snapshot(&fixture);
                snapshot.files.ignored_directories = vec![target()];
                SourceControlModel::ready(key.clone(), &snapshot)
            };
            app.sidebar_model.source_control = Some(model());
            let task = open_change(&mut app, &key, "other.txt", ChangeArea::Unstaged);
            settle(&mut app, task).await;
            let card = app.workspace.focused().unwrap();
            if open {
                drop(app.update(Message::Sidebar(SidebarAction::ToggleDirectory {
                    key: key.clone(),
                    path: target(),
                })));
            }
            app.cancel_source_read();
            app.refresh_ui.source_reload = Default::default();
            app.refresh_ui.source_missed = false;

            work_elsewhere(&mut app);
            // An agent's edit there has it read again, for the panel's view.
            drop(app.secondary_source_snapshot_task(key.clone()));
            let request = app.inspector_sources.entries[&key].generation;
            let read = SourceControlRead::Changed(Box::new(model()));
            drop(app.secondary_source_control_loaded(key.clone(), request, Ok(read)));

            drop(app.workspace.focus(card));
            drop(app.rebind_source_control());
            assert!(app.source_control_is_bound(&key));
            assert_eq!(app.sidebar_state.directory_is_expanded(&target()), open);
            assert_eq!(app.refresh_ui.source_cancel.is_some(), open);
        }
    }

    /// The files of a commit are stepped through once the panel has gone back
    /// to the history, too.
    #[tokio::test]
    async fn a_commits_files_are_stepped_through_after_the_panel_leaves_it() {
        let fixture = Fixture::new().await;
        for name in ["current.txt", "other.txt"] {
            std::fs::write(fixture.root.join(name), "changed\n").unwrap();
        }
        git(&fixture, &["commit", "-qam", "two"]);
        let (mut app, first) = fixture.app(false, false).await;
        let key = bind_sidebar(&mut app, &fixture, first);
        read_again(&mut app, &fixture, &key, first).await;
        let history = RepositoryService::system("git")
            .history(
                &HistoryRequest {
                    worktree: fixture.root.clone(),
                    revision: HistoryRevision::Head,
                    page: 0,
                    path: None,
                },
                &CancellationToken::default(),
            )
            .unwrap();
        let oid = history[0].oid.clone();
        let basis = DiffBasis::CommitToParent {
            oid: oid.clone(),
            parent: history[0].parents.first().cloned(),
        };
        let source = app.sidebar_model.source_control.as_mut().unwrap();
        source.append_history(&history);

        let task = app.open_history_commit(key.clone(), oid.clone());
        settle(&mut app, task).await;
        let path = RepoPath::parse("current.txt").unwrap();
        let task = app.open_commit_file(key.clone(), oid, path);
        settle(&mut app, task).await;
        let card = app.workspace.focused().unwrap();
        assert_shows(&app, card, "current.txt", &basis);
        let task = app.update(Message::Sidebar(SidebarAction::CloseCommit {
            key: key.clone(),
        }));
        settle(&mut app, task).await;
        let source = app.sidebar_model.source_control.as_ref().unwrap();
        assert!(source.commit_changes.is_none(), "the panel is back");
        read_again(&mut app, &fixture, &key, card).await;

        for (forward, shows, at) in [
            (true, "other.txt", "2 of 2 in commit"),
            (true, "other.txt", "2 of 2 in commit"),
            (false, "current.txt", "1 of 2 in commit"),
        ] {
            let task = app.step_review_file(card, forward);
            settle(&mut app, task).await;
            assert_shows(&app, card, shows, &basis);
            assert_eq!(position(&app, card), at);
        }
    }

    /// Past the last change of a file is the first of the next, and before its
    /// first the last of the one before. Holding the key stops at each file's
    /// end, and nothing moves at the list's.
    #[tokio::test]
    async fn a_step_past_a_files_changes_goes_to_the_next_file() {
        use crate::repository_widget::test_support::current_change;

        let fixture = Fixture::new().await;
        let (mut app, first) = fixture.app(false, false).await;
        let text = changed_lines(&fixture, &[10, 90]);
        std::fs::write(fixture.root.join("current.txt"), text).unwrap();
        std::fs::write(fixture.root.join("other.txt"), "changed\n").unwrap();
        let key = bind_sidebar(&mut app, &fixture, first);
        read_again(&mut app, &fixture, &key, first).await;
        let unstaged = DiffBasis::IndexToWorktree;

        // With no file open the next one is the first there is.
        let task =
            app.navigate_local_diff(first, workspace_widget::GlobalShortcut::ReviewPreviousFile);
        settle(&mut app, task).await;
        assert!(runtime(&app, first).selected_path().is_none());
        let task = app.navigate_local_diff(first, workspace_widget::GlobalShortcut::ReviewNextFile);
        settle(&mut app, task).await;
        let card = app.workspace.focused().unwrap();
        assert_shows(&app, card, "current.txt", &unstaged);
        assert_eq!(current_change(runtime(&app, card)), 0);

        let press = |character: &str, repeat: bool| {
            KeyPress::character(character)
                .modifiers(keyboard::Modifiers::ALT)
                .repeat(repeat)
                .message(false)
        };
        for (key, repeat, shows, change) in [
            ("k", false, "current.txt", 0),
            ("j", true, "current.txt", 1),
            ("j", true, "current.txt", 1),
            ("j", false, "other.txt", 0),
            ("j", false, "other.txt", 0),
            ("k", true, "other.txt", 0),
            ("k", false, "current.txt", 1),
        ] {
            let task = app.update(press(key, repeat));
            settle(&mut app, task).await;
            assert_shows(&app, card, shows, &unstaged);
            assert_eq!(
                current_change(runtime(&app, card)),
                change,
                "{key} {repeat}"
            );
        }

        // A file open to edit is in no list, though it held a comparison.
        let task = open_file(&mut app, &key, "other.txt");
        settle(&mut app, task).await;
        let card = app.workspace.focused().unwrap();
        assert!(!runtime(&app, card).shows_diff());
        assert!(app.review_position(card).is_none());
    }

    /// A chat's edit opens the file's diff at that edit.
    #[tokio::test]
    async fn an_edit_opens_its_files_diff_at_its_line() {
        use crate::repository_widget::test_support::current_change;

        let fixture = Fixture::new().await;
        let (mut app, first) = fixture.app(false, false).await;
        let text = changed_lines(&fixture, &[10, 50, 90]);
        std::fs::write(fixture.root.join("current.txt"), text).unwrap();
        std::fs::write(fixture.root.join("other.txt"), "changed\n").unwrap();
        let key = bind_sidebar(&mut app, &fixture, first);
        read_again(&mut app, &fixture, &key, first).await;
        for (line, change) in [(None, 0), (Some(90), 2), (Some(50), 1)] {
            let path = fixture.root.join("current.txt");
            let task = app.try_open_worktree_diff(first, &path, line).unwrap();
            settle(&mut app, task).await;
            let card = app.workspace.focused().unwrap();
            assert_shows(&app, card, "current.txt", &DiffBasis::IndexToWorktree);
            assert_eq!(current_change(runtime(&app, card)), change, "{line:?}");
            let task = open_change(&mut app, &key, "other.txt", ChangeArea::Unstaged);
            settle(&mut app, task).await;
        }
    }

    /// An edit pressed while its worktree's changes are still being read opens
    /// as a diff once they are, unless its reader has moved on by then.
    #[tokio::test]
    async fn an_edit_waits_for_its_worktrees_changes_to_be_read() {
        use crate::repository_widget::test_support::current_change;

        let fixture = Fixture::new().await;
        let (mut app, first) = fixture.app(false, false).await;
        let text = changed_lines(&fixture, &[10, 50, 90]);
        std::fs::write(fixture.root.join("current.txt"), text).unwrap();
        let key = bind_sidebar(&mut app, &fixture, first);
        let path = fixture.root.join("current.txt");
        let target = super::chat_ui::Target {
            card: first,
            generation: 0,
        };
        let press = |app: &mut Cagents| {
            app.sidebar_model.source_control = Some(SourceControlModel::loading(key.clone()));
            app.refresh_ui.source_cancel = Some(Default::default());
            drop(app.open_edited_file(target, path.clone(), Some(50), None));
            assert!(app.held_edit_due().is_none());
            assert!(app.input_focus.held_edit.is_some(), "it waits");
        };
        let read = |app: &mut Cagents| {
            app.refresh_ui.source_cancel = None;
            app.sidebar_model.source_control =
                Some(SourceControlModel::ready(key.clone(), &snapshot(&fixture)));
        };

        press(&mut app);
        app.input_focus
            .input_trace
            .record(&iced::Event::Mouse(iced::mouse::Event::ButtonPressed(
                iced::mouse::Button::Left,
            )));
        read(&mut app);
        assert!(app.held_edit_due().is_none(), "they went on elsewhere");
        assert!(app.input_focus.held_edit.is_none());

        press(&mut app);
        read(&mut app);
        assert!(app.held_edit_due().is_some());
        assert!(app.held_edit_due().is_none(), "opened once");
        app.window_exit.update_prepared = true;
        app.status = None;
        drop(app.open_held_edit());
        assert!(app.input_focus.held_edit.is_none());
        assert!(app.status.is_none(), "an update is prepared, so none opens");

        app.window_exit.update_prepared = false;
        press(&mut app);
        read(&mut app);
        app.window_exit.update_prepared = true;
        assert!(app.held_edit_due().is_none(), "nor is one released");
        assert!(app.input_focus.held_edit.is_none());
        app.window_exit.update_prepared = false;

        press(&mut app);
        read(&mut app);
        assert!(app.held_edit_due().is_some());
        let open = app.open_held_edit();
        settle(&mut app, open).await;
        let card = app.workspace.focused().unwrap();
        assert_shows(&app, card, "current.txt", &DiffBasis::IndexToWorktree);
        assert_eq!(current_change(runtime(&app, card)), 1);

        // A change made since the last read is read before the file opens.
        let other = fixture.root.join("other.txt");
        std::fs::write(&other, "changed\n").unwrap();
        drop(app.open_edited_file(target, other.clone(), None, None));
        assert!(app.refresh_ui.source_cancel.is_some(), "a read begins");
        assert!(app.held_edit_due().is_none(), "it waits");
        read(&mut app);
        assert!(app.held_edit_due().is_some());
        let open = app.open_held_edit();
        settle(&mut app, open).await;
        let card = app.workspace.focused().unwrap();
        assert_shows(&app, card, "other.txt", &DiffBasis::IndexToWorktree);

        git(&fixture, &["checkout", "-q", "--", "other.txt"]);
        read(&mut app);
        app.status = None;
        drop(app.open_edited_file(target, other, None, None));
        read(&mut app);
        assert!(app.held_edit_due().is_some());
        drop(app.open_held_edit());
        assert!(
            app.status
                .as_ref()
                .is_some_and(|notice| notice.message.contains("No uncommitted changes"))
        );

        // A new file isn't called unchanged by a read that left those out.
        let new = fixture.root.join("new.txt");
        std::fs::write(&new, "new\n").unwrap();
        app.status = None;
        drop(app.open_edited_file(target, new, None, None));
        let listed = RepositoryService::system("git")
            .snapshot_with_options(
                &fixture.root,
                crate::repository::SnapshotOptions {
                    untracked_changes: false,
                    ..Default::default()
                },
                &CancellationToken::default(),
            )
            .unwrap();
        app.refresh_ui.source_cancel = None;
        app.sidebar_model.source_control = Some(SourceControlModel::ready(key.clone(), &listed));
        assert!(app.held_edit_due().is_some());
        drop(app.open_held_edit());
        assert!(
            app.status
                .as_ref()
                .is_some_and(|notice| notice.message.contains("No tracked changes"))
        );
    }

    /// A wait for a worktree's changes ends whether they are read or not, and
    /// scrolling meanwhile doesn't drop what was pressed.
    #[tokio::test]
    async fn an_edit_waits_only_so_long_for_changes_to_be_read() {
        let fixture = Fixture::new().await;
        let (mut app, first) = fixture.app(false, false).await;
        let key = bind_sidebar(&mut app, &fixture, first);
        let target = super::chat_ui::Target {
            card: first,
            generation: 0,
        };
        let press = |app: &mut Cagents| {
            app.sidebar_model.source_control = Some(SourceControlModel::loading(key.clone()));
            app.refresh_ui.source_cancel = Some(Default::default());
            drop(app.open_edited_file(target, fixture.root.join("other.txt"), None, None));
            assert!(app.held_edit_due().is_none());
            assert!(app.input_focus.held_edit.is_some(), "it waits");
        };

        press(&mut app);
        let held = app.input_focus.held_edit.as_mut().unwrap();
        held.wait_out();
        assert!(app.held_edit_due().is_some());
        app.status = None;
        drop(app.open_held_edit());
        assert!(
            app.status
                .as_ref()
                .is_some_and(|notice| notice.message.contains("Still reading"))
        );

        press(&mut app);
        app.input_focus.input_trace.record(&iced::Event::Mouse(
            iced::mouse::Event::WheelScrolled {
                delta: iced::mouse::ScrollDelta::Lines { x: 0.0, y: -1.0 },
            },
        ));
        assert!(app.held_edit_due().is_none());
        assert!(app.input_focus.held_edit.is_some(), "it still waits");
        app.refresh_ui.source_cancel = None;
        assert!(app.held_edit_due().is_some());
    }

    /// The file whose row in `card`'s inspector has the keyboard once `task`
    /// has run, and its group, as Enter there says. Drawing the pane blocks on
    /// an executor of its own, so the test's has to have another thread.
    fn focused_file(
        app: &Cagents,
        card: CardId,
        size: iced::Size,
        cache: &mut cosmic::iced::runtime::user_interface::Cache,
        task: Task<Message>,
    ) -> Option<(String, ChangeArea)> {
        use cosmic::iced::futures::FutureExt;
        use cosmic::iced::runtime::user_interface::UserInterface;

        tokio::task::block_in_place(|| {
            let mut renderer = headless_renderer();
            let mut ui = UserInterface::build(
                app.card_view(card, true, false),
                size,
                std::mem::take(cache),
                &mut renderer,
            );
            let mut actions = iced::runtime::task::into_stream(task).expect("a task");
            // What is left is timers that outlive the test.
            while let Some(Some(action)) = actions.next().now_or_never() {
                let iced::runtime::Action::Widget(mut walk) = action else {
                    continue;
                };
                loop {
                    ui.operate(&renderer, walk.as_mut());
                    match walk.finish() {
                        iced::advanced::widget::operation::Outcome::Chain(next) => walk = next,
                        _ => break,
                    }
                }
            }
            *cache = ui.into_cache();
            let enter = KeyPress::named(keyboard::key::Named::Enter).event();
            let (messages, _) = super::super::pane_inspector::tests::pane_keyboard(
                app,
                card,
                size,
                cache,
                Task::none(),
                &[iced::Event::Keyboard(enter)],
            );
            messages.into_iter().find_map(|message| match message {
                Message::InspectorSidebar(_, SidebarAction::OpenChange { path, area, .. }) => {
                    Some((path.display().into_owned(), area))
                }
                _ => None,
            })
        })
    }

    /// Escape in a comparison opened from the keyboard goes back to its
    /// file's row in the panel. Once that file is staged, that is its row
    /// under Staged, or until the pane knows, the row after where it was.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn escape_in_a_comparison_returns_to_its_files_row() {
        use cosmic::iced::runtime::user_interface::Cache;

        let fixture = Fixture::new().await;
        let (mut app, card) = fixture.app(false, false).await;
        let size = iced::Size::new(1200.0, 900.0);
        drop(app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event: WorkspaceViewportEvent::Resized(size.width),
        }));
        for name in ["current.txt", "other.txt"] {
            std::fs::write(fixture.root.join(name), "changed\n").unwrap();
        }
        let key = bind_sidebar(&mut app, &fixture, card);
        app.open_pane_inspector_now(card);
        assert_eq!(app.sidebar_state.active_worktree(), Some(&key));
        let read = |app: &mut Cagents| {
            let snapshot = RepositoryService::system("git")
                .snapshot_with_options(
                    &fixture.root,
                    crate::repository::SnapshotOptions::default(),
                    &CancellationToken::default(),
                )
                .unwrap();
            app.sidebar_model.source_control =
                Some(SourceControlModel::ready(key.clone(), &snapshot));
        };
        read(&mut app);
        let mut cache = Cache::new();
        let mut focused_file =
            |app: &Cagents, task: Task<Message>| focused_file(app, card, size, &mut cache, task);
        let open = |path: &str| {
            Message::InspectorSidebar(
                card,
                SidebarAction::OpenChange {
                    key: key.clone(),
                    path: RepoPath::parse(path).unwrap(),
                    area: ChangeArea::Unstaged,
                },
            )
        };
        let escape = || KeyPress::named(keyboard::key::Named::Escape).message(false);
        let row = |path: &str, area| Some((path.to_owned(), area));
        let unstaged = ChangeArea::Unstaged;
        let stage = |path: &str| {
            let staged = std::process::Command::new("/usr/bin/git")
                .env_clear()
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .current_dir(&fixture.root)
                .args(["add", path])
                .status()
                .unwrap();
            assert!(staged.success());
        };

        let task = app.update(open("current.txt"));
        settle(&mut app, task).await;
        assert_eq!(app.workspace.focused(), Some(card));
        assert_shows(&app, card, "current.txt", &DiffBasis::IndexToWorktree);
        let task = app.update(escape());
        assert_eq!(focused_file(&app, task), row("current.txt", unstaged));
        assert!(app.input_focus.reviewed.is_none(), "it returns once");

        // Its change is discarded: with the keyboard in it that is back on
        // the row, once Git has said so, and from anywhere else it stays
        // where it is.
        for held in [false, true] {
            let task = app.update(open("current.txt"));
            settle(&mut app, task).await;
            if held {
                repository_widget::test_support::hold_diff_keyboard(runtime(&app, card));
            }
            git(&fixture, &["checkout", "--", "current.txt"]);
            let refresh = repository_runtime_mut(&mut app, card).refresh_after_mutation(card);
            settle_runtime(&mut app, card, refresh).await;
            assert!(runtime(&app, card).diff_focus_target(card).is_none());
            let offer = app.settle_diff_keyboard();
            assert_eq!(iced::runtime::task::into_stream(offer).is_some(), held);
            assert!(app.input_focus.reviewed.is_some());
            if held {
                let finished = |card| Message::BranchUi(branch_ui::Action::DiffFinished(card));
                drop(app.update(finished(None)));
                assert!(app.input_focus.reviewed.is_some(), "it is elsewhere");
                let task = app.update(finished(Some(card)));
                assert_eq!(focused_file(&app, task), row("current.txt", unstaged));
                assert!(app.input_focus.reviewed.is_none());
            }
            std::fs::write(fixture.root.join("current.txt"), "changed\n").unwrap();
        }

        let task = app.update(open("current.txt"));
        settle(&mut app, task).await;
        stage("current.txt");
        read(&mut app);
        let task = app.update(escape());
        assert_eq!(focused_file(&app, task), row("other.txt", unstaged));

        // Once the pane has read the staging too, it compares what was
        // staged, whose row is under Staged.
        let task = app.update(open("other.txt"));
        settle(&mut app, task).await;
        stage("other.txt");
        read(&mut app);
        let refresh = repository_runtime_mut(&mut app, card).refresh_after_mutation(card);
        settle(&mut app, repository_task(refresh)).await;
        assert_shows(&app, card, "other.txt", &DiffBasis::HeadToIndex);
        let task = app.update(escape());
        assert_eq!(
            focused_file(&app, task),
            row("other.txt", ChangeArea::Staged)
        );

        // Staged while the keyboard is in its text, the change is still on
        // screen to read, so the keyboard stays.
        std::fs::write(fixture.root.join("current.txt"), "again\n").unwrap();
        read(&mut app);
        let task = app.update(open("current.txt"));
        settle(&mut app, task).await;
        assert_shows(&app, card, "current.txt", &DiffBasis::IndexToWorktree);
        assert!(app.input_focus.reviewed.is_some());
        repository_widget::test_support::hold_diff_keyboard(repository_runtime_mut(&mut app, card));
        stage("current.txt");
        read(&mut app);
        let refresh = repository_runtime_mut(&mut app, card).refresh_after_mutation(card);
        settle(&mut app, repository_task(refresh)).await;
        assert_shows(&app, card, "current.txt", &DiffBasis::HeadToIndex);
        assert!(runtime(&app, card).diff_focus_target(card).is_some());
        assert!(app.input_focus.reviewed.is_some(), "it stays in the text");
    }

    /// A search of the worktree's files from a pane's inspector, a match gone
    /// to, and Escape, or asking for the search again, back at the list and
    /// the place in it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn escape_in_a_match_returns_to_the_search_it_was_found_by() {
        use crate::project_search_ui::Action;

        let fixture = Fixture::new().await;
        let (mut app, ids, key) = four_panes_first_focused(&fixture);
        let from = ids[0];
        let CardKind::Terminal(session) = &mut app.card_state_mut(from).unwrap().kind else {
            unreachable!("the fixture's panes are terminals")
        };
        session.launch.working_directory = fixture.root.clone();
        app.open_pane_inspector_now(from);
        assert_eq!(app.sidebar_state.active_worktree(), Some(&key));
        std::fs::write(fixture.root.join("tide.txt"), "low tide\nhigh tide\n").unwrap();

        let task = app.search_files();
        settle(&mut app, task).await;
        let task = app.update(Message::FileSearch(from, Action::Query("tide".into())));
        settle(&mut app, task).await;
        let search = app.file_search_state(from);
        assert_eq!(search.query(), "tide");
        assert_eq!(search.found(1).unwrap().path, Path::new("tide.txt"));
        assert!(search.found(2).is_none() && !search.is_searching());

        let escape = || KeyPress::named(keyboard::key::Named::Escape).message(false);
        for asked in [false, true] {
            let task = app.update(Message::FileSearch(from, Action::Open(1)));
            settle(&mut app, task).await;
            let editor = app.workspace.focused().unwrap();
            assert!(!ids.contains(&editor), "it opened beside the pane");
            let shown = repository_runtime(&app, editor);
            assert_eq!(shown.selected_text().as_deref(), Some("tide"));

            let task = if asked {
                app.search_files()
            } else {
                app.update(escape())
            };
            assert_eq!(app.workspace.focused(), Some(from));
            settle(&mut app, task).await;
            let search = app.file_search_state(from);
            assert_eq!(search.query(), "tide");
            assert!(search.found(1).is_some() && search.chose("tide"));
        }

        let task = app.update(Message::FileSearch(from, Action::Open(1)));
        settle(&mut app, task).await;
        let editor = app.workspace.focused().unwrap();
        for action in [
            palette_ui::Action::OpenGoToLine,
            palette_ui::Action::Query(":1:3".into()),
            palette_ui::Action::Submit,
        ] {
            let task = app.update(Message::Palette(action));
            settle(&mut app, task).await;
        }
        let shown = repository_runtime(&app, editor);
        assert_eq!(shown.caret_status().unwrap().label(), "Ln 1, Col 3");
    }

    /// Escape goes back to the pane a comparison was opened from, but not
    /// into an inspector closed since.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn escape_in_a_comparison_returns_to_the_pane_it_came_from() {
        for closed in [false, true] {
            let fixture = Fixture::new().await;
            let (mut app, ids, key) = four_panes_first_focused(&fixture);
            let CardKind::Terminal(session) = &mut app.card_state_mut(ids[0]).unwrap().kind else {
                unreachable!("the fixture's panes are terminals")
            };
            session.launch.working_directory = fixture.root.clone();
            let source = app.sidebar_model.source_control.clone();
            app.open_pane_inspector_now(ids[0]);
            assert_eq!(app.sidebar_state.active_worktree(), Some(&key));
            app.sidebar_model.source_control = source;

            let task = app.update(Message::InspectorSidebar(
                ids[0],
                SidebarAction::OpenChange {
                    key: key.clone(),
                    path: RepoPath::parse("other.txt").unwrap(),
                    area: ChangeArea::Unstaged,
                },
            ));
            let diff = app.workspace.focused().unwrap();
            assert!(!ids.contains(&diff), "it opened beside the pane");
            settle(&mut app, task).await;
            if closed {
                drop(app.set_pane_inspector_open(ids[0], false));
                app.settle_pane_inspectors();
            }
            let task = app.update(KeyPress::named(keyboard::key::Named::Escape).message(false));
            assert_eq!(
                app.workspace.focused(),
                Some(if closed { diff } else { ids[0] })
            );
            if !closed {
                let row = focused_file(
                    &app,
                    ids[0],
                    iced::Size::new(1200.0, 900.0),
                    &mut cosmic::iced::runtime::user_interface::Cache::new(),
                    task,
                );
                assert_eq!(row, Some(("other.txt".to_owned(), ChangeArea::Unstaged)));
            }
        }
    }

    /// Escape goes back only from the comparison that was opened with the
    /// keyboard and those stepped to from it: not from a file opened in the
    /// same pane since, nor from a comparison something else opened there.
    #[tokio::test]
    async fn only_the_comparison_opened_from_the_panel_returns_to_it() {
        let fixture = Fixture::new().await;
        let (mut app, card) = fixture.app(false, false).await;
        for name in ["current.txt", "other.txt"] {
            std::fs::write(fixture.root.join(name), "changed\n").unwrap();
        }
        let key = bind_sidebar(&mut app, &fixture, card);
        app.open_pane_inspector_now(card);
        let snapshot = RepositoryService::system("git")
            .snapshot_with_options(
                &fixture.root,
                crate::repository::SnapshotOptions::default(),
                &CancellationToken::default(),
            )
            .unwrap();
        app.sidebar_model.source_control = Some(SourceControlModel::ready(key.clone(), &snapshot));
        let path = |name: &str| RepoPath::parse(name).unwrap();
        let area = ChangeArea::Unstaged;
        let open = |name: &str| {
            Message::InspectorSidebar(
                card,
                SidebarAction::OpenChange {
                    key: key.clone(),
                    path: path(name),
                    area,
                },
            )
        };

        let task = app.update(open("current.txt"));
        settle(&mut app, task).await;
        assert_eq!(app.review_opener(card), Some(card));
        let task = app.step_review_file(card, true);
        settle(&mut app, task).await;
        assert_shows(&app, card, "other.txt", &DiffBasis::IndexToWorktree);
        assert_eq!(app.review_opener(card), Some(card), "stepped to");
        // Two presses before the pane shows what the first one opened.
        drop(app.step_review_file(card, false));
        let task = app.step_review_file(card, false);
        settle(&mut app, task).await;
        assert_shows(&app, card, "current.txt", &DiffBasis::IndexToWorktree);
        assert_eq!(app.review_opener(card), Some(card), "stepped to twice");

        for name in ["other.txt", "current.txt"] {
            let task = app.update(open("other.txt"));
            settle(&mut app, task).await;
            assert_eq!(app.review_opener(card), Some(card));
            let task = app.update(Message::Sidebar(SidebarAction::OpenFile {
                key: key.clone(),
                path: path(name),
            }));
            settle(&mut app, task).await;
            assert!(app.return_to_review_row().is_none(), "{name} to edit");
        }

        let task = app.update(open("other.txt"));
        settle(&mut app, task).await;
        let task = app.open_working_change(key.clone(), path("other.txt"), area, Some(card));
        settle(&mut app, task).await;
        assert_shows(&app, card, "other.txt", &DiffBasis::IndexToWorktree);
        assert!(app.return_to_review_row().is_none(), "opened from a chat");
    }

    /// A comparison opened from an edit card goes back to its chat by Escape,
    /// also after stepping to the next file, by going back and by closing it,
    /// and only closing it takes its pane away.
    #[tokio::test]
    async fn a_comparison_opened_from_an_edit_card_goes_back_to_its_chat() {
        use crate::agent::Provider;
        use crate::app::chat_ui::tests::{chat_runtime_mut, live_chat_in};
        use crate::chat::{FileChangeKey, FileChangeSource};
        use crate::repository_widget::Travel;

        let fixture = Fixture::new().await;
        // Before the pane lists what has changed, which going back reads.
        std::fs::write(fixture.root.join("third.txt"), "a third file\n").unwrap();
        git(&fixture, &["add", "third.txt"]);
        git(&fixture, &["commit", "-qm", "third"]);
        for name in ["current.txt", "other.txt", "third.txt"] {
            std::fs::write(fixture.root.join(name), "changed\n").unwrap();
        }
        let (mut app, card) = fixture.app(false, false).await;
        let chat = live_chat_in(&mut app, Provider::Claude, &fixture.root, Some("edits"));
        let target = chat_runtime_mut(&mut app, chat).target;
        let key = bind_sidebar(&mut app, &fixture, card);
        let snapshot = RepositoryService::system("git")
            .snapshot_with_options(
                &fixture.root,
                crate::repository::SnapshotOptions::default(),
                &CancellationToken::default(),
            )
            .unwrap();
        app.sidebar_model.source_control = Some(SourceControlModel::ready(key, &snapshot));
        let open = |app: &mut Cagents| {
            drop(app.update(Message::FocusCard(chat)));
            app.update(Message::ChatUi(chat_ui::Action::OpenEdit(
                target,
                FileChangeKey {
                    source: FileChangeSource::Conversation,
                    path: "current.txt".into(),
                },
                "e1".into(),
                "edit-card.t1.e1.0".into(),
            )))
        };
        let escape = || KeyPress::named(keyboard::key::Named::Escape).message(false);
        let basis = DiffBasis::IndexToWorktree;

        let task = open(&mut app);
        settle(&mut app, task).await;
        let diff = app.workspace.focused().unwrap();
        assert_ne!(diff, chat);
        assert_shows(&app, diff, "current.txt", &basis);
        assert_eq!(app.review_opener(diff), Some(chat));
        assert_eq!(app.row_opener(diff), None, "it doesn't go back by itself");
        drop(app.update(escape()));
        assert_eq!(app.workspace.focused(), Some(chat));
        assert!(app.input_focus.reviewed.is_none(), "it returns once");
        assert_shows(&app, diff, "current.txt", &basis);

        let task = open(&mut app);
        settle(&mut app, task).await;
        assert_eq!(app.workspace.focused(), Some(diff));
        let task = app.step_review_file(diff, true);
        settle(&mut app, task).await;
        assert_shows(&app, diff, "other.txt", &basis);
        drop(app.update(escape()));
        assert_eq!(app.workspace.focused(), Some(chat), "stepped to");

        // Back goes to the comparison stepped from, and from there to the
        // chat, though the pane showed another file earlier.
        let task = open(&mut app);
        settle(&mut app, task).await;
        let task = app.step_review_file(diff, true);
        settle(&mut app, task).await;
        assert!(app.can_travel(Travel::Back));
        let task = app.travel(Travel::Back);
        settle(&mut app, task).await;
        assert_eq!(app.workspace.focused(), Some(diff));
        assert_shows(&app, diff, "current.txt", &basis);
        assert!(app.can_travel(Travel::Back));
        drop(app.travel(Travel::Back));
        assert_eq!(app.workspace.focused(), Some(chat));
        assert_shows(&app, diff, "current.txt", &basis);

        // One who steps on and to the card's own file again goes back through
        // both, and not to the chat from the second visit.
        let task = open(&mut app);
        settle(&mut app, task).await;
        for forward in [true, false] {
            let task = app.step_review_file(diff, forward);
            settle(&mut app, task).await;
        }
        assert_shows(&app, diff, "current.txt", &basis);
        for name in ["other.txt", "current.txt"] {
            let task = app.travel(Travel::Back);
            settle(&mut app, task).await;
            assert_eq!(app.workspace.focused(), Some(diff));
            assert_shows(&app, diff, name, &basis);
        }
        drop(app.travel(Travel::Back));
        assert_eq!(app.workspace.focused(), Some(chat));

        // Escape goes to the chat from part-way back too.
        let task = open(&mut app);
        settle(&mut app, task).await;
        for name in ["other.txt", "third.txt"] {
            let task = app.step_review_file(diff, true);
            settle(&mut app, task).await;
            assert_shows(&app, diff, name, &basis);
        }
        let task = app.travel(Travel::Back);
        settle(&mut app, task).await;
        assert_shows(&app, diff, "other.txt", &basis);
        drop(app.update(escape()));
        assert_eq!(app.workspace.focused(), Some(chat), "part-way back");

        let task = open(&mut app);
        settle(&mut app, task).await;
        drop(app.update(Message::CloseCard(diff)));
        drop(app.update(Message::CommitClose(diff)));
        assert!(!app.card_state(diff).unwrap().existence.is_open());
        assert_eq!(app.workspace.focused(), Some(chat));
        assert!(app.input_focus.reviewed.is_none(), "its card was gone to");

        // One who has carried on in the chat stays where they are.
        type Goes = fn(&mut Cagents, chat_ui::Target);
        let went: [(&str, Goes); 2] = [
            ("scrolled", crate::app::chat_ui::tests::scroll_up),
            ("pressed Send", |app, target| {
                let mode = crate::chat::PromptMode::Send;
                drop(app.update(Message::ChatUi(chat_ui::Action::Submit(target, mode))));
            }),
        ];
        for (name, goes) in went {
            let task = open(&mut app);
            settle(&mut app, task).await;
            let diff = app.workspace.focused().unwrap();
            assert_ne!(diff, chat);
            assert_eq!(app.edit_to_close_to(diff), Some(chat));
            goes(&mut app, target);
            drop(app.update(Message::CloseCard(diff)));
            drop(app.update(Message::CommitClose(diff)));
            assert!(!app.card_state(diff).unwrap().existence.is_open());
            assert_eq!(app.workspace.focused(), Some(chat));
            assert!(
                app.input_focus.reviewed.is_some(),
                "{name}: the chat wasn't brought back to the edit"
            );
        }
    }

    /// A comparison that waited for its worktree's changes to be read goes
    /// back to its edit card too. Closing it leaves a chat its reader carried
    /// on in meanwhile.
    #[tokio::test]
    async fn a_comparison_that_waited_goes_back_to_its_edit_card() {
        use crate::agent::Provider;
        use crate::app::chat_ui::tests::{chat_runtime_mut, live_chat_in, scroll_up};
        use crate::chat::{FileChangeKey, FileChangeSource};

        let fixture = Fixture::new().await;
        std::fs::write(fixture.root.join("current.txt"), "changed\n").unwrap();
        let (mut app, card) = fixture.app(false, false).await;
        let chat = live_chat_in(&mut app, Provider::Claude, &fixture.root, Some("edits"));
        let target = chat_runtime_mut(&mut app, chat).target;
        let key = bind_sidebar(&mut app, &fixture, card);
        let press = |app: &mut Cagents| {
            drop(app.update(Message::FocusCard(chat)));
            app.sidebar_model.source_control = Some(SourceControlModel::loading(key.clone()));
            app.refresh_ui.source_cancel = Some(Default::default());
            drop(app.handle_chat_ui(chat_ui::Action::OpenEdit(
                target,
                FileChangeKey {
                    source: FileChangeSource::Conversation,
                    path: "current.txt".into(),
                },
                "e1".into(),
                "edit-card.t1.e1.0".into(),
            )));
            assert!(app.held_edit_due().is_none());
            assert!(app.input_focus.held_edit.is_some(), "it waits");
            assert_eq!(app.workspace.focused(), Some(chat));
        };
        let release = |app: &mut Cagents| {
            app.refresh_ui.source_cancel = None;
            app.sidebar_model.source_control =
                Some(SourceControlModel::ready(key.clone(), &snapshot(&fixture)));
            assert!(app.held_edit_due().is_some());
            app.open_held_edit()
        };

        press(&mut app);
        let task = release(&mut app);
        settle(&mut app, task).await;
        let diff = app.workspace.focused().unwrap();
        assert_ne!(diff, chat);
        assert_shows(&app, diff, "current.txt", &DiffBasis::IndexToWorktree);
        assert_eq!(app.edit_to_close_to(diff), Some(chat));
        drop(app.update(KeyPress::named(keyboard::key::Named::Escape).message(false)));
        assert_eq!(app.workspace.focused(), Some(chat));
        assert!(app.input_focus.reviewed.is_none(), "it was gone back to");

        press(&mut app);
        scroll_up(&mut app, target);
        let task = release(&mut app);
        settle(&mut app, task).await;
        assert_eq!(app.workspace.focused(), Some(diff));
        assert_eq!(app.edit_to_close_to(diff), None);
        drop(app.update(Message::CloseCard(diff)));
        drop(app.update(Message::CommitClose(diff)));
        assert_eq!(app.workspace.focused(), Some(chat));
        assert!(
            app.input_focus.reviewed.is_some(),
            "the chat was left alone"
        );
    }

    /// Lines of a comparison opened from a chat's Changes panel go to whoever
    /// worked there, and with no one known back to that chat, also after
    /// stepping to the next file. Opened from a change the chat reported, they
    /// go to it at once. A file of an old commit isn't that review.
    #[tokio::test]
    async fn lines_of_a_comparison_go_to_the_chat_it_was_opened_from() {
        use crate::agent::Provider;
        use crate::app::chat_ui::tests::{chat_runtime_mut, live_chat_in};

        const LINES: &str = "About other.txt:1, in the unstaged changes:\n\n```\nchanged\n```\n\n";
        let fixture = Fixture::new().await;
        let (mut app, card) = fixture.app(false, false).await;
        for name in ["current.txt", "other.txt"] {
            std::fs::write(fixture.root.join(name), "changed\n").unwrap();
        }
        let [opener, other] = ["opener", "other"]
            .map(|id| live_chat_in(&mut app, Provider::Claude, &fixture.root, Some(id)));
        let key = bind_sidebar(&mut app, &fixture, card);
        let snapshot = RepositoryService::system("git")
            .snapshot_with_options(
                &fixture.root,
                crate::repository::SnapshotOptions::default(),
                &CancellationToken::default(),
            )
            .unwrap();
        app.sidebar_model.source_control = Some(SourceControlModel::ready(key.clone(), &snapshot));
        let path = |name: &str| RepoPath::parse(name).unwrap();
        let area = ChangeArea::Unstaged;

        let task = app.open_working_change(key.clone(), path("current.txt"), area, Some(opener));
        let diff = app.workspace.focused().unwrap();
        settle(&mut app, task).await;
        assert_shows(&app, diff, "current.txt", &DiffBasis::IndexToWorktree);
        assert_eq!(
            runtime(&app, diff).opened_from,
            Some(repository_widget::OpenedFrom {
                file: "current.txt".into(),
                chat: opener,
                reported: false,
            })
        );
        let task = app.step_review_file(diff, true);
        settle(&mut app, task).await;
        assert_shows(&app, diff, "other.txt", &DiffBasis::IndexToWorktree);
        let writer = chat_runtime_mut(&mut app, other).session.id;
        let answer = |app: &mut Cagents, lines: &str, workers: &[TerminalId]| {
            let (lines, root) = (lines.to_owned(), fixture.root.clone());
            drop(app.put_diff_lines_in_agents_chat(diff, Some(diff), lines, root, workers));
        };
        drop(app.ask_about_lines(diff, LINES.into()));
        assert_eq!(runtime(&app, diff).asking_about[0].opener, Some(opener));
        let more = LINES.replace(":1", ":2");
        drop(app.ask_about_lines(diff, more.clone()));
        let draft = |app: &mut Cagents, chat| chat_runtime_mut(app, chat).unsent_text();
        for chat in [opener, other] {
            assert_eq!(draft(&mut app, chat).trim(), "", "who to ask isn't known");
        }
        answer(&mut app, LINES, &[]);
        assert_eq!(draft(&mut app, opener).trim_end(), LINES.trim_end());
        assert_eq!(draft(&mut app, other).trim(), "");
        answer(&mut app, &more, &[writer]);
        assert_eq!(draft(&mut app, opener).trim_end(), LINES.trim_end());
        assert_eq!(draft(&mut app, other).trim_end(), more.trim_end());
        assert!(runtime(&app, diff).asking_about.is_empty());

        // Another file shown here since says nothing of who to ask.
        let shown = super::repository_runtime_mut(&mut app, diff);
        shown.opened_from.as_mut().unwrap().file = "current.txt".into();
        let third = LINES.replace(":1", ":3");
        drop(app.ask_about_lines(diff, third.clone()));
        assert_eq!(runtime(&app, diff).asking_about[0].opener, None);
        answer(&mut app, &third, &[writer]);

        let file = fixture.root.join("other.txt");
        let task = app.try_open_worktree_diff(opener, &file, None).unwrap();
        let diff = app.workspace.focused().unwrap();
        settle(&mut app, task).await;
        assert_shows(&app, diff, "other.txt", &DiffBasis::IndexToWorktree);
        let fourth = LINES.replace(":1", ":4");
        drop(app.ask_about_lines(diff, fourth.clone()));
        assert!(runtime(&app, diff).asking_about.is_empty());
        assert!(draft(&mut app, opener).contains(fourth.trim_end()));

        // The pane's own panel can go back through the history.
        let commit = DiffBasis::CommitToParent {
            oid: crate::repository::Oid::parse("a".repeat(40)).unwrap(),
            parent: None,
        };
        drop(app.open_committed_file(key.clone(), path("other.txt"), None, commit, Some(diff)));
        assert_eq!(runtime(&app, diff).opened_from, None);

        let task = app.open_working_change(key, path("other.txt"), area, None);
        settle(&mut app, task).await;
        assert_eq!(runtime(&app, diff).opened_from, None);
    }

    /// A diff's header says where its file is among its group's, and its
    /// primary action stages the file and goes on to the next one. After the
    /// last one the pane stays. A file with unsaved edits is saved first,
    /// then staged.
    #[tokio::test]
    async fn the_diff_header_stages_a_file_and_goes_on_to_the_next() {
        let fixture = Fixture::new().await;
        let git = |arguments: &[&str]| {
            let output = std::process::Command::new("/usr/bin/git")
                .env_clear()
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .current_dir(&fixture.root)
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                ])
                .args(arguments)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap()
        };
        for name in ["a.txt", "z.txt"] {
            std::fs::write(fixture.root.join(name), "committed\n").unwrap();
        }
        git(&["add", "a.txt", "z.txt"]);
        git(&["commit", "-qm", "more"]);
        let (mut app, first) = fixture.app(false, false).await;
        for name in ["a.txt", "current.txt", "other.txt", "z.txt"] {
            std::fs::write(fixture.root.join(name), "changed\n").unwrap();
        }
        let key = bind_sidebar(&mut app, &fixture, first);
        let read = |app: &mut Cagents| {
            let snapshot = RepositoryService::system("git")
                .snapshot_with_options(
                    &fixture.root,
                    crate::repository::SnapshotOptions::default(),
                    &CancellationToken::default(),
                )
                .unwrap();
            app.sidebar_model.source_control =
                Some(SourceControlModel::ready(key.clone(), &snapshot));
        };
        read(&mut app);
        // `settle`, also finishing the Git mutations the header starts.
        async fn finish(app: &mut Cagents, task: Task<Message>) {
            tokio::time::timeout(Duration::from_secs(10), async {
                let mut pending = VecDeque::from([task]);
                while let Some(task) = pending.pop_front() {
                    let Some(mut stream) = iced::runtime::task::into_stream(task) else {
                        continue;
                    };
                    while let Some(action) = stream.next().await {
                        if let iced::runtime::Action::Output(cosmic::Action::App(
                            message @ (Message::Repository(_)
                            | Message::SourceControlMutated { .. }),
                        )) = action
                        {
                            pending.push_back(app.update(message));
                        }
                    }
                }
            })
            .await
            .expect("the stage and the loads it starts finish");
        }
        let staged = || git(&["diff", "--cached", "--name-only"]);
        let unstaged = DiffBasis::IndexToWorktree;

        let task = open_change(&mut app, &key, "current.txt", ChangeArea::Unstaged);
        settle(&mut app, task).await;
        let card = app.workspace.focused().unwrap();
        let chords = crate::shortcut_hints::EditorChords::default();
        let review = app.diff_review(card, &chords);
        let stepper = review.stepper.unwrap();
        assert_eq!(stepper.position, "2 of 4 unstaged");
        assert!(stepper.previous.is_some() && stepper.next.is_some());
        let action = review.action.unwrap();
        assert_eq!(action.label, "Stage file");
        assert!(action.message.is_some(), "{:?}", action.disabled_reason);

        let task = app.update(Message::ReviewFinishFile { card });
        finish(&mut app, task).await;
        assert_eq!(staged(), "current.txt\n");
        assert_eq!(app.workspace.focused(), Some(card), "the same pane goes on");
        assert_shows(&app, card, "other.txt", &unstaged);
        read(&mut app);
        assert_eq!(
            app.diff_review(card, &chords).stepper.unwrap().position,
            "2 of 3 unstaged"
        );
        // The second press of a double click is not one for the next file.
        app.review_advanced = Some(Instant::now());
        let task = app.update(Message::ReviewFinishFile { card });
        finish(&mut app, task).await;
        assert_eq!(staged(), "current.txt\n");

        // After the last file the pane stays on it, with nothing to unstage
        // where the person has just pressed, and the skipped ones behind it.
        let task = app.update(Message::ReviewStepFile {
            card,
            forward: true,
        });
        settle(&mut app, task).await;
        assert_shows(&app, card, "z.txt", &unstaged);
        let task = app.update(Message::ReviewFinishFile { card });
        finish(&mut app, task).await;
        assert_eq!(staged(), "current.txt\nz.txt\n");
        read(&mut app);
        assert_shows(&app, card, "z.txt", &unstaged);
        let review = app.diff_review(card, &chords);
        let stepper = review.stepper.unwrap();
        assert_eq!(stepper.position, "2 unstaged");
        assert!(stepper.next.is_none() && stepper.previous.is_some());
        let action = review.action.unwrap();
        assert_eq!(action.label, "Stage file");
        assert!(action.message.is_none());
        let task = app.update(Message::ReviewStepFile {
            card,
            forward: false,
        });
        settle(&mut app, task).await;
        assert_shows(&app, card, "other.txt", &unstaged);

        // Unsaved edits are saved, then staged.
        edit_in_editor(&mut app, card).await;
        let task = app.update(Message::Repository(RepositoryAction::ApplySourceSurface {
            card,
            diff: true,
        }));
        settle(&mut app, task).await;
        let review = app.diff_review(card, &chords);
        assert!(
            review.stepper.unwrap().next.is_none(),
            "unsaved edits keep the pane on its file"
        );
        let action = review.action.unwrap();
        assert_eq!(action.label, "Save and stage");
        assert!(action.message.is_some(), "{:?}", action.disabled_reason);
        let task = app.update(Message::ReviewFinishFile { card });
        finish(&mut app, task).await;
        assert!(!runtime(&app, card).is_dirty());
        assert_eq!(staged(), "current.txt\nother.txt\nz.txt\n");
        assert_eq!(
            git(&["show", ":other.txt"]),
            std::fs::read_to_string(fixture.root.join("other.txt")).unwrap(),
            "the saved edits are what is staged"
        );
        assert_shows(&app, card, "other.txt", &unstaged);

        // Nothing is staged before its comparison is on screen.
        read(&mut app);
        let load = app.update(Message::ReviewStepFile {
            card,
            forward: false,
        });
        assert!(
            app.diff_review(card, &chords)
                .action
                .unwrap()
                .message
                .is_none()
        );
        drop(app.update(Message::ReviewFinishFile { card }));
        settle(&mut app, load).await;
        assert_shows(&app, card, "a.txt", &unstaged);
        assert!(!staged().contains("a.txt"));
        assert!(
            app.diff_review(card, &chords)
                .action
                .unwrap()
                .message
                .is_some()
        );

        // After the last changed file come the new ones. Held down, the
        // chord goes through none of them.
        std::fs::write(fixture.root.join("new.txt"), "new\n").unwrap();
        read(&mut app);
        let mut chord = KeyPress::character("S")
            .modifiers(keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT);
        chord.repeat = true;
        let task = app.update(chord.message(false));
        finish(&mut app, task).await;
        assert!(!staged().contains("a.txt"));
        app.review_advanced = None;
        let task = app.update(Message::ReviewFinishFile { card });
        finish(&mut app, task).await;
        assert!(staged().contains("a.txt"));
        assert_shows(&app, card, "new.txt", &unstaged);
        read(&mut app);
        let stepper = app.diff_review(card, &chords).stepper.unwrap();
        assert_eq!(stepper.position, "1 of 1 untracked");

        // A save refused because an agent has rewritten the file doesn't
        // stage what the agent wrote.
        edit_in_editor(&mut app, card).await;
        let task = app.update(Message::Repository(RepositoryAction::ApplySourceSurface {
            card,
            diff: true,
        }));
        settle(&mut app, task).await;
        std::fs::write(fixture.root.join("new.txt"), "an agent's\n").unwrap();
        app.review_advanced = None;
        let task = app.update(Message::ReviewFinishFile { card });
        finish(&mut app, task).await;
        assert!(runtime(&app, card).has_save_conflict());
        assert!(runtime(&app, card).is_dirty());
        assert!(!staged().contains("new.txt"));
        let action = app.diff_review(card, &chords).action.unwrap();
        assert_eq!(action.label, "Save and stage");
        assert!(action.message.is_none());
    }

    /// A focused diff pane in Worktree B keeps its Stage/Unstage button, file
    /// stepper, `Ctrl+Shift+S`, and stepping even while another pane's
    /// inspector is open on Worktree A — both when the diff pane's own
    /// inspector is closed (so Worktree B binds primary while Worktree A stays
    /// live in `inspector_sources`) and when Worktree B is held in
    /// `inspector_sources` behind Worktree A.
    #[tokio::test]
    async fn focused_diff_keeps_review_controls_with_another_worktrees_inspector_open() {
        let fixture_a = Fixture::new().await;
        let fixture_b = Fixture::new().await;
        for name in ["current.txt", "other.txt"] {
            std::fs::write(fixture_b.root.join(name), "changed\n").unwrap();
        }
        std::fs::write(fixture_b.root.join("new.txt"), "untracked\n").unwrap();

        let (mut app, diff_pane) = fixture_b.app(false, false).await;
        let project = runtime(&app, diff_pane).descriptor.project;

        let mut pane_a = terminal_card_state();
        pane_a.width_fraction = 0.5;
        if let CardKind::Terminal(session) = &mut pane_a.kind {
            session.launch.working_directory = fixture_a.root.clone();
        }
        let pane_a_id = pane_a.id;
        let mut pane_b = app.card_state(diff_pane).unwrap().clone();
        pane_b.width_fraction = 0.5;
        install_workspace(&mut app, [pane_a, pane_b], Some(diff_pane));
        app.cards.insert(pane_a_id, CardRuntime::Loading);
        app.index_cards();
        drop(app.workspace.resize_viewport(1800.0));

        app.sidebar_model = SidebarModel::ready(
            sidebar::SidebarMode::Expanded,
            vec![SidebarProject::new(
                project,
                RepositoryId::new(),
                "two worktrees".into(),
                fixture_a.root.join(".git"),
                vec![
                    SidebarWorktree::from_durable(
                        WorktreeId::new(),
                        fixture_a.root.clone(),
                        Some("main".into()),
                    ),
                    SidebarWorktree::from_durable(
                        WorktreeId::new(),
                        fixture_b.root.clone(),
                        Some("feature".into()),
                    ),
                ],
                Vec::new(),
            )],
        );
        let key_a = app.sidebar_model.worktree_at(&fixture_a.root).unwrap();
        let key_b = app.sidebar_model.worktree_at(&fixture_b.root).unwrap();

        // Pane 1 (Worktree A) has its inspector open; focused Pane 2 (Worktree
        // B) has its inspector closed.
        app.context_sections
            .set_open(context_sections::Section::Workspace, true);
        app.open_pane_inspector_now(pane_a_id);
        drop(app.workspace.focus(diff_pane));
        app.sync_pane_inspectors();
        drop(app.rebind_source_control());

        assert!(app.pane_inspectors.is_open(pane_a_id));
        assert!(!app.pane_inspectors.is_open(diff_pane));
        assert_eq!(
            app.inspector_panel_pin().as_deref(),
            Some(fixture_b.root.as_path()),
            "focused diff pane binds its own listed worktree"
        );
        assert_eq!(app.sidebar_state.active_worktree(), Some(&key_b));
        assert!(
            app.inspector_sources.entries.contains_key(&key_a),
            "Worktree A's open inspector stays live in inspector_sources"
        );

        let snap_a = snapshot(&fixture_a);
        let snap_b = snapshot(&fixture_b);
        app.sidebar_model.source_control = Some(SourceControlModel::ready(key_b.clone(), &snap_b));
        app.inspector_sources.entries.insert(
            key_a.clone(),
            source_control_ui::SecondarySource {
                model: SourceControlModel::ready(key_a.clone(), &snap_a),
                generation: 1,
                cancel: None,
                dirty: false,
                read_for: None,
            },
        );

        async fn finish(app: &mut Cagents, task: Task<Message>) {
            tokio::time::timeout(Duration::from_secs(10), async {
                let mut pending = VecDeque::from([task]);
                while let Some(task) = pending.pop_front() {
                    let Some(mut stream) = iced::runtime::task::into_stream(task) else {
                        continue;
                    };
                    while let Some(action) = stream.next().await {
                        if let iced::runtime::Action::Output(cosmic::Action::App(
                            message @ (Message::Repository(_)
                            | Message::SourceControlMutated { .. }),
                        )) = action
                        {
                            pending.push_back(app.update(message));
                        }
                    }
                }
            })
            .await
            .expect("the stage and the loads it starts finish");
        }

        let task = open_change(&mut app, &key_b, "current.txt", ChangeArea::Unstaged);
        settle(&mut app, task).await;
        assert_eq!(app.workspace.focused(), Some(diff_pane));
        assert_shows(&app, diff_pane, "current.txt", &DiffBasis::IndexToWorktree);

        let chords = crate::shortcut_hints::EditorChords::default();
        assert!(app.finishes_file(diff_pane));
        let review = app.diff_review(diff_pane, &chords);
        assert!(
            review
                .action
                .as_ref()
                .is_some_and(|action| action.message.is_some()),
            "focused diff pane keeps its Stage button while Worktree A's inspector is open"
        );
        assert_eq!(review.stepper.as_ref().unwrap().position, "1 of 2 unstaged");

        // Ctrl+Shift+S stages current.txt and advances to other.txt.
        let chord = KeyPress::character("S")
            .modifiers(keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT);
        let task = app.update(chord.message(false));
        finish(&mut app, task).await;
        assert_eq!(
            git(&fixture_b, &["diff", "--cached", "--name-only"]),
            "current.txt"
        );
        assert_shows(&app, diff_pane, "other.txt", &DiffBasis::IndexToWorktree);
        app.sidebar_model.source_control = Some(SourceControlModel::ready(
            key_b.clone(),
            &snapshot(&fixture_b),
        ));

        // Step forward from Unstaged into Untracked.
        let task = app.step_review_file(diff_pane, true);
        settle(&mut app, task).await;
        assert_shows(&app, diff_pane, "new.txt", &DiffBasis::IndexToWorktree);

        // Secondary-inspector case: open Pane 2's inspector and focus Pane 1
        // so Worktree A becomes primary and Worktree B moves into
        // `inspector_sources`.
        app.open_pane_inspector_now(diff_pane);
        drop(app.workspace.focus(pane_a_id));
        app.sync_pane_inspectors();
        drop(app.rebind_source_control());
        assert_eq!(app.sidebar_state.active_worktree(), Some(&key_a));
        assert!(
            app.sidebar_model
                .source_control
                .as_ref()
                .is_some_and(|source| source.key == key_a)
        );
        assert!(app.inspector_sources.entries.contains_key(&key_b));

        assert!(app.finishes_file(diff_pane));
        let review = app.diff_review(diff_pane, &chords);
        assert!(
            review
                .action
                .as_ref()
                .is_some_and(|action| action.message.is_some()),
            "diff review action stays enabled when Worktree B is in inspector_sources"
        );
        let stepper = review.stepper.as_ref().unwrap();
        assert_eq!(stepper.position, "1 of 1 untracked");
        assert!(stepper.previous.is_some());

        // Step backward from Untracked -> Unstaged via secondary `review_neighbor`.
        let task = app.step_review_file(diff_pane, false);
        settle(&mut app, task).await;
        assert_shows(&app, diff_pane, "other.txt", &DiffBasis::IndexToWorktree);
        assert_eq!(position(&app, diff_pane), "1 of 1 unstaged");

        // Re-focus Pane 1 so Worktree B is again secondary in `inspector_sources`,
        // then confirm `finish_review_file` starts staging Worktree B.
        drop(app.workspace.focus(pane_a_id));
        app.sync_pane_inspectors();
        drop(app.rebind_source_control());
        assert_eq!(app.sidebar_state.active_worktree(), Some(&key_a));
        assert!(app.inspector_sources.entries.contains_key(&key_b));
        app.review_advanced = None;
        let _task = app.finish_review_file(diff_pane);
        assert!(
            app.source_control_mutations.contains_key(&fixture_b.root),
            "staging from a diff pane whose worktree is in inspector_sources must start the mutation"
        );
    }

    /// Saving a file in Worktree B while Worktree A is primary and Worktree B
    /// is held in `inspector_sources` triggers a reload of Worktree B's
    /// secondary inspector without reloading Worktree A.
    #[tokio::test]
    async fn saving_in_secondary_inspector_worktree_reloads_secondary_source_control() {
        let fixture_a = Fixture::new().await;
        let fixture_b = Fixture::new().await;
        let (mut app, editor_pane) = fixture_b.app(true, false).await;
        let project = runtime(&app, editor_pane).descriptor.project;
        edit(&mut app, editor_pane);

        let mut pane_a = terminal_card_state();
        pane_a.width_fraction = 0.5;
        if let CardKind::Terminal(session) = &mut pane_a.kind {
            session.launch.working_directory = fixture_a.root.clone();
        }
        let pane_a_id = pane_a.id;
        let mut pane_b = app.card_state(editor_pane).unwrap().clone();
        pane_b.width_fraction = 0.5;
        install_workspace(&mut app, [pane_a, pane_b], Some(pane_a_id));
        app.cards.insert(pane_a_id, CardRuntime::Loading);
        app.index_cards();
        drop(app.workspace.resize_viewport(1800.0));

        app.sidebar_model = SidebarModel::ready(
            sidebar::SidebarMode::Expanded,
            vec![SidebarProject::new(
                project,
                RepositoryId::new(),
                "two worktrees".into(),
                fixture_a.root.join(".git"),
                vec![
                    SidebarWorktree::from_durable(
                        WorktreeId::new(),
                        fixture_a.root.clone(),
                        Some("main".into()),
                    ),
                    SidebarWorktree::from_durable(
                        WorktreeId::new(),
                        fixture_b.root.clone(),
                        Some("feature".into()),
                    ),
                ],
                Vec::new(),
            )],
        );
        let key_a = app.sidebar_model.worktree_at(&fixture_a.root).unwrap();
        let key_b = app.sidebar_model.worktree_at(&fixture_b.root).unwrap();

        app.context_sections
            .set_open(context_sections::Section::Workspace, true);
        app.open_pane_inspector_now(pane_a_id);
        app.open_pane_inspector_now(editor_pane);
        drop(app.workspace.focus(pane_a_id));
        app.sync_pane_inspectors();
        drop(app.rebind_source_control());
        assert_eq!(app.sidebar_state.active_worktree(), Some(&key_a));
        assert!(app.inspector_sources.entries.contains_key(&key_b));

        let snap_a = snapshot(&fixture_a);
        let snap_b = snapshot(&fixture_b);
        app.sidebar_model.source_control = Some(SourceControlModel::ready(key_a.clone(), &snap_a));
        let secondary_gen = app.inspector_sources.next_generation();
        app.inspector_sources.entries.insert(
            key_b.clone(),
            source_control_ui::SecondarySource {
                model: SourceControlModel::ready(key_b.clone(), &snap_b),
                generation: secondary_gen,
                cancel: None,
                dirty: false,
                read_for: None,
            },
        );
        let primary_gen = app.refresh_ui.source_generation;

        let save = app.update(Message::Repository(RepositoryAction::Save {
            card: editor_pane,
            overwrite: false,
        }));
        settle(&mut app, save).await;

        assert!(!runtime(&app, editor_pane).is_dirty());
        let entry = &app.inspector_sources.entries[&key_b];
        assert!(
            entry.generation > secondary_gen,
            "saving in Worktree B must reload Worktree B's secondary inspector"
        );
        assert!(entry.cancel.is_some());
        assert!(entry.model.is_reloading());
        assert_eq!(
            app.refresh_ui.source_generation, primary_gen,
            "saving in Worktree B must not reload primary Worktree A"
        );
    }

    /// The palette goes to the line a query names, and back undoes it.
    #[tokio::test]
    async fn a_line_named_in_the_palette_is_gone_to_and_back_from() {
        let fixture = Fixture::new().await;
        let (mut app, first) = fixture.app(false, false).await;
        let key = bind_sidebar(&mut app, &fixture, first);
        let task = open_file(&mut app, &key, "current.txt");
        settle(&mut app, task).await;
        let card = app.workspace.focused().unwrap();
        let caret = |app: &Cagents| runtime(app, card).caret_status().unwrap().label();
        assert!(!app.can_travel(repository_widget::Travel::Back));
        for action in [
            palette_ui::Action::OpenGoToLine,
            palette_ui::Action::Query(":42:3".into()),
            palette_ui::Action::Submit,
        ] {
            let task = app.update(Message::Palette(action));
            settle(&mut app, task).await;
        }
        assert_eq!(caret(&app), "Ln 42, Col 3");
        let task = app.travel(repository_widget::Travel::Back);
        settle(&mut app, task).await;
        assert_eq!(caret(&app), "Ln 1, Col 1");
        // As the mouse's forward button does.
        let task = app.update(Message::Travel(repository_widget::Travel::Forward));
        settle(&mut app, task).await;
        assert_eq!(caret(&app), "Ln 42, Col 3");
        // A compiler's line names the file, and no other file's does.
        assert!(app.palette_line_result("./current.txt:7:2:").is_some());
        assert!(app.palette_line_result("other.txt:7").is_none());
    }

    /// Four panes, none of them a repository browser, with the first focused
    /// and Source control bound to the fixture worktree showing other.txt
    /// modified.
    fn four_panes_first_focused(fixture: &Fixture) -> (Cagents, Vec<CardId>, ActiveWorktreeKey) {
        let mut app = context_inspector_test_app(false);
        let cards: Vec<CardState> = (0..4).map(|_| terminal_card_state()).collect();
        let ids: Vec<CardId> = cards.iter().map(|card| card.id).collect();
        install_workspace(&mut app, cards, Some(ids[0]));
        for id in &ids {
            app.cards.insert(*id, CardRuntime::Loading);
        }
        assert_eq!(app.workspace.focused(), Some(ids[0]));
        let project = ProjectId::new();
        app.sidebar_model = SidebarModel::ready(
            sidebar::SidebarMode::Expanded,
            vec![SidebarProject::new(
                project,
                RepositoryId::new(),
                "placement fixture".into(),
                fixture.root.join(".git"),
                vec![SidebarWorktree::from_durable(
                    WorktreeId::new(),
                    fixture.root.clone(),
                    None,
                )],
                Vec::new(),
            )],
        );
        assert!(app.sidebar_state.sync_active_worktree(
            &app.sidebar_model,
            &sidebar::SidebarFocus::Repository {
                worktree: fixture.root.clone(),
            },
        ));
        let key = app.sidebar_state.active_worktree().unwrap().clone();
        std::fs::write(fixture.root.join("other.txt"), "changed on disk\n").unwrap();
        let snapshot = RepositoryService::system("git")
            .snapshot_with_options(
                &fixture.root,
                crate::repository::SnapshotOptions::default(),
                &CancellationToken::default(),
            )
            .unwrap();
        app.sidebar_model.source_control = Some(SourceControlModel::ready(key.clone(), &snapshot));
        (app, ids, key)
    }

    /// The pane at `index` in the strip and in the saved cards.
    fn pane_at(app: &Cagents, index: usize) -> (CardId, CardId) {
        (
            app.workspace.order().nth(index).unwrap(),
            app.durable.cards[index].id,
        )
    }

    /// A file opened from the first of four panes's Source control opens as
    /// the second pane, beside the pane it was opened from, not as the fifth
    /// at the far end of the strip.
    #[tokio::test]
    async fn source_control_opens_a_new_pane_beside_the_pane_it_came_from() {
        let fixture = Fixture::new().await;
        let (mut app, ids, key) = four_panes_first_focused(&fixture);

        let task = open_change(&mut app, &key, "other.txt", ChangeArea::Unstaged);
        let opened = app.workspace.focused().unwrap();
        settle(&mut app, task).await;
        assert!(!ids.contains(&opened), "a new pane opened");
        assert_eq!(pane_at(&app, 1), (opened, opened));
        assert_eq!(
            app.workspace.order().collect::<Vec<_>>(),
            [ids[0], opened, ids[1], ids[2], ids[3]]
        );
        assert_shows(&app, opened, "other.txt", &DiffBasis::IndexToWorktree);

        // The same file again reuses that pane rather than opening another.
        drop(app.update(Message::FocusCard(ids[2])));
        let task = open_file(&mut app, &key, "other.txt");
        settle(&mut app, task).await;
        assert_eq!(app.workspace.focused(), Some(opened));
        assert_eq!(app.workspace.cards().len(), 5);
    }

    /// A Files row opened while a later pane is focused goes after that pane,
    /// and a pull request pane takes the same placement.
    #[tokio::test]
    async fn files_rows_and_pull_requests_open_beside_the_focused_pane() {
        let fixture = Fixture::new().await;
        let (mut app, ids, key) = four_panes_first_focused(&fixture);
        drop(app.update(Message::FocusCard(ids[2])));

        let task = open_file(&mut app, &key, "current.txt");
        let opened = app.workspace.focused().unwrap();
        settle(&mut app, task).await;
        assert_eq!(pane_at(&app, 3), (opened, opened));

        drop(app.update(Message::FocusCard(ids[0])));
        let (review, _) = app.add_pull_requests_card(fixture.root.clone());
        assert_eq!(pane_at(&app, 1), (review, review));
        assert_eq!(
            app.workspace.order().collect::<Vec<_>>(),
            [ids[0], review, ids[1], ids[2], opened, ids[3]]
        );
    }

    /// Files rows take the same route, parked until the chosen browser's
    /// file list lands.
    #[tokio::test]
    async fn files_rows_skip_browsers_that_refuse_navigation() {
        let fixture = Fixture::new().await;
        let (mut app, first, second, key) = dirty_first_browser(&fixture).await;

        let task = open_file(&mut app, &key, "other.txt");
        settle(&mut app, task).await;
        assert_eq!(app.workspace.focused(), Some(second));
        assert_eq!(
            runtime(&app, second).selected_path(),
            Some(Path::new("other.txt"))
        );
        assert!(runtime(&app, first).is_dirty());

        // A row for the file a browser is editing focuses those edits.
        let task = open_file(&mut app, &key, "current.txt");
        settle(&mut app, task).await;
        assert_eq!(app.workspace.focused(), Some(first));
        assert!(app.pending_panel_open.is_none());
        assert_eq!(app.repository_browsers(&fixture.root).count(), 2);

        // With every browser refusing navigation, the row opens a new one.
        edit_in_editor(&mut app, second).await;
        let task = open_file(&mut app, &key, "new.txt");
        let third = app.workspace.focused().unwrap();
        settle(&mut app, task).await;
        assert_eq!(
            app.repository_browsers(&fixture.root).collect::<Vec<_>>(),
            [first, second, third]
        );
        assert_eq!(
            runtime(&app, third).selected_path(),
            Some(Path::new("new.txt"))
        );
        for card in [first, second] {
            assert!(runtime(&app, card).is_dirty());
        }
    }

    /// A pane opened through a path that is not canonical, such as a file
    /// link through a symlink, still counts as editing the file.
    #[test]
    fn same_file_sees_through_a_non_canonical_path() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("real")).unwrap();
        std::fs::write(root.join("real/file.txt"), "").unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("alias")).unwrap();
        assert!(super::super::same_file(
            &root.join("alias/file.txt"),
            &root.join("real/file.txt")
        ));
        std::fs::write(root.join("real/other.txt"), "").unwrap();
        assert!(!super::super::same_file(
            &root.join("alias/other.txt"),
            &root.join("real/file.txt")
        ));
    }

    /// History and branch rows open committed comparisons through the same
    /// route.
    #[tokio::test]
    async fn committed_files_skip_browsers_that_refuse_navigation() {
        let fixture = Fixture::new().await;
        let (mut app, first, second, key) = dirty_first_browser(&fixture).await;
        let head = std::process::Command::new("/usr/bin/git")
            .current_dir(&fixture.root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        let head =
            crate::repository::Oid::parse_object(String::from_utf8(head.stdout).unwrap().trim())
                .unwrap();
        let basis = DiffBasis::CommitToParent {
            oid: head,
            parent: None,
        };

        let task = app.open_committed_file(
            key.clone(),
            RepoPath::parse("other.txt").unwrap(),
            None,
            basis.clone(),
            app.panel_opener(),
        );
        settle(&mut app, task).await;
        assert_eq!(app.workspace.focused(), Some(second));
        assert_shows(&app, second, "other.txt", &basis);
        assert!(runtime(&app, first).is_dirty());

        // The edited file's own commit shows in its browser, beside the
        // buffer.
        drop(app.update(Message::FocusCard(second)));
        let task = app.open_committed_file(
            key.clone(),
            RepoPath::parse("current.txt").unwrap(),
            None,
            basis.clone(),
            app.panel_opener(),
        );
        settle(&mut app, task).await;
        assert_eq!(app.workspace.focused(), Some(first));
        assert_shows(&app, first, "current.txt", &basis);
        assert!(runtime(&app, first).is_dirty());

        // A rename cannot be compared beside the buffer. The browser keeps
        // its edits, and the notice says what to do.
        let task = app.update(Message::Repository(RepositoryAction::ApplySourceSurface {
            card: first,
            diff: false,
        }));
        settle(&mut app, task).await;
        drop(app.update(Message::FocusCard(second)));
        app.status = None;
        let task = app.open_committed_file(
            key.clone(),
            RepoPath::parse("current.txt").unwrap(),
            Some(RepoPath::parse("previous.txt").unwrap()),
            basis,
            app.panel_opener(),
        );
        settle(&mut app, task).await;
        assert_eq!(app.workspace.focused(), Some(first));
        assert!(!runtime(&app, first).shows_diff());
        assert!(runtime(&app, first).is_dirty());
        // Told where the person looks for an answer to the click, not in
        // Notices alone (#9024).
        let refusal = app.status.take().unwrap();
        assert_eq!(
            refusal.message,
            "Save or discard your changes to current.txt to open this comparison"
        );
        app.notices.record(refusal);
        assert_eq!(
            app.notice_row_says().map(|(words, ..)| words).as_deref(),
            Some("Save or discard your changes to current.txt to open this comparison")
        );
        assert_eq!(app.repository_browsers(&fixture.root).count(), 2);
    }

    #[tokio::test]
    async fn browser_clone_loads_live_file_and_independent_navigation() {
        let fixture = Fixture::new().await;
        let (mut app, source) = fixture.app(true, false).await;
        let source_runtime = runtime(&app, source) as *const RepositoryRuntime;
        let expected = runtime(&app, source).navigation().unwrap();
        let editor = expected.editor.unwrap();
        assert_eq!(editor.caret.line, 80);
        assert_eq!(editor.selection.unwrap().line, 79);
        assert_eq!(editor.scroll_line, 70);
        assert_eq!(editor.scroll_vertical, 2.5);
        assert_eq!(editor.scroll_horizontal, 7.0);
        let mut stale = expected.clone();
        stale.selected_file = Some("other.txt".into());
        stale.editor = None;
        Arc::make_mut(&mut app.durable)
            .repository_navigation
            .insert(source, stale);
        assert_ne!(app.durable.repository_navigation[&source], expected);

        let task = app.clone_focused_pane();
        let clone = app.workspace.focused().unwrap();
        assert_ne!(clone, source);
        settle(&mut app, task).await;
        assert_eq!(app.workspace.focused(), Some(clone));
        assert_eq!(
            runtime(&app, clone).editor_text(),
            Some(fixture.text.clone())
        );
        assert_eq!(runtime(&app, clone).navigation(), Some(expected.clone()));
        assert_eq!(runtime(&app, source).navigation(), Some(expected.clone()));
        assert_eq!(
            runtime(&app, source).editor_text(),
            Some(fixture.text.clone())
        );
        assert_eq!(
            runtime(&app, source) as *const RepositoryRuntime,
            source_runtime
        );
        for card in [source, clone] {
            assert!(runtime(&app, card).descriptor.selected_file.is_none());
            assert!(matches!(&app.card_state(card).unwrap().kind,
                CardKind::Repository(view) if view.selected_file.is_none()));
            assert!(!runtime(&app, card).is_dirty());
        }

        // Drive the sidebar row, not a card-addressed repository action:
        // the sidebar must choose the focused clone rather than the first
        // browser, which is still the source.
        let key = bind_sidebar(&mut app, &fixture, clone);
        let project = runtime(&app, clone).descriptor.project;
        assert_eq!(app.repository_browsers(&fixture.root).next(), Some(source));
        let other = Path::new("other.txt");
        assert_eq!(
            app.repository_panel_destination(&fixture.root, other, Some(clone)),
            Some(clone)
        );
        let task = app.update(Message::Sidebar(SidebarAction::OpenFile {
            key,
            path: RepoPath::parse("other.txt").unwrap(),
        }));
        settle(&mut app, task).await;
        assert_eq!(
            runtime(&app, clone).selected_path(),
            Some(Path::new("other.txt"))
        );
        assert_eq!(
            runtime(&app, clone).editor_text().as_deref(),
            Some("a different file\n")
        );
        assert_eq!(runtime(&app, source).navigation(), Some(expected));
        assert_eq!(
            runtime(&app, source).editor_text(),
            Some(fixture.text.clone())
        );

        // An ineligible opener takes the browser after it, never the first
        // browser further back in the strip: here there is none, so a new
        // one opens beside it. None of these cases may retarget a fixed file
        // or a pane belonging to another worktree/channel.
        let falls_through = |app: &Cagents, case: &str| {
            assert_eq!(
                app.repository_panel_destination(&fixture.root, other, Some(clone)),
                None,
                "{case}"
            );
            assert_eq!(
                app.repository_panel_destination(&fixture.root, other, Some(source)),
                Some(source),
                "{case}"
            );
        };
        let eligible = app.card_state(clone).unwrap().clone();
        for fixed_file in [true, false] {
            let CardKind::Repository(view) = &mut app.card_state_mut(clone).unwrap().kind else {
                panic!("repository clone");
            };
            if fixed_file {
                view.selected_file = Some("other.txt".into());
            } else {
                view.worktree = fixture.root.join("different-worktree");
            }
            falls_through(
                &app,
                if fixed_file {
                    "fixed file"
                } else {
                    "other worktree"
                },
            );
            *app.card_state_mut(clone).unwrap() = eligible.clone();
        }
        app.card_state_mut(clone).unwrap().kind = CardKind::Settings;
        falls_through(&app, "settings pane");
        *app.card_state_mut(clone).unwrap() = eligible.clone();
        app.card_state_mut(clone).unwrap().existence = crate::model::Existence::Closing {
            operation_id: crate::model::OperationId::new(),
        };
        falls_through(&app, "closing pane");
        *app.card_state_mut(clone).unwrap() = eligible.clone();
        Arc::make_mut(&mut app.durable)
            .channels
            .push(ProjectChannel {
                id: ChannelId::new(),
                project_id: project,
                title: "other channel".into(),
                title_source: Default::default(),
                ordinal: 0,
                shared: false,
                cards: vec![clone],
                focused: Some(clone),
                checkout: None,
            });
        falls_through(&app, "other channel");
        Arc::make_mut(&mut app.durable).channels.pop();
        let position = app
            .durable
            .cards
            .iter()
            .position(|card| card.id == clone)
            .unwrap();
        Arc::make_mut(&mut app.durable).cards.remove(position);
        assert_eq!(app.workspace.focused(), Some(clone));
        falls_through(&app, "removed card");
        Arc::make_mut(&mut app.durable)
            .cards
            .insert(position, eligible);

        // Cloning location must not move or share the source's unsaved
        // buffer and navigation fence. It does not clone unsaved bytes.
        drop(app.update(Message::FocusCard(source)));
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card: source,
                action: repository_widget::EditorAction::Edit(
                    repository_widget::EditorEdit::Insert('!'),
                ),
            })),
        );
        let dirty_text = runtime(&app, source).editor_text();
        let dirty_navigation = runtime(&app, source).navigation();
        assert!(runtime(&app, source).is_dirty());
        assert!(runtime(&app, source).blocks_navigation());
        let task = app.clone_focused_pane();
        let independent = app.workspace.focused().unwrap();
        settle(&mut app, task).await;
        assert_ne!(independent, source);
        assert_eq!(runtime(&app, independent).editor_text(), Some(fixture.text));
        assert!(!runtime(&app, independent).is_dirty());
        assert_eq!(runtime(&app, source).editor_text(), dirty_text);
        assert_eq!(runtime(&app, source).navigation(), dirty_navigation);
        assert_eq!(
            runtime(&app, source) as *const RepositoryRuntime,
            source_runtime
        );
        assert!(runtime(&app, source).is_dirty());
        assert!(runtime(&app, source).blocks_navigation());
    }

    #[tokio::test]
    async fn clone_keeps_empty_and_fixed_file_recipes_and_reopen_separate() {
        let fixture = Fixture::new().await;
        for (selected, fixed_file) in [(false, false), (true, true)] {
            let (mut app, source) = fixture.app(selected, fixed_file).await;
            let expected = runtime(&app, source).navigation();
            // An empty browser must not acquire an old saved selection.
            if !selected {
                let view = runtime(&app, source).descriptor.clone();
                Arc::make_mut(&mut app.durable)
                    .repository_navigation
                    .insert(
                        source,
                        crate::model::RepositoryNavigation {
                            project: view.project,
                            worktree: view.worktree,
                            selected_file: Some("other.txt".into()),
                            editor: None,
                        },
                    );
            }
            let task = app.clone_focused_pane();
            let clone = app.workspace.focused().unwrap();
            settle(&mut app, task).await;
            assert_ne!(clone, source);
            assert_eq!(runtime(&app, clone).navigation(), expected);
            assert_eq!(
                runtime(&app, clone).descriptor.selected_file.is_some(),
                fixed_file
            );
            assert_eq!(
                runtime(&app, source).descriptor,
                runtime(&app, clone).descriptor
            );
            assert_eq!(runtime(&app, clone).selected_path().is_some(), selected);
        }

        let (mut app, source) = fixture.app(true, false).await;
        let original_navigation = runtime(&app, source).navigation();
        // Closed entries store the old Open CardState. Deliberately keep
        // its live runtime here too: neither existence nor an ID match
        // may turn the separate Reopen route into a live-view clone.
        app.recently_closed.push((
            app.card_state(source).unwrap().clone(),
            app.active_workspace_destination(),
        ));
        let task = app.run_workspace_command(
            workspace_widget::GlobalShortcut::ReopenPane,
            keyboard::Modifiers::empty(),
        );
        let reopened = app.workspace.focused().unwrap();
        settle(&mut app, task).await;
        assert_ne!(reopened, source);
        assert_eq!(runtime(&app, reopened).selected_path(), None);
        assert_eq!(runtime(&app, reopened).navigation(), None);
        assert_eq!(runtime(&app, source).navigation(), original_navigation);
    }
}

mod window_restore {
    include!("window_restore_tests.rs");
}

mod home_admission {
    include!("home_admission_tests.rs");
}

mod repository_clone_lsp_ownership {
    include!("repository_clone_lsp_ownership_tests.rs");
}

mod navigation_saves {
    include!("navigation_save_tests.rs");
}

#[test]
fn pane_title_rename_task_persists_the_override_for_window_reload() {
    let directory = tempfile::tempdir().unwrap();
    let (session, _) = SessionRuntime::open(
        directory.path().join("state.sqlite3"),
        crate::model::BootId::new("title-persistence-test"),
    )
    .unwrap();
    let store = session.operation_store();
    let mut app = context_inspector_test_app(true);
    app.session = Some(session);
    writable_settings(&mut app, directory.path());
    let source = app.workspace.focused().unwrap();
    let _ = app.update_chrome(chrome_ui::Action::Rename(source));
    let _ = app.update_chrome(chrome_ui::Action::RenameChanged("Release review".into()));
    let task = app.update_chrome(chrome_ui::Action::RenameSubmit);
    settle_settings_task(&mut app, task);

    // Drive the action's actual returned task. A manual capture would
    // pass even when RenameSubmit forgot to schedule WindowView saving.
    let saved = store
        .load_window_view()
        .unwrap()
        .expect("rename saved its window view");
    let restored: WindowView = serde_json::from_str(&saved).unwrap();
    assert_eq!(restored.user_titles[&source], "Release review");
    app.chrome_ui = chrome_ui::State::default()
        .with_user_titles(restored.user_titles, restored.published_titles);
    // The card's own title follows its process beneath the name.
    assert!(app.apply_reported_title(source, "automatic process title".into()));
    assert_eq!(
        app.repository_chrome(app.card_state(source).unwrap()),
        "Release review"
    );
}

#[test]
fn pane_clone_preserves_explicit_titles_across_later_process_reports() {
    for chat in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(true);
        writable_settings(&mut app, directory.path());
        let source = app.workspace.focused().unwrap();
        if chat {
            let mut recipe = launch_recipe("/tmp");
            recipe.program = "claude".into();
            app.card_state_mut(source).unwrap().kind = CardKind::Chat(crate::chat::Session {
                native_continuity: Default::default(),
                owned_codex_listener: None,
                id: TerminalId::new(),
                launch: crate::chat::Launch {
                    provider: crate::agent::Provider::Claude,
                    recipe,
                    session_id: None,
                    draft_model: None,
                },
                proof: None,
                terminal: None,
            });
        }
        let _ = app.update_chrome(chrome_ui::Action::Rename(source));
        let _ = app.update_chrome(chrome_ui::Action::RenameChanged("Release review".into()));
        let _ = app.update_chrome(chrome_ui::Action::RenameSubmit);
        app.chrome_ui.tabs_focus = Some(source);
        let before_clone = app.settings_persistence.save_generation;
        let _ = app.clone_focused_pane();
        let cloned = app.workspace.focused().unwrap();
        assert_ne!(cloned, source);
        assert_eq!(app.chrome_ui.tabs_focus, Some(cloned));
        assert!(app.settings_persistence.save_generation > before_clone);
        // The copy keeps its own title beneath the name, not the name.
        assert_ne!(app.card_state(cloned).unwrap().title, "Release review");
        assert_eq!(app.chrome_ui.user_titles[&cloned], "Release review");
        app.apply_reported_title(cloned, "automatic process title".into());
        assert_eq!(
            app.card_display_title(app.card_state(cloned).unwrap()),
            "Release review"
        );
        // Clearing the copy's name shows its own title, not the name again.
        let _ = app.update_chrome(chrome_ui::Action::Rename(cloned));
        let _ = app.update_chrome(chrome_ui::Action::RenameChanged(String::new()));
        let _ = app.update_chrome(chrome_ui::Action::RenameSubmit);
        assert!(!app.chrome_ui.user_titles.contains_key(&cloned));
        let card = app.card_state(cloned).unwrap();
        assert_ne!(app.card_display_title(card), "Release review");
        assert_eq!(app.card_display_title(card), card.title);
    }
}

#[test]
fn reopening_a_renamed_pane_keeps_its_title_override() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(true);
    writable_settings(&mut app, directory.path());
    let source = app.workspace.focused().unwrap();
    let _ = app.update_chrome(chrome_ui::Action::Rename(source));
    let _ = app.update_chrome(chrome_ui::Action::RenameChanged("Release logs".into()));
    let _ = app.update_chrome(chrome_ui::Action::RenameSubmit);
    app.recently_closed.push((
        app.card_state(source).unwrap().clone(),
        app.active_workspace_destination(),
    ));
    app.chrome_ui.tabs_focus = Some(source);
    let before_reopen = app.settings_persistence.save_generation;
    let _ = app.run_workspace_command(
        workspace_widget::GlobalShortcut::ReopenPane,
        keyboard::Modifiers::empty(),
    );
    let reopened = app.workspace.focused().unwrap();
    assert_ne!(reopened, source);
    assert_eq!(app.chrome_ui.tabs_focus, Some(reopened));
    assert!(app.settings_persistence.save_generation > before_reopen);
    assert!(app.recently_closed.is_empty());
    assert_eq!(app.chrome_ui.user_titles[&reopened], "Release logs");
    assert_ne!(app.card_state(reopened).unwrap().title, "Release logs");
    app.apply_reported_title(reopened, "automatic process title".into());
    assert_eq!(
        app.card_display_title(app.card_state(reopened).unwrap()),
        "Release logs"
    );
}

#[test]
fn reopening_an_agent_terminal_returns_to_its_conversation() {
    use crate::model::agent_recovery::{
        hint_from_launch, observed_hint_from_launch, picker_recipe,
    };
    let conversation = "a1b2c3d4-1111-4111-8111-123456789abc";
    let agent = |arguments: &[&str]| {
        let mut recipe = launch_recipe("/var/tmp");
        recipe.program = "claude".into();
        recipe.arguments = arguments.iter().map(|value| (*value).to_owned()).collect();
        recipe
    };
    let named = agent(&["--resume", conversation]);
    let prompted = agent(&["Fix the build"]);
    let unnamed = agent(&["--model", "opus"]);
    let shell = launch_recipe("/var/tmp");
    for (launch, hint, expected, kept) in [
        // Started afresh with a prompt, then observed in a conversation.
        (&prompted, hint_from_launch(&named), named.clone(), true),
        // The same, inside a shell.
        (&shell, hint_from_launch(&named), named.clone(), true),
        // Never observed in one: the person chooses.
        (
            &unnamed,
            observed_hint_from_launch(&unnamed),
            picker_recipe(&unnamed).unwrap(),
            false,
        ),
        (&shell, None, shell.clone(), false),
    ] {
        let mut app = context_inspector_test_app(true);
        let source = app.workspace.focused().unwrap();
        // Where the shell had got to, which isn't where a conversation began.
        if hint.is_some() {
            app.terminal_ui
                .working_directories
                .insert(source, "/usr".into());
        }
        let CardKind::Terminal(session) = &mut app.card_state_mut(source).unwrap().kind else {
            panic!("the fixture is a terminal");
        };
        session.launch = launch.clone();
        session.resume_hint = hint.clone();
        let closed = session.id;
        app.recently_closed.push((
            app.card_state(source).unwrap().clone(),
            app.active_workspace_destination(),
        ));
        let _ = app.run_workspace_command(
            workspace_widget::GlobalShortcut::ReopenPane,
            keyboard::Modifiers::empty(),
        );
        let reopened = app.workspace.focused().unwrap();
        assert_ne!(reopened, source);
        let CardKind::Terminal(session) = &app.card_state(reopened).unwrap().kind else {
            panic!("a terminal reopens as one");
        };
        assert_ne!(session.id, closed);
        assert_eq!(session.launch, expected);
        assert_eq!(session.resume_hint, hint.filter(|_| kept));
    }

    // A prompt whose conversation was never observed isn't sent again.
    let mut app = context_inspector_test_app(true);
    let source = app.workspace.focused().unwrap();
    let CardKind::Terminal(session) = &mut app.card_state_mut(source).unwrap().kind else {
        panic!("the fixture is a terminal");
    };
    session.launch = prompted;
    app.recently_closed.push((
        app.card_state(source).unwrap().clone(),
        app.active_workspace_destination(),
    ));
    let _ = app.run_workspace_command(
        workspace_widget::GlobalShortcut::ReopenPane,
        keyboard::Modifiers::empty(),
    );
    assert_eq!(app.workspace.focused(), Some(source));
    assert!(
        app.status
            .as_ref()
            .is_some_and(|notice| notice.message.starts_with("Can't reopen this agent"))
    );
}

#[test]
fn saved_title_overrides_keep_durable_and_recent_panes_without_orphans() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(true);
    writable_settings(&mut app, directory.path());
    let durable = app.durable.cards[0].id;
    let mut recent = app.durable.cards[0].clone();
    recent.id = CardId::new();
    let recent_id = recent.id;
    let orphan = CardId::new();
    app.recently_closed.push((recent, None));
    for id in [durable, recent_id, orphan] {
        app.chrome_ui.user_titles.insert(id, "Custom title".into());
    }
    drop(app.save_settings_task(false));
    let saved = app.capture_window_view();
    assert_eq!(saved.user_titles.len(), 2);
    assert!(saved.user_titles.contains_key(&durable));
    assert!(saved.user_titles.contains_key(&recent_id));
    assert!(!app.chrome_ui.user_titles.contains_key(&orphan));
    app.recently_closed.clear();
    drop(app.save_settings_task(false));
    assert!(
        !app.capture_window_view()
            .user_titles
            .contains_key(&recent_id)
    );
}

#[test]
fn pane_clone_starts_a_new_chat_without_reusing_source_conversation() {
    let mut app = context_inspector_test_app(true);
    let source_id = app.workspace.focused().unwrap();
    let mut recipe = launch_recipe("/var/tmp");
    recipe.program = "claude".into();
    let conversation = "a1b2c3d4-1111-4111-8111-123456789abc";
    recipe.arguments = vec!["--resume".into(), conversation.into(), "--bare".into()];
    let original = crate::chat::Session {
        native_continuity: crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
        owned_codex_listener: None,
        id: TerminalId::new(),
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe,
            session_id: Some(conversation.into()),
            draft_model: None,
        },
        proof: Some(HostSessionProof {
            host_session_id: "source-holder".into(),
            boot_id: "boot".into(),
            host_incarnation: "source-daemon".into(),
        }),
        terminal: None,
    };
    assert!(original.has_valid_native_continuity());
    app.card_state_mut(source_id).unwrap().kind = CardKind::Chat(original.clone());
    let _unpolled = app.clone_focused_pane();
    let cloned = app.workspace.focused().unwrap();
    assert_ne!(cloned, source_id);
    assert_eq!(
        app.card_state(cloned).unwrap().title,
        crate::agent::Provider::Claude.chat_title(),
        "unnamed chat clones retain the provider's default title"
    );
    let CardKind::Chat(copy) = &app.card_state(cloned).unwrap().kind else {
        panic!("cloned conversation must stay native");
    };
    assert_ne!(copy.id, original.id);
    assert_eq!(copy.launch.provider, original.launch.provider);
    assert_eq!(copy.launch.recipe.arguments, ["--bare"]);
    assert!(copy.launch.session_id.is_none());
    assert!(copy.proof.is_none());
    assert!(copy.terminal.is_none());
    assert!(copy.is_unstarted());
    assert!(copy.has_valid_native_continuity());
    assert_eq!(
        app.card_state(source_id).unwrap().kind,
        CardKind::Chat(original)
    );
}

#[test]
fn pane_clone_releases_owned_and_legacy_codex_endpoints_before_changing_identity() {
    for owned in [true, false] {
        let mut app = context_inspector_test_app(true);
        let source_id = app.workspace.focused().unwrap();
        let id = TerminalId::new();
        let socket = PathBuf::from("/var/tmp")
            .join(format!("cagents-codex-{id}"))
            .join("control.sock");
        let proof = HostSessionProof {
            host_session_id: "source-holder".into(),
            boot_id: "boot".into(),
            host_incarnation: "source-daemon".into(),
        };
        let mut recipe = launch_recipe("/var/tmp");
        recipe.program = "codex".into();
        recipe.arguments = vec!["--remote".into(), format!("unix://{}", socket.display())];
        let original = crate::chat::Session {
            id,
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Codex,
                recipe,
                session_id: Some("source-conversation".into()),
                draft_model: None,
            },
            proof: Some(proof.clone()),
            terminal: None,
            native_continuity: if owned {
                crate::chat::NativeContinuity::Durable {
                    provider_version: "0.157.1".into(),
                }
            } else {
                crate::chat::NativeContinuity::ReconnectOnly
            },
            owned_codex_listener: owned.then_some(crate::chat::OwnedCodexListener {
                socket,
                allocator: proof,
            }),
        };
        assert!(original.has_valid_native_continuity());
        app.card_state_mut(source_id).unwrap().kind = CardKind::Chat(original.clone());
        drop(app.clone_focused_pane());
        let cloned = app.workspace.focused().unwrap();
        assert_ne!(cloned, source_id);
        let CardKind::Chat(copy) = &app.card_state(cloned).unwrap().kind else {
            panic!("cloned conversation must stay native");
        };
        assert_ne!(copy.id, original.id);
        assert_eq!(copy.launch.recipe.arguments, ["--remote", "unix://"]);
        assert!(copy.is_unstarted());
        assert!(copy.has_valid_native_continuity());
        assert_eq!(
            app.card_state(source_id).unwrap().kind,
            CardKind::Chat(original)
        );
    }
}

fn diagnostic(message: &str) -> crate::lsp::LspDiagnostic {
    crate::lsp::LspDiagnostic::new(
        crate::lsp::LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 1)),
        crate::lsp::LspSeverity::Error,
        message.into(),
        None,
        None,
    )
}

fn completion_item(label: &str) -> crate::lsp::LspCompletionItem {
    crate::lsp::LspCompletionItem {
        label: label.into(),
        kind: None,
        detail: None,
        documentation: None,
        sort_text: None,
        filter_text: None,
        preselect: false,
        deprecated: false,
        edit: crate::lsp::LspCompletionEdit {
            range: crate::lsp::LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 0)),
            replace_range: None,
            new_text: label.into(),
            snippet: None,
        },
        additional_edits: Vec::new(),
    }
}

fn lsp_test_app() -> Cagents {
    let mut app = context_inspector_test_app(false);
    // No configured server, so nothing in these tests can spawn a process
    // or depend on one being installed on the machine running them.
    app.settings.language_servers = Vec::new();
    app.lsp_ui.manager = LspManager::new(Vec::new());
    app
}

fn repository_card(app: &mut Cagents, worktree: &str) -> CardId {
    let card = CardId::new();
    let view = RepositoryView {
        selected_file: None,
        project: ProjectId::new(),
        repository: PathBuf::from(worktree),
        worktree: PathBuf::from(worktree),
        reveal: None,
    };
    // The durable card names its kind, which decides whether it has an
    // inspector.
    Arc::make_mut(&mut app.durable).cards.push(CardState {
        id: card,
        generation: 0,
        title: "Repository".into(),
        width_fraction: 0.7,
        existence: Existence::Open,
        kind: CardKind::Repository(view.clone()),
    });
    app.cards.insert(
        card,
        CardRuntime::Repository(Box::new(
            repository_widget::RepositoryRuntime::file_list_fixture(
                view,
                &["src/main.rs", "src/other.rs"],
            ),
        )),
    );
    card
}

/// An editor opened from another worktree's changes names that worktree,
/// and its inspector's panels show it even while the editor is focused:
/// without the pin they would bind the window's channel's checkout first and
/// list the main checkout's changes beside the other worktree's file.
#[test]
fn an_editor_drawing_source_control_pins_the_worktree_it_shows() {
    let mut app = lsp_test_app();
    // Projects lists /repo/main and /repo/fix-sidebar.
    app.sidebar_model = crate::sidebar::test_support::panel_model();
    let editor = repository_card(&mut app, "/repo/fix-sidebar");
    Arc::make_mut(&mut app.durable).focused = Some(editor);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    drop(app.workspace.resize_viewport(1600.0));
    app.index_cards();
    app.open_pane_inspector_now(editor);
    assert!(app.pane_shows_source_control(editor));
    assert_eq!(
        app.inspector_panel_pin(),
        Some(PathBuf::from("/repo/fix-sidebar"))
    );
}

#[test]
fn editor_language_results_expand_their_section() {
    use context_sections::Section;
    use terminal_output_tests::{settings_captures, source_control_rebinds};
    let mut app = lsp_test_app();
    let card = repository_card(&mut app, "/repo");
    for (action, section) in [
        (
            repository_widget::EditorLspAction::Diagnostics,
            Section::Problems,
        ),
        (
            repository_widget::EditorLspAction::References(None),
            Section::Locations,
        ),
    ] {
        app.context_sections.set_open(section, false);
        let (captures, rebinds) = (settings_captures(), source_control_rebinds());
        let _ = app.update(Message::Repository(RepositoryAction::Language {
            card,
            action,
        }));
        assert!(
            app.pane_inspectors.is_open(card),
            "the editor's own inspector opens"
        );
        assert!(
            app.context_sections.is_open(section),
            "a collapsed section hides the requested language results"
        );
        // One save holds the section and the inspector, after one rebind.
        assert_eq!(settings_captures() - captures, 1);
        assert_eq!(source_control_rebinds() - rebinds, 1);
    }
    let doc = LspDocumentId(1);
    let request = crate::lsp::LspRequestId(1);
    app.lsp_ui.documents.insert(doc, card);
    let attachment = &mut lsp_state(&mut app, card).context.attachment;
    attachment.document = Some(LspDocumentId(2));
    attachment.navigation_requested(request);
    app.context_sections.set_open(Section::Locations, false);
    // A response that cannot jump opens the closed inspector from a handler
    // that returns before its message's projection; the inspector still
    // owes one, and the save after it.
    let _ = app.update(Message::TogglePaneInspector(card));
    app.settle_pane_inspectors();
    assert!(!app.pane_inspectors.is_open(card));
    let (captures, rebinds) = (settings_captures(), source_control_rebinds());
    let answer = LspEvent::Locations {
        doc,
        request,
        kind: crate::lsp::LocationKind::Definition,
        items: Vec::new(),
    };
    let _ = app.update(Message::Lsp(answer.clone()));
    assert!(!app.pane_inspectors.is_open(card));

    lsp_state(&mut app, card).context.attachment.document = Some(doc);
    let _ = app.update(Message::Lsp(answer));
    assert!(app.pane_inspectors.is_open(card));
    assert!(
        app.context_sections.is_open(Section::Locations),
        "a definition response that cannot jump must expose its results"
    );
    assert_eq!(settings_captures() - captures, 1);
    assert_eq!(source_control_rebinds() - rebinds, 1);
}

#[test]
fn unfocused_escape_dismisses_editor_hover_before_find_and_keeps_inspector_locations() {
    let mut app = lsp_test_app();
    let card = repository_card(&mut app, "/repo");
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "lib.rs", "fn main() {}\n");
    runtime.set_editor_hover(
        Some("`fn main()`"),
        Some(crate::lsp::LspPosition::new(0, 3)),
    );
    drop(runtime.update(RepositoryAction::OpenFind { card }));
    assert!(runtime.has_editor_results());
    assert!(runtime.find_is_open());
    app.cards
        .insert(card, CardRuntime::Repository(Box::new(runtime)));
    app.workspace
        .add_card(
            WorkspaceCard::new(card, "Repository", CardWidth::Fraction(0.5)).unwrap(),
            0,
            false,
        )
        .unwrap();
    app.workspace.focus(card).unwrap();
    lsp_state(&mut app, card)
        .context
        .attachment
        .results
        .locations = Some((crate::lsp::LocationKind::References, Vec::new()));

    let escape = iced::keyboard::Event::KeyPressed {
        key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape),
        modified_key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape),
        physical_key: iced::keyboard::key::Physical::Code(iced::keyboard::key::Code::Escape),
        location: iced::keyboard::Location::Standard,
        modifiers: iced::keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    };
    let _ = app.update(Message::KeyEvent {
        event: escape.clone(),
        captured: false,
    });

    let Some(CardRuntime::Repository(runtime)) = app.cards.get(&card) else {
        panic!("expected repository card");
    };
    assert!(
        !runtime.has_editor_results(),
        "first Escape dismisses the unfocused editor hover card"
    );
    assert!(
        runtime.find_is_open(),
        "Find stays open while hover took the first Escape"
    );
    assert!(
        lsp_state(&mut app, card)
            .context
            .attachment
            .results
            .locations
            .is_some(),
        "dismissing hover keeps inspector Locations intact"
    );

    let _ = app.update(Message::KeyEvent {
        event: escape.clone(),
        captured: false,
    });
    let Some(CardRuntime::Repository(runtime)) = app.cards.get(&card) else {
        panic!("expected repository card");
    };
    assert!(!runtime.find_is_open(), "second Escape closes Find");

    // Hover card over a second unfocused repository card also dismisses on Escape.
    let second = repository_card(&mut app, "/repo2");
    let (mut runtime2, _) = RepositoryRuntime::open_fixture(second, "other.rs", "fn other() {}\n");
    runtime2.set_editor_hover(
        Some("`fn other()`"),
        Some(crate::lsp::LspPosition::new(0, 3)),
    );
    app.cards
        .insert(second, CardRuntime::Repository(Box::new(runtime2)));
    app.workspace
        .add_card(
            WorkspaceCard::new(second, "Repository 2", CardWidth::Fraction(0.5)).unwrap(),
            1,
            false,
        )
        .unwrap();
    app.workspace.resize_viewport(1200.0);
    app.workspace.focus(card).unwrap();
    let _ = app.update(Message::KeyEvent {
        event: escape,
        captured: false,
    });
    let Some(CardRuntime::Repository(runtime2)) = app.cards.get(&second) else {
        panic!("expected second repository card");
    };
    assert!(
        !runtime2.has_editor_results(),
        "Escape dismisses hover card over another visible repository pane"
    );
}

fn lsp_state(app: &mut Cagents, card: CardId) -> &mut LspInspectorState {
    app.lsp_ui.contexts.entry(card).or_default()
}

#[tokio::test]
async fn duplicate_editor_can_attach_after_its_language_server_owner_closes() {
    use crate::settings::{LanguageServerLanguage, LanguageServerSettings};
    let directory = tempfile::tempdir().unwrap();
    let mut app = lsp_test_app();
    app.lsp_ui.manager = LspManager::new(vec![LanguageServerSettings {
        id: "fixture".into(),
        languages: vec![LanguageServerLanguage {
            language_id: "rust".into(),
            extensions: vec!["rs".into()],
        }],
        command: vec![
            directory
                .path()
                .join("absent-server")
                .to_str()
                .unwrap()
                .into(),
        ],
        root_markers: Vec::new(),
        initialization_options: None,
    }]);
    let first = repository_card(&mut app, "/repo");
    let second = repository_card(&mut app, "/repo");
    for card in [first, second] {
        let (runtime, _) = RepositoryRuntime::open_fixture(card, "shared.rs", "fn main() {}\n");
        app.cards
            .insert(card, CardRuntime::Repository(Box::new(runtime)));
        drop(app.drain_lsp_intents(card));
    }

    let original = app.lsp_document(first).unwrap();
    assert_eq!(app.lsp_ui.manager.document_version(original), Some(1));
    assert!(app.lsp_document(second).is_none());
    assert!(app.lsp_ui.contexts[&second].blocked_by_other_buffer);
    assert!(matches!(
        app.lsp_context(second).unwrap().status,
        Some(LspStatus::Unavailable { .. })
    ));

    app.close_lsp_document(first);
    assert_eq!(app.lsp_ui.manager.document_version(original), None);
    drop(app.update_lsp(InspectorAction::RestartLanguageServer(second)));
    let replacement = app.lsp_document(second).unwrap();
    assert_ne!(replacement, original);
    assert_eq!(app.lsp_ui.manager.document_version(replacement), Some(1));
    assert!(!app.lsp_ui.contexts[&second].blocked_by_other_buffer);
    app.close_lsp_document(second);
}

fn notice(app: &Cagents) -> Option<&str> {
    app.status.as_ref().map(|notice| notice.message.as_str())
}

#[test]
fn dismissing_open_project_folder_keeps_the_notice_and_opens_nothing() {
    let mut app = context_inspector_test_app(false);
    app.report_notice(TransientNotice::error(
        Raised::Background,
        "An earlier load failed",
    ));
    let notices = app.notices.entries.len();
    let projects = app.sidebar_model.projects.clone();

    drop(app.update(Message::RepositorySelected(Ok(None))));
    assert_eq!(app.notices.entries.len(), notices);
    assert_eq!(latest_notice(&app).message, "An earlier load failed");
    assert_eq!(app.sidebar_model.projects, projects);

    drop(app.update(Message::RepositorySelected(Err(
        "open dialog failed".into(),
    ))));
    assert_eq!(app.notices.entries.len(), notices + 1);
    let notice = latest_notice(&app);
    assert_eq!(notice.message, "Couldn't open that folder as a project.");
    assert_eq!(notice.details.as_deref(), Some("open dialog failed"));
}

/// A card is closed far more often than a file is. Leaving its document
/// open would keep a server analysing and publishing for a file nobody can
/// see, and would grow all three maps for the life of the session.
#[test]
fn closing_a_card_retires_everything_it_held_at_the_lsp_boundary() {
    let mut app = lsp_test_app();
    // The fixture's durable card is the one the workspace closes.
    let card = repository_card(&mut app, "/repo");
    app.workspace
        .add_card(
            WorkspaceCard::new(card, "Repository", CardWidth::Fraction(0.7)).unwrap(),
            0,
            true,
        )
        .unwrap();
    app.workspace.request_close(card).unwrap();
    let state = lsp_state(&mut app, card);
    state.context.attachment.document = Some(LspDocumentId(1));
    state.path = Some(PathBuf::from("/repo/a.rs"));
    app.lsp_ui.documents.insert(LspDocumentId(1), card);
    app.lsp_ui.pending_jumps.insert(
        card,
        PendingLspJump {
            path: PathBuf::from("/repo/b.rs"),
            at: LspPosition::new(0, 0),
            coordinates: LspCoordinates::Scalar,
        },
    );

    let _ = app.update(Message::CommitClose(card));

    assert!(!app.cards.contains_key(&card));
    assert!(!app.lsp_ui.contexts.contains_key(&card));
    assert!(!app.lsp_ui.documents.contains_key(&LspDocumentId(1)));
    assert!(!app.lsp_ui.pending_jumps.contains_key(&card));
}

/// A server idles out only once it holds no documents, so a hidden pane
/// that kept its document would keep its server for the whole session and,
/// one worktree at a time, fill the session cap.
#[test]
fn hibernating_a_repository_pane_releases_its_document_until_it_returns() {
    let executor = current_thread_runtime();
    let _entered = executor.enter();
    let mut app = lsp_test_app();
    app.lsp_ui.manager = LspManager::new(AppSettings::default().language_servers);
    app.lifecycle = LifecycleManager::new(LifecycleBudget {
        max_hot_cards: 6,
        offscreen_grace: Duration::ZERO,
    });
    let now = Instant::now();
    let panes: Vec<_> = (0..3)
        .map(|index| {
            let card = repository_card(&mut app, "/repo");
            let (runtime, _) =
                RepositoryRuntime::open_fixture(card, &format!("{index}.rs"), "fn main() {}\n");
            app.cards
                .insert(card, CardRuntime::Repository(Box::new(runtime)));
            app.lifecycle
                .register(card, Exposure::Visible, Residency::Hot, now);
            drop(app.drain_lsp_intents(card));
            card
        })
        .collect();
    let [hidden, other, shown] = panes[..] else {
        unreachable!()
    };
    let opened: Vec<_> = panes
        .iter()
        .map(|card| app.lsp_document(*card).unwrap())
        .collect();
    // An unsaved edit the reopened document has to carry.
    let runtime = repository_runtime_mut(&mut app, hidden);
    runtime.move_cursor_to(LspPosition::new(0, 0));
    drop(runtime.update(RepositoryAction::EditorAction {
        card: hidden,
        action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(Arc::new(
            "\n".into(),
        ))),
    }));
    drop(app.drain_lsp_intents(hidden));
    assert_eq!(app.lsp_ui.manager.document_version(opened[0]), Some(2));

    drop(app.reconcile_lifecycle(&HashSet::from([shown]), &HashSet::new(), &HashSet::new()));

    let open_documents = opened
        .iter()
        .filter(|doc| app.lsp_ui.manager.document_version(**doc).is_some())
        .count();
    for card in [hidden, other] {
        assert_eq!(
            app.lifecycle.state(card).map(|(_, residency)| residency),
            Some(&Residency::Hibernated)
        );
        assert!(app.lsp_document(card).is_none());
    }
    assert_eq!(open_documents, 1);
    assert_eq!(app.lsp_document(shown), Some(opened[2]));
    assert!(repository_runtime_mut(&mut app, hidden).is_dirty());

    // A file that loads while the pane is hidden waits for it to return.
    repository_runtime_mut(&mut app, other).resync_lsp();
    drop(app.drain_lsp_intents(other));
    assert!(app.lsp_document(other).is_none());

    drop(app.reconcile_lifecycle(
        &HashSet::from([hidden, shown]),
        &HashSet::new(),
        &HashSet::new(),
    ));

    let reopened = app.lsp_document(hidden).unwrap();
    assert_ne!(reopened, opened[0]);
    assert_eq!(app.lsp_ui.manager.document_version(reopened), Some(2));
    assert_eq!(app.lsp_document(shown), Some(opened[2]));
    assert!(app.lsp_document(other).is_none());

    // The pane whose open waited reopens too, once, when it returns.
    drop(app.reconcile_lifecycle(
        &HashSet::from([hidden, other, shown]),
        &HashSet::new(),
        &HashSet::new(),
    ));
    assert!(app.lsp_document(other).is_some());
    assert_eq!(app.lsp_document(hidden), Some(reopened));
}

#[test]
fn hibernating_a_repository_pane_reopens_language_tools_in_the_visible_duplicate() {
    let executor = current_thread_runtime();
    let _entered = executor.enter();
    let mut app = lsp_test_app();
    app.lsp_ui.manager = LspManager::new(AppSettings::default().language_servers);
    let grace = Duration::from_secs(30);
    app.lifecycle = LifecycleManager::new(LifecycleBudget {
        max_hot_cards: 6,
        offscreen_grace: grace,
    });
    let now = Instant::now();
    let mut open = |exposure, last_visible| {
        let card = repository_card(&mut app, "/repo");
        let (runtime, _) = RepositoryRuntime::open_fixture(card, "shared.rs", "fn main() {}\n");
        app.cards
            .insert(card, CardRuntime::Repository(Box::new(runtime)));
        app.lifecycle
            .register_unbudgeted(card, exposure, Residency::Hot, last_visible);
        drop(app.drain_lsp_intents(card));
        card
    };
    let owner = open(Exposure::Offscreen, now - grace);
    let hidden = open(Exposure::Offscreen, now);
    let visible = open(Exposure::Visible, now);
    let original = app.lsp_document(owner).unwrap();
    for card in [hidden, visible] {
        assert!(app.lsp_ui.contexts[&card].blocked_by_other_buffer);
        assert_eq!(app.lsp_document(card), None);
    }

    let runtime = repository_runtime_mut(&mut app, visible);
    runtime.move_cursor_to(LspPosition::new(0, 0));
    drop(runtime.update(RepositoryAction::EditorAction {
        card: visible,
        action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(Arc::new(
            "// unsaved\n".into(),
        ))),
    }));
    drop(app.drain_lsp_intents(visible));

    drop(app.reconcile_lifecycle(&HashSet::from([visible]), &HashSet::new(), &HashSet::new()));

    assert_eq!(
        app.lifecycle.state(owner),
        Some((&Exposure::Offscreen, &Residency::Hibernated))
    );
    assert_eq!(app.lsp_document(owner), None);
    assert_eq!(app.lsp_ui.manager.document_version(original), None);
    assert_eq!(
        app.lifecycle.state(hidden),
        Some((&Exposure::Offscreen, &Residency::Hot))
    );
    assert_eq!(app.lsp_document(hidden), None);
    assert!(app.lsp_ui.contexts[&hidden].blocked_by_other_buffer);
    let reopened = app.lsp_document(visible).unwrap();
    assert_ne!(reopened, original);
    assert_eq!(app.lsp_ui.manager.document_version(reopened), Some(2));
    assert!(!app.lsp_ui.contexts[&visible].blocked_by_other_buffer);
    assert!(!matches!(
        app.lsp_context(visible).unwrap().status,
        Some(LspStatus::Unavailable { .. })
    ));
}

/// A repository pane is opened like any other, so the lifecycle has to hold
/// it for hibernation to ever release its language server.
#[test]
fn an_attached_repository_pane_is_held_by_the_lifecycle() {
    let mut app = lsp_test_app();
    let card = repository_card(&mut app, "/repo");
    let view = match &app.card_state(card).unwrap().kind {
        CardKind::Repository(view) => view.clone(),
        _ => unreachable!(),
    };
    drop(app.attach_repository_pane(card, view));
    assert_eq!(
        app.lifecycle.state(card).map(|(_, residency)| residency),
        Some(&Residency::Hot)
    );
    assert!(app.lifecycle.is_unbudgeted(card));
}

#[test]
fn inexact_editor_changes_invalidate_diagnostics_through_the_real_drain() {
    let executor = current_thread_runtime();
    let _entered = executor.enter();
    for (original, published_version, preserves) in [
        ("first\nerror\r", 1, false),
        ("first\nerror\n", 0, false),
        ("first\nerror\n", 1, true),
    ] {
        let mut app = lsp_test_app();
        app.lsp_ui.manager = LspManager::new(AppSettings::default().language_servers);
        let card = repository_card(&mut app, "/repo");
        let (runtime, _) = RepositoryRuntime::open_fixture(card, "a.rs", original);
        app.cards
            .insert(card, CardRuntime::Repository(Box::new(runtime)));
        drop(app.drain_lsp_intents(card));
        let doc = app.lsp_document(card).unwrap();
        assert_eq!(app.lsp_ui.manager.document_version(doc), Some(1));
        let publish = |version| {
            Message::Lsp(LspEvent::Diagnostics {
                doc,
                version,
                items: vec![diagnostic("standing error")],
            })
        };
        drop(app.update(publish(1)));
        // A manager reopen can advance beyond the standing publication before
        // the next edit. Its old coordinates must not become current again.
        assert!(
            app.lsp_ui
                .contexts
                .get_mut(&card)
                .unwrap()
                .context
                .attachment
                .accept_diagnostics(
                    vec![diagnostic("standing error")],
                    published_version,
                    Some(published_version)
                )
        );
        let runtime = repository_runtime_mut(&mut app, card);
        runtime.move_cursor_to(LspPosition::new(0, 0));
        drop(runtime.update(RepositoryAction::EditorAction {
            card,
            action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(Arc::new(
                "\n".into(),
            ))),
        }));
        drop(app.drain_lsp_intents(card));
        assert_eq!(app.lsp_ui.manager.document_version(doc), Some(2));
        assert_eq!(
            app.lsp_ui.contexts[&card]
                .context
                .attachment
                .results
                .diagnostics
                .is_empty(),
            !preserves
        );
        assert_eq!(
            app.lsp_ui.contexts[&card]
                .context
                .attachment
                .diagnostics_version(),
            preserves.then_some(2)
        );
        if preserves {
            assert_eq!(
                app.lsp_ui.contexts[&card]
                    .context
                    .attachment
                    .results
                    .diagnostics[0]
                    .range
                    .start,
                LspPosition::new(1, 0)
            );
        }
        let runtime = repository_runtime(&app, card);
        assert_eq!(runtime.diagnostic_navigation_available(), preserves);
        // A late publication cannot reinstall marks for the old coordinates.
        drop(app.update(publish(1)));
        assert_eq!(
            app.lsp_ui.contexts[&card]
                .context
                .attachment
                .results
                .diagnostics
                .is_empty(),
            !preserves
        );
        drop(app.update(publish(2)));
        let runtime = repository_runtime(&app, card);
        assert!(runtime.diagnostic_navigation_available());
        assert_eq!(
            app.lsp_ui.contexts[&card]
                .context
                .attachment
                .diagnostics_version(),
            Some(2)
        );
    }
}

#[test]
fn resource_events_refresh_every_document_even_when_the_routing_document_closed() {
    for close_routing_document in [false, true] {
        let mut app = lsp_test_app();
        let first = repository_card(&mut app, "/repo");
        let last = repository_card(&mut app, "/repo");
        for (card, doc) in [(first, LspDocumentId(1)), (last, LspDocumentId(2))] {
            let state = lsp_state(&mut app, card);
            state.context.attachment.document = Some(doc);
            state.context.status = Some(LspStatus::Ready);
            app.lsp_ui.documents.insert(doc, card);
        }
        if close_routing_document {
            app.close_lsp_document(last);
        }
        // This is the state after the watchdog retires the shared session:
        // the manager reports Disabled while the UI still caches Ready.
        assert_eq!(
            app.lsp_ui.manager.status(LspDocumentId(1)),
            LspStatus::Disabled
        );
        drop(app.update(Message::Lsp(LspEvent::Resources {
            doc: LspDocumentId(2),
        })));
        assert_eq!(
            app.lsp_ui.contexts[&first].context.status,
            Some(app.lsp_ui.manager.status(LspDocumentId(1)))
        );
        if !close_routing_document {
            assert_eq!(
                app.lsp_ui.contexts[&last].context.status,
                Some(app.lsp_ui.manager.status(LspDocumentId(2)))
            );
        }
    }
}

#[test]
fn resource_updates_clear_refusals_without_a_registered_document() {
    let mut app = lsp_test_app();
    let card = repository_card(&mut app, "/repo");
    let doc = LspDocumentId(1);
    let state = lsp_state(&mut app, card);
    state.context.attachment.document = Some(doc);
    state.context.status = Some(LspStatus::Unavailable {
        reason: "admission refused before document registration".into(),
    });
    app.lsp_ui.documents.insert(doc, card);
    assert_eq!(app.lsp_ui.manager.document_version(doc), None);
    app.apply_lsp_event(LspEvent::Resources { doc });
    assert_eq!(
        app.lsp_context(card).unwrap().status,
        Some(LspStatus::Disabled)
    );
}

#[tokio::test]
async fn resource_updates_preserve_cap_refusal_and_retry_after_edit_and_holder_close() {
    let (manager, holder) = crate::lsp::test_support::progress_fixture().await;
    let mut app = lsp_test_app();
    app.lsp_ui.manager = manager.with_lifecycle(600, 1);
    app.settings.language_servers = app.lsp_ui.manager.servers().to_vec();
    app.settings.lsp_max_sessions = 1;
    app.lsp_ui.next_document = holder.doc.0 + 1;
    let holder_card = repository_card(&mut app, "/holder");
    lsp_state(&mut app, holder_card).context.attachment.document = Some(holder.doc);
    app.lsp_ui.documents.insert(holder.doc, holder_card);
    assert!(app.lsp_ui.manager.event_is_current(&holder.ready));
    app.apply_lsp_event(holder.ready.clone());
    assert_eq!(
        app.lsp_context(holder_card).unwrap().status,
        Some(LspStatus::Ready)
    );

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"cap-refused\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(root.join("src/main.rs"), "before\n").unwrap();
    let card = repository_card(&mut app, root.to_str().unwrap());
    let runtime = repository_runtime_mut(&mut app, card);
    drop(runtime.update(RepositoryAction::OpenFile {
        card,
        path: "src/main.rs".into(),
    }));
    drop(runtime.update(RepositoryAction::FileLoaded {
        identity: repository_widget::AsyncIdentity {
            card,
            worktree: root.to_owned(),
            path: "src/main.rs".into(),
            generation: 1,
        },
        result: crate::editor::load_file(
            root,
            Path::new("src/main.rs"),
            crate::editor::PdfTone::Original,
        ),
    }));
    assert_eq!(runtime.editor_text().as_deref(), Some("before\n"));
    drop(app.drain_lsp_intents(card));
    let doc = app.lsp_document(card).unwrap();
    let events = app.lsp_ui.manager.events();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            app.apply_lsp_event(events.recv().await.unwrap());
            if matches!(
                app.lsp_context(card).unwrap().status,
                Some(LspStatus::Unavailable { .. })
            ) {
                break;
            }
        }
    })
    .await
    .unwrap();
    let refusal = app.lsp_context(card).unwrap().status.clone();
    assert!(matches!(&refusal, Some(LspStatus::Unavailable { reason })
        if reason.contains("limit (1) reached")));
    assert_eq!(app.lsp_ui.manager.status(doc), LspStatus::Disabled);
    assert_eq!(app.lsp_ui.manager.document_version(doc), Some(1));
    let restart_action =
        |app: &Cagents| inspector::restart_action(card, app.lsp_context(card).unwrap());
    // The first telemetry refresh occurs before any edit in the native
    // failure: another live server must not erase this document's refusal.
    app.apply_lsp_event(LspEvent::Resources { doc: holder.doc });
    assert_eq!(app.lsp_context(card).unwrap().status, refusal);
    assert!(restart_action(&app).is_some());
    let runtime = repository_runtime_mut(&mut app, card);
    drop(runtime.update(RepositoryAction::EditorAction {
        card,
        action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(Arc::new(
            "🌲".into(),
        ))),
    }));
    assert_eq!(runtime.editor_text().as_deref(), Some("🌲before\n"));
    drop(app.drain_lsp_intents(card));
    app.apply_lsp_event(LspEvent::Resources { doc: holder.doc });
    assert_eq!(app.lsp_context(card).unwrap().status, refusal);
    assert_eq!(app.lsp_ui.manager.document_version(doc), Some(2));
    assert_eq!(
        app.lsp_ui
            .manager
            .scalar_position(doc, LspPosition::new(0, 2))
            .unwrap(),
        LspPosition::new(0, 1)
    );
    app.close_lsp_document(holder_card);
    // Even telemetry routed through the now-closed last holder must keep
    // the refused editor's ordinary inspector action available.
    app.apply_lsp_event(LspEvent::Resources { doc: holder.doc });
    let restart = restart_action(&app).expect("retained refusal offers ordinary Retry");
    drop(app.update(Message::ContextInspector(restart)));
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            app.apply_lsp_event(events.recv().await.unwrap());
            if app.lsp_context(card).unwrap().status == Some(LspStatus::Ready) {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(app.lsp_ui.manager.status(doc), LspStatus::Ready);
    assert_eq!(
        app.lsp_ui
            .manager
            .scalar_position(doc, LspPosition::new(0, 2))
            .unwrap(),
        LspPosition::new(0, 1)
    );
    let runtime = repository_runtime(&app, card);
    assert_eq!(runtime.editor_text().as_deref(), Some("🌲before\n"));

    app.settings.language_servers.clear();
    drop(app.synchronize_language_servers());
    assert!(app.lsp_document(card).is_none());
    assert_eq!(
        app.lsp_context(card).unwrap().status,
        Some(LspStatus::Disabled)
    );
    assert!(restart_action(&app).is_none());
    app.close_lsp_document(card);
    app.apply_lsp_event(LspEvent::Resources { doc: holder.doc });
    assert!(app.lsp_context(card).unwrap().status.is_none());
    assert!(restart_action(&app).is_none());
    drop(app.open_lsp_document(
        card,
        &root.join("notes.txt"),
        root,
        1,
        &repository_widget::LspChangeText::Text("plain".into()),
    ));
    app.apply_lsp_event(LspEvent::Resources { doc: holder.doc });
    assert_eq!(
        app.lsp_context(card).unwrap().status,
        Some(LspStatus::Disabled)
    );
    assert!(restart_action(&app).is_none());
    app.lsp_ui.manager.begin_shutdown().await;
}

/// The jump arm must consult that predicate rather than jumping blind.
#[test]
fn a_jump_into_stale_diagnostics_is_refused() {
    let mut app = lsp_test_app();
    let card = repository_card(&mut app, "/repo");
    // A published list, and a document the manager does not hold, which is
    // exactly the shape the predicate refuses.
    lsp_state(&mut app, card).context.attachment.document = Some(LspDocumentId(1));
    assert!(
        lsp_state(&mut app, card)
            .context
            .attachment
            .accept_diagnostics(Vec::new(), 6, Some(6))
    );

    let _ = app.update_lsp(InspectorAction::JumpToLspDiagnostic {
        card,
        at: LspPosition::new(3, 0),
    });
    assert_eq!(
        notice(&app),
        Some("These problems are from an earlier version of the file. They update in a moment.")
    );
}

/// A current-thread Tokio runtime, entered or blocked on by the test.
pub(super) fn current_thread_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// The completions the inspector shows for `card`.
fn shown_completions(app: &Cagents, card: CardId) -> &[repository_widget::CompletionTarget] {
    &app.lsp_ui.contexts[&card]
        .context
        .attachment
        .results
        .completions
}

/// No completion is shown or pending on `card`.
fn assert_completion_retired(app: &Cagents, card: CardId) {
    assert!(
        app.lsp_ui.contexts[&card]
            .context
            .attachment
            .completion_request()
            .is_none()
    );
    assert!(shown_completions(app, card).is_empty());
}

/// Chooses `target` on `card` as the completion at index 0.
fn choose_completion(app: &mut Cagents, card: CardId, target: repository_widget::CompletionTarget) {
    drop(app.update_editor_lsp(
        card,
        repository_widget::EditorLspAction::Choose { index: 0, target },
    ));
}

fn publish_test_completions(
    app: &mut Cagents,
    card: CardId,
    items: Vec<crate::lsp::LspCompletionItem>,
) -> Vec<repository_widget::CompletionTarget> {
    let runtime = repository_runtime_mut(app, card);
    runtime.set_editor_completions(items);
    let targets = runtime.editor_completion_targets(card);
    assert!(
        !targets.is_empty(),
        "the fixture has a registered editable document"
    );
    let intent = runtime.editor_completion_intent();
    let state = lsp_state(app, card);
    assert_eq!(
        state.context.attachment.reconcile_completion_intent(intent),
        None
    );
    state.context.attachment.results.completions = targets.clone();
    targets
}

// A current-thread runtime is entered, never driven, by these tests.
// Registration has a real manager version/request ID, while discovery and
// server tasks cannot run; response injection exercises App admission only.
fn completion_intent_fixture() -> (Cagents, CardId, LspDocumentId) {
    completion_intent_fixture_text("tail\n", false)
}

fn completion_intent_fixture_text(text: &str, focused: bool) -> (Cagents, CardId, LspDocumentId) {
    let mut app = if focused {
        context_inspector_test_app(true)
    } else {
        lsp_test_app()
    };
    app.lsp_ui.manager = LspManager::new(AppSettings::default().language_servers);
    let card = if focused {
        app.workspace.focused().unwrap()
    } else {
        repository_card(&mut app, "/repo")
    };
    let (runtime, _) = RepositoryRuntime::open_fixture(card, "main.rs", text);
    app.cards
        .insert(card, CardRuntime::Repository(Box::new(runtime)));
    drop(app.drain_lsp_intents(card));
    let doc = app
        .lsp_document(card)
        .expect("the editable fixture is registered");
    assert!(app.lsp_ui.manager.document_version(doc).is_some());
    (app, card, doc)
}

fn request_test_completion(
    app: &mut Cagents,
    card: CardId,
) -> (crate::lsp::LspRequestId, LspPosition) {
    drop(app.request_lsp(card, LspRequestKind::Completion));
    app.lsp_ui.contexts[&card]
        .context
        .attachment
        .completion_request()
        .unwrap()
}

fn editor_find_key(backwards: bool) -> KeyPress {
    KeyPress::named(keyboard::key::Named::F3)
        .code(keyboard::key::Code::F3)
        .shift(backwards)
}

#[test]
fn editor_find_respects_configured_f3_shortcuts() {
    for (backwards, chord, first, second) in [(false, "F3", 1, 2), (true, "Shift+F3", 2, 1)] {
        let mut app = context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let (runtime, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "tail tail tail\n");
        app.cards
            .insert(card, CardRuntime::Repository(Box::new(runtime)));
        drop(app.update(Message::Repository(RepositoryAction::OpenFind { card })));
        drop(
            app.update(Message::Repository(RepositoryAction::FindQueryChanged {
                card,
                query: "tail".into(),
            })),
        );
        let position = |app: &Cagents| repository_runtime(app, card).find_match_position();
        assert_eq!(position(&app), Some((0, 3)));

        let key = || editor_find_key(backwards);
        // A focused Find field captures both the initial press and repeats.
        drop(app.update(key().message(true)));
        assert_eq!(position(&app), Some((first, 3)), "{chord}");
        drop(app.update(key().repeat(true).message(true)));
        assert_eq!(position(&app), Some((second, 3)), "held {chord}");

        app.settings.keyboard_shortcuts.command_palette = settings::parse_chords(chord);
        // The workspace captures a bound chord before the editor sees it.
        drop(app.update(key().message(true)));
        assert!(app.palette.is_open(), "{chord} opens the palette");
        assert_eq!(position(&app), Some((second, 3)), "bound {chord}");

        // Dismiss the palette while the chord is still held, so the next
        // repeat reaches the workspace again.
        drop(app.update(Message::Palette(palette_ui::Action::Close)));
        drop(app.update(key().repeat(true).message(true)));
        assert!(
            !app.palette.is_open(),
            "held {chord} leaves the palette closed"
        );
        assert_eq!(position(&app), Some((second, 3)), "held, bound {chord}");
    }
}

#[test]
fn find_navigation_retires_shown_and_pending_completion_across_caret_round_trip() {
    let executor = current_thread_runtime();
    let _entered = executor.enter();
    let (mut app, card, doc) = completion_intent_fixture_text("tail tail\n", true);
    drop(app.update(Message::Repository(RepositoryAction::OpenFind { card })));
    drop(
        app.update(Message::Repository(RepositoryAction::FindQueryChanged {
            card,
            query: "tail".into(),
        })),
    );
    let shown = publish_test_completions(&mut app, card, vec![completion_item("shown")]).remove(0);
    let pending = request_test_completion(&mut app, card);
    let version = app.lsp_ui.manager.document_version(doc);
    drop(app.update(editor_find_key(false).message(false)));
    let runtime = repository_runtime(&app, card);
    assert_ne!(runtime.cursor_position(), Some(pending.1));
    assert!(runtime.editor_completion_targets(card).is_empty());
    assert_completion_retired(&app, card);
    drop(app.update(editor_find_key(true).message(false)));
    let runtime = repository_runtime(&app, card);
    assert_eq!(runtime.cursor_position(), Some(pending.1));
    assert_eq!(runtime.editor_text().as_deref(), Some("tail tail\n"));
    assert_eq!(app.lsp_ui.manager.document_version(doc), version);
    app.apply_lsp_event(LspEvent::Completion {
        request: pending.0,
        doc,
        items: vec![completion_item("late")],
    });
    choose_completion(&mut app, card, shown);
    let runtime = repository_runtime(&app, card);
    assert_eq!(runtime.editor_text().as_deref(), Some("tail tail\n"));
    assert!(runtime.editor_completion_targets(card).is_empty());

    let fresh = request_test_completion(&mut app, card);
    app.apply_lsp_event(LspEvent::Completion {
        request: pending.0,
        doc,
        items: vec![completion_item("late")],
    });
    assert_eq!(
        app.lsp_ui.contexts[&card]
            .context
            .attachment
            .completion_request(),
        Some(fresh)
    );
    app.apply_lsp_event(LspEvent::Completion {
        request: fresh.0,
        doc,
        items: vec![completion_item("fresh")],
    });
    let target = shown_completions(&app, card)[0].clone();
    choose_completion(&mut app, card, target);
    let runtime = repository_runtime(&app, card);
    assert_eq!(runtime.editor_text().as_deref(), Some("freshtail tail\n"));
}

#[test]
fn same_text_find_replacement_retires_completion_without_advancing_text_version() {
    let executor = current_thread_runtime();
    let _entered = executor.enter();
    for all in [false, true] {
        let (mut app, card, doc) = completion_intent_fixture_text("tail tail\n", true);
        drop(app.update(Message::Repository(RepositoryAction::OpenFind { card })));
        drop(
            app.update(Message::Repository(RepositoryAction::FindQueryChanged {
                card,
                query: "tail".into(),
            })),
        );
        drop(
            app.update(Message::Repository(RepositoryAction::ReplaceQueryChanged {
                card,
                query: "tail".into(),
            })),
        );
        let shown = publish_test_completions(&mut app, card, vec![completion_item("shown")]);
        let pending = request_test_completion(&mut app, card);
        let version = app.lsp_ui.manager.document_version(doc);
        let runtime = repository_runtime(&app, card);
        assert_eq!(runtime.selected_text().as_deref(), Some("tail"));
        let dirty = runtime.is_dirty();
        drop(
            app.update(Message::Repository(RepositoryAction::ReplaceMatch {
                card,
                all,
            })),
        );
        let runtime = repository_runtime(&app, card);
        assert_eq!(runtime.editor_text().as_deref(), Some("tail tail\n"));
        // Replace walks on to the next match and Replace all keeps the
        // reader's place, so a match stays selected either way.
        assert_eq!(runtime.selected_text().as_deref(), Some("tail"));
        assert_eq!(runtime.is_dirty(), dirty);
        assert_eq!(app.lsp_ui.manager.document_version(doc), version);
        assert!(runtime.editor_completion_targets(card).is_empty());
        assert_completion_retired(&app, card);
        app.apply_lsp_event(LspEvent::Completion {
            request: pending.0,
            doc,
            items: vec![completion_item("late")],
        });
        choose_completion(&mut app, card, shown[0].clone());
        let runtime = repository_runtime(&app, card);
        assert_eq!(runtime.editor_text().as_deref(), Some("tail tail\n"));
    }
}

#[test]
fn deferred_find_selection_retires_completion_only_for_accepted_visible_callback() {
    use cosmic::iced::futures::{StreamExt, executor::block_on};
    let executor = current_thread_runtime();
    let _entered = executor.enter();
    for hidden in [false, true] {
        let (mut app, card, doc) = completion_intent_fixture_text("tail tail\n", true);
        drop(app.update(Message::Repository(RepositoryAction::OpenFind { card })));
        drop(
            app.update(Message::Repository(RepositoryAction::FindOptionsChanged {
                card,
                option: crate::ui_controls::FindOption::Regex,
                enabled: true,
            })),
        );
        let shown = publish_test_completions(&mut app, card, vec![completion_item("shown")]);
        let pending = request_test_completion(&mut app, card);
        let version = app.lsp_ui.manager.document_version(doc);
        let runtime = repository_runtime_mut(&mut app, card);
        let task = runtime.update(RepositoryAction::FindQueryChanged {
            card,
            query: "tail".into(),
        });
        let mut stream =
            iced::runtime::task::into_stream(task).expect("regex Find uses its real worker");
        // Poll only the Find future. The entered manager runtime is never
        // driven, so no discovery/server tasks can execute in this fixture.
        let result = block_on(async {
            loop {
                let event = stream.next().await.expect("Find produces a callback");
                if let iced::runtime::Action::Output(result @ RepositoryAction::FindLoaded { .. }) =
                    event
                {
                    break result;
                }
            }
        });
        let mut stale = result.clone();
        let RepositoryAction::FindLoaded { ticket, .. } = &mut stale else {
            unreachable!()
        };
        *ticket = uuid::Uuid::new_v4();
        drop(app.update(Message::Repository(stale)));
        let mut foreign = result.clone();
        let RepositoryAction::FindLoaded {
            card: foreign_card, ..
        } = &mut foreign
        else {
            unreachable!()
        };
        *foreign_card = CardId::new();
        drop(app.update(Message::Repository(foreign)));
        assert_eq!(
            app.lsp_ui.contexts[&card]
                .context
                .attachment
                .completion_request(),
            Some(pending)
        );
        assert_eq!(shown_completions(&app, card), shown);
        if hidden {
            let runtime = repository_runtime_mut(&mut app, card);
            drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true }));
            assert!(!runtime.editable_surface_visible());
        }
        drop(app.update(Message::Repository(result)));
        assert_eq!(app.lsp_ui.manager.document_version(doc), version);
        let runtime = repository_runtime(&app, card);
        assert_eq!(runtime.editor_text().as_deref(), Some("tail tail\n"));
        if hidden {
            assert_eq!(runtime.cursor_position(), Some(pending.1));
            assert_eq!(
                app.lsp_ui.contexts[&card]
                    .context
                    .attachment
                    .completion_request(),
                Some(pending)
            );
            assert_eq!(shown_completions(&app, card), shown);
        } else {
            assert_ne!(runtime.cursor_position(), Some(pending.1));
            assert!(runtime.editor_completion_targets(card).is_empty());
            assert_completion_retired(&app, card);
            app.apply_lsp_event(LspEvent::Completion {
                request: pending.0,
                doc,
                items: vec![completion_item("late")],
            });
            assert!(shown_completions(&app, card).is_empty());
        }
    }
}

#[test]
fn completion_caret_round_trip_retires_old_answer_and_accepts_a_fresh_request() {
    let executor = current_thread_runtime();
    let _entered = executor.enter();
    let (mut app, card, doc) = completion_intent_fixture();
    let version = app.lsp_ui.manager.document_version(doc);
    let (old, at) = request_test_completion(&mut app, card);
    for (step, motion) in [
        widget::text_editor::Motion::Right,
        widget::text_editor::Motion::Left,
    ]
    .into_iter()
    .enumerate()
    {
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card,
                action: widget::text_editor::Action::Move(motion),
            })),
        );
        if step == 0 {
            let runtime = repository_runtime(&app, card);
            assert_ne!(
                runtime.cursor_position(),
                Some(at),
                "the caret really leaves A"
            );
        }
    }
    let runtime = repository_runtime(&app, card);
    assert_eq!(runtime.cursor_position(), Some(at));
    assert_eq!(runtime.editor_text().as_deref(), Some("tail\n"));
    assert_eq!(app.lsp_ui.manager.document_version(doc), version);
    let old_answer = || LspEvent::Completion {
        request: old,
        doc,
        items: vec![completion_item("old")],
    };
    app.apply_lsp_event(old_answer());
    assert_completion_retired(&app, card);
    let runtime = repository_runtime(&app, card);
    assert!(runtime.editor_completion_targets(card).is_empty());

    let pending = request_test_completion(&mut app, card);
    assert_ne!(pending.0, old);
    app.apply_lsp_event(old_answer());
    assert_eq!(
        app.lsp_ui.contexts[&card]
            .context
            .attachment
            .completion_request(),
        Some(pending)
    );
    app.apply_lsp_event(LspEvent::Completion {
        request: pending.0,
        doc,
        items: vec![completion_item("fresh")],
    });
    let target = shown_completions(&app, card)[0].clone();
    choose_completion(&mut app, card, target);
    let runtime = repository_runtime(&app, card);
    assert_eq!(runtime.editor_text().as_deref(), Some("freshtail\n"));
    assert!(shown_completions(&app, card).is_empty());
}

#[test]
fn no_change_editor_intent_retires_shown_inspector_candidates_and_pending_request() {
    let executor = current_thread_runtime();
    let _entered = executor.enter();
    for action in [
        widget::text_editor::Action::Move(widget::text_editor::Motion::Left),
        widget::text_editor::Action::ClearSelection,
    ] {
        let (mut app, card, doc) = completion_intent_fixture();
        let target =
            publish_test_completions(&mut app, card, vec![completion_item("shown")]).remove(0);
        let version = app.lsp_ui.manager.document_version(doc);
        let pending = request_test_completion(&mut app, card);
        let state = app.lsp_ui.contexts.get_mut(&card).unwrap();
        state.context.attachment.results.locations =
            Some((crate::lsp::LocationKind::References, Vec::new()));
        state.context.attachment.results.diagnostics = vec![diagnostic("standing diagnostic")];
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card,
                action,
            })),
        );
        assert_eq!(app.lsp_ui.manager.document_version(doc), version);
        let state = &app.lsp_ui.contexts[&card];
        assert!(state.context.attachment.completion_request().is_none());
        assert!(state.context.attachment.results.completions.is_empty());
        assert!(state.context.attachment.results.locations.is_some());
        assert_eq!(state.context.attachment.results.diagnostics.len(), 1);
        app.apply_lsp_event(LspEvent::Completion {
            request: pending.0,
            doc,
            items: vec![completion_item("late")],
        });
        choose_completion(&mut app, card, target);
        let runtime = repository_runtime(&app, card);
        assert_eq!(runtime.cursor_position(), Some(pending.1));
        assert_eq!(runtime.editor_text().as_deref(), Some("tail\n"));
        assert!(runtime.editor_completion_targets(card).is_empty());
        assert!(shown_completions(&app, card).is_empty());
    }
}

#[test]
fn scroll_preserves_pending_and_shown_completion_and_inspector_activation() {
    let executor = current_thread_runtime();
    let _entered = executor.enter();
    let (mut app, card, doc) = completion_intent_fixture();
    let pending = request_test_completion(&mut app, card);
    let scroll = || {
        Message::Repository(RepositoryAction::EditorAction {
            card,
            action: widget::text_editor::Action::Scroll { lines: 2 },
        })
    };
    drop(app.update(scroll()));
    assert_eq!(
        app.lsp_ui.contexts[&card]
            .context
            .attachment
            .completion_request(),
        Some(pending)
    );
    app.apply_lsp_event(LspEvent::Completion {
        request: pending.0,
        doc,
        items: vec![completion_item("scroll")],
    });
    let target = shown_completions(&app, card)[0].clone();
    drop(app.update(scroll()));
    assert_eq!(shown_completions(&app, card), vec![target.clone()]);
    let runtime = repository_runtime(&app, card);
    assert_eq!(
        runtime.editor_completion_targets(card),
        vec![target.clone()]
    );
    choose_completion(&mut app, card, target);
    let runtime = repository_runtime(&app, card);
    assert_eq!(runtime.editor_text().as_deref(), Some("scrolltail\n"));
}

#[test]
fn rejected_hidden_and_foreign_editor_actions_preserve_completion_intents() {
    let executor = current_thread_runtime();
    let _entered = executor.enter();
    for control in 0..4 {
        let (mut app, card, _) = completion_intent_fixture();
        let targets = publish_test_completions(&mut app, card, vec![completion_item("current")]);
        let pending = request_test_completion(&mut app, card);
        let action_card = match control {
            0 => {
                app.dialogs.worktree = Some(WorktreeDialog::new(
                    ProjectId::new(),
                    PathBuf::from("/repo"),
                    WorktreeDraft::default(),
                ));
                assert!(app.modal_is_open());
                card
            }
            1 => {
                let runtime = repository_runtime_mut(&mut app, card);
                drop(runtime.update(RepositoryAction::ApplySourceSurface { card, diff: true }));
                assert!(runtime.shows_diff());
                assert!(!runtime.editable_surface_visible());
                card
            }
            2 => CardId::new(),
            _ => {
                app.cards.insert(card, CardRuntime::Settings);
                card
            }
        };
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card: action_card,
                action: widget::text_editor::Action::Move(widget::text_editor::Motion::Right),
            })),
        );
        assert_eq!(
            app.lsp_ui.contexts[&card]
                .context
                .attachment
                .completion_request(),
            Some(pending)
        );
        assert_eq!(shown_completions(&app, card), targets);
    }
}

/// Both UI routes must retain the chosen publication and exact edits,
/// including a replacement that reuses the same label.
#[test]
fn a_completion_whose_label_moved_is_not_applied() {
    let executor = current_thread_runtime();
    let _entered = executor.enter();
    for replacement_kind in 0..3 {
        let mut app = lsp_test_app();
        // Register a real document without driving discovery or a server.
        app.lsp_ui.manager = LspManager::new(AppSettings::default().language_servers);
        let card = repository_card(&mut app, "/repo");
        let (runtime, _) = RepositoryRuntime::open_fixture(card, "main.rs", "tail\n");
        app.cards
            .insert(card, CardRuntime::Repository(Box::new(runtime)));
        drop(app.drain_lsp_intents(card));
        let held =
            publish_test_completions(&mut app, card, vec![completion_item("alpha")]).remove(0);
        let mut replacement = completion_item(if replacement_kind == 0 {
            "beta"
        } else {
            "alpha"
        });
        if replacement_kind == 1 {
            replacement.edit.new_text = "different-edit".into();
        }
        let expected = format!("{}tail\n", replacement.edit.new_text);
        let fresh = publish_test_completions(&mut app, card, vec![replacement]).remove(0);
        choose_completion(&mut app, card, held);
        assert_eq!(
            notice(&app),
            Some("The suggestions changed, so nothing was inserted.")
        );
        assert_eq!(shown_completions(&app, card).len(), 1);
        let runtime = repository_runtime(&app, card);
        assert_eq!(runtime.editor_text().as_deref(), Some("tail\n"));
        assert_eq!(
            runtime.editor_completion_targets(card).len(),
            1,
            "rejecting an old action must not dismiss the fresh response"
        );
        app.status = None;
        choose_completion(&mut app, card, fresh);
        let runtime = repository_runtime(&app, card);
        assert_eq!(runtime.editor_text().as_deref(), Some(expected.as_str()));
        assert!(shown_completions(&app, card).is_empty());
    }
}

/// An index past the end of a list that shrank must not panic or apply.
#[test]
fn a_completion_index_past_the_end_applies_nothing() {
    let mut app = lsp_test_app();
    let card = repository_card(&mut app, "/repo");
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "tail\n");
    runtime.set_editor_completions(vec![completion_item("alpha")]);
    let target = runtime.editor_completion_targets(card).remove(0);
    lsp_state(&mut app, card)
        .context
        .attachment
        .results
        .completions = vec![target.clone()];
    drop(app.update_editor_lsp(
        card,
        repository_widget::EditorLspAction::Choose { index: 4, target },
    ));
    assert_eq!(notice(&app), None);
    assert_eq!(shown_completions(&app, card).len(), 1);
}

/// A card the saved state could not restore is reported until the card
/// opens here anyway, from a shared view that still holds it (#3062).
#[test]
fn a_card_restore_report_stands_until_the_card_opens() {
    let mut app = context_inspector_test_app(true);
    let card = app.durable.cards[0].clone();
    Arc::make_mut(&mut app.durable)
        .cards
        .retain(|held| held.id != card.id);
    let notice = card_restore_notice(&cagents_window_store::RestoreWarning {
        card: card.id,
        title: "git log".into(),
        problem: cagents_window_store::RestoreProblem::Unreadable(
            "corrupt stored terminal continuity".into(),
        ),
    });
    assert_eq!(
        notice.message,
        "Could not restore “git log”. Its saved data is kept."
    );
    assert_eq!(
        notice.details.as_deref(),
        Some("corrupt stored terminal continuity")
    );
    app.notices.record(notice);
    let key = NoticeKey::CardRestore(card.id);
    app.resolve_card_notices();
    assert!(app.notices.has(key.clone()), "the card is still missing");

    Arc::make_mut(&mut app.durable).cards.push(card);
    app.resolve_card_notices();
    assert!(!app.notices.has(key));

    // A missing record leaves nothing kept to claim.
    let missing = card_restore_notice(&cagents_window_store::RestoreWarning {
        card: CardId::new(),
        title: "git log".into(),
        problem: cagents_window_store::RestoreProblem::Missing,
    });
    assert_eq!(
        missing.message,
        "Could not restore “git log”: its saved record is missing."
    );
    assert_eq!(missing.details, None);
}

/// Two cards can hold two documents at once, and diagnostics arrive
/// unsolicited for either. Routing them by anything but the document id
/// puts one file's errors on another file's card.
#[test]
fn diagnostics_land_on_the_card_that_owns_the_document() {
    // Enter without driving: production open registers a manager-owned
    // version, but discovery and language-server processes never run.
    let executor = current_thread_runtime();
    let _entered = executor.enter();
    let mut app = lsp_test_app();
    app.lsp_ui.manager = LspManager::new(AppSettings::default().language_servers);
    let first = repository_card(&mut app, "/repo");
    let second = repository_card(&mut app, "/repo");
    for (card, name, text) in [
        (first, "first.rs", "first\n"),
        (second, "second.rs", "second\n"),
    ] {
        let (runtime, _) = RepositoryRuntime::open_fixture(card, name, text);
        app.cards
            .insert(card, CardRuntime::Repository(Box::new(runtime)));
        drop(app.drain_lsp_intents(card));
        let doc = app.lsp_document(card).unwrap();
        assert_eq!(app.lsp_ui.manager.document_version(doc), Some(1));
        assert_eq!(app.lsp_ui.documents.get(&doc), Some(&card));
        assert_eq!(
            app.lsp_ui.contexts[&card].context.attachment.document,
            Some(doc)
        );
    }
    let first_doc = app.lsp_document(first).unwrap();
    let second_doc = app.lsp_document(second).unwrap();
    assert_ne!(first_doc, second_doc);
    let publish = |doc, message: &str| {
        Message::Lsp(LspEvent::Diagnostics {
            doc,
            version: 1,
            items: vec![diagnostic(message)],
        })
    };
    drop(app.update(publish(second_doc, "second diagnostic")));
    assert_eq!(
        app.lsp_ui.contexts[&second]
            .context
            .attachment
            .results
            .diagnostics,
        vec![diagnostic("second diagnostic")]
    );
    assert_eq!(
        app.lsp_ui.contexts[&second]
            .context
            .attachment
            .diagnostics_version(),
        Some(1)
    );
    assert!(
        app.lsp_ui.contexts[&first]
            .context
            .attachment
            .results
            .diagnostics
            .is_empty()
    );
    assert_eq!(
        app.lsp_ui.contexts[&first]
            .context
            .attachment
            .diagnostics_version(),
        None
    );
    for (card, expected) in [(first, false), (second, true)] {
        let runtime = repository_runtime(&app, card);
        assert_eq!(runtime.diagnostic_navigation_available(), expected);
    }

    drop(app.update(publish(first_doc, "first diagnostic")));
    assert_eq!(
        app.lsp_ui.contexts[&first]
            .context
            .attachment
            .results
            .diagnostics,
        vec![diagnostic("first diagnostic")]
    );
    assert_eq!(
        app.lsp_ui.contexts[&first]
            .context
            .attachment
            .diagnostics_version(),
        Some(1)
    );
    assert_eq!(
        app.lsp_ui.contexts[&second]
            .context
            .attachment
            .results
            .diagnostics,
        vec![diagnostic("second diagnostic")]
    );
    let runtime = repository_runtime(&app, first);
    assert!(runtime.diagnostic_navigation_available());

    app.close_lsp_document(second);
    assert_eq!(app.lsp_ui.manager.document_version(second_doc), None);
    assert!(!app.lsp_ui.documents.contains_key(&second_doc));
    drop(app.update(publish(second_doc, "late closed diagnostic")));
    assert!(
        app.lsp_ui.contexts[&second]
            .context
            .attachment
            .results
            .diagnostics
            .is_empty()
    );
    assert_eq!(
        app.lsp_ui.contexts[&second]
            .context
            .attachment
            .diagnostics_version(),
        None
    );
    let runtime = repository_runtime(&app, second);
    assert!(!runtime.diagnostic_navigation_available());
    assert_eq!(
        app.lsp_ui.contexts[&first]
            .context
            .attachment
            .results
            .diagnostics,
        vec![diagnostic("first diagnostic")]
    );
}

#[test]
fn diagnostics_for_an_unregistered_document_cannot_install_answers() {
    let mut app = lsp_test_app();
    let card = repository_card(&mut app, "/repo");
    let doc = LspDocumentId(1);
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "first.rs", "first\n");
    runtime.set_lsp_document(Some(doc));
    app.cards
        .insert(card, CardRuntime::Repository(Box::new(runtime)));
    // Deliberately retain the old test's incomplete App-only registration.
    // It is not authority to publish when the manager has no document.
    lsp_state(&mut app, card).context.attachment.document = Some(doc);
    app.lsp_ui.documents.insert(doc, card);
    assert_eq!(app.lsp_ui.manager.document_version(doc), None);
    drop(app.update(Message::Lsp(LspEvent::Diagnostics {
        doc,
        version: 1,
        items: vec![diagnostic("unregistered diagnostic")],
    })));
    assert!(
        app.lsp_ui.contexts[&card]
            .context
            .attachment
            .results
            .diagnostics
            .is_empty()
    );
    assert_eq!(
        app.lsp_ui.contexts[&card]
            .context
            .attachment
            .diagnostics_version(),
        None
    );
    let runtime = repository_runtime(&app, card);
    assert!(!runtime.diagnostic_navigation_available());
}

/// An event for a document nobody holds any more has no surface to land on.
#[test]
fn an_event_for_a_closed_document_is_dropped() {
    let mut app = lsp_test_app();
    let card = repository_card(&mut app, "/repo");
    lsp_state(&mut app, card).context.attachment.document = Some(LspDocumentId(1));
    app.lsp_ui.documents.insert(LspDocumentId(1), card);

    app.apply_lsp_event(LspEvent::Diagnostics {
        doc: LspDocumentId(9),
        version: 1,
        items: vec![diagnostic("undefined name")],
    });

    assert!(
        app.lsp_ui.contexts[&card]
            .context
            .attachment
            .results
            .diagnostics
            .is_empty()
    );
}

/// A desync means the two sides disagreed about the text every answer was
/// computed against. The buffer survives; the answers cannot.
#[test]
fn a_desync_drops_the_answers_and_keeps_the_diagnostics() {
    let mut app = lsp_test_app();
    let card = repository_card(&mut app, "/repo");
    let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "tail\n");
    runtime.set_lsp_document(Some(LspDocumentId(1)));
    runtime.set_editor_completions(vec![completion_item("alpha")]);
    let target = runtime.editor_completion_targets(card).remove(0);
    app.cards
        .insert(card, CardRuntime::Repository(Box::new(runtime)));
    app.lsp_ui.documents.insert(LspDocumentId(1), card);
    let state = lsp_state(&mut app, card);
    state.context.attachment.document = Some(LspDocumentId(1));
    state.context.attachment.results.completions = vec![target.clone()];
    state.context.attachment.results.locations =
        Some((crate::lsp::LocationKind::Definition, Vec::new()));
    state.context.attachment.results.diagnostics = vec![diagnostic("undefined name")];

    app.apply_lsp_event(LspEvent::DocumentDesynced {
        doc: LspDocumentId(1),
        version: 12,
        error: LspError::NoServer,
    });

    let state = &app.lsp_ui.contexts[&card];
    assert!(state.context.attachment.results.completions.is_empty());
    assert!(state.context.attachment.results.locations.is_none());
    // Diagnostics are the server's own standing answer, replaced on its
    // schedule, and are refused by version at the point of use instead.
    assert_eq!(state.context.attachment.results.diagnostics.len(), 1);
    assert!(state.context.notice.is_some());
    let runtime = repository_runtime(&app, card);
    assert!(runtime.editor_completion_targets(card).is_empty());
    choose_completion(&mut app, card, target);
    let runtime = repository_runtime(&app, card);
    assert!(runtime.editor_completion_targets(card).is_empty());
    assert_eq!(runtime.editor_text().as_deref(), Some("tail\n"));
}

#[test]
fn dismiss_and_restart_retire_native_completion_answers_with_the_inspector() {
    for restart in [false, true] {
        let mut app = lsp_test_app();
        let card = repository_card(&mut app, "/repo");
        let (mut runtime, _) = RepositoryRuntime::lsp_open_fixture(card, "tail\n");
        runtime.set_lsp_document(Some(LspDocumentId(1)));
        runtime.set_editor_completions(vec![completion_item("alpha")]);
        runtime.set_editor_diagnostics(vec![diagnostic("standing")]);
        let target = runtime.editor_completion_targets(card).remove(0);
        assert!(runtime.diagnostic_navigation_available());
        app.cards
            .insert(card, CardRuntime::Repository(Box::new(runtime)));
        let state = lsp_state(&mut app, card);
        state.context.attachment.document = Some(LspDocumentId(1));
        state.context.attachment.results.completions = vec![target.clone()];
        state.context.attachment.results.diagnostics = vec![diagnostic("standing")];
        let action = if restart {
            InspectorAction::RestartLanguageServer(card)
        } else {
            InspectorAction::DismissLspResults(card)
        };
        drop(app.update_lsp(action));
        assert!(shown_completions(&app, card).is_empty());
        assert_eq!(
            app.lsp_ui.contexts[&card]
                .context
                .attachment
                .results
                .diagnostics
                .is_empty(),
            restart
        );
        choose_completion(&mut app, card, target);
        let runtime = repository_runtime(&app, card);
        assert!(runtime.editor_completion_targets(card).is_empty());
        assert_eq!(runtime.editor_text().as_deref(), Some("tail\n"));
        assert_eq!(runtime.diagnostic_navigation_available(), !restart);
    }
}

/// The Problems section's details fold and unfold on request, and a restart
/// or dismissal folds them, so the next failure doesn't arrive unfolded.
#[test]
fn language_server_details_unfold_until_restart_dismissal_or_another_file() {
    let mut app = lsp_test_app();
    let card = repository_card(&mut app, "/repo");
    lsp_state(&mut app, card).context.attachment.document = Some(LspDocumentId(1));
    app.lsp_ui.documents.insert(LspDocumentId(1), card);
    lsp_state(&mut app, card)
        .context
        .set_status(LspStatus::Missing {
            server: "typescript-language-server".into(),
            program: "typescript-language-server".into(),
        });
    let details = |app: &Cagents| app.lsp_ui.contexts[&card].context.details_open;

    let _ = app.update_lsp(InspectorAction::ToggleLanguageServerDetails(card));
    assert!(details(&app));
    let _ = app.update_lsp(InspectorAction::ToggleLanguageServerDetails(card));
    assert!(!details(&app));

    let _ = app.update_lsp(InspectorAction::ToggleLanguageServerDetails(card));
    let _ = app.update_lsp(InspectorAction::RestartLanguageServer(card));
    assert!(!details(&app), "a restart left the old reason unfolded");

    let _ = app.update_lsp(InspectorAction::ToggleLanguageServerDetails(card));
    let _ = app.update_lsp(InspectorAction::DismissLspResults(card));
    assert!(!details(&app), "a dismissal left the details unfolded");

    let _ = app.update_lsp(InspectorAction::ToggleLanguageServerDetails(card));
    app.close_lsp_document(card);
    assert!(
        !details(&app),
        "the next file opened with the last one's details"
    );
}

/// A superseded request is the ordinary result of typing while one is in
/// flight. Reporting it would put a notice on screen for every keystroke.
#[test]
fn a_cancelled_request_is_not_reported() {
    let mut app = lsp_test_app();
    let card = repository_card(&mut app, "/repo");
    lsp_state(&mut app, card).context.attachment.document = Some(LspDocumentId(1));
    app.lsp_ui.documents.insert(LspDocumentId(1), card);

    app.apply_lsp_event(LspEvent::RequestFailed {
        request: crate::lsp::LspRequestId(1),
        doc: LspDocumentId(1),
        error: LspError::Cancelled,
    });
    assert!(app.lsp_ui.contexts[&card].context.notice.is_none());

    // A reply to a request the pane no longer waits on is not reported,
    // whatever its reason; one to the request it waits on is.
    app.apply_lsp_event(LspEvent::RequestFailed {
        request: crate::lsp::LspRequestId(2),
        doc: LspDocumentId(1),
        error: LspError::NoServer,
    });
    assert!(app.lsp_ui.contexts[&card].context.notice.is_none());
    lsp_state(&mut app, card)
        .context
        .attachment
        .references_requested(crate::lsp::LspRequestId(3));
    app.apply_lsp_event(LspEvent::RequestFailed {
        request: crate::lsp::LspRequestId(3),
        doc: LspDocumentId(1),
        error: LspError::NoServer,
    });
    assert!(app.lsp_ui.contexts[&card].context.notice.is_some());
}

#[tokio::test]
async fn a_queued_ready_cannot_replace_starting_after_restart() {
    let (manager, publisher) = crate::lsp::test_support::progress_fixture().await;
    let mut app = lsp_test_app();
    app.lsp_ui.manager = manager;
    let card = repository_card(&mut app, "/repo");
    let doc = publisher.doc;
    lsp_state(&mut app, card).context.attachment.document = Some(doc);
    app.lsp_ui.documents.insert(doc, card);
    app.lsp_ui.manager.restart(doc);
    lsp_state(&mut app, card).context.status = Some(LspStatus::Starting);
    app.apply_lsp_event(publisher.ready.clone());
    assert_eq!(
        app.lsp_ui.contexts[&card].context.status,
        Some(LspStatus::Starting)
    );
    let events = app.lsp_ui.manager.events();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(30), events.recv())
            .await
            .unwrap()
            .unwrap();
        if matches!(
            &event,
            LspEvent::Status {
                status: LspStatus::Ready,
                ..
            }
        ) {
            app.apply_lsp_event(event);
            break;
        }
    }
    assert_eq!(
        app.lsp_ui.contexts[&card].context.status,
        Some(LspStatus::Ready)
    );
    app.lsp_ui.manager.begin_shutdown().await;
}

#[test]
fn a_current_unbacked_refusal_keeps_its_reason_and_a_closed_one_is_ignored() {
    let mut app = lsp_test_app();
    app.lsp_ui.manager = LspManager::new(AppSettings::default().language_servers);
    let card = repository_card(&mut app, "/repo");
    let doc = LspDocumentId(1);
    lsp_state(&mut app, card).context.attachment.document = Some(doc);
    app.lsp_ui.documents.insert(doc, card);
    let language = app
        .lsp_ui
        .manager
        .language_for(Path::new("/repo/a.rs"))
        .unwrap();
    // This real admission refusal has no backing session or snapshot.
    let status = app.lsp_ui.manager.open(
        doc,
        Path::new("/repo/a.rs"),
        Path::new("/repo"),
        language,
        1,
        "",
    );
    assert!(matches!(status, LspStatus::Unavailable { .. }));
    assert_eq!(app.lsp_ui.manager.status(doc), LspStatus::Disabled);
    let event = app.lsp_ui.manager.events().try_recv().unwrap();
    app.apply_lsp_event(event.clone());
    assert_eq!(app.lsp_ui.contexts[&card].context.status, Some(status));
    app.lsp_ui.manager.close(doc);
    lsp_state(&mut app, card).context.status = Some(LspStatus::Starting);
    app.apply_lsp_event(event);
    assert_eq!(
        app.lsp_ui.contexts[&card].context.status,
        Some(LspStatus::Starting)
    );
}

/// The fixture server's "Indexing" progress report.
fn indexing(percentage: Option<u32>, done: bool) -> crate::lsp::LspProgress {
    crate::lsp::LspProgress {
        token: "indexing".into(),
        title: Some("Indexing".into()),
        message: None,
        percentage,
        done,
    }
}

/// Progress occupies the notice slot until its producer marks it done.
#[tokio::test]
async fn progress_occupies_the_notice_slot_until_it_is_done() {
    let (manager, publisher) = crate::lsp::test_support::progress_fixture().await;
    let mut app = lsp_test_app();
    app.lsp_ui.manager = manager;
    let card = repository_card(&mut app, "/repo");
    lsp_state(&mut app, card).context.attachment.document = Some(LspDocumentId(1));
    app.lsp_ui.documents.insert(LspDocumentId(1), card);

    app.apply_lsp_event(publisher.publish(indexing(Some(40), false)).await);
    assert_eq!(
        app.lsp_ui.contexts[&card].context.notice,
        Some(inspector::LspNotice::Progress("Indexing (40%)".into()))
    );

    app.apply_lsp_event(publisher.publish(indexing(Some(100), true)).await);
    assert!(app.lsp_ui.contexts[&card].context.notice.is_none());
    app.lsp_ui.manager.begin_shutdown().await;
}

/// A location arrives absolute and the card's file list is
/// worktree-relative. A target the worktree does not contain has no row to
/// open, and must not be guessed at.
#[test]
fn a_jump_outside_the_worktree_opens_nothing() {
    let mut app = lsp_test_app();
    let card = repository_card(&mut app, "/repo");

    let _ = app.update_lsp(InspectorAction::JumpToLspLocation {
        card,
        path: PathBuf::from("/elsewhere/other.rs"),
        at: LspPosition::new(1, 0),
        coordinates: LspCoordinates::Scalar,
    });

    assert_eq!(
        notice(&app),
        Some("That definition is outside this worktree.")
    );
    assert!(!app.lsp_ui.pending_jumps.contains_key(&card));
}

/// A jump into a file the card is not showing parks until that file is the
/// open buffer: a column is only placeable against the text it indexes.
#[test]
fn a_jump_into_another_file_parks_until_it_is_open() {
    let mut app = lsp_test_app();
    let card = repository_card(&mut app, "/repo");

    let task = app.update_lsp(InspectorAction::JumpToLspLocation {
        card,
        path: PathBuf::from("/repo/src/other.rs"),
        at: LspPosition::new(4, 2),
        coordinates: LspCoordinates::Utf16,
    });

    // Parking without asking the card to open the file is a jump that never
    // lands: that open is the only thing that releases it, and the file
    // list it addresses is keyed on the worktree-relative path.
    assert!(matches!(
        task_app_message(task),
        Message::Repository(RepositoryAction::OpenFile { card: at, ref path })
            if at == card && path == Path::new("src/other.rs")
    ));
    let parked = app
        .lsp_ui
        .pending_jumps
        .get(&card)
        .expect("the jump is parked on the open");
    // Parked absolute, because that is the side the *next* open reports and
    // the only side the two can be compared on.
    assert_eq!(parked.path, PathBuf::from("/repo/src/other.rs"));
    assert_eq!(parked.at, LspPosition::new(4, 2));
    assert_eq!(parked.coordinates, LspCoordinates::Utf16);
    assert_eq!(notice(&app), None);
}

#[test]
fn a_confirmed_git_retry_resolves_its_failed_commit_notice() {
    let mut app = context_inspector_test_app(false);
    let key = install_panel(&mut app);
    app.active_workspace = Some(key.canonical_path.clone());
    let notice_key = NoticeKey::GitCommit(key.clone());
    app.notices.record(TransientNotice::warning(
        Raised::Background,
        "Unrelated report",
    ));
    let first = app
        .begin_mutation(&key, MutationKind::Commit, None)
        .unwrap();
    let (report, committed) = commit_report(Ok(CommitOutcome::NotCreated {
        failure: crate::repository::MutationFailure::Rejected {
            reason: "fixture pre-commit refusal".into(),
        },
    }));
    assert!(report.is_some() && !committed);
    source_control_mutated(&mut app, &key, first, report, committed);
    assert!(app.notices.has(notice_key.clone()));
    assert!(source_control(&app).error.is_some());
    let original_notice = app.notices.recent().next().unwrap().notice.clone();
    let retry = app
        .begin_mutation(&key, MutationKind::Commit, None)
        .unwrap();
    assert!(
        app.notices.has(notice_key.clone()),
        "admission is not success"
    );
    assert_eq!(app.notices.recent().next().unwrap().notice, original_notice);
    let (report, committed) = commit_report(Ok(CommitOutcome::Created {
        oid: crate::repository::Oid::parse_object("a".repeat(40)).unwrap(),
        warnings: Vec::new(),
    }));
    assert!(report.is_none() && committed);
    source_control_mutated(&mut app, &key, retry, report, committed);
    assert!(!app.notices.has(notice_key));
    assert!(source_control(&app).error.is_none());
    let said: Vec<_> = app
        .notices
        .recent()
        .map(|entry| entry.notice.message.clone())
        .collect();
    assert_eq!(said, ["Committed your changes", "Unrelated report"]);
}

#[test]
fn a_push_fetch_or_pull_that_works_clears_only_its_own_earlier_refusal() {
    let mut app = context_inspector_test_app(false);
    let key = install_panel(&mut app);
    app.active_workspace = Some(key.canonical_path.clone());
    let kinds = [
        (
            MutationKind::Push,
            MutationOperation::Push,
            NoticeKey::GitPush(key.clone()),
        ),
        (
            MutationKind::Fetch,
            MutationOperation::Fetch,
            NoticeKey::GitFetch(key.clone()),
        ),
        (
            MutationKind::Pull,
            MutationOperation::Pull,
            NoticeKey::GitPull(key.clone()),
        ),
    ];
    for (kind, operation, _) in &kinds {
        for _ in 0..2 {
            let id = app.begin_mutation(&key, *kind, None).unwrap();
            let report = MutationReport::worker_failed(*operation, "fixture refusal");
            source_control_mutated(&mut app, &key, id, Some(report), false);
        }
    }
    assert_eq!(app.notices.len(), 3, "a second refusal replaces the first");
    for (position, (kind, _, notice)) in kinds.iter().enumerate() {
        assert!(app.notices.has(notice.clone()));
        let id = app.begin_mutation(&key, *kind, None).unwrap();
        source_control_mutated(&mut app, &key, id, None, false);
        assert!(!app.notices.has(notice.clone()));
        // The panel may have nothing left to show for a push.
        if *kind == MutationKind::Push {
            let said = &app.notices.recent().next().unwrap().notice;
            assert_eq!(said.message, "Pushed your branch");
        }
        for (_, _, later) in &kinds[position + 1..] {
            assert!(app.notices.has(later.clone()), "another action's stays");
        }
    }
}

/// The row or banner that asked is gone by then, which says nothing to
/// someone who can't see it go.
#[test]
fn a_stash_or_an_operation_s_step_says_what_became_of_it() {
    let mut app = context_inspector_test_app(false);
    let key = install_panel(&mut app);
    app.active_workspace = Some(key.canonical_path.clone());
    for (kind, operation, said) in [
        (
            MutationKind::Stash,
            MutationOperation::Stash,
            "Stashed your changes",
        ),
        (
            MutationKind::RestoreStash,
            MutationOperation::RestoreStash,
            "Restored the stash",
        ),
        (
            MutationKind::DropStash,
            MutationOperation::DropStash,
            "Deleted the stash",
        ),
        (
            MutationKind::Continue,
            MutationOperation::Continue(None),
            "Continued past that step",
        ),
        (
            MutationKind::Skip,
            MutationOperation::Skip,
            "Skipped that step",
        ),
    ] {
        let id = app.begin_mutation(&key, kind, None).unwrap();
        let refusal = MutationReport::worker_failed(operation, "fixture refusal");
        source_control_mutated(&mut app, &key, id, Some(refusal), false);
        assert_ne!(latest_notice(&app).message.as_str(), said, "it did not");
        let id = app.begin_mutation(&key, kind, None).unwrap();
        source_control_mutated(&mut app, &key, id, None, false);
        assert_eq!(latest_notice(&app).message.as_str(), said);
    }
}

/// Git keeps the commits of the steps already done, and is out of the
/// operation by the time it is said, so the notice names that and no more.
#[test]
fn aborting_says_which_operation_ended() {
    use crate::repository::{InProgressOperation, OperationKind};
    for (kind, said) in [
        (OperationKind::Merge, "Aborted the merge"),
        (OperationKind::Rebase, "Aborted the rebase"),
        (OperationKind::CherryPick, "Aborted the cherry-pick"),
        (OperationKind::Revert, "Aborted the revert"),
    ] {
        let mut app = context_inspector_test_app(false);
        let key = install_panel(&mut app);
        app.active_workspace = Some(key.canonical_path.clone());
        let source = app.sidebar_model.source_control.as_mut().unwrap();
        source.operation = Some(InProgressOperation {
            kind,
            pending_commit: false,
            sequence: true,
            subject: None,
            progress: None,
            message: None,
        });
        let id = app.begin_mutation(&key, MutationKind::Abort, None).unwrap();
        app.sidebar_model.source_control.as_mut().unwrap().operation = None;
        source_control_mutated(&mut app, &key, id, None, false);
        assert_eq!(latest_notice(&app).message.as_str(), said);
    }
}

/// The keyboard goes on from the Delete of a stash that went to the next
/// one's, where the same key pressed again only asks, however often. Someone
/// who has moved since is asked as ever.
#[test]
fn a_stash_is_deleted_by_a_repeated_key_only_where_the_reader_went() {
    let mut app = context_inspector_test_app(false);
    let key = install_panel(&mut app);
    app.active_workspace = Some(key.canonical_path.clone());
    let request = Message::Sidebar(SidebarAction::RequestDropStash {
        key,
        stash: crate::repository::Stash {
            oid: crate::repository::Oid::parse("1".repeat(40)).unwrap(),
            branch: None,
            message: "notes.md".into(),
            unix_seconds: 0,
        },
    });
    let mut opens_on = |control: widget::Id| {
        let opened = app.update(request.clone());
        assert_eq!(task_focuses(opened, &control), (true, false));
        drop(app.update(Message::Sidebar(SidebarAction::CancelGitConfirmation)));
    };
    crate::interaction::note_keyboard_handed_on();
    // Each Enter that cancels leaves the next one on the same Delete.
    for _ in 0..3 {
        opens_on(sidebar::git_confirmation_cancel_id());
    }
    crate::interaction::note_reader_moved_on();
    opens_on(sidebar::git_confirmation_confirm_id());
}

/// "Amend last commit" goes as the commit box comes, so the keyboard goes to
/// the message. The box's own checkbox stays and keeps it.
#[test]
fn amending_the_last_commit_by_keyboard_goes_on_to_its_message() {
    let mut app = context_inspector_test_app(false);
    let key = install_panel(&mut app);
    app.active_workspace = Some(key.canonical_path.clone());
    let message = sidebar::commit_message_focus_id_for(app.inspector_panel_scope(), &key);
    let amend = |app: &mut Cagents, amend| {
        app.update(Message::Sidebar(SidebarAction::AmendChanged {
            key: key.clone(),
            amend,
        }))
    };
    assert!(task_focuses_unheld(amend(&mut app, true), &message));
    assert!(!task_focuses_unheld(amend(&mut app, false), &message));
    assert_eq!(task_focuses(amend(&mut app, true), &message), (false, true));

    // Asked in a pane's own panel, it goes to the message there.
    let card = CardId::new();
    let own = sidebar::commit_message_focus_id_for(sidebar::PanelScope::Pane(card), &key);
    assert_ne!(own, message);
    let asked = || {
        Message::InspectorSidebar(
            card,
            SidebarAction::AmendChanged {
                key: key.clone(),
                amend: true,
            },
        )
    };
    assert!(task_focuses_unheld(app.update(asked()), &own));
    assert!(!task_focuses_unheld(app.update(asked()), &message));
}

/// Both write the worktree's files, and an undo changes the rows a click
/// would be waiting for.
#[test]
fn undoing_a_discard_waits_for_a_fetch_or_pull_and_nothing_waits_behind_it() {
    let mut app = context_inspector_test_app(false);
    let key = install_panel(&mut app);
    app.active_workspace = Some(key.canonical_path.clone());
    app.sidebar_state.offer_discard_undo(
        &key,
        crate::repository::SavedDiscard {
            recovery: "discard-1".into(),
            paths: vec![RepoPath::parse("a.rs").unwrap()],
            conflict: false,
        },
    );
    let press = |app: &mut Cagents, action| drop(app.update(Message::Sidebar(action)));
    let running = |app: &Cagents| {
        let mutation = &app.source_control_mutations[&key.canonical_path];
        (mutation.kind, mutation.queue.behind)
    };
    let undo = SidebarAction::UndoDiscard { key: key.clone() };
    for kind in [MutationKind::Fetch, MutationKind::Pull] {
        let id = app.begin_mutation(&key, kind, None).unwrap();
        press(&mut app, undo.clone());
        assert_eq!(running(&app), (kind, None));
        source_control_mutated(&mut app, &key, id, None, false);
    }
    press(&mut app, undo);
    for action in [
        SidebarAction::Fetch {
            key: key.clone(),
            remote: "origin".into(),
        },
        SidebarAction::Stage {
            key: key.clone(),
            selection: vec![PathSelection::new(RepoPath::parse("b.rs").unwrap())],
        },
    ] {
        press(&mut app, action);
        assert_eq!(running(&app), (MutationKind::RestoreDiscarded, None));
    }
}

#[test]
fn git_notice_resolution_keeps_other_worktrees_and_mutation_kinds() {
    let mut app = context_inspector_test_app(false);
    let key = install_panel(&mut app);
    let sibling = app
        .sidebar_model
        .worktree_at(Path::new("/repo/fix-sidebar"))
        .unwrap();
    let primary_notice = NoticeKey::GitCommit(key.clone());
    let sibling_notice = NoticeKey::GitCommit(sibling.clone());
    for target in [&key, &sibling] {
        app.active_workspace = Some(target.canonical_path.clone());
        drop(app.rebind_source_control());
        let operation = app
            .begin_mutation(target, MutationKind::Commit, None)
            .unwrap();
        let (report, committed) = commit_report(Ok(CommitOutcome::NotCreated {
            failure: crate::repository::MutationFailure::Rejected {
                reason: "fixture refusal".into(),
            },
        }));
        source_control_mutated(&mut app, target, operation, report, committed);
    }
    assert!(app.notices.has(primary_notice.clone()));
    assert!(app.notices.has(sibling_notice.clone()));
    app.active_workspace = Some(key.canonical_path.clone());
    drop(app.rebind_source_control());
    let operation = app.begin_mutation(&key, MutationKind::Stage, None).unwrap();
    let report = mutation_report(
        MutationOperation::Stage,
        Ok(MutationOutcome::Applied { paths: Vec::new() }),
    );
    assert!(report.is_none());
    source_control_mutated(&mut app, &key, operation, report, false);
    assert!(
        app.notices.has(primary_notice.clone()),
        "Stage cannot resolve Commit"
    );
    assert!(app.notices.has(sibling_notice.clone()));
    app.active_workspace = Some(sibling.canonical_path.clone());
    drop(app.rebind_source_control());
    let operation = app
        .begin_mutation(&sibling, MutationKind::Commit, None)
        .unwrap();
    let (report, committed) = commit_report(Ok(CommitOutcome::Created {
        oid: crate::repository::Oid::parse_object("b".repeat(40)).unwrap(),
        warnings: Vec::new(),
    }));
    source_control_mutated(&mut app, &sibling, operation, report, committed);
    assert!(!app.notices.has(sibling_notice));
    assert!(app.notices.has(primary_notice));
}

#[test]
fn a_stale_git_completion_cannot_clear_or_replace_a_newer_owners_notice() {
    let mut app = context_inspector_test_app(false);
    let key = install_panel(&mut app);
    app.active_workspace = Some(key.canonical_path.clone());
    let notice_key = NoticeKey::GitCommit(key.clone());
    let first = app
        .begin_mutation(&key, MutationKind::Commit, None)
        .unwrap();
    let (report, committed) = commit_report(Ok(CommitOutcome::NotCreated {
        failure: crate::repository::MutationFailure::Rejected {
            reason: "first refusal".into(),
        },
    }));
    source_control_mutated(&mut app, &key, first, report, committed);
    let first_notice = app.notices.recent().next().unwrap().clone();
    let retry = app
        .begin_mutation(&key, MutationKind::Commit, None)
        .unwrap();
    source_control_mutated(&mut app, &key, first, None, true);
    assert_eq!(app.source_control_mutations[&key.canonical_path].id, retry);
    assert_eq!(app.notices.recent().next().unwrap(), &first_notice);
    let (report, committed) = commit_report(Ok(CommitOutcome::NotCreated {
        failure: crate::repository::MutationFailure::Rejected {
            reason: "newer refusal".into(),
        },
    }));
    source_control_mutated(&mut app, &key, retry, report, committed);
    let replacement = app.notices.recent().next().unwrap().clone();
    assert_ne!(replacement.id, first_notice.id);
    assert_eq!(app.notices.len(), 1, "same-key retry replaces its report");
    let newest = app
        .begin_mutation(&key, MutationKind::Commit, None)
        .unwrap();
    source_control_mutated(
        &mut app,
        &key,
        retry,
        Some(MutationReport::worker_failed(
            MutationOperation::Stage,
            "stale other failure",
        )),
        false,
    );
    drop(app.update(Message::DismissNotice(first_notice.id)));
    assert_eq!(app.source_control_mutations[&key.canonical_path].id, newest);
    assert_eq!(app.notices.recent().next().unwrap(), &replacement);
    assert!(app.notices.has(notice_key.clone()));
    let (report, committed) = commit_report(Ok(CommitOutcome::Created {
        oid: crate::repository::Oid::parse_object("c".repeat(40)).unwrap(),
        warnings: Vec::new(),
    }));
    source_control_mutated(&mut app, &key, newest, report, committed);
    assert!(!app.notices.has(notice_key));
}

#[test]
fn successful_stage_of_another_selection_keeps_unkeyed_failure_partial_and_unknown_notices() {
    use crate::repository::{MutationFailure, PathSelection, RepoPath};

    let path_a = RepoPath::parse("src/a.rs").unwrap();
    let path_b = RepoPath::parse("src/b.rs").unwrap();
    let path_c = RepoPath::parse("src/c.rs").unwrap();
    assert_ne!(path_a, path_b);
    for outcome in [
        MutationOutcome::NotApplied {
            failure: MutationFailure::Rejected {
                reason: "A was refused before execution".into(),
            },
        },
        MutationOutcome::PartiallyApplied {
            paths: vec![path_a.clone()],
            failures: vec![MutationFailure::Rejected {
                reason: "another selected path refused".into(),
            }],
        },
        MutationOutcome::OutcomeUnknown {
            failure: MutationFailure::Rejected {
                reason: "A has no completion proof".into(),
            },
        },
    ] {
        let mut app = context_inspector_test_app(false);
        let key = install_panel(&mut app);
        app.active_workspace = Some(key.canonical_path.clone());

        // Use the public reducer's selected-path action, not a synthetic
        // begin_mutation which could conceal loss of the original subject.
        // Worker tasks are not polled: these are callback custody oracles,
        // not actual Git or filesystem qualification.
        let selected_a = if matches!(&outcome, MutationOutcome::PartiallyApplied { .. }) {
            vec![path_a.clone(), path_c.clone()]
        } else {
            vec![path_a.clone()]
        };
        drop(
            app.update(Message::Sidebar(SidebarAction::Stage {
                key: key.clone(),
                selection: selected_a
                    .into_iter()
                    .map(|path| PathSelection {
                        path,
                        old_path: None,
                    })
                    .collect(),
            })),
        );
        let first = app.source_control_mutations[&key.canonical_path].clone();
        assert_eq!(first.kind, MutationKind::Stage);
        let report = mutation_report(MutationOperation::Stage, Ok(outcome));
        assert!(report.is_some());
        source_control_mutated(&mut app, &key, first.id, report, false);
        assert_eq!(app.notices.len(), 1);
        let original = app.notices.recent().next().unwrap().clone();
        assert_eq!(original.notice.key, None);
        assert_eq!(original.expires_at, None);

        drop(app.update(Message::Sidebar(SidebarAction::Stage {
            key: key.clone(),
            selection: vec![PathSelection {
                path: path_b.clone(),
                old_path: None,
            }],
        })));
        let second = app.source_control_mutations[&key.canonical_path].clone();
        assert_eq!(second.kind, MutationKind::Stage);
        assert_ne!(second.id, first.id);
        let report = mutation_report(
            MutationOperation::Stage,
            Ok(MutationOutcome::Applied {
                paths: vec![path_b.clone()],
            }),
        );
        assert!(report.is_none());
        source_control_mutated(&mut app, &key, second.id, report, false);
        assert!(
            !app.source_control_mutations
                .contains_key(&key.canonical_path)
        );
        assert!(source_control(&app).error.is_none());
        let said: Vec<_> = app.notices.recent().collect();
        assert_eq!(said.len(), 2);
        assert_eq!(said[0].notice.message, "Staged the changes");
        assert_eq!(
            said[1], &original,
            "Stage(B) success does not resolve Stage(A)'s failure or uncertainty"
        );
    }
}

#[test]
fn git_mutation_ownership_survives_navigation_and_fences_old_completions() {
    let mut app = context_inspector_test_app(false);
    let key = install_panel(&mut app);
    let sibling = app
        .sidebar_model
        .worktree_at(Path::new("/repo/fix-sidebar"))
        .unwrap();
    app.active_workspace = Some(key.canonical_path.clone());
    let first = app.begin_mutation(&key, MutationKind::Stage, None).unwrap();
    app.active_workspace = Some(sibling.canonical_path.clone());
    drop(app.rebind_source_control());
    assert!(!source_control(&app).busy());
    let other = app
        .begin_mutation(&sibling, MutationKind::Push, None)
        .unwrap();
    app.active_workspace = Some(key.canonical_path.clone());
    drop(app.rebind_source_control());
    assert!(source_control(&app).busy());
    assert!(
        app.begin_mutation(&key, MutationKind::Commit, None)
            .is_none()
    );
    source_control_mutated(&mut app, &sibling, other, None, false);
    assert!(
        source_control(&app).busy(),
        "another worktree's completion cannot release this command"
    );
    source_control_mutated(&mut app, &key, first, None, false);
    assert!(!source_control(&app).busy());
    let newer = app
        .begin_mutation(&key, MutationKind::Unstage, None)
        .unwrap();
    source_control_mutated(
        &mut app,
        &key,
        first,
        Some(MutationReport::worker_failed(
            MutationOperation::Stage,
            "stale failure",
        )),
        true,
    );
    assert!(source_control(&app).busy());
    assert_eq!(app.source_control_mutations[&key.canonical_path].id, newer);
    assert!(source_control(&app).error.is_none());
}

#[test]
fn a_slow_push_can_be_cancelled_from_any_panel_and_ends_without_a_failure() {
    let mut app = context_inspector_test_app(false);
    let key = install_panel(&mut app);
    app.active_workspace = Some(key.canonical_path.clone());
    let cancel = |app: &mut Cagents, key: &ActiveWorktreeKey| {
        drop(app.update(Message::Sidebar(SidebarAction::CancelMutation {
            key: key.clone(),
        })));
    };

    let push = app.begin_mutation(&key, MutationKind::Push, None).unwrap();
    let token = app.source_control_mutations[&key.canonical_path]
        .cancellation
        .clone();
    assert_eq!(
        source_control(&app).mutation_wait,
        sidebar::MutationWait::Brief
    );
    // A tick for an earlier command says nothing about this one.
    drop(app.update(Message::SourceControlMutationSlow {
        key: key.clone(),
        operation: uuid::Uuid::new_v4(),
    }));
    assert_eq!(
        source_control(&app).mutation_wait,
        sidebar::MutationWait::Brief
    );
    drop(app.update(Message::SourceControlMutationSlow {
        key: key.clone(),
        operation: push,
    }));
    assert_eq!(
        source_control(&app).mutation_wait,
        sidebar::MutationWait::Long { cancellable: true }
    );

    // Leaving for another worktree and coming back still offers it.
    let sibling = app
        .sidebar_model
        .worktree_at(Path::new("/repo/fix-sidebar"))
        .unwrap();
    app.active_workspace = Some(sibling.canonical_path.clone());
    drop(app.rebind_source_control());
    app.active_workspace = Some(key.canonical_path.clone());
    drop(app.rebind_source_control());
    assert_eq!(
        source_control(&app).mutation_wait,
        sidebar::MutationWait::Long { cancellable: true }
    );

    assert!(!token.is_cancelled());
    cancel(&mut app, &key);
    assert!(token.is_cancelled());
    assert_eq!(
        source_control(&app).mutation_wait,
        sidebar::MutationWait::Cancelling
    );
    assert!(source_control(&app).busy(), "Git has not stopped yet");

    let report = MutationReport::worker_failed(MutationOperation::Push, "stopped").cancelled();
    source_control_mutated(&mut app, &key, push, Some(report), false);
    assert!(!source_control(&app).busy());
    assert_eq!(
        source_control(&app)
            .error
            .as_ref()
            .map(|problem| problem.headline.as_str()),
        Some("Push cancelled.")
    );
    assert_eq!(app.notices.len(), 0, "the user knows: they cancelled it");

    // One that Git had already finished says so where it can be read, not only
    // among the notices.
    let pull = app.begin_mutation(&key, MutationKind::Pull, None).unwrap();
    drop(app.update(Message::SourceControlMutationSlow {
        key: key.clone(),
        operation: pull,
    }));
    cancel(&mut app, &key);
    source_control_mutated(&mut app, &key, pull, None, false);
    let notice = &app.notices.recent().next().unwrap().notice;
    assert_eq!(notice.message, "The pull was too far along to cancel");
    assert_eq!(notice.raised, Raised::Asked);
    assert_eq!(notice.severity, NoticeSeverity::Warning);

    // So does a fetch, which may have found nothing to show for it.
    let fetch = app.begin_mutation(&key, MutationKind::Fetch, None).unwrap();
    source_control_mutated(&mut app, &key, fetch, None, false);
    let notice = &app.notices.recent().next().unwrap().notice;
    assert_eq!(notice.message, "Fetched the remote’s commits");
    assert_eq!(notice.raised, Raised::Asked);
}

/// Cancel reaches the hook that is running, not only the panel's state.
#[tokio::test]
async fn cancelling_from_the_panel_stops_the_running_hook() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_path_buf();
    let git = |arguments: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&root)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(arguments)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        output.stdout
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.name", "Test"]);
    git(&["config", "user.email", "test@example.invalid"]);
    std::fs::write(root.join("file"), "one\n").unwrap();
    git(&["add", "file"]);
    git(&["commit", "-qm", "first"]);
    std::fs::write(root.join("file"), "two\n").unwrap();
    git(&["add", "file"]);
    let hook = root.join(".git/hooks/pre-commit");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\ntouch .git/hook-ran\nexec sleep 600\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let head = git(&["rev-parse", "HEAD"]);

    let mut app = context_inspector_test_app(false);
    let key = install_panel(&mut app);
    app.active_workspace = Some(key.canonical_path.clone());
    let operation = app
        .begin_mutation(&key, MutationKind::Commit, None)
        .unwrap();
    let task = app.mutation_task(
        key.clone(),
        operation,
        MutationOperation::Commit,
        RepositoryRequest::Commit {
            request: CommitRequest {
                worktree: root.clone(),
                message: "second".into(),
            },
            amend: false,
            amends: None,
            shown: None,
        },
        |reply| commit_report(reply.and_then(RepositoryReply::into_commit)),
    );
    let mut messages = iced::runtime::task::into_stream(task).unwrap();
    let report = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let Some(iced::runtime::Action::Output(cosmic::Action::App(message))) =
                messages.next().await
            else {
                continue;
            };
            match message {
                Message::SourceControlMutationSlow { .. } => {
                    drop(app.update(message));
                    while !root.join(".git/hook-ran").exists() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    drop(app.update(Message::Sidebar(SidebarAction::CancelMutation {
                        key: key.clone(),
                    })));
                }
                Message::SourceControlMutated { report, .. } => break report,
                other => panic!("{other:?}"),
            }
        }
    })
    .await
    .expect("cancelling ends the commit");
    assert_eq!(
        report.unwrap().outcome,
        sidebar::MutationReportOutcome::Cancelled
    );
    assert_eq!(git(&["rev-parse", "HEAD"]), head);
    assert!(!root.join(".git/index.lock").exists());
}

/// A commit message is saved with the window as it is typed, comes back for
/// its checkout, and goes once it is committed.
#[test]
fn a_commit_message_that_is_not_committed_is_saved_with_the_window() {
    let mut app = context_inspector_test_app(false);
    let key = install_panel(&mut app);
    app.active_workspace = Some(key.canonical_path.clone());
    app.navigation_save = None;
    drop(
        app.update(Message::Sidebar(SidebarAction::CommitMessageChanged {
            key: key.clone(),
            message: "Fix startup".into(),
        })),
    );
    assert!(app.navigation_save.is_some(), "typing alone saves it");
    app.navigation_save = None;
    drop(app.update(Message::Device(device_ui::Action::CommitMessage(
        "Tune the kernel".into(),
    ))));
    assert!(app.navigation_save.is_some());
    assert_eq!(app.window_close_transient_blocker(), None);
    let saved = app.persistent_workspace().unsent_text.clone();
    assert_eq!(saved.commits[&key.canonical_path].message, "Fix startup");
    assert_eq!(saved.device_commits[0].message, "Tune the kernel");

    let mut back = context_inspector_test_app(false);
    let key = install_panel(&mut back);
    back.active_workspace = Some(key.canonical_path.clone());
    back.restore_unsent_text(saved.clone());
    drop(back.rebind_source_control());
    assert_eq!(back.sidebar_state.commit_message_for(&key), "Fix startup");
    assert_eq!(back.unsent_text(), saved);

    let revision = back
        .sidebar_state
        .submitted_commit_revision(&key, "Fix startup", false);
    let commit = back
        .begin_mutation(&key, MutationKind::Commit, revision)
        .unwrap();
    source_control_mutated(&mut back, &key, commit, None, true);
    assert!(back.persistent_workspace().unsent_text.commits.is_empty());
}

#[test]
fn git_commit_completion_preserves_later_edits_and_settles_parked_drafts() {
    let mut app = context_inspector_test_app(false);
    let key = install_panel(&mut app);
    let sibling = app
        .sidebar_model
        .worktree_at(Path::new("/repo/fix-sidebar"))
        .unwrap();
    app.active_workspace = Some(key.canonical_path.clone());
    drop(
        app.update(Message::Sidebar(SidebarAction::CommitMessageChanged {
            key: key.clone(),
            message: "Submitted subject\n\nSubmitted body".into(),
        })),
    );
    let revision = app
        .sidebar_state
        .submitted_commit_revision(&key, app.sidebar_state.commit_message(), false)
        .unwrap();
    let first = app
        .begin_mutation(&key, MutationKind::Commit, Some(revision))
        .unwrap();
    drop(
        app.update(Message::Sidebar(SidebarAction::CommitEditorAction {
            key: key.clone(),
            action: iced::widget::text_editor::Action::Edit(
                iced::widget::text_editor::Edit::Paste(Arc::new("Later edit ".into())),
            ),
        })),
    );
    let later = app.sidebar_state.commit_message().to_owned();
    app.active_workspace = Some(sibling.canonical_path.clone());
    drop(app.rebind_source_control());
    drop(
        app.update(Message::Sidebar(SidebarAction::CommitMessageChanged {
            key: sibling.clone(),
            message: "Sibling draft".into(),
        })),
    );
    drop(
        app.update(Message::Sidebar(SidebarAction::CommitMessageChanged {
            key: key.clone(),
            message: "Departed widget".into(),
        })),
    );
    assert_eq!(app.sidebar_state.commit_message(), "Sibling draft");
    source_control_mutated(&mut app, &key, first, None, true);
    app.active_workspace = Some(key.canonical_path.clone());
    drop(app.rebind_source_control());
    assert_eq!(app.sidebar_state.commit_message(), later);
    let revision = app
        .sidebar_state
        .submitted_commit_revision(&key, &later, false)
        .unwrap();
    let second = app
        .begin_mutation(&key, MutationKind::Commit, Some(revision))
        .unwrap();
    app.active_workspace = Some(sibling.canonical_path.clone());
    drop(app.rebind_source_control());
    source_control_mutated(&mut app, &key, second, None, true);
    assert_eq!(app.sidebar_state.commit_message(), "Sibling draft");
    app.active_workspace = Some(key.canonical_path.clone());
    drop(app.rebind_source_control());
    assert!(
        app.sidebar_state.commit_message().is_empty(),
        "an unchanged submitted draft clears even when success arrives elsewhere"
    );
}

#[test]
fn files_result_changes_reset_scroll_and_reject_departed_worktrees() {
    use iced::advanced::{
        Layout, layout,
        widget::{Operation, Tree, operation},
    };
    let mut app = context_inspector_test_app(false);
    let key = install_panel(&mut app);
    let actions = [
        SidebarAction::FilesPage {
            key: key.clone(),
            page: 1,
        },
        SidebarAction::ToggleFilesFilter { key: key.clone() },
        SidebarAction::FilesQueryChanged {
            key: key.clone(),
            query: "file-0".into(),
        },
        SidebarAction::FilesQueryChanged {
            key: key.clone(),
            query: String::new(),
        },
        SidebarAction::FilesQueryChanged {
            key: key.clone(),
            query: "file-1".into(),
        },
        SidebarAction::ToggleFilesFilter { key: key.clone() },
    ];
    for action in actions {
        let task = app.update(Message::Sidebar(action));
        let renderer = headless_renderer();
        let mut element: Element<'_, Message> =
            widget::scrollable(widget::Space::new().height(1000))
                .id(sidebar::files_scroll_id(&key))
                .height(200)
                .into();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(300.0, 200.0)),
        );
        let mut scroll = operation::scrollable::scroll_to(
            sidebar::files_scroll_id(&key),
            operation::scrollable::AbsoluteOffset {
                x: None,
                y: Some(500.0),
            },
        );
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut scroll);
        #[derive(Default)]
        struct Offset(f32);
        impl Operation for Offset {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn scrollable(
                &mut self,
                _: Option<&widget::Id>,
                _: iced::Rectangle,
                _: iced::Rectangle,
                translation: iced::Vector,
                _: &mut dyn operation::Scrollable,
            ) {
                self.0 = translation.y;
            }
        }
        let mut before = Offset::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut before);
        assert_eq!(before.0, 500.0);
        let mut stream =
            iced::runtime::task::into_stream(task).expect("result change issues widget operation");
        let executor = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        while let Some(action) = executor.block_on(stream.next()) {
            if let iced::runtime::Action::Widget(mut operation) = action {
                element.as_widget_mut().operate(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &mut operation,
                );
            }
        }
        let mut after = Offset::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut after);
        assert_eq!(after.0, 0.0, "new results start at their first row");
    }
    assert_eq!(app.sidebar_state.files_query(), "");
    assert!(!app.sidebar_state.files_filter_open());
    let unchanged_sidebar = app.sidebar_state.clone();
    let departed = ActiveWorktreeKey {
        worktree_id: WorktreeId::new(),
        ..key
    };
    for action in [
        SidebarAction::FilesPage {
            key: departed.clone(),
            page: 9,
        },
        SidebarAction::FilesQueryChanged {
            key: departed.clone(),
            query: "stale".into(),
        },
        SidebarAction::ToggleFilesFilter { key: departed },
    ] {
        // The public dispatch postlude may wrap an empty result in a
        // batch. Refused stale input must emit no effects, regardless of
        // whether that batch has a stream allocation.
        if let Some(mut effects) =
            iced::runtime::task::into_stream(app.update(Message::Sidebar(action)))
        {
            let executor = current_thread_runtime();
            assert!(executor.block_on(effects.next()).is_none());
        }
        assert_eq!(app.sidebar_state.files_query(), "");
        assert!(!app.sidebar_state.files_filter_open());
        assert_eq!(app.sidebar_state, unchanged_sidebar);
    }
}

/// Who holds the keyboard once a task's widget operations have run.
///
/// Focus arrives as a widget operation rather than a message, so it is
/// read the way the runtime reads one: run the task's operations over the
/// tree the frame actually built, then ask that tree who holds focus.
pub(super) fn focused(app: &Cagents, task: Task<Message>) -> Option<widget::Id> {
    focused_element(cosmic::Application::view(app), task)
}

pub(super) fn focused_element(
    element: Element<'_, Message>,
    task: Task<Message>,
) -> Option<widget::Id> {
    run_over(element, task).0
}

/// Presses a key with `id` holding the keyboard in what `app` draws, as the
/// window does: the widgets see it first, and then the application.
fn press_at(app: &mut Cagents, id: widget::Id, event: keyboard::Event) -> Task<Message> {
    use cosmic::iced::advanced::widget::{Tree, operation::focusable};
    use cosmic::iced::advanced::{Layout, Shell, clipboard, layout};

    let captured = {
        let renderer = headless_renderer();
        let viewport = iced::Rectangle::with_size(iced::Size::new(1600.0, 1200.0));
        let mut window = cosmic::Application::view(app);
        let mut tree = Tree::new(&window);
        let node = window.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, viewport.size()),
        );
        window.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut focusable::focus::<()>(id),
        );
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        window.as_widget_mut().update(
            &mut tree,
            &iced::Event::Keyboard(event.clone()),
            Layout::new(&node),
            iced::mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut shell,
            &viewport,
        );
        shell.is_event_captured()
    };
    app.update(Message::KeyEvent { event, captured })
}

/// In the sidebar's search, Ctrl+Shift+Z reopens no pane and Ctrl+F leaves
/// the terminal behind it alone; from the terminal both still act on panes.
#[test]
fn shortcuts_in_the_sidebar_search_leave_the_pane_behind_it_alone() {
    use workspace_widget::GlobalShortcut;
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(true);
    app.sidebar_model.projects.push(restored_sidebar_project(
        ProjectId::new(),
        "Fixture",
        Path::new("/fixture"),
    ));
    let card = app.workspace.focused().unwrap();
    app.cards.insert(
        card,
        CardRuntime::Terminal(unconnected_surface(directory.path(), TerminalId::new())),
    );
    app.settings.terminal_keeps_shell_keys = false;
    let mut closed = app.card_state(card).unwrap().clone();
    closed.id = CardId::new();
    app.recently_closed.push((closed, None));
    drop(app.update(Message::FocusProjectSearch));

    let press = |character: &str, code, shift: bool| {
        let mut modifiers = keyboard::Modifiers::COMMAND;
        if shift {
            modifiers |= keyboard::Modifiers::SHIFT;
        }
        KeyPress::character(character)
            .code(code)
            .modifiers(modifiers)
            .event()
    };
    let redo = press("z", keyboard::key::Code::KeyZ, true);
    let find = press("f", keyboard::key::Code::KeyF, false);
    let search = sidebar::search_focus_id();
    assert_eq!(
        app.offered_global_shortcut(&redo),
        Some(GlobalShortcut::ReopenPane)
    );

    drop(press_at(&mut app, search.clone(), redo.clone()));
    assert_eq!(app.recently_closed.len(), 1, "redo is the field's");
    let task = press_at(&mut app, search.clone(), find.clone());
    assert!(!app.terminal_ui.find.contains_key(&card));
    assert_eq!(focused(&app, task), Some(search));

    let terminal = workspace_widget::card_focus_id(card);
    drop(press_at(&mut app, terminal.clone(), find));
    assert!(app.terminal_ui.find[&card].open);
    drop(app.update(Message::TerminalFind(terminal_ui::Action::Close(card))));
    drop(press_at(&mut app, terminal, redo));
    assert!(app.recently_closed.is_empty(), "the closed pane is back");
}

/// The messages `task` sends once its widget operations have run over what
/// `app` draws.
fn messages_over(app: &Cagents, task: Task<Message>) -> Vec<Message> {
    run_over(cosmic::Application::view(app), task).1
}

/// Who holds the keyboard in `element` once `task` has run over it, and the
/// messages it sent.
fn run_over(
    mut element: Element<'_, Message>,
    task: Task<Message>,
) -> (Option<widget::Id>, Vec<Message>) {
    use cosmic::iced::advanced::layout;
    use cosmic::iced::advanced::widget::Tree;
    use cosmic::iced::advanced::widget::{Operation, operation};
    use cosmic::iced::{Size, advanced::Layout};

    let renderer = headless_renderer();
    let mut tree = Tree::new(element.as_widget_mut());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(1600.0, 1200.0)),
    );

    let mut messages = Vec::new();
    // An empty task is not an error here: it is precisely the answer a
    // jump that forgot to focus gives, and the assertion that reads this
    // says so far better than an unwrap would.
    if let Some(mut stream) = cosmic::iced::runtime::task::into_stream(task) {
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("executor");
        while let Some(action) = executor.block_on(stream.next()) {
            let mut operation = match action {
                cosmic::iced::runtime::Action::Widget(operation) => operation,
                cosmic::iced::runtime::Action::Output(cosmic::Action::App(message)) => {
                    messages.push(message);
                    continue;
                }
                _ => continue,
            };
            loop {
                element.as_widget_mut().operate(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &mut operation,
                );
                match operation.finish() {
                    operation::Outcome::Chain(next) => operation = next,
                    _ => break,
                }
            }
        }
    }

    // `find_focused` reports an `Id`; `operate` takes an operation over
    // `()`, so the answer comes back through a cell.
    let found: Arc<std::sync::Mutex<Option<widget::Id>>> = Default::default();
    let sink = Arc::clone(&found);
    let mut probe = operation::map(operation::focusable::find_focused(), move |id| {
        *sink.lock().expect("the probe is not shared across a panic") = Some(id);
    });
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut probe);
    let _ = probe.finish();

    let focused = found.lock().expect("the probe survived").clone();
    (focused, messages)
}

/// The window of `app` from one frame to the next, menus and popovers
/// included, as someone at its keyboard has it: what holds the keyboard keeps
/// it for as long as it is drawn.
pub(super) struct Keyboard<'a> {
    pub(super) app: &'a mut Cagents,
    cache: cosmic::iced::runtime::user_interface::Cache,
    renderer: cosmic::Renderer,
    executor: Executor,
}

/// Runs what a [`Keyboard`]'s tasks do in the background. A command sent to a
/// chat waits 40 seconds for a daemon that never answers a fixture, and a
/// runtime waits for its threads when it is dropped, so this one leaves those
/// behind. Work that ends by itself still ends before the test does.
struct Executor(Option<tokio::runtime::Runtime>);

impl Executor {
    fn new() -> Self {
        Self(Some(current_thread_runtime()))
    }

    fn handle(&self) -> &tokio::runtime::Handle {
        self.0.as_ref().expect("the window is open").handle()
    }
}

impl Drop for Executor {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_timeout(Duration::from_secs(1));
        }
    }
}

impl<'a> Keyboard<'a> {
    pub(super) fn new(app: &'a mut Cagents) -> Self {
        Self {
            app,
            cache: Default::default(),
            renderer: headless_renderer(),
            executor: Executor::new(),
        }
    }

    /// Presses `key` and applies what comes of it in the order the runtime
    /// does: the messages of the control that took it, and then the key.
    pub(super) fn press(&mut self, key: keyboard::key::Named) {
        let (messages, answered) = self.deliver(key);
        for message in messages {
            self.update(message);
        }
        self.update(answered);
    }

    /// Presses `key` on what is drawn, and returns the messages of the
    /// control that took it and the one the window hears of the key by.
    pub(super) fn deliver(&mut self, key: keyboard::key::Named) -> (Vec<Message>, Message) {
        self.deliver_event(KeyPress::named(key).event())
    }

    /// As [`Self::press`], for any key press.
    pub(super) fn press_key(&mut self, key: KeyPress) {
        self.press_event(key.event());
    }

    /// As [`Self::press`], for a press as the window has it.
    pub(super) fn press_event(&mut self, event: keyboard::Event) {
        let (messages, heard) = self.deliver_event(event);
        for message in messages.into_iter().chain([heard]) {
            self.update(message);
        }
    }

    /// Types `letter`, and answers what the control that took it published.
    pub(super) fn deliver_letter(&mut self, letter: &str) -> (Vec<Message>, Message) {
        self.deliver_event(KeyPress::character(letter).typing_event())
    }

    /// As [`Self::deliver`], for any key press.
    pub(super) fn deliver_event(&mut self, event: keyboard::Event) -> (Vec<Message>, Message) {
        let (messages, mut heard) = self.deliver_together(vec![event]);
        (messages, heard.remove(0))
    }

    /// As [`Self::deliver_event`], for keys that come before the window has
    /// answered the first of them.
    pub(super) fn deliver_together(
        &mut self,
        events: Vec<keyboard::Event>,
    ) -> (Vec<Message>, Vec<Message>) {
        let delivered: Vec<_> = events.iter().cloned().map(iced::Event::Keyboard).collect();
        let (messages, statuses) = self.events(&delivered, iced::mouse::Cursor::Unavailable);
        let heard = events
            .into_iter()
            .zip(statuses)
            .map(|(event, status)| Message::KeyEvent {
                event,
                captured: status == iced::event::Status::Captured,
            })
            .collect();
        (messages, heard)
    }

    fn center_of(&mut self, control: &widget::Id) -> iced::Point {
        let mut bounds = FocusableBounds(HashMap::new());
        self.window(|ui, renderer| ui.operate(renderer, &mut bounds));
        bounds
            .0
            .get(&control.to_string())
            .unwrap_or_else(|| panic!("{control} is in the window"))
            .center()
    }

    /// Drags `control` right by `by`, doing `held` before letting go.
    pub(super) fn drag(&mut self, control: &widget::Id, by: f32, held: impl FnOnce(&mut Self)) {
        use cosmic::iced::mouse;
        let at = self.center_of(control);
        let to = iced::Point::new(at.x + by, at.y);
        for (event, at) in [
            (mouse::Event::CursorMoved { position: at }, at),
            (mouse::Event::ButtonPressed(mouse::Button::Left), at),
            (mouse::Event::CursorMoved { position: to }, to),
        ] {
            self.point(event, at);
        }
        held(self);
        self.point(mouse::Event::ButtonReleased(mouse::Button::Left), to);
    }

    /// Delivers `event` with the pointer at `at`, and applies what comes of it.
    fn point(&mut self, event: iced::mouse::Event, at: iced::Point) {
        let (messages, _) = self.events(
            &[iced::Event::Mouse(event)],
            iced::mouse::Cursor::Available(at),
        );
        for message in messages {
            self.update(message);
        }
    }

    /// Clicks `control`.
    pub(super) fn click(&mut self, control: &widget::Id) {
        let at = self.center_of(control);
        self.click_at(at);
    }

    /// Opens the menu of the region `id` with a right click at its start, and
    /// draws the menu's first frame.
    pub(super) fn right_click_in(&mut self, id: &widget::Id) {
        use cosmic::iced::mouse;
        let mut region = RegionBounds(id.clone(), None);
        self.window(|ui, renderer| ui.operate(renderer, &mut region));
        let bounds = region.1.unwrap_or_else(|| panic!("{id} is in the window"));
        let at = iced::Point::new(bounds.x + 2.0, bounds.center_y());
        for event in [
            mouse::Event::CursorMoved { position: at },
            mouse::Event::ButtonPressed(mouse::Button::Right),
            mouse::Event::ButtonReleased(mouse::Button::Right),
        ] {
            self.point(event, at);
        }
        let drawn = iced::Event::Window(iced::window::Event::RedrawRequested(Instant::now()));
        let (messages, _) = self.events(&[drawn], mouse::Cursor::Available(at));
        for message in messages {
            self.update(message);
        }
    }

    /// Clicks whatever is at `at`.
    pub(super) fn click_at(&mut self, at: iced::Point) {
        use cosmic::iced::mouse;
        let landing = self.app.has_landing();
        let (messages, _) = self.events(
            &[
                iced::Event::Mouse(mouse::Event::CursorMoved { position: at }),
                iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            ],
            mouse::Cursor::Available(at),
        );
        // The window hears of a press as well while the keyboard waits.
        let heard = landing.then_some(Message::Landing(keyboard_focus::LandingEvent::Pressed));
        for message in messages.into_iter().chain(heard) {
            self.update(message);
        }
    }

    pub(super) fn update(&mut self, message: Message) {
        let task = self.app.update(message);
        self.run(task);
    }

    /// Puts the keyboard on `control`, as walking to it would.
    pub(super) fn focus(&mut self, control: &widget::Id) {
        self.run(iced::widget::operation::focus(control.clone()));
        assert_eq!(
            self.focused().as_ref(),
            Some(control),
            "it is in the window"
        );
    }

    /// Runs what `task` does at once to the window, and applies what it
    /// answers at once. What it waits for is left out.
    pub(super) fn run(&mut self, task: Task<Message>) {
        self.run_task(task, true);
    }

    /// As [`Self::run`], without applying what the task answers, which may
    /// start a session or a page.
    pub(super) fn run_operations(&mut self, task: Task<Message>) {
        self.run_task(task, false);
    }

    fn run_task(&mut self, task: Task<Message>, answers: bool) {
        use cosmic::iced::advanced::widget::operation::Outcome;
        use cosmic::iced::futures::FutureExt;
        use cosmic::iced::runtime::Action;
        let Some(mut stream) = cosmic::iced::runtime::task::into_stream(task) else {
            return;
        };
        let executor = self.executor.handle().clone();
        let mut ready = || {
            let _entered = executor.enter();
            // Iced answers a mapped widget result one turn after its
            // operation has run.
            (0..4).find_map(|_| stream.next().now_or_never().flatten())
        };
        while let Some(action) = ready() {
            match action {
                Action::Widget(mut operation) => self.window(|ui, renderer| {
                    loop {
                        ui.operate(renderer, operation.as_mut());
                        match operation.finish() {
                            Outcome::Chain(next) => operation = next,
                            _ => break,
                        }
                    }
                }),
                Action::Output(cosmic::Action::App(message)) if answers => self.update(message),
                _ => {}
            }
        }
    }

    pub(super) fn focused(&mut self) -> Option<widget::Id> {
        use cosmic::iced::advanced::widget::{Operation, operation};
        let found: Arc<std::sync::Mutex<Option<widget::Id>>> = Default::default();
        let sink = Arc::clone(&found);
        let mut probe = operation::map(operation::focusable::find_focused(), move |id| {
            *sink.lock().expect("the probe is not shared across a panic") = Some(id);
        });
        self.window(|ui, renderer| ui.operate(renderer, &mut probe));
        let _ = probe.finish();
        found.lock().expect("the probe survived").clone()
    }

    fn events(
        &mut self,
        events: &[iced::Event],
        cursor: iced::mouse::Cursor,
    ) -> (Vec<Message>, Vec<iced::event::Status>) {
        use cosmic::iced::advanced::clipboard;
        let mut published = Vec::new();
        let statuses = self.window(|ui, renderer| {
            let (_, statuses) = ui.update(
                events,
                cursor,
                renderer,
                &mut clipboard::Null,
                &mut published,
            );
            statuses
        });
        let messages = published
            .into_iter()
            .filter_map(|message| match message {
                cosmic::Action::App(message) => Some(message),
                _ => None,
            })
            .collect();
        (messages, statuses)
    }

    /// Does `work` in the frame `app` draws now, over what the last one left.
    fn window<T>(
        &mut self,
        work: impl FnOnce(
            &mut cosmic::iced::runtime::UserInterface<
                '_,
                cosmic::Action<Message>,
                cosmic::Theme,
                cosmic::Renderer,
            >,
            &mut cosmic::Renderer,
        ) -> T,
    ) -> T {
        let mut ui = cosmic::iced::runtime::UserInterface::build(
            frame(self.app),
            CLICK_WINDOW,
            std::mem::take(&mut self.cache),
            &mut self.renderer,
        );
        let answer = work(&mut ui, &mut self.renderer);
        self.cache = ui.into_cache();
        answer
    }
}

/// An Enter that took away the control it was on, as a dialog's step that
/// another replaces does, leaves the keyboard in the dialog. One that nothing
/// took, or that left the keyboard somewhere, moves nothing (#9081).
#[test]
fn an_enter_that_loses_the_keyboard_in_a_dialog_returns_it_there() {
    use keyboard::key::Named;
    let mut app = context_inspector_test_app(false);
    drop(app.update(Message::Sidebar(SidebarAction::OpenSettings)));
    drop(app.workspace.resize_viewport(1600.0));
    drop(app.update(Message::ResetSettings));
    let mut window = Keyboard::new(&mut app);
    let layer = window.app.top_modal().expect("the question is open");
    let first = window.app.modal_focus_target(layer).unwrap();
    assert_eq!(window.focused(), None);
    window.update(KeyPress::named(Named::Enter).message(false));
    assert_eq!(window.focused(), None, "nothing took that key");
    window.update(KeyPress::named(Named::Enter).message(true));
    assert_eq!(window.focused().as_ref(), Some(&first));
    let other = widget::Id::new("dialog.reset-settings.cancel");
    assert_ne!(other, first);
    window.focus(&other);
    window.update(KeyPress::named(Named::Enter).message(true));
    assert_eq!(window.focused(), Some(other), "what is held stays");
}

/// A jump that moves the caret must also hand the editor the keyboard.
///
/// An unfocused `text_editor` draws no caret at all, so without this the
/// application answers a click on a result with a frame indistinguishable
/// from the one the user clicked in - measured live before this was wired:
/// frame differencing over the caret's blink found a 2px column with the
/// editor focused and zero pixel delta after a jump.
#[test]
fn a_jump_gives_the_editor_the_keyboard() {
    let (mut app, card) = editing_repository_app();

    // Into the buffer that is already open, which is the one jump that
    // needs no running server to place its caret.
    lsp_state(&mut app, card).path = Some(PathBuf::from("/repo/notes.txt"));
    let task = app.update_lsp(InspectorAction::JumpToLspLocation {
        card,
        path: PathBuf::from("/repo/notes.txt"),
        at: LspPosition::new(0, 0),
        coordinates: LspCoordinates::Scalar,
    });
    assert_eq!(
        focused(&app, task),
        Some(repository_widget::editor_focus_id(card)),
        "the jump left the editor unfocused, so its caret is invisible"
    );
}

#[test]
fn pane_navigation_past_an_end_returns_focus_from_its_tab() {
    let mut app = context_inspector_test_app(false);
    let _ = app.update(Message::Sidebar(SidebarAction::OpenSettings));
    app.workspace.resize_viewport(1200.0);
    let pane = app.workspace.focused().unwrap();
    let title = app.card_header_widget_id(pane);
    assert_eq!(
        focused(
            &app,
            iced::widget::operation::focus(title.clone()).map(cosmic::Action::App)
        ),
        Some(title.clone()),
        "the tab must be a real focusable control outside the pane body",
    );
    for direction in [
        crate::workspace::FocusDirection::Left,
        crate::workspace::FocusDirection::Right,
    ] {
        let navigation = app.update(Message::FocusAdjacent(direction));
        let task = iced::widget::operation::focus(title.clone())
            .map(cosmic::Action::App)
            .chain(navigation);
        assert_eq!(
            focused(&app, task),
            Some(crate::settings_widgets::search_id())
        );
        assert_eq!(app.workspace.focused(), Some(pane));
    }
}

#[test]
fn restored_editor_startup_focus_follows_the_loaded_surface() {
    let (mut app, pane) = editing_repository_app();
    let update = app.workspace.resize_viewport(1200.0);
    assert_eq!(
        app.card_keyboard_focus(pane),
        repository_widget::editor_focus_id(pane)
    );
    let startup = app.apply_viewport(update, false, DurableChange::None);
    assert_eq!(
        focused(&app, startup),
        Some(repository_widget::editor_focus_id(pane))
    );
    let _ = app.update(Message::Repository(RepositoryAction::OpenFind {
        card: pane,
    }));
    assert_eq!(
        app.card_keyboard_focus(pane),
        repository_widget::find_focus_id(pane)
    );
    let _ = app.update(Message::Repository(RepositoryAction::CloseFind {
        card: pane,
    }));
    let _ = app.update(Message::Repository(RepositoryAction::ApplyMarkdownMode {
        card: pane,
        preview: true,
    }));
    // The rendered preview pages from the keyboard, so it takes it.
    assert!(!repository_runtime(&app, pane).find_is_open());
    assert_eq!(
        app.card_keyboard_focus(pane),
        repository_widget::preview_focus_id(pane)
    );
}

#[test]
fn fresh_editor_load_returns_keyboard_without_saved_navigation() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("notes.txt"), "fresh source\n").unwrap();
    let (mut app, pane) = editing_repository_app();
    let view = RepositoryView {
        project: ProjectId::new(),
        repository: directory.path().into(),
        worktree: directory.path().into(),
        selected_file: None,
        reveal: None,
    };
    Arc::make_mut(&mut app.durable)
        .cards
        .iter_mut()
        .find(|card| card.id == pane)
        .unwrap()
        .kind = CardKind::Repository(view.clone());
    let mut runtime = RepositoryRuntime::new_directory(view);
    // This is the public action emitted after sidebar navigation resolves
    // its file list, without saved caret or viewport metadata.
    let load = runtime.update(RepositoryAction::OpenFile {
        card: pane,
        path: "notes.txt".into(),
    });
    app.cards
        .insert(pane, CardRuntime::Repository(Box::new(runtime)));
    app.window_geometry.width = 1900.0;
    let update = app.workspace.resize_viewport(1200.0);
    drop(app.apply_viewport(update, false, DurableChange::None));
    assert!(app.card_holds_keyboard(pane));
    let placeholder = app.card_header_widget_id(pane);
    let (completed_read, tasks) = settle_repository_read(&mut app, pane, load);
    assert!(
        completed_read,
        "the actual file worker must answer the open"
    );
    let initial = iced::widget::operation::focus(placeholder).map(cosmic::Action::App);
    assert_eq!(
        focused(&app, initial.chain(Task::batch(tasks))),
        Some(repository_widget::editor_focus_id(pane)),
        "a freshly opened editor must receive typing without a body click"
    );
}

#[test]
fn restored_editor_focus_waits_for_its_file_in_a_narrow_window() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("notes.txt"), "saved\n").unwrap();
    let (mut app, pane) = editing_repository_app();
    let view = RepositoryView {
        project: ProjectId::new(),
        repository: directory.path().into(),
        worktree: directory.path().into(),
        selected_file: None,
        reveal: None,
    };
    Arc::make_mut(&mut app.durable)
        .cards
        .iter_mut()
        .find(|card| card.id == pane)
        .unwrap()
        .kind = CardKind::Repository(view.clone());
    let mut runtime = RepositoryRuntime::new_directory(view.clone());
    runtime.restore_navigation(&crate::model::RepositoryNavigation {
        project: view.project,
        worktree: view.worktree,
        selected_file: Some("notes.txt".into()),
        editor: Some(crate::model::EditorNavigation {
            caret: crate::model::EditorPosition { line: 0, column: 0 },
            selection: None,
            scroll_line: 0,
            scroll_vertical: 0.0,
            scroll_horizontal: 0.0,
        }),
    });
    let load = runtime.initial_load(pane);
    app.cards
        .insert(pane, CardRuntime::Repository(Box::new(runtime)));
    let update = app.workspace.resize_viewport(1200.0);
    let initial = app.apply_viewport(update, false, DurableChange::None);
    assert_eq!(
        focused(&app, initial),
        Some(app.card_header_widget_id(pane))
    );
    // A narrow window still shows the pane, whose inspector keeps to the
    // pane, so the editor takes the keyboard as soon as its file loads.
    app.window_geometry.width = 900.0;
    let update = app.workspace.resize_viewport(500.0);
    drop(app.apply_viewport(update, false, DurableChange::None));
    let (completed_read, loaded) = settle_repository_read(&mut app, pane, load);
    assert!(
        completed_read,
        "the actual file worker must answer the load"
    );
    assert_eq!(
        focused(&app, Task::batch(loaded)),
        Some(repository_widget::editor_focus_id(pane))
    );
}

#[test]
fn restored_editor_focus_preserves_controls_chosen_during_loading() {
    let (mut app, pane) = editing_repository_app();
    app.workspace.resize_viewport(1200.0);
    let _ = app.workspace.take_widget_focus_request();
    let _ = app.update(Message::Repository(RepositoryAction::OpenFind {
        card: pane,
    }));
    let editor = repository_widget::editor_focus_id(pane);
    let placeholder = app.card_header_widget_id(pane);
    for current in [
        None,
        Some(placeholder.clone()),
        Some(editor.clone()),
        Some(repository_widget::find_focus_id(pane)),
    ] {
        let initial = current.as_ref().map_or_else(Task::none, |id| {
            iced::widget::operation::focus(id.clone()).map(cosmic::Action::App)
        });
        let task = initial.chain(
            workspace_widget::focus_after_loading(placeholder.clone(), editor.clone())
                .map(cosmic::Action::App),
        );
        let expected = current
            .filter(|id| *id != placeholder)
            .unwrap_or_else(|| editor.clone());
        assert_eq!(focused(&app, task), Some(expected));
    }
}

#[test]
fn pane_navigation_past_an_end_preserves_editor_and_find_focus() {
    let (mut app, pane) = editing_repository_app();
    app.workspace.resize_viewport(1200.0);
    // Startup's default focus has already run before a user moves into
    // the editor or its find bar. Do not replay that fixture-only request.
    let _ = app.workspace.take_widget_focus_request();
    let _ = app.update(Message::Repository(RepositoryAction::OpenFind {
        card: pane,
    }));
    for target in [
        repository_widget::editor_focus_id(pane),
        repository_widget::find_focus_id(pane),
    ] {
        for step in [
            Message::FocusAdjacent(crate::workspace::FocusDirection::Left),
            Message::FocusAdjacent(crate::workspace::FocusDirection::Right),
            KeyPress::named(keyboard::key::Named::Tab)
                .code(keyboard::key::Code::Tab)
                .modifiers(keyboard::Modifiers::CTRL)
                .message(false),
        ] {
            let navigation = app.update(step);
            let task = iced::widget::operation::focus(target.clone())
                .map(cosmic::Action::App)
                .chain(navigation);
            assert_eq!(focused(&app, task), Some(target.clone()));
            assert_eq!(app.workspace.focused(), Some(pane));
        }
    }
}

/// Closing a pane hands the keyboard to the next one, or to the toolbar while
/// that one is out of view. A field chosen before the close has landed keeps
/// what is typed into it; going to a pane afterwards still moves the keyboard.
#[test]
fn a_close_leaves_the_keyboard_where_it_was_put_meanwhile() {
    use crate::workspace::FocusTarget;
    for (width, in_view) in [(320.0, true), (1920.0, false)] {
        for (search, navigate) in [(false, false), (true, false), (true, true)] {
            let mut app = context_inspector_test_app(false);
            app.sidebar_model.projects.push(restored_sidebar_project(
                ProjectId::new(),
                "Fixture",
                Path::new("/fixture"),
            ));
            let mut settings = terminal_card_state();
            settings.kind = CardKind::Settings;
            let (closing, next) = (settings.id, terminal_card_state());
            let survivor = next.id;
            install_workspace(&mut app, [settings, next], Some(closing));
            app.cards.insert(closing, CardRuntime::Settings);
            app.cards.insert(survivor, CardRuntime::Loading);
            for card in [closing, survivor] {
                let _ = app
                    .workspace
                    .set_card_width(card, crate::workspace::CardWidth::Fixed(width));
            }
            let update = app.workspace.resize_viewport(640.0);
            drop(app.apply_viewport(update, false, DurableChange::None));

            let request = app.request_card_removal(closing);
            assert_eq!(
                app.workspace.pending_close().unwrap().target,
                if in_view {
                    FocusTarget::Card(survivor)
                } else {
                    FocusTarget::WorkspaceToolbar
                }
            );
            let choice = if search {
                app.update(Message::FocusProjectSearch)
            } else {
                Task::none()
            };
            let commit = app.update(Message::CommitClose(closing));
            assert_eq!(app.workspace.focused(), Some(survivor));
            let navigation = if navigate {
                app.focus_workspace_card(survivor)
            } else {
                Task::none()
            };
            let expected = if search && !navigate {
                sidebar::search_focus_id()
            } else {
                app.card_keyboard_focus(survivor)
            };
            assert_eq!(
                focused(&app, request.chain(choice).chain(commit).chain(navigation)),
                Some(expected),
                "in view: {in_view}, search: {search}, navigate: {navigate}"
            );
        }
    }
}

#[test]
fn an_unmounted_pane_focus_query_does_not_blur_its_tab() {
    let mut app = context_inspector_test_app(false);
    let _ = app.update(Message::Sidebar(SidebarAction::OpenSettings));
    app.workspace.resize_viewport(1200.0);
    let pane = app.workspace.focused().unwrap();
    let title = app.card_header_widget_id(pane);
    let task = iced::widget::operation::focus(title.clone())
        .map(cosmic::Action::App)
        .chain(
            workspace_widget::focus_card_if_outside(
                workspace_widget::card_widget_id(CardId::new()),
                app.card_keyboard_focus(pane),
            )
            .map(cosmic::Action::App),
        );
    assert_eq!(focused(&app, task), Some(title));
}

/// The same, for the jump that has to open a file first.
///
/// Go to definition and Find references usually land in a *different*
/// file, so the caret cannot be placed when the answer arrives: the jump
/// is parked, the file is opened, and the open answers it. That second
/// path reaches the caret through `flush_pending_lsp_jump` rather than
/// directly, and has to hand over the keyboard just the same - a caret
/// placed in a buffer nobody focused is a caret nobody can see.
#[test]
fn a_jump_that_opens_a_file_gives_the_editor_the_keyboard_too() {
    let (mut app, card) = editing_repository_app();

    // Parked the way `jump_to_lsp_location` parks one, on the path the
    // card is about to open.
    let path = PathBuf::from("/repo/notes.txt");
    lsp_state(&mut app, card).path = Some(path.clone());
    app.lsp_ui.pending_jumps.insert(
        card,
        PendingLspJump {
            path: path.clone(),
            at: LspPosition::new(0, 0),
            coordinates: LspCoordinates::Scalar,
        },
    );

    let task = app.flush_pending_lsp_jump(card, &path);

    assert!(
        !app.lsp_ui.pending_jumps.contains_key(&card),
        "the open answered the jump, so it must not stay parked"
    );
    assert_eq!(
        focused(&app, task),
        Some(repository_widget::editor_focus_id(card)),
        "the jump placed its caret in a buffer it never focused, so the caret is invisible"
    );
}

/// A definition can resolve into a file the card has no row for - a
/// generated or ignored source inside the worktree. `OpenFile` answers
/// those by doing nothing, so parking on that open would wait forever and
/// leave the user with no answer at all.
#[test]
fn a_jump_into_a_file_the_card_cannot_open_says_so() {
    let mut app = lsp_test_app();
    let card = repository_card(&mut app, "/repo");

    let _ = app.update_lsp(InspectorAction::JumpToLspLocation {
        card,
        path: PathBuf::from("/repo/target/generated.rs"),
        at: LspPosition::new(1, 0),
        coordinates: LspCoordinates::Scalar,
    });

    assert_eq!(
        notice(&app),
        Some("target/generated.rs isn't in this worktree's file list.")
    );
    assert!(!app.lsp_ui.pending_jumps.contains_key(&card));
}

/// A jump is answered by the open it asked for or by nothing. Surviving an
/// unrelated open would let the caret be yanked minutes later, when the
/// user opens that file themselves, against text that has since changed.
#[test]
fn a_parked_jump_does_not_survive_a_different_file_opening() {
    let mut app = lsp_test_app();
    let card = repository_card(&mut app, "/repo");
    app.lsp_ui.pending_jumps.insert(
        card,
        PendingLspJump {
            path: PathBuf::from("/repo/src/other.rs"),
            at: LspPosition::new(4, 2),
            coordinates: LspCoordinates::Scalar,
        },
    );

    // The flush is driven directly because these fixtures configure no
    // server, so `open_lsp_document` short-circuits into the disabled
    // status before reaching it - the half that
    // `a_file_with_no_server_reports_disabled_and_clears_a_parked_jump`
    // already covers.
    let _ = app.flush_pending_lsp_jump(card, Path::new("/repo/src/main.rs"));

    assert!(!app.lsp_ui.pending_jumps.contains_key(&card));
}

/// The notice slot has two independent producers. An indexing report
/// arriving a second later must not erase the one message telling the user
/// their hover, locations and completions were thrown away.
#[tokio::test]
async fn progress_does_not_erase_a_failure_the_user_has_not_read() {
    let (manager, publisher) = crate::lsp::test_support::progress_fixture().await;
    let mut app = lsp_test_app();
    app.lsp_ui.manager = manager;
    let card = repository_card(&mut app, "/repo");
    lsp_state(&mut app, card).context.attachment.document = Some(LspDocumentId(1));
    app.lsp_ui.documents.insert(LspDocumentId(1), card);

    app.apply_lsp_event(LspEvent::DocumentDesynced {
        doc: LspDocumentId(1),
        version: 3,
        error: LspError::NoServer,
    });
    let failure = app.lsp_ui.contexts[&card]
        .context
        .notice
        .clone()
        .expect("the desync is reported");
    assert!(failure.is_failure(), "a desync is a failure, not progress");

    for done in [false, true] {
        app.apply_lsp_event(publisher.publish(indexing(None, done)).await);
        assert_eq!(
            app.lsp_ui.contexts[&card].context.notice.as_ref(),
            Some(&failure),
            "progress with done={done} replaced the failure"
        );
    }

    // Dismissing is the user saying they have read it; only then may
    // progress have the slot.
    let _ = app.update_lsp(InspectorAction::DismissLspResults(card));
    app.apply_lsp_event(publisher.publish(indexing(Some(10), false)).await);
    assert_eq!(
        app.lsp_ui.contexts[&card].context.notice,
        Some(inspector::LspNotice::Progress("Indexing (10%)".into()))
    );
    app.lsp_ui.manager.begin_shutdown().await;
}

/// Opening a file no configured server claims is a supported configuration,
/// not a failure, and it must not leave an earlier file's jump parked.
#[test]
fn a_file_with_no_server_reports_disabled_and_clears_a_parked_jump() {
    let mut app = lsp_test_app();
    let card = repository_card(&mut app, "/repo");
    app.lsp_ui.pending_jumps.insert(
        card,
        PendingLspJump {
            path: PathBuf::from("/repo/gone.rs"),
            at: LspPosition::new(1, 0),
            coordinates: LspCoordinates::Scalar,
        },
    );

    let _ = app.open_lsp_document(
        card,
        Path::new("/repo/notes.unknownext"),
        Path::new("/repo"),
        1,
        &"text\n".into(),
    );

    let state = &app.lsp_ui.contexts[&card];
    assert_eq!(state.context.status, Some(LspStatus::Disabled));
    assert!(state.context.attachment.document.is_none());
    // Recorded even with no server: the file *is* open, and a later jump
    // compares against this path to decide whether it must open anything.
    assert_eq!(
        state.path.as_deref(),
        Some(Path::new("/repo/notes.unknownext"))
    );
    assert!(!app.lsp_ui.pending_jumps.contains_key(&card));
}

/// Closing the buffer must retract the document from the routing map, or a
/// later document reusing the card would receive the dead one's events.
#[test]
fn closing_a_document_retracts_it_from_the_routing_map() {
    let mut app = lsp_test_app();
    let card = repository_card(&mut app, "/repo");
    lsp_state(&mut app, card).context.attachment.document = Some(LspDocumentId(1));
    lsp_state(&mut app, card).path = Some(PathBuf::from("/repo/a.rs"));
    app.lsp_ui.documents.insert(LspDocumentId(1), card);

    app.close_lsp_document(card);

    assert!(app.lsp_ui.documents.is_empty());
    let state = &app.lsp_ui.contexts[&card];
    assert!(state.context.attachment.document.is_none());
    assert!(state.path.is_none());
    assert_eq!(state.context.attachment.diagnostics_version(), None);
}

/// The shell re-runs one `RedrawRequested` through update and layout while
/// any pass publishes a message, rebuilding the view in between, and warns
/// once a frame has cost three such passes. Animated geometry therefore has
/// to be a function of the frame: when it was a function of the wall clock
/// the inspector was a few hundredths of a pixel wider on every pass, the
/// workspace strip measured a new viewport width each time and reported it,
/// and an animating frame never reached a fixed point.
#[test]
fn inspector_progress_is_the_same_for_every_pass_over_one_frame() {
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let _ = app.update(Message::ToggleContextInspector);
    assert!(
        app.pane_inspectors.is_animating(),
        "the toggle has to start a transition for this to measure anything",
    );

    let first = app.pane_inspector_progress(card);
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(
        app.pane_inspector_progress(card),
        first,
        "a second pass over the same frame has to measure the same progress",
    );

    let frame = Instant::now() + DIALOG_TRANSITION_DURATION / 2;
    let _ = app.frame_clock.elapsed(frame);
    let advanced = app.pane_inspector_progress(card);
    let target = 1.0;
    assert!(
        (advanced - target).abs() < (first - target).abs(),
        "a later frame does advance the animation towards {target}: {first} then {advanced}",
    );
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(
        app.pane_inspector_progress(card),
        advanced,
        "and every pass over that frame measures it identically",
    );
}

#[test]
fn sidebar_worktree_collapse_survives_selection_synchronization() {
    let mut app = context_inspector_test_app(true);
    let project = ProjectId::new();
    let selected = WorktreeId::new();
    let other = WorktreeId::new();
    let row = |id, path: &str| {
        sidebar::SidebarWorktree::new(
            id,
            path.into(),
            Some("topic".into()),
            false,
            false,
            None,
            None,
            None,
        )
    };
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId(uuid::Uuid::new_v4()),
        "Example".into(),
        "/repo".into(),
        vec![row(selected, "/tmp"), row(other, "/other")],
        vec![],
    ));
    app.synchronize_sidebar_selection();
    drop(app.rebind_source_control());
    let other_row = sidebar::SelectionRow::Worktree(project, other);
    assert!(
        sidebar::visible_selection_rows(&app.sidebar_model, &app.sidebar_state, false)
            .contains(&other_row)
    );
    drop(app.update(Message::Sidebar(SidebarAction::ToggleWorktrees(project))));
    app.synchronize_sidebar_selection();
    let visible = sidebar::visible_selection_rows(&app.sidebar_model, &app.sidebar_state, false);
    assert!(!visible.contains(&other_row));
    assert!(visible.contains(&sidebar::SelectionRow::Worktree(project, selected)));
}

#[test]
fn the_checkouts_toggle_hides_every_checkout_and_returns_to_the_mode_they_had() {
    use settings::SidebarWorktrees::*;
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let path = writable_settings(&mut app, directory.path());
    drop(app.apply_setting_input(
        SettingsField::Experiment(settings::Experiment::SidebarCheckouts),
        "true".into(),
    ));
    drop(app.apply_setting_input(SettingsField::SidebarWorktrees, "expanded".into()));
    let project = ProjectId::new();
    drop(
        app.update(Message::Sidebar(SidebarAction::SetWorktreeDisplay {
            project_id: project,
            mode: Some(Grouped),
        })),
    );
    for (shown, expected) in [(true, Hidden), (false, Expanded), (true, Hidden)] {
        assert_eq!(app.settings.sidebar_worktrees.shows_checkouts(), shown);
        let generation = app.settings_persistence.save_generation;
        drop(app.update(Message::Sidebar(SidebarAction::ToggleCheckouts)));
        assert_eq!(app.settings.sidebar_worktrees, expected);
        assert_eq!(
            app.settings_ui.draft.sidebar_worktrees(),
            expected,
            "the settings page shows the same default"
        );
        assert_eq!(
            app.sidebar_state.worktree_display(project),
            if expected == Hidden { Hidden } else { Grouped },
            "a hidden default wins over the project's own mode, which then applies again"
        );
        assert!(
            app.settings_persistence.save_generation > generation,
            "the toggle saves"
        );
    }
    assert_eq!(app.settings.sidebar_worktrees_when_shown, Expanded);
    app.save_settings_now().unwrap();
    let saved = settings::load(&path).unwrap();
    assert_eq!(saved.sidebar_worktrees, Hidden);
    assert_eq!(saved.sidebar_worktrees_when_shown, Expanded);
    assert_eq!(
        saved.sidebar_worktree_overrides.get(&project),
        Some(&Grouped)
    );
    // The settings page choosing a visible mode is what the toggle returns
    // to after hiding them again.
    drop(app.apply_setting_input(SettingsField::SidebarWorktrees, "grouped".into()));
    drop(app.update(Message::Sidebar(SidebarAction::ToggleCheckouts)));
    drop(app.update(Message::Sidebar(SidebarAction::ToggleCheckouts)));
    assert_eq!(app.settings.sidebar_worktrees, Grouped);
}

/// Checkouts stay out of the sidebar until their experiment is on, even for
/// someone whose settings already show them: nothing in the window shows
/// or hides them, and their shortcut is typing. Turning the experiment on,
/// here or in another window, brings back the modes the settings hold.
#[test]
fn sidebar_checkouts_wait_for_their_experiment() {
    use settings::SidebarWorktrees::*;
    use workspace_widget::GlobalShortcut;
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let path = writable_settings(&mut app, directory.path());
    let project = ProjectId::new();
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "Fixture".into(),
        "/fixture".into(),
        Vec::new(),
        Vec::new(),
    ));
    let offers_toggle = |app: &Cagents| {
        app.palette_entries().iter().any(|(_, _, message)| {
            matches!(
                message,
                Message::RunCommand(GlobalShortcut::ToggleCheckouts)
            )
        })
    };
    let observe = |app: &mut Cagents, experiment: bool| {
        let mut external = settings::load(&path).unwrap();
        external.set_sidebar_worktrees(Grouped);
        external
            .sidebar_worktree_overrides
            .insert(project, Expanded);
        external.set_experiment(settings::Experiment::SidebarCheckouts, experiment);
        settings::save(&path, &external).unwrap();
        drop(app.update(Message::SharedPreferencesObserved {
            generation: app.settings_persistence.ack_generation,
            settings: Box::new(external),
        }));
    };

    observe(&mut app, false);
    assert_eq!(app.settings.sidebar_worktrees, Grouped);
    assert_eq!(app.sidebar_state.worktree_display(project), Hidden);
    assert!(!offers_toggle(&app), "the palette offers no toggle");
    assert!(
        app.withheld_shortcuts()
            .contains(GlobalShortcut::ToggleCheckouts),
        "a chord bound to it reaches the pane"
    );
    let generation = app.settings_persistence.save_generation;
    drop(app.update(Message::Sidebar(SidebarAction::ToggleCheckouts)));
    drop(
        app.update(Message::Sidebar(SidebarAction::SetWorktreeDisplay {
            project_id: project,
            mode: Some(Hidden),
        })),
    );
    assert_eq!(app.settings.sidebar_worktrees, Grouped);
    assert_eq!(
        app.settings.sidebar_worktree_overrides.get(&project),
        Some(&Expanded)
    );
    assert_eq!(
        app.settings_persistence.save_generation, generation,
        "nothing saves"
    );

    observe(&mut app, true);
    assert_eq!(app.sidebar_state.worktree_display(project), Expanded);
    assert!(offers_toggle(&app));
    assert!(
        !app.withheld_shortcuts()
            .contains(GlobalShortcut::ToggleCheckouts)
    );

    observe(&mut app, false);
    assert_eq!(app.sidebar_state.worktree_display(project), Hidden);
    drop(app.apply_setting_input(
        SettingsField::Experiment(settings::Experiment::SidebarCheckouts),
        "true".into(),
    ));
    assert_eq!(
        app.sidebar_state.worktree_display(project),
        Expanded,
        "turning it on in Settings applies at once"
    );
    drop(app.update(Message::Sidebar(SidebarAction::ToggleCheckouts)));
    assert_eq!(app.settings.sidebar_worktrees, Hidden);
}

/// Candidates are offered until turned off. Off, the window has no way to
/// them and stops reading them: the header button, the Work pane's view, the
/// palette entry and the shortcut go, a Work pane showing them moves to the
/// worktrees, and their chord is typing. Turning them on, here or in another
/// window, brings every way back.
#[test]
fn candidates_go_entirely_while_turned_off() {
    use workspace_widget::GlobalShortcut;
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let path = writable_settings(&mut app, directory.path());
    let offers_entry = |app: &Cagents| {
        app.palette_entries().iter().any(|(_, _, message)| {
            matches!(message, Message::RunCommand(GlobalShortcut::OpenCandidates))
        })
    };
    let press = || {
        KeyPress::character("j")
            .code(keyboard::key::Code::KeyJ)
            .modifiers(keyboard::Modifiers::CTRL | keyboard::Modifiers::ALT)
    };
    app.settings.keyboard_shortcuts.open_candidates = vec!["Ctrl+Alt+J".into()];

    // On by default, the shortcut opens the Work pane on them.
    assert!(app.candidates_enabled());
    assert!(app.candidates_control().is_some());
    assert!(offers_entry(&app));
    assert_eq!(
        app.offered_global_shortcut(&press().event()),
        Some(GlobalShortcut::OpenCandidates)
    );
    drop(app.update(Message::RunCommand(GlobalShortcut::OpenCandidates)));
    assert!(app.work_ui.shows_candidates());
    drop(app.freshen_candidates());
    assert!(
        app.candidates_ui.reading(),
        "the list is read while offered"
    );

    // Turned off in Settings while the pane shows them.
    drop(app.apply_setting_input(SettingsField::CandidatesEnabled, "false".into()));
    assert!(!app.settings.candidates_enabled);
    assert!(
        app.work_ui.shows_worktrees(),
        "the pane moves to the worktrees"
    );
    assert!(
        !app.candidates_ui.reading(),
        "the read in flight is forgotten"
    );
    assert!(app.candidates_control().is_none());
    assert!(!offers_entry(&app));
    assert!(
        app.withheld_shortcuts()
            .contains(GlobalShortcut::OpenCandidates)
    );
    assert_eq!(app.offered_global_shortcut(&press().event()), None);
    // No way in opens them, and nothing reads them.
    drop(app.update(Message::RunCommand(GlobalShortcut::OpenCandidates)));
    drop(app.open_candidates(None));
    drop(app.update(Message::WorkUi(crate::work_ui::Action::Layout(
        crate::work_ui::Layout::Candidates,
    ))));
    assert!(app.work_ui.shows_worktrees());
    drop(app.candidates_shown());
    drop(app.freshen_candidates());
    assert!(!app.candidates_ui.reading());
    app.save_settings_now().unwrap();
    assert!(!settings::load(&path).unwrap().candidates_enabled);

    // Another window turning them on brings them back here, but reads
    // nothing while no Work pane is on screen.
    let observe = |app: &mut Cagents, enabled: bool| {
        let mut external = settings::load(&path).unwrap();
        external.set_candidates_enabled(enabled);
        settings::save(&path, &external).unwrap();
        drop(app.update(Message::SharedPreferencesObserved {
            generation: app.settings_persistence.ack_generation,
            settings: Box::new(external),
        }));
    };
    let work = app
        .durable
        .cards
        .iter()
        .find(|card| card.kind == CardKind::Work)
        .map(|card| card.id)
        .expect("the shortcut opened a Work pane");
    assert_ne!(
        app.workspace.visibility(work),
        Some(VisibilityClass::Visible)
    );
    observe(&mut app, true);
    assert!(app.candidates_enabled());
    assert!(
        !app.candidates_ui.reading(),
        "nothing reads them off screen"
    );
    // With the Work pane on screen, the worktrees read them for their links.
    observe(&mut app, false);
    assert!(!app.candidates_enabled());
    app.workspace.resize_viewport(2400.0);
    app.workspace.native_scroll(0.0, 2400.0);
    assert_eq!(
        app.workspace.visibility(work),
        Some(VisibilityClass::Visible)
    );
    observe(&mut app, true);
    assert!(
        app.candidates_ui.reading(),
        "the worktrees read them for their links"
    );
    assert!(app.candidates_control().is_some());
    assert!(offers_entry(&app));
    assert!(
        !app.withheld_shortcuts()
            .contains(GlobalShortcut::OpenCandidates)
    );
    drop(app.update(Message::RunCommand(GlobalShortcut::OpenCandidates)));
    assert!(app.work_ui.shows_candidates());
}

#[test]
fn sidebar_preferences_observed_after_local_save_can_reset_external_override() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let path = writable_settings(&mut app, directory.path());
    app.settings
        .set_sidebar_worktrees(settings::SidebarWorktrees::Grouped);
    app.save_settings_now().unwrap();
    let project = ProjectId::new();
    let mut external = settings::load(&path).unwrap();
    assert_eq!(
        external.sidebar_worktrees,
        settings::SidebarWorktrees::Grouped
    );
    external.sidebar_worktrees = settings::SidebarWorktrees::Hidden;
    external
        .sidebar_worktree_overrides
        .insert(project, settings::SidebarWorktrees::Expanded);
    settings::save(&path, &external).unwrap();
    drop(app.update(Message::SharedPreferencesObserved {
        generation: app.settings_persistence.ack_generation,
        settings: Box::new(external),
    }));
    // A hidden default hides every project's checkouts; the project's
    // own mode is kept for when they show again.
    assert_eq!(
        app.sidebar_state.worktree_display(project),
        settings::SidebarWorktrees::Hidden
    );
    assert_eq!(
        app.settings.sidebar_worktree_overrides.get(&project),
        Some(&settings::SidebarWorktrees::Expanded)
    );
    app.settings.sidebar_worktree_overrides.remove(&project);
    app.save_settings_now().unwrap();
    let saved = settings::load(&path).unwrap();
    assert_eq!(saved.sidebar_worktrees, settings::SidebarWorktrees::Hidden);
    assert!(!saved.sidebar_worktree_overrides.contains_key(&project));
}

#[test]
fn another_windows_skipped_question_is_adopted_and_its_reenable_survives_a_save() {
    use settings::Confirmation::{CloseActiveTerminal, StopWorkingChat};
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let path = writable_settings(&mut app, directory.path());
    app.save_settings_now().unwrap();
    // Another window stops asking both questions.
    let mut external = settings::load(&path).unwrap();
    external.set_asks(StopWorkingChat, false);
    external.set_asks(CloseActiveTerminal, false);
    settings::save(&path, &external).unwrap();
    drop(app.update(Message::SharedPreferencesObserved {
        generation: app.settings_persistence.ack_generation,
        settings: Box::new(external),
    }));
    for question in [StopWorkingChat, CloseActiveTerminal] {
        assert!(!app.asks(question), "{question:?} is adopted");
        assert_eq!(
            app.settings_ui.draft.confirmation(question).as_ref(),
            Some(&false),
            "Settings shows {question:?} off"
        );
    }
    // This window turns one back on; the other's choice is kept.
    let enable = app.update(Message::SettingsChanged {
        field: SettingsField::Confirm(StopWorkingChat),
        value: "true".into(),
    });
    settle_settings_task(&mut app, enable);
    let saved = settings::load(&path).unwrap();
    assert!(saved.asks(StopWorkingChat));
    assert!(!saved.asks(CloseActiveTerminal));
}

pub(super) fn context_inspector_test_app(with_focused_card: bool) -> Cagents {
    let card = with_focused_card.then(terminal_card_state);
    let card_id = card.as_ref().map(|card| card.id);
    let durable = Arc::new(WorkspaceState {
        cards: card.into_iter().collect(),
        focused: card_id,
        ..WorkspaceState::default()
    });
    let workspace = Cagents::rebuild_workspace(&durable);
    let settings = AppSettings::default();
    let (terminal_wake_tx, terminal_wake_rx) = async_channel::unbounded();
    let mut core = Core::default();
    core.window.show_headerbar = false;
    core.window.border_padding = Some(0);

    Cagents {
        startup_gate: startup_gate::State::default(),
        decision_inbox: decision_inbox::State::default(),
        workspace,
        durable,
        terminal_ui: terminal_ui::State::default(),
        cards: card_id
            .map(|card_id| HashMap::from([(card_id, CardRuntime::Loading)]))
            .unwrap_or_default(),
        card_chrome: HashMap::new(),
        card_indices: card_index::CardIndex::default(),
        place_index: inspector_place::PlaceIndex::default(),
        palette: palette_ui::State::default(),
        quick_chat: Default::default(),
        commands: command_ui::Commands::default(),
        recently_closed: Vec::new(),
        presence: HashMap::new(),
        lifecycle: LifecycleManager::new(LifecycleBudget {
            max_hot_cards: settings.max_hot_cards,
            offscreen_grace: Duration::from_millis(settings.hibernation_delay_ms),
        }),
        lsp_ui: lsp_ui::State::new(LspManager::from_settings(&settings)),
        lifecycle_sweep: lifecycle_reconcile::SweepState::default(),
        navigation_save: None,
        replica_capture: ReplicaCapture::default(),
        navigation_save_generation: 0,
        pending_repository_reconciliation: Vec::new(),
        shared_projection: projection_state::SharedProjection::for_window(),
        observed_run: None,
        released_repository_navigation: HashMap::new(),
        input_focus: keyboard_focus::State::default(),
        reported_title_save: ReportedTitleSave::default(),
        terminal_adoption: terminal_adoption::State::new(
            terminal_wake_tx,
            terminal_wake_rx,
            async_channel::unbounded().1,
        ),
        terminal_failure: terminal_failure::State::default(),
        terminal_save: terminal_save::State::default(),
        terminal_ids: Default::default(),
        workspace_resize: None,
        held_workspace_resizes: HashMap::new(),
        saved_terminals: saved_terminal::State::default(),
        recovery_inventory: daemon_recovery::RecoveryInventory::default(),
        shared_views: shared_views::State::default(),
        workspace_model: Default::default(),
        // A fixture's model is complete as it stands: its browser panes are
        // the person's unless it lists them as an agent's.
        browser_agents: {
            let mut agents = browser_agents::State::default();
            agents.known_through(0);
            agents
        },
        shared_project_recovery: Default::default(),
        project_devices: Default::default(),
        workspace_model_rx: async_channel::unbounded().1,
        // Unbounded and unread: a fixture publishes into a queue nobody
        // drains, which is what keeps a test off the daemon entirely.
        workspace_model_tx: workspace_model_sync::model_channel().0,
        activation_rx: async_channel::unbounded().1,
        notification_ui: notification_ui::State::default(),
        live_panes: live_panes::State::default(),
        attention_focus_epoch: 0,
        daemon_health_ui: daemon_health_ui::State::default(),
        device_mirrors: Default::default(),
        session: None,
        save_health: None,
        session_recovery: session_recovery::State::default(),
        settings_ui: settings_ui::State::from_settings(&settings),
        settings_persistence: settings_persistence::State::new(&settings),
        window_exit: window_lifecycle::ExitState::default(),
        document_tone: crate::theme::DocumentToneSync::default(),
        settings,
        #[cfg(target_os = "linux")]
        browser_teardowns: Vec::new(),
        #[cfg(target_os = "linux")]
        browser_import: browser_import_ui::State::default(),
        #[cfg(target_os = "linux")]
        browser_menu: browser_menu::State::default(),
        #[cfg(target_os = "linux")]
        browser_clipboard: browser_clipboard::State::default(),
        #[cfg(target_os = "linux")]
        browser_downloads: browser_downloads::Downloads::default(),
        #[cfg(target_os = "linux")]
        browser_downloads_handle: crate::browser::BrowserDownloadsHandle::fixture(),
        #[cfg(target_os = "linux")]
        chrome_popup: chrome_popup::State::default(),
        #[cfg(target_os = "linux")]
        chrome_tip: chrome_tip::State::default(),
        terminal_teardowns: Vec::new(),
        #[cfg(target_os = "linux")]
        browser_factory: None,
        #[cfg(target_os = "linux")]
        browser_backend: browser_backend::State::default(),
        #[cfg(target_os = "linux")]
        browser_parent_lifetime: None,
        system_url_opener: file_manager::SystemUrlOpener::default(),
        external_opens: file_ui::ExternalOpensState::default(),
        window_geometry: window_lifecycle::WindowGeometry::default(),
        core,
        settings_path: None,
        terminal_recovery: super::terminal_rejoin::RecoveryState::default(),
        settings_write_blocked: true,
        notices: NoticeLog::default(),
        notice_row: Default::default(),
        sidebar_model: SidebarModel::ready(SidebarMode::Expanded, Vec::new()),
        sidebar_state: SidebarState::default(),
        project_ui: project_ui::State::default(),
        worktree_protections: Default::default(),
        channel_ui: channel_ui::State::default(),
        sidebar_selection_ui: sidebar_selection_ui::State::default(),
        candidates_selection_ui: super::candidates_selection_ui::State::default(),
        merge_pull_request: super::merge_pull_request::State::default(),
        steward: super::steward_ui::State::default(),
        chat_ui: chat_ui::State::default(),
        resume_ui: resume_ui::State::default(),
        update_ui: update_ui::State::default(),
        update_resume: update_resume::State::default(),
        pane_follow: None,
        put_away: Default::default(),
        chrome_ui: chrome_ui::State::default(),
        pull_request_inspector: pull_request_ui::State::default(),
        pull_request_memory: Default::default(),
        branch_ui: branch_ui::State::default(),
        history_ui: history_ui::State::default(),
        refresh_ui: refresh_ui::State::default(),
        source_control_mutations: HashMap::new(),
        lost_discards: HashMap::new(),
        inspector_sources: source_control_ui::InspectorSources::default(),
        inspector_action_card: None,
        operation_recovery: Default::default(),
        device_ui: device_ui::State::default(),
        device_update_ui: device_update_ui::State::default(),
        device_github: device_github::State::default(),
        phone_ui: phone_ui::State::default(),
        start_ui: start_ui::State::seen(),
        account_ui: account_ui::Accounts::default(),
        sign_ins: account_ui::SignIns::default(),
        automation_ui: crate::automation_ui::State::default(),
        automation_accounts: 0,
        automation_reads_ahead: Default::default(),
        prompt_answering: crate::prompt_answering_ui::State::default(),
        work_ui: crate::work_ui::State::default(),
        worktrees_ui: crate::worktrees_ui::State::default(),
        candidates_ui: crate::candidates_ui::State::default(),
        window_comes_back: true,
        automation_approval: automation_approval::State::default(),
        active_workspace: None,
        read_only_history_workspace: None,
        worktree_focus: HashMap::new(),
        channel_offsets: HashMap::new(),
        worktree_offsets: HashMap::new(),
        worktree_owners: Default::default(),
        #[cfg(any(test, feature = "development"))]
        projected_protections: Default::default(),
        known_worktree_roots: worktree_ui::KnownWorktreeRoots::default(),
        worktree_paths: worktree_ui::WorktreePathIndex::default(),
        pull_request_observations: Default::default(),
        pull_request_board: chat_ui::PullRequestBoard::default(),
        workspace_view_generation: 0,
        workspace_scroll_id: widget::Id::new("workspace-strip-0"),
        repository_load: review_request_ui::RepositoryLoadState::default(),
        dialogs: overlay_stack::Dialogs::default(),
        terminal_close_state: terminal_close::State::default(),
        // As before a window view is restored: tests that do not restore one
        // never show a workspace.
        slots_ui: slots::State::default(),
        worktree_operations: HashMap::new(),
        preparing_pr_checkouts: HashMap::new(),
        tab_moves_focus: false,
        pending_panel_open: None,
        stage_after_save: HashMap::new(),
        review_advanced: None,
        file_searches: file_search::Searches::default(),
        deferred_navigation: VecDeque::new(),
        owed_projection: None,
        attention_scope_changed: false,
        dispatching: 0,
        frame_clock: FrameClock::default(),
        latency: crate::performance::InteractionLatency::default(),
        latency_focus: None,
        #[cfg(feature = "latency-harness")]
        latency_fixture: None,
        #[cfg(feature = "latency-harness")]
        latency_fixture_started: false,
        pane_inspectors: pane_inspector::PaneInspectors::default(),
        context_sections: context_sections::Sections::default(),
        keyboard_layout: None,
        tab_history: crate::tab_history::TabHistory::default(),
        workspace_history: crate::tab_history::TabHistory::default(),
        workspace_cycle_modifiers: keyboard::Modifiers::empty(),
        keyboard_modifiers: keyboard::Modifiers::empty(),
        reopen_utility: None,
        status: None,
    }
}

#[test]
fn pane_attention_tracks_semantic_events_and_a_hover_never_reads_a_pane() {
    use crate::agent::{Activity, ActivityState, Provider};
    let mut app = context_inspector_test_app(true);
    let window = window::Id::RESERVED;
    app.core.set_main_window_id(Some(window));
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
        window, true,
    ))));
    app.settings.focus_follows_mouse = true;
    let first = app.workspace.focused().unwrap();
    let second = terminal_card_state();
    let third = terminal_card_state();
    let (second_id, third_id) = (second.id, third.id);
    Arc::make_mut(&mut app.durable)
        .cards
        .extend([second, third]);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.workspace.resize_viewport(1_000.0);
    app.workspace.native_scroll(120.5, 1_000.0);
    let activity = |state| Some(Activity::new(Provider::Omp, state));
    app.observe_agent_activity_for_card(first, activity(ActivityState::Working));
    app.observe_agent_activity_for_card(first, activity(ActivityState::Idle));
    assert!(!app.sidebar_state.has_card_update(first));
    app.observe_agent_activity_for_card(second_id, activity(ActivityState::Waiting));
    assert!(app.sidebar_state.has_card_update(second_id));
    let offset = app.workspace.camera().offset();
    let _ = app.update(Message::Viewport {
        generation: app.workspace_view_generation,
        event: WorkspaceViewportEvent::PointerEntered(second_id),
    });
    assert_eq!(app.workspace.focused(), Some(second_id));
    assert_eq!(app.workspace.camera().offset(), offset);
    // Hover focus is immediate, but the pointer resting on a pane, however
    // long, does not read it: no dwell starts, and a timer from before reads
    // nothing.
    assert!(app.sidebar_state.has_card_update(second_id));
    drop(app.sync_visible_attention());
    drop(app.update(Message::AcknowledgeVisiblePane {
        card: second_id,
        epoch: app.attention_focus_epoch,
    }));
    assert!(app.sidebar_state.has_card_update(second_id));
    // News for a pane the pointer only rests on is news.
    app.observe_agent_activity_for_card(third_id, activity(ActivityState::Working));
    let _ = app.update(Message::Viewport {
        generation: app.workspace_view_generation,
        event: WorkspaceViewportEvent::PointerEntered(third_id),
    });
    app.observe_agent_activity_for_card(third_id, activity(ActivityState::Idle));
    assert!(app.sidebar_state.has_card_update(third_id));
    // The pane chosen before the pointer wandered is chosen again on return,
    // so its news is read as it arrives.
    let _ = app.update(Message::Viewport {
        generation: app.workspace_view_generation,
        event: WorkspaceViewportEvent::PointerEntered(first),
    });
    app.observe_agent_activity_for_card(first, activity(ActivityState::Working));
    app.observe_agent_activity_for_card(first, activity(ActivityState::Idle));
    assert!(!app.sidebar_state.has_card_update(first));
    app.settings.focus_follows_mouse = false;
    let _ = app.update(Message::Viewport {
        generation: app.workspace_view_generation,
        event: WorkspaceViewportEvent::PointerEntered(third_id),
    });
    assert_eq!(app.workspace.focused(), Some(first));
    assert!(app.sidebar_state.has_card_update(third_id));
}

/// The frame around a pane says its agent needs the person. News of a
/// finished run is unread all the same, and only its tab and row say so.
#[test]
fn only_a_pane_that_waits_for_you_or_failed_is_framed() {
    use crate::agent::{Activity, ActivityState, Provider, standing::Failure};
    let (mut app, ids) = four_terminals();
    let activity = |state| Some(Activity::new(Provider::Omp, state));

    app.observe_agent_activity_for_card(ids[1], activity(ActivityState::Working));
    assert!(!app.pane_needs_you(ids[1], false));
    app.observe_agent_activity_for_card(ids[1], activity(ActivityState::Idle));
    assert!(app.sidebar_state.has_card_update(ids[1]));
    assert!(!app.pane_needs_you(ids[1], false), "a finished run is news");

    app.observe_agent_activity_for_card(ids[2], activity(ActivityState::Waiting));
    assert!(app.pane_needs_you(ids[2], false));
    assert!(
        !app.pane_needs_you(ids[2], true),
        "the chosen pane does not mark itself"
    );

    app.sidebar_state
        .set_failures(std::collections::BTreeMap::from([(
            ids[3],
            Failure::Failed,
        )]));
    assert!(app.pane_needs_you(ids[3], false));
}

/// Focusing a pane is enough to read it, by any choice: a press, typing in
/// it, its tab or a row, or moving focus to it. The pane the pointer had
/// already focused is read when chosen, at once rather than after a dwell.
#[test]
fn choosing_a_pane_reads_its_update_at_once() {
    let (mut app, ids) = four_terminals();
    let window = window::Id::RESERVED;
    app.core.set_main_window_id(Some(window));
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
        window, true,
    ))));
    app.settings.focus_follows_mouse = true;
    for &card in &ids[1..] {
        app.observe_agent_update_for_card(card);
        assert!(app.sidebar_state.has_card_update(card));
    }
    let hovered_then = |app: &mut Cagents, card, choose: &dyn Fn(&mut Cagents)| {
        viewport(app, WorkspaceViewportEvent::PointerEntered(card));
        assert_eq!(app.workspace.focused(), Some(card));
        assert!(
            app.sidebar_state.has_card_update(card),
            "hover reads nothing"
        );
        choose(app);
        assert_eq!(app.workspace.focused(), Some(card));
        assert!(!app.sidebar_state.has_card_update(card), "choosing reads");
    };
    hovered_then(&mut app, ids[1], &|app| {
        viewport(
            app,
            WorkspaceViewportEvent::PointerFocused {
                card: ids[1],
                primary: true,
            },
        );
    });
    hovered_then(&mut app, ids[2], &|app| {
        type_key(
            app,
            keyboard::Key::Character("a".into()),
            keyboard::Modifiers::empty(),
        );
    });
    hovered_then(&mut app, ids[3], &|app| {
        drop(app.update(Message::FocusCard(ids[3])));
    });

    // Focus moved to a pane by anything but the pointer reads it too.
    app.observe_agent_update_for_card(ids[1]);
    assert!(app.sidebar_state.has_card_update(ids[1]));
    drop(app.update(Message::FocusCard(ids[1])));
    assert!(!app.sidebar_state.has_card_update(ids[1]));

    // The pointer drifting over another pane and back leaves the chosen pane
    // chosen: news there is read as it arrives, while the pane passed over
    // still has its own.
    viewport(&mut app, WorkspaceViewportEvent::PointerEntered(ids[2]));
    app.observe_agent_update_for_card(ids[2]);
    viewport(&mut app, WorkspaceViewportEvent::PointerEntered(ids[1]));
    assert_eq!(app.workspace.focused(), Some(ids[1]));
    app.observe_agent_update_for_card(ids[1]);
    assert!(!app.sidebar_state.has_card_update(ids[1]), "still chosen");
    assert!(app.sidebar_state.has_card_update(ids[2]));
}

/// Scrolling a pane's content is reading it, as the pointer resting on it,
/// however long, is not.
#[test]
fn scrolling_a_pane_reads_it_where_resting_the_pointer_does_not() {
    let (mut app, ids) = four_terminals();
    let window = window::Id::RESERVED;
    app.core.set_main_window_id(Some(window));
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
        window, true,
    ))));
    app.settings.focus_follows_mouse = true;
    for &card in &ids[1..] {
        app.observe_agent_update_for_card(card);
    }
    viewport(&mut app, WorkspaceViewportEvent::PointerEntered(ids[1]));
    assert_eq!(app.workspace.focused(), Some(ids[1]));
    drop(app.sync_visible_attention());
    drop(app.update(Message::AcknowledgeVisiblePane {
        card: ids[1],
        epoch: app.attention_focus_epoch,
    }));
    assert!(
        app.sidebar_state.has_card_update(ids[1]),
        "resting reads nothing"
    );

    viewport(&mut app, WorkspaceViewportEvent::PointerScrolled(ids[1]));
    assert!(
        !app.sidebar_state.has_card_update(ids[1]),
        "scrolling reads"
    );
    // The pane being read is chosen now, so news there is read as it comes.
    app.observe_agent_update_for_card(ids[1]);
    assert!(!app.sidebar_state.has_card_update(ids[1]));

    // A pane scrolled without the focus is read where it stands.
    viewport(&mut app, WorkspaceViewportEvent::PointerScrolled(ids[2]));
    assert_eq!(app.workspace.focused(), Some(ids[1]));
    assert!(!app.sidebar_state.has_card_update(ids[2]));
    assert!(app.sidebar_state.has_card_update(ids[3]));
    // Only panes whose scrolling reads or chooses something hear the wheel.
    assert!(app.reads_on_scroll(ids[3]));
    assert!(!app.reads_on_scroll(ids[1]) && !app.reads_on_scroll(ids[2]));

    // A pane the pointer rests on with nothing new is chosen by scrolling,
    // so its later news is read as it comes.
    app.settings.focus_follows_mouse = true;
    viewport(&mut app, WorkspaceViewportEvent::PointerEntered(ids[0]));
    assert!(app.reads_on_scroll(ids[0]));
    viewport(&mut app, WorkspaceViewportEvent::PointerScrolled(ids[0]));
    app.observe_agent_update_for_card(ids[0]);
    assert!(!app.sidebar_state.has_card_update(ids[0]));
}

/// Moving focus alone is saved once per burst rather than once per move,
/// but the durable state carries it at once, so any save that happens
/// sooner - or the one on exit - records it.
#[test]
fn focus_only_changes_are_saved_once_per_burst() {
    let mut app = context_inspector_test_app(true);
    app.settings.focus_follows_mouse = true;
    let second = terminal_card_state();
    let third = terminal_card_state();
    let (second_id, third_id) = (second.id, third.id);
    Arc::make_mut(&mut app.durable)
        .cards
        .extend([second, third]);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    // Every pane fits, so moving focus exposes nothing new.
    let update = app.workspace.resize_viewport(3_000.0);
    let _ = app.apply_viewport(update, false, DurableChange::Content);
    assert!(app.navigation_save.is_none());

    for card in [second_id, third_id] {
        let _ = app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event: WorkspaceViewportEvent::PointerEntered(card),
        });
        assert_eq!(app.durable.focused, Some(card));
        assert!(
            app.navigation_save.is_some(),
            "the save waits for the burst"
        );
    }
    let _ = app.update(Message::NavigationSaveDue(app.navigation_save_generation));
    assert!(app.navigation_save.is_none());

    // A change that must be saved now takes the pending focus with it.
    let _ = app.update(Message::Viewport {
        generation: app.workspace_view_generation,
        event: WorkspaceViewportEvent::PointerEntered(second_id),
    });
    assert!(app.navigation_save.is_some());
    let _ = app.apply_viewport(ViewportUpdate::unchanged(), false, DurableChange::Content);
    assert!(app.navigation_save.is_none());
}

/// Seen means seen by the user. The focused pane of a window in the
/// background has not been seen, so its news must still mark it unread.
#[test]
fn an_update_for_the_focused_pane_of_a_background_window_marks_it_unread() {
    let mut app = context_inspector_test_app(true);
    app.core.set_main_window_id(Some(window::Id::RESERVED));
    let card = app.workspace.focused().unwrap();

    app.refresh_ui.focused = true;
    assert!(
        app.pane_is_active(card),
        "the fixture differs from a seen pane only in window focus"
    );
    app.observe_agent_update_for_card(card);
    assert!(!app.sidebar_state.has_card_update(card));

    app.refresh_ui.focused = false;
    app.observe_agent_update_for_card(card);
    assert!(app.sidebar_state.has_card_update(card));
}

#[test]
fn unread_agent_updates_snapshot_only_saved_open_cards_and_persist_reads() {
    let mut app = context_inspector_test_app(true);
    let open = app.workspace.focused().unwrap();
    let owner = (
        crate::model::ProjectId::new(),
        crate::model::WorktreeId::new(),
    );
    let mut closed = terminal_card_state();
    closed.existence = Existence::Closed {
        tombstone: crate::model::Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: Some("closed unread fixture".into()),
        },
    };
    let closed_id = closed.id;
    Arc::make_mut(&mut app.durable).cards.push(closed);
    let missing = CardId::new();
    app.sidebar_state
        .observe_agent_update(open, owner.0, owner.1);
    app.sidebar_state.observe_card_update(closed_id);
    app.sidebar_state.observe_card_update(missing);

    let saved = app.persistent_workspace();
    assert_eq!(
        saved.agent_updates,
        std::collections::BTreeMap::from([(open, Some(owner))])
    );
    assert_eq!(app.durable.agent_updates, saved.agent_updates);
    let retained = Arc::clone(&app.durable);
    drop(app.persistent_workspace());
    assert!(
        Arc::ptr_eq(&retained, &app.durable),
        "unchanged unread does not clone durable state"
    );

    let mut restored = sidebar::SidebarState::default();
    restored.restore_unread_updates(saved.agent_updates.clone());
    assert!(restored.has_card_update(open));
    assert!(restored.has_agent_update(owner.0, owner.1));
    assert!(!restored.has_card_update(closed_id));
    assert!(!restored.has_card_update(missing));

    app.sidebar_state
        .acknowledge_agent_update(open, &sidebar::AttentionPlacement::default());
    let read = app.persistent_workspace();
    assert!(read.agent_updates.is_empty());
    assert!(app.durable.agent_updates.is_empty());
    assert!(
        saved.agent_updates.contains_key(&open),
        "a queued prior snapshot remains immutable"
    );
}

/// Every snapshot handed to the session writer is one storage accepts,
/// whichever path stopped a pane being open and whatever it left the strip
/// showing.
#[test]
fn a_snapshot_never_focuses_a_pane_the_window_no_longer_holds_open() {
    let closed = || Existence::Closed {
        tombstone: crate::model::Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: Some("closed fixture".into()),
        },
    };
    let mut app = context_inspector_test_app(true);
    let first_id = app.durable.focused.unwrap();
    let second = terminal_card_state();
    let second_id = second.id;
    Arc::make_mut(&mut app.durable).cards.push(second);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    let update = app.workspace.focus(second_id).unwrap();
    let _ = app.apply_viewport(update, false, DurableChange::None);
    assert_eq!(app.durable.focused, Some(second_id));

    // The strip closes the focused pane and its update goes unapplied.
    app.workspace.request_close(second_id).unwrap();
    app.workspace.commit_close(second_id).unwrap();
    Arc::make_mut(&mut app.durable).cards[1].existence = closed();
    let saved = app.persistent_workspace();
    crate::persistence::validate_workspace(&saved).unwrap();
    assert_eq!(saved.focused, Some(first_id));
    assert_eq!(app.durable.focused, Some(first_id));

    // The strip still shows a pane the window no longer holds open.
    Arc::make_mut(&mut app.durable).cards[0].existence = closed();
    assert_eq!(app.workspace.focused(), Some(first_id));
    let saved = app.persistent_workspace();
    crate::persistence::validate_workspace(&saved).unwrap();
    assert_eq!(saved.focused, None);
}

/// The app under the Attention filter with `card` held by one channel.
fn attention_channel_test_app() -> (Cagents, CardId, crate::model::ChannelId) {
    use crate::model::{ChannelId, ProjectChannel};
    use crate::sidebar::{SidebarFilter, SidebarProject};

    let mut app = context_inspector_test_app(true);
    app.refresh_ui.focused = false;
    let card = app.workspace.focused().unwrap();
    let project = ProjectId::new();
    let channel = ChannelId::new();
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "project".into(),
        "/repo".into(),
        Vec::new(),
        Vec::new(),
    ));
    Arc::make_mut(&mut app.durable)
        .channels
        .push(ProjectChannel {
            title_source: Default::default(),
            id: channel,
            project_id: project,
            title: "channel".into(),
            ordinal: 0,
            shared: false,
            cards: vec![card],
            focused: Some(card),
            checkout: None,
        });
    drop(app.update(Message::Sidebar(SidebarAction::SetFilter(
        SidebarFilter::Attention,
    ))));
    (app, card, channel)
}

fn attention_lists_channel(app: &Cagents, channel: crate::model::ChannelId) -> bool {
    attention_lists(app, sidebar::SelectionRow::Channel(channel))
}

fn attention_lists(app: &Cagents, row: sidebar::SelectionRow) -> bool {
    sidebar::visible_selection_rows(&app.sidebar_model, &app.sidebar_state, false).contains(&row)
}

/// The unread updates of `cards` say nothing of how their runs ended, so they
/// need the user. The Attention list has no row for a finished chat that is
/// only unread.
fn end_without_outcome(app: &mut Cagents, cards: &[CardId]) {
    let concerns = cards
        .iter()
        .map(|card| (*card, sidebar::UpdateConcern::Unconfirmed))
        .collect();
    app.sidebar_state.set_update_concerns(concerns);
}

/// Moves `card` out of `channel` onto a new worktree of the channel's
/// project, as an unchanneled pane scoped to it, which the Attention list
/// names on a pane row of its own. A channel's own panes never get one.
fn add_attention_worktree(
    app: &mut Cagents,
    card: CardId,
    channel: crate::model::ChannelId,
) -> (ProjectId, crate::model::WorktreeId) {
    let project = app
        .durable
        .channels
        .iter()
        .find(|entry| entry.id == channel)
        .unwrap()
        .project_id;
    let worktree = crate::model::WorktreeId::new();
    let path = PathBuf::from("/repo/feature");
    app.sidebar_model
        .projects
        .iter_mut()
        .find(|entry| entry.id == project)
        .unwrap()
        .worktrees
        .push(sidebar::SidebarWorktree::from_durable(
            worktree,
            path.clone(),
            Some("feature".into()),
        ));
    let durable = Arc::make_mut(&mut app.durable);
    for entry in &mut durable.channels {
        entry.cards.retain(|known| *known != card);
        if entry.focused == Some(card) {
            entry.focused = None;
        }
    }
    durable.card_scopes.insert(card, path);
    (project, worktree)
}

/// Accessible names of everything the expanded sidebar draws.
fn sidebar_names(app: &Cagents) -> Vec<String> {
    let mut element = sidebar::view(
        &app.sidebar_model,
        &app.sidebar_state,
        SidebarMode::Expanded,
        320.0,
        false,
    );
    accessible_nodes(
        &mut element,
        &headless_renderer(),
        iced::Size::new(320.0, 900.0),
    )
    .iter()
    .filter_map(|node| node.node().label())
    .map(ToOwned::to_owned)
    .collect()
}

/// Rows kept under Attention go with their channel or pane on the next
/// ordinary update, so one listed again is not drawn as read.
#[test]
fn attention_forgets_kept_rows_once_their_surface_is_gone() {
    let (mut app, card, channel) = attention_channel_test_app();
    let channel_row = sidebar::SelectionRow::Channel(channel);
    app.sidebar_state.observe_card_update(card);
    end_without_outcome(&mut app, &[card]);
    app.refresh_sidebar_channels();
    assert!(attention_lists(&app, channel_row));
    drop(app.update(Message::Sidebar(SidebarAction::MarkChannelRead(channel))));
    assert!(!app.sidebar_state.has_card_update(card));
    assert!(
        attention_lists(&app, channel_row),
        "the channel row is kept"
    );
    let saved_channel = app
        .durable
        .channels
        .iter()
        .find(|entry| entry.id == channel)
        .unwrap()
        .clone();
    Arc::make_mut(&mut app.durable)
        .channels
        .retain(|entry| entry.id != channel);
    drop(app.update(Message::Sidebar(
        SidebarAction::SearchChanged(String::new()),
    )));
    Arc::make_mut(&mut app.durable).channels.push(saved_channel);
    drop(app.update(Message::Sidebar(
        SidebarAction::SearchChanged(String::new()),
    )));
    assert!(
        !attention_lists(&app, channel_row),
        "a channel created again is not drawn as read"
    );

    let card_row = sidebar::SelectionRow::Card(card);
    let (project, worktree) = add_attention_worktree(&mut app, card, channel);
    app.sidebar_state
        .observe_agent_update(card, project, worktree);
    end_without_outcome(&mut app, &[card]);
    app.refresh_sidebar_channels();
    assert!(attention_lists(&app, card_row));
    app.read_card_update(card);
    assert!(!app.sidebar_state.has_card_update(card));
    app.refresh_sidebar_channels();
    assert!(attention_lists(&app, card_row), "the pane row is kept");
    // The pane joins the channel, whose row now speaks for it, and leaves
    // it again with nothing new to say.
    let durable = Arc::make_mut(&mut app.durable);
    durable
        .channels
        .iter_mut()
        .find(|entry| entry.id == channel)
        .unwrap()
        .cards
        .push(card);
    drop(app.update(Message::Sidebar(
        SidebarAction::SearchChanged(String::new()),
    )));
    assert!(!attention_lists(&app, card_row));
    for entry in &mut Arc::make_mut(&mut app.durable).channels {
        entry.cards.retain(|known| *known != card);
    }
    drop(app.update(Message::Sidebar(
        SidebarAction::SearchChanged(String::new()),
    )));
    assert!(
        !attention_lists(&app, card_row),
        "a pane listed again is not drawn as read"
    );
}

/// Closing a pane whose update is unread is not reading it, so its row
/// leaves the Attention list instead of staying as read.
#[test]
fn attention_does_not_keep_the_row_of_a_closed_unread_pane() {
    let (mut app, card, channel) = attention_channel_test_app();
    let card_row = sidebar::SelectionRow::Card(card);
    let (project, worktree) = add_attention_worktree(&mut app, card, channel);
    app.sidebar_state
        .observe_agent_update(card, project, worktree);
    end_without_outcome(&mut app, &[card]);
    app.refresh_sidebar_channels();
    assert!(attention_lists(&app, card_row));
    app.workspace.request_close(card).unwrap();
    drop(app.update(Message::CommitClose(card)));
    assert!(
        app.card_state(card)
            .is_none_or(|state| !state.existence.is_open()),
        "the pane closed"
    );
    assert!(!attention_lists(&app, card_row));
}

/// The Attention list names the pane that needs the user, with the
/// checkout it runs in, however the user groups worktrees elsewhere: it
/// has no checkout rows to group, and hides nothing behind a disclosure.
#[test]
fn attention_lists_unchanneled_panes_without_checkout_rows() {
    let (mut app, card, channel) = attention_channel_test_app();
    let (project, worktree) = add_attention_worktree(&mut app, card, channel);
    let title = app
        .card_state(card)
        .map(|state| app.card_display_title(state).to_owned())
        .unwrap();
    let news =
        sidebar::AttentionSummary::card(None, true, Some(sidebar::UpdateConcern::Unconfirmed))
            .description();
    offer_sidebar_checkouts(&mut app);
    for display in [
        settings::SidebarWorktrees::Grouped,
        settings::SidebarWorktrees::Expanded,
    ] {
        app.sidebar_state.set_sidebar_worktrees(display);
        app.sidebar_state
            .observe_agent_update(card, project, worktree);
        end_without_outcome(&mut app, &[card]);
        app.refresh_sidebar_channels();
        let rows = sidebar::visible_selection_rows(&app.sidebar_model, &app.sidebar_state, false);
        assert_eq!(
            rows,
            vec![
                sidebar::SelectionRow::Project(project),
                sidebar::SelectionRow::Card(card),
            ],
            "{display:?}"
        );
        let names = sidebar_names(&app);
        assert!(
            names
                .iter()
                .any(|name| name == &format!("Open pane {title} in feature, {news}")),
            "{display:?}: {names:?}"
        );
        assert!(
            !names.iter().any(|name| name.contains("Worktrees")),
            "{display:?}: {names:?}"
        );

        app.read_card_update(card);
        drop(app.update(Message::Sidebar(SidebarAction::HideReadAttention)));
        assert!(!attention_lists(&app, sidebar::SelectionRow::Card(card)));
    }
}

/// Opening a pane row goes to the pane and reads it; the row stays where
/// the user left it, drawn as read, until read rows are hidden.
#[test]
fn opening_a_pane_row_focuses_and_reads_the_pane() {
    let (mut app, card, channel) = attention_channel_test_app();
    let card_row = sidebar::SelectionRow::Card(card);
    let (project, worktree) = add_attention_worktree(&mut app, card, channel);
    app.sidebar_state
        .observe_agent_update(card, project, worktree);
    end_without_outcome(&mut app, &[card]);
    app.refresh_sidebar_channels();
    assert!(attention_lists(&app, card_row));
    drop(app.update(Message::Sidebar(SidebarAction::NavigateRow {
        row: card_row,
        key: keyboard::key::Named::Enter,
    })));
    assert_eq!(app.workspace.focused(), Some(card));
    assert!(!app.sidebar_state.has_card_update(card));
    assert!(attention_lists(&app, card_row), "the read row is kept");
    assert!(
        sidebar_names(&app)
            .iter()
            .any(|name| name.starts_with("Open pane") && name.ends_with(", read")),
        "the kept row is described as read"
    );
    // Deleting from a pane row closes nothing.
    drop(app.update(Message::Sidebar(SidebarAction::DeleteRow(card_row))));
    assert!(
        app.card_state(card)
            .is_some_and(|state| state.existence.is_open())
    );
    drop(app.update(Message::Sidebar(SidebarAction::HideReadAttention)));
    assert!(!attention_lists(&app, card_row));
}

/// A conversation open in two panes has one row, and opening it reads
/// both cards, not only the one it goes to.
#[test]
fn opening_a_pane_row_reads_every_card_of_its_conversation() {
    let (mut app, card, channel) = attention_channel_test_app();
    let (project, worktree) = add_attention_worktree(&mut app, card, channel);
    let mut alias = app.card_state(card).unwrap().clone();
    alias.id = CardId::new();
    let alias_id = alias.id;
    let durable = Arc::make_mut(&mut app.durable);
    durable
        .card_scopes
        .insert(alias_id, PathBuf::from("/repo/feature"));
    durable.cards.push(alias);
    for id in [card, alias_id] {
        app.sidebar_state
            .observe_agent_update(id, project, worktree);
    }
    end_without_outcome(&mut app, &[card, alias_id]);
    drop(app.update(Message::Sidebar(
        SidebarAction::SearchChanged(String::new()),
    )));
    assert_eq!(
        sidebar::visible_selection_rows(&app.sidebar_model, &app.sidebar_state, false),
        vec![
            sidebar::SelectionRow::Project(project),
            sidebar::SelectionRow::Card(card),
        ],
        "one row for the chat"
    );
    drop(app.update(Message::Sidebar(SidebarAction::OpenCard { card })));
    assert_eq!(app.workspace.focused(), Some(card));
    assert!(!app.sidebar_state.has_card_update(card));
    assert!(
        !app.sidebar_state.has_card_update(alias_id),
        "the other card of the chat is read with it"
    );
}

/// Revealing a pane while the Attention list draws its row goes to that
/// row and keeps the list; a pane the list does not draw is revealed at
/// its checkout, in the unfiltered list.
#[test]
fn revealing_a_pane_under_attention_targets_its_row() {
    let (mut app, card, channel) = attention_channel_test_app();
    app.pane_inspectors = pane_inspector::PaneInspectors::default();
    let card_row = sidebar::SelectionRow::Card(card);
    let (project, worktree) = add_attention_worktree(&mut app, card, channel);
    app.sidebar_state
        .observe_agent_update(card, project, worktree);
    end_without_outcome(&mut app, &[card]);
    app.refresh_sidebar_channels();
    app.sidebar_state
        .apply(&SidebarAction::ToggleProject(project));
    assert!(!attention_lists(&app, card_row), "folded away");
    drop(app.update_chrome(chrome_ui::Action::Reveal(card)));
    assert_eq!(app.workspace.focused(), Some(card));
    assert_eq!(
        app.sidebar_state.filter(),
        sidebar::SidebarFilter::Attention
    );
    assert!(attention_lists(&app, card_row), "its project unfolds");
    assert_eq!(app.reveal_card_row(card), Some(card_row));

    app.read_card_update(card);
    drop(app.update(Message::Sidebar(SidebarAction::HideReadAttention)));
    assert!(!attention_lists(&app, card_row));
    Arc::make_mut(&mut app.durable).active_channel = None;
    app.active_workspace = Some(PathBuf::from("/repo/feature"));
    assert_eq!(
        app.reveal_card_row(card),
        Some(sidebar::SelectionRow::Worktree(project, worktree))
    );
    assert_eq!(app.sidebar_state.filter(), sidebar::SidebarFilter::All);

    // A working pane's row is under In progress: revealing it unfolds
    // that section and leaves its folded project alone.
    drop(app.update(Message::Sidebar(SidebarAction::SetFilter(
        sidebar::SidebarFilter::Attention,
    ))));
    app.observe_agent_activity_for_card(card, agent_activity(crate::agent::ActivityState::Working));
    app.refresh_sidebar_channels();
    if app.sidebar_state.project_expanded(project) {
        app.sidebar_state
            .apply(&SidebarAction::ToggleProject(project));
    }
    assert!(!attention_lists(&app, card_row), "Working starts folded");
    assert_eq!(app.reveal_card_row(card), Some(card_row));
    assert!(!app.sidebar_state.in_progress_collapsed());
    assert!(!app.sidebar_state.project_expanded(project));
    assert_eq!(
        app.sidebar_state.filter(),
        sidebar::SidebarFilter::Attention
    );
}

/// With checkouts hidden, the unfiltered list names every open pane, a
/// quiet one included, and Reveal and Open treat its row as the Attention
/// list does; a checkout's own row never comes back to stand in for it.
#[test]
fn hidden_checkouts_reveal_and_open_a_pane_by_its_row() {
    let (mut app, card, channel) = attention_channel_test_app();
    app.pane_inspectors = pane_inspector::PaneInspectors::default();
    let card_row = sidebar::SelectionRow::Card(card);
    let (project, worktree) = add_attention_worktree(&mut app, card, channel);
    app.sidebar_state
        .set_sidebar_worktrees(settings::SidebarWorktrees::Hidden);
    drop(app.update(Message::Sidebar(SidebarAction::SetFilter(
        sidebar::SidebarFilter::All,
    ))));
    app.refresh_sidebar_channels();
    assert!(
        attention_lists(&app, card_row),
        "a pane with no news has a row"
    );
    app.sidebar_state
        .apply(&SidebarAction::ToggleProject(project));
    drop(app.update_chrome(chrome_ui::Action::Reveal(card)));
    assert_eq!(app.workspace.focused(), Some(card));
    assert!(attention_lists(&app, card_row), "its project unfolds");
    assert_eq!(app.reveal_card_row(card), Some(card_row));

    drop(app.update(Message::Sidebar(SidebarAction::OpenCard { card })));
    assert_eq!(app.workspace.focused(), Some(card));
    let rows = sidebar::visible_selection_rows(&app.sidebar_model, &app.sidebar_state, false);
    assert!(
        !rows.contains(&sidebar::SelectionRow::Worktree(project, worktree)),
        "{rows:?}"
    );
    assert!(rows.contains(&card_row), "{rows:?}");
}

/// A plain New terminal records no scope: the workspace files it under
/// the checkout holding its launch directory, and its row goes there too
/// while checkouts are hidden. Without one the pane had no row and
/// nothing in the sidebar led to it.
#[test]
fn hidden_checkouts_list_a_plain_terminal_under_its_launch_checkout() {
    let (app, card, project, worktree, terminal) = hidden_checkouts_plain_terminal();
    assert_ne!(terminal, card);
    assert!(
        matches!(
            &app.card_state(terminal).unwrap().kind,
            CardKind::Terminal(session)
                if session.launch.working_directory == Path::new("/repo/feature")
        ),
        "a terminal launched in the checkout"
    );
    assert!(
        !app.durable.card_scopes.contains_key(&terminal),
        "a plain terminal records no scope"
    );
    assert!(attention_lists(&app, sidebar::SelectionRow::Card(terminal)));
    let row = pane_row(&app, project, terminal).expect("the terminal has a row in its project");
    assert_eq!(row.worktree, Some(worktree));
    assert!(row.terminal);
}

/// With checkouts hidden, an open New terminal in /repo/feature: the
/// app, the pre-existing pane, its project and checkout, and the
/// terminal.
fn hidden_checkouts_plain_terminal()
-> (Cagents, CardId, ProjectId, crate::model::WorktreeId, CardId) {
    let (mut app, card, channel) = attention_channel_test_app();
    let (project, worktree) = add_attention_worktree(&mut app, card, channel);
    Arc::make_mut(&mut app.durable).active_channel = None;
    app.sidebar_state
        .set_sidebar_worktrees(settings::SidebarWorktrees::Hidden);
    drop(app.update(Message::Sidebar(SidebarAction::SetFilter(
        sidebar::SidebarFilter::All,
    ))));
    // New terminal opens in the selected checkout, through the update
    // path that refreshes the sidebar.
    app.active_workspace = Some(PathBuf::from("/repo/feature"));
    drop(app.update(Message::NewTerminal));
    let terminal = app.workspace.focused().unwrap();
    (app, card, project, worktree, terminal)
}

fn pane_row(app: &Cagents, project: ProjectId, card: CardId) -> Option<&sidebar::SidebarCard> {
    app.sidebar_model
        .projects
        .iter()
        .find(|entry| entry.id == project)?
        .panes
        .iter()
        .find(|row| row.id == card)
}

/// A shell's host title, "command · directory", names its directory,
/// which the row's place already does by its checkout: the row keeps the
/// command, and reads "fish · feature" rather than "fish · feature ·
/// feature". Any other title, and one the user gave, shows whole.
#[test]
fn a_pane_row_titles_a_shell_by_its_command_beside_its_place() {
    let (mut app, _, project, _, terminal) = hidden_checkouts_plain_terminal();
    let retitle = |app: &mut Cagents, title: &str| {
        assert!(app.apply_reported_title(terminal, title.into()));
        app.refresh_attention_card_rows();
        pane_row(app, project, terminal).unwrap().title.clone()
    };
    assert_eq!(retitle(&mut app, "fish · feature"), "fish");
    // The shell moved: the directory it reports comes from where it is.
    app.terminal_ui
        .working_directories
        .insert(terminal, PathBuf::from("/repo/feature/src"));
    assert_eq!(retitle(&mut app, "cargo · src"), "cargo");
    assert_eq!(retitle(&mut app, "cargo · feature"), "cargo · feature");
    assert_eq!(retitle(&mut app, "main.rs - VIM"), "main.rs - VIM");
    // The tab keeps the whole title; it names no place.
    assert_eq!(
        app.card_display_title(app.card_state(terminal).unwrap()),
        "main.rs - VIM"
    );
    assert!(app.apply_reported_title(terminal, "fish · src".into()));
    app.chrome_ui
        .user_titles
        .insert(terminal, "fish · src".into());
    app.refresh_attention_card_rows();
    assert_eq!(
        pane_row(&app, project, terminal).unwrap().title,
        "fish · src",
        "a title the user gave is theirs"
    );
}

/// Renaming a pane renames its row in the Attention list at once.
#[test]
fn renaming_a_pane_retitles_its_attention_row() {
    let (mut app, card, channel) = attention_channel_test_app();
    let (project, worktree) = add_attention_worktree(&mut app, card, channel);
    app.sidebar_state
        .observe_agent_update(card, project, worktree);
    end_without_outcome(&mut app, &[card]);
    app.refresh_sidebar_channels();
    let _ = app.update_chrome(chrome_ui::Action::Rename(card));
    let _ = app.update_chrome(chrome_ui::Action::RenameChanged("Release review".into()));
    drop(app.update_chrome(chrome_ui::Action::RenameSubmit));
    let row = app
        .sidebar_model
        .projects
        .iter()
        .flat_map(|project| &project.panes)
        .find(|row| row.id == card)
        .expect("the pane keeps its row");
    assert_eq!(row.title, "Release review");
    assert!(
        sidebar_names(&app)
            .iter()
            .any(|name| name.starts_with("Open pane Release review in feature")),
        "{:?}",
        sidebar_names(&app)
    );
}

/// Folding In progress while one of its rows has keyboard focus hands
/// focus to the section's header, where the user can unfold it again;
/// folding it with focus elsewhere moves nothing.
#[test]
fn folding_in_progress_moves_focus_from_its_rows_to_its_header() {
    use cosmic::iced::advanced::widget::Tree;
    use cosmic::iced::advanced::{Layout, layout};
    use cosmic::iced::runtime::{Action, task};
    use cosmic::iced::{Size, advanced::widget::operation};

    /// Runs `tasks` in turn over one tree of the app's view, as the
    /// runtime runs them over the frame it built, and returns the
    /// messages they answer with.
    fn run(app: &Cagents, tasks: Vec<Task<Message>>) -> Vec<Message> {
        use cosmic::iced::futures::StreamExt;
        let renderer = headless_renderer();
        let mut element = cosmic::Application::view(app);
        let mut tree = Tree::new(element.as_widget_mut());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(1600.0, 1200.0)),
        );
        let executor = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("executor");
        let mut messages = Vec::new();
        for task in tasks {
            let Some(mut stream) = task::into_stream(task) else {
                continue;
            };
            while let Some(action) = executor.block_on(stream.next()) {
                match action {
                    Action::Widget(mut operation) => loop {
                        element.as_widget_mut().operate(
                            &mut tree,
                            Layout::new(&node),
                            &renderer,
                            &mut operation,
                        );
                        match operation.finish() {
                            operation::Outcome::Chain(next) => operation = next,
                            _ => break,
                        }
                    },
                    Action::Output(cosmic::Action::App(message)) => messages.push(message),
                    _ => {}
                }
            }
        }
        messages
    }

    let (mut app, card, channel) = attention_channel_test_app();
    app.pane_inspectors = pane_inspector::PaneInspectors::default();
    let card_row = sidebar::SelectionRow::Card(card);
    add_attention_worktree(&mut app, card, channel);
    app.observe_agent_activity_for_card(card, agent_activity(crate::agent::ActivityState::Working));
    app.refresh_sidebar_channels();
    drop(app.update(Message::Sidebar(SidebarAction::ToggleInProgress)));
    assert!(
        attention_lists(&app, card_row),
        "the working pane is in progress"
    );
    assert_eq!(
        app.sidebar_row_heading(card_row),
        Some(sidebar::in_progress_focus_id()),
        "Left goes to the section's heading, not to a project above it"
    );

    for (focus, refocus) in [(Some(card_row), true), (None, false)] {
        let mut tasks = Vec::new();
        if let Some(row) = focus {
            tasks.push(
                sidebar::focus_and_reveal(sidebar::selection_row_focus_id(row))
                    .map(cosmic::Action::App),
            );
        }
        tasks.push(app.update(Message::Sidebar(SidebarAction::ToggleInProgress)));
        assert!(
            !app.sidebar_state.in_progress_collapsed(),
            "the fold waits for the probe"
        );
        let answers = run(&app, tasks);
        let [Message::FoldInProgress { refocus: answer }] = answers.as_slice() else {
            panic!("one answer: {answers:?}")
        };
        assert_eq!(*answer, refocus);
        let task = app.update(Message::FoldInProgress { refocus: *answer });
        assert!(app.sidebar_state.in_progress_collapsed());
        assert!(!attention_lists(&app, card_row));
        assert_eq!(
            focused(&app, task),
            refocus.then(sidebar::in_progress_focus_id),
            "focus={focus:?}"
        );
        // Unfolding is immediate.
        drop(app.update(Message::Sidebar(SidebarAction::ToggleInProgress)));
        assert!(!app.sidebar_state.in_progress_collapsed());
    }

    // Two quick presses leave the section as it was, though the first
    // press's probe answers after the second press.
    let first = app.update(Message::Sidebar(SidebarAction::ToggleInProgress));
    let second = app.update(Message::Sidebar(SidebarAction::ToggleInProgress));
    let answers = run(&app, vec![first, second]);
    assert_eq!(answers.len(), 1, "only the fold waits on a probe");
    for answer in answers {
        drop(app.update(answer));
    }
    assert!(!app.sidebar_state.in_progress_collapsed());
    assert!(attention_lists(&app, card_row));
}

fn agent_activity(state: crate::agent::ActivityState) -> Option<crate::agent::Activity> {
    Some(crate::agent::Activity::new(
        crate::agent::Provider::Claude,
        state,
    ))
}

/// Dealing with a row in the Attention list, by reading it or by
/// answering its waiting agent, leaves the row where the pointer left it
/// until the user hides read rows or chooses another filter.
#[test]
fn attention_keeps_channels_the_user_dealt_with_until_hidden() {
    use crate::agent::ActivityState;
    use crate::sidebar::SidebarFilter;

    let (mut app, card, channel) = attention_channel_test_app();
    let hide = || Message::Sidebar(SidebarAction::HideReadAttention);
    app.observe_agent_update_for_card(card);
    end_without_outcome(&mut app, &[card]);
    app.refresh_sidebar_channels();
    assert!(attention_lists_channel(&app, channel));
    drop(app.update(Message::Sidebar(SidebarAction::MarkChannelRead(channel))));
    assert!(!app.sidebar_state.has_card_update(card));
    assert!(
        attention_lists_channel(&app, channel),
        "a channel read under Attention stays listed"
    );
    let task = app.update(hide());
    assert!(
        !attention_lists_channel(&app, channel),
        "hiding read rows drops it"
    );
    assert_eq!(app.sidebar_state.filter(), SidebarFilter::Attention);
    assert_eq!(
        focused(&app, task),
        Some(sidebar::attention_filter_focus_id()),
        "focus leaves the control hiding removed for the filter it served"
    );

    // A wait the user already read elsewhere lists the channel on its own.
    drop(app.update(Message::Sidebar(SidebarAction::SetFilter(
        SidebarFilter::All,
    ))));
    app.observe_agent_activity_for_card(card, agent_activity(ActivityState::Waiting));
    app.read_card_update(card);
    drop(app.update(Message::Sidebar(SidebarAction::SetFilter(
        SidebarFilter::Attention,
    ))));
    assert!(attention_lists_channel(&app, channel));
    app.observe_agent_activity_for_card(card, agent_activity(ActivityState::Working));
    app.refresh_sidebar_channels();
    assert!(
        attention_lists_channel(&app, channel),
        "answering a waiting agent keeps its channel"
    );
    drop(app.update(hide()));
    app.sidebar_state.unfold_in_progress();
    assert_eq!(
        sidebar::visible_selection_rows(&app.sidebar_model, &app.sidebar_state, false),
        vec![sidebar::SelectionRow::Channel(channel)],
        "hidden, the working channel is only in progress"
    );
}

/// A wait that changes what it waits for is still the one wait: it is not
/// news again once read. Answering a wait of any kind settles it as
/// answering an unnamed one does.
#[test]
fn a_wait_changing_its_kind_stays_one_wait_and_any_kind_is_answered() {
    use crate::agent::ActivityState;

    let (mut app, card, channel) = attention_channel_test_app();
    drop(app.update(Message::Sidebar(SidebarAction::SetFilter(
        sidebar::SidebarFilter::Attention,
    ))));
    app.observe_agent_activity_for_card(card, agent_activity(ActivityState::Approval));
    assert!(app.sidebar_state.has_card_update(card));
    app.read_card_update(card);
    app.observe_agent_activity_for_card(card, agent_activity(ActivityState::Question));
    assert!(
        !app.sidebar_state.has_card_update(card),
        "a question after a permission is the same wait"
    );
    app.refresh_sidebar_channels();
    assert!(attention_lists_channel(&app, channel));
    app.observe_agent_activity_for_card(card, agent_activity(ActivityState::Working));
    app.refresh_sidebar_channels();
    assert!(
        attention_lists_channel(&app, channel),
        "answering the question keeps its channel"
    );
}

/// A waiting agent that disconnects, or whose chat goes away, was not
/// answered: its row leaves the Attention list with the wait.
#[test]
fn attention_drops_a_waiting_chat_that_disconnects_or_closes() {
    use crate::agent::ActivityState;

    let (mut app, card, channel) = attention_channel_test_app();
    // The user is looking at the pane, so its wait is not also unread
    // news: only the wait lists the channel.
    app.refresh_ui.focused = true;
    let ends: [fn(&mut Cagents, CardId); 3] = [
        |app, card| app.shared_chat_detach(card),
        |app, card| app.chat_forget(card),
        |app, card| {
            app.sidebar_state.forget_card_attention(card);
            app.chat_forget(card);
        },
    ];
    for (index, end) in ends.into_iter().enumerate() {
        app.observe_agent_activity_for_card(card, agent_activity(ActivityState::Waiting));
        app.refresh_sidebar_channels();
        assert!(!app.sidebar_state.has_card_update(card), "path {index}");
        assert!(attention_lists_channel(&app, channel), "path {index}");
        end(&mut app, card);
        app.refresh_sidebar_channels();
        // A kept row would stay listed after its wait ended.
        assert!(
            !attention_lists_channel(&app, channel),
            "path {index} was not an answer"
        );
    }
}

#[test]
fn an_agent_finishing_its_turn_marks_its_project_for_a_read() {
    use crate::agent::{Activity, ActivityState, Provider};
    use crate::model::{ChannelId, ProjectChannel, WorktreeId};
    use crate::sidebar::{SidebarProject, SidebarWorktree};

    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let project = ProjectId::new();
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "project".into(),
        "/tmp".into(),
        vec![SidebarWorktree::from_durable(
            WorktreeId::new(),
            "/tmp".into(),
            Some("main".into()),
        )],
        Vec::new(),
    ));
    let activity = |state| Some(Activity::new(Provider::Claude, state));
    app.observe_agent_activity_for_card(card, activity(ActivityState::Working));
    app.observe_agent_activity_for_card(card, activity(ActivityState::Waiting));
    assert!(!app.refresh_ui.is_stale(project));
    app.observe_agent_activity_for_card(card, activity(ActivityState::Working));
    app.observe_agent_activity_for_card(card, activity(ActivityState::Idle));
    assert!(app.refresh_ui.is_stale(project));

    // A channel's agent works in its project without a worktree row.
    let channel_project = ProjectId::new();
    Arc::make_mut(&mut app.durable)
        .channels
        .push(ProjectChannel {
            title_source: Default::default(),
            id: ChannelId::new(),
            project_id: channel_project,
            title: "channel".into(),
            ordinal: 0,
            shared: false,
            cards: vec![card],
            focused: None,
            checkout: None,
        });
    app.observe_agent_activity_for_card(card, activity(ActivityState::Working));
    app.observe_agent_activity_for_card(card, activity(ActivityState::Idle));
    assert!(app.refresh_ui.is_stale(channel_project));
}

/// A refresh tick reads one project at a time, only while the window is
/// focused, and leaves a project whose checkout failed to its retry.
#[test]
fn explicit_picker_reads_prevent_focus_refresh_until_failure_or_cancellation() {
    for cancelled in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let checkout = directory.path().canonicalize().unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&checkout)
                .status()
                .unwrap()
                .success()
        );
        let repository = checkout.join(".git");
        let project = ProjectId::new();
        let mut app = context_inspector_test_app(false);
        app.sidebar_model
            .projects
            .push(restored_sidebar_project(project, "Existing", &repository));
        app.sidebar_state.apply(&SidebarAction::OpenRepository {
            project_id: project,
            repository: repository.clone(),
        });
        app.core.set_main_window_id(Some(window::Id::RESERVED));
        let picked = ProjectId::new();
        let picker = app.repository_load_task(checkout, Some(picked), true);
        drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
            window::Id::RESERVED,
            true,
        ))));
        assert!(
            !app.repository_load.generations.contains_key(&project),
            "focus must not outrank the unresolved picker"
        );
        drop(app.update(task_app_message(picker)));
        let generation = app.repository_load.generations[&picked];
        drop(app.update(Message::RefreshUi(refresh_ui::Action::Tick)));
        assert!(
            !app.repository_load.generations.contains_key(&project),
            "periodic polling must also defer during a slow picker read"
        );
        if cancelled {
            app.refresh_ui.projects[&picked].cancel();
        } else {
            drop(app.update(Message::RepositoryLoaded {
                open_cards: true,
                project_id: picked,
                generation,
                result: Err("picker failed".into()),
            }));
        }
        drop(app.update(Message::RefreshUi(refresh_ui::Action::Tick)));
        assert!(
            app.repository_load.generations.contains_key(&project),
            "normal refresh must resume after the open settles"
        );
        assert!(!app.refresh_ui.projects.contains_key(&picked));
    }
}

#[test]
fn refresh_ticks_read_one_reachable_project_at_a_time_while_focused() {
    use crate::model::WorktreeId;
    use crate::sidebar::{SidebarProject, SidebarWorktree};

    let mut app = context_inspector_test_app(false);
    let projects = [ProjectId::new(), ProjectId::new(), ProjectId::new()];
    for (index, &project) in projects.iter().enumerate() {
        let root = PathBuf::from(format!("/nonexistent/project-{index}"));
        let mut row = SidebarProject::new(
            project,
            RepositoryId::new(),
            format!("project {index}"),
            root.clone(),
            vec![SidebarWorktree::from_durable(
                WorktreeId::new(),
                root,
                Some("main".into()),
            )],
            Vec::new(),
        );
        if index == 0 {
            row.unreachable = Some("fixture".into());
        }
        app.sidebar_model.projects.push(row);
    }
    let tick = |app: &mut Cagents| drop(app.update(Message::RefreshUi(refresh_ui::Action::Tick)));
    tick(&mut app);
    assert!(
        app.refresh_ui.projects.is_empty(),
        "unfocused windows read nothing"
    );

    app.core.set_main_window_id(Some(window::Id::RESERVED));
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
        window::Id::RESERVED,
        true,
    ))));
    let reading = app.refresh_ui.projects.keys().copied().collect::<Vec<_>>();
    assert_eq!(reading.len(), 1);
    assert_ne!(reading[0], projects[0]);
    tick(&mut app);
    assert_eq!(
        app.refresh_ui.projects.keys().copied().collect::<Vec<_>>(),
        reading
    );
    // Once that read lands, the next tick moves on to the other one.
    app.refresh_ui.projects.clear();
    tick(&mut app);
    let next = app.refresh_ui.projects.keys().copied().collect::<Vec<_>>();
    assert_eq!(next.len(), 1);
    assert!(!next.contains(&reading[0]) && !next.contains(&projects[0]));
}

#[test]
fn restored_duplicate_projects_preserve_worktrees_and_writer_generations() {
    let directory = tempfile::tempdir().unwrap();
    let common = directory.path().join(".git");
    let alias = directory.path().join("alias");
    std::fs::create_dir(&common).unwrap();
    std::os::unix::fs::symlink(&common, &alias).unwrap();
    let original = ProjectState {
        kind: Default::default(),
        id: ProjectId::new(),
        generation: 7,
        name: "original".into(),
        repository: common.canonicalize().unwrap(),
        existence: Existence::Open,
    };
    let duplicate = ProjectState {
        kind: Default::default(),
        id: ProjectId::new(),
        generation: 3,
        repository: alias,
        ..original.clone()
    };
    let mut projects = vec![duplicate.clone(), original.clone()];
    let mut worktrees = [original.id, duplicate.id].map(|project_id| WorktreeState {
        id: crate::model::WorktreeId::new(),
        project_id,
        generation: 9,
        path: directory.path().join(project_id.to_string()),
        branch: Some("main".into()),
        existence: Existence::Open,
    });
    let expected = worktrees.clone().map(|mut worktree| {
        worktree.project_id = original.id;
        worktree
    });
    reconcile_restored_projects(&mut projects, &mut worktrees, &[original.id]);
    assert_eq!(projects, vec![original]);
    assert_eq!(worktrees, expected);
}

#[test]
fn folder_projects_participate_in_workspace_history_alongside_git_and_channels() {
    let mut app = context_inspector_test_app(false);
    let folder = ProjectId::new();
    let git = ProjectId::new();
    let worktree = crate::model::WorktreeId::new();
    let channel = crate::model::ChannelId::new();
    *app.sidebar_model.projects = vec![
        SidebarProject::new(
            folder,
            RepositoryId::new(),
            "Folder".into(),
            "/folder".into(),
            Vec::new(),
            Vec::new(),
        )
        .with_kind(ProjectKind::Folder),
        SidebarProject::new(
            git,
            RepositoryId::new(),
            "Git".into(),
            "/git/.git".into(),
            vec![SidebarWorktree::from_durable(
                worktree,
                "/git".into(),
                Some("main".into()),
            )],
            Vec::new(),
        ),
    ];
    app.sidebar_model.projects[0]
        .channels
        .push(sidebar::SidebarChannel::new(
            channel,
            "Channel".into(),
            false,
            None,
            false,
            1,
            true,
            1,
        ));
    let destinations = sidebar::workspace_cycle(&app.sidebar_model, &app.sidebar_state);
    let kinds: Vec<_> = destinations
        .iter()
        .filter_map(workspace_destination)
        .collect();
    assert_eq!(
        kinds,
        vec![
            WorkspaceDestination::Folder(folder),
            WorkspaceDestination::Channel(channel),
            WorkspaceDestination::Worktree(worktree)
        ]
    );
    app.workspace_history
        .observe(Some(WorkspaceDestination::Channel(channel)));
    app.workspace_history
        .observe(Some(WorkspaceDestination::Folder(folder)));
    app.workspace_history
        .observe(Some(WorkspaceDestination::Worktree(worktree)));
    app.active_workspace = Some("/git".into());
    let previous = app
        .next_workspace(crate::workspace::FocusDirection::Right)
        .unwrap();
    assert_eq!(
        workspace_destination(&previous),
        Some(WorkspaceDestination::Folder(folder))
    );
    app.active_workspace = Some("/folder".into());
    assert_eq!(
        app.active_workspace_destination(),
        Some(WorkspaceDestination::Folder(folder))
    );
    app.sidebar_model.projects.remove(0);
    assert!(
        app.next_workspace(crate::workspace::FocusDirection::Right)
            .is_some()
    );
}

/// A folder shows only its files, so a Files section saved closed before the
/// summary reads closed there even when the saved view is Git, and the first
/// press opens it.
#[test]
fn a_folder_s_section_saved_closed_opens_on_the_first_press() {
    use context_sections::{Action, Section, Sections, WorkspaceView};
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap().join("directory");
    std::fs::create_dir(&root).unwrap();
    let loaded = load_project(
        &root,
        None,
        CancellationToken::default(),
        true,
        None,
        |_| None,
    )
    .unwrap();
    let project = loaded.project.id;
    let mut app = context_inspector_test_app(false);
    app.repository_load.generations.insert(project, 1);
    drop(app.update(repository_load_result(project, Ok(loaded))));
    drop(app.select_worktree(root, false));
    assert_eq!(app.workspace_view(), WorkspaceView::Files);
    app.context_sections =
        serde_json::from_str::<Sections>(r#"{"workspace":false,"workspace_view":"SourceControl"}"#)
            .unwrap();
    let open = |app: &Cagents| app.context_sections.workspace_open_in(app.workspace_view());
    assert!(!open(&app), "the folder's tree stays closed");
    drop(app.update(Message::ContextSection(Action::Toggle(Section::Workspace))));
    assert!(open(&app), "the first press opens it");
}

#[test]
fn folder_projects_select_a_directory_scope_and_keep_their_mode_on_refresh() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap().join("directory");
    std::fs::create_dir(&root).unwrap();
    let loaded = load_project(
        &root,
        None,
        CancellationToken::default(),
        true,
        None,
        |_| None,
    )
    .unwrap();
    assert_eq!(loaded.project.kind, ProjectKind::Folder);
    assert!(loaded.repository.is_none());
    assert!(loaded.worktrees.is_empty());
    let project = loaded.project.id;
    let mut app = context_inspector_test_app(false);
    app.repository_load.generations.insert(project, 1);
    drop(app.update(repository_load_result(project, Ok(loaded))));
    drop(app.select_worktree(root.clone(), false));
    assert_eq!(app.active_workspace.as_ref(), Some(&root));
    assert!(app.active_folder_scope());
    assert_eq!(app.workspace_view(), context_sections::WorkspaceView::Files);
    let key = app.sidebar_model.worktree_at(&root).unwrap();
    assert!(app.sidebar_model.contains_worktree(&key));
    assert_eq!(key.project_id, project);
    let card = CardId::new();
    drop(app.attach_repository_pane(
        card,
        RepositoryView {
            selected_file: None,
            project,
            repository: root.clone(),
            worktree: root.clone(),
            reveal: None,
        },
    ));
    assert!(
        matches!(app.cards.get(&card), Some(CardRuntime::Repository(runtime))
        if runtime.is_directory_only())
    );
    drop(
        app.update(Message::ContextSection(context_sections::Action::Show(
            context_sections::WorkspaceView::SourceControl,
        ))),
    );
    assert_eq!(app.workspace_view(), context_sections::WorkspaceView::Files);

    std::fs::create_dir(root.join(".git")).unwrap();
    std::fs::write(root.join(".git/HEAD"), "invalid ref\n").unwrap();
    let alias = directory.path().join("alias");
    std::os::unix::fs::symlink(&root, &alias).unwrap();
    let refreshed = load_project(
        &alias,
        Some(project),
        CancellationToken::default(),
        true,
        None,
        |canonical| {
            assert_eq!(canonical, root);
            Some(ProjectKind::Folder)
        },
    )
    .unwrap();
    assert_eq!(refreshed.project.kind, ProjectKind::Folder);
    assert_eq!(refreshed.project.repository, root);
    assert!(
        load_project(
            &root,
            None,
            CancellationToken::default(),
            true,
            None,
            |_| None
        )
        .is_err()
    );
}

#[test]
fn repeated_repository_add_reconciles_aliases_and_concurrent_linked_loads() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("checkout");
    let linked = directory.path().join("linked");
    let alias = directory.path().join("alias");
    let git = |cwd: &Path, args: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(directory.path(), &["init", "-b", "main", "checkout"]);
    git(&root, &["commit", "--allow-empty", "-m", "initial"]);
    git(
        &root,
        &["worktree", "add", "-b", "linked", linked.to_str().unwrap()],
    );
    std::fs::create_dir(root.join("subdir")).unwrap();
    std::os::unix::fs::symlink(&root, &alias).unwrap();

    // These independent requests all finish before any result is accepted,
    // as when two picker loads race while another add is still in flight.
    let first = load_repository(&root, None, CancellationToken::default()).unwrap();
    let aliased =
        load_repository(&alias.join("subdir"), None, CancellationToken::default()).unwrap();
    let linked_load = load_repository(&linked, None, CancellationToken::default()).unwrap();
    assert_eq!(
        first.repository.as_ref().unwrap().id,
        aliased.repository.as_ref().unwrap().id
    );
    assert_eq!(
        first.repository.as_ref().unwrap().id,
        linked_load.repository.as_ref().unwrap().id
    );
    let canonical_root = root.canonicalize().unwrap();
    let canonical_linked = linked.canonicalize().unwrap();
    assert_eq!(
        aliased.repository.as_ref().unwrap().worktree_root.as_ref(),
        Some(&canonical_root)
    );
    assert_eq!(
        linked_load
            .repository
            .as_ref()
            .unwrap()
            .worktree_root
            .as_ref(),
        Some(&canonical_linked)
    );

    let mut app = context_inspector_test_app(false);
    let cards = [&canonical_root, &canonical_linked]
        .into_iter()
        .map(|path| {
            let mut card = terminal_card_state();
            if let CardKind::Terminal(session) = &mut card.kind {
                session.launch.working_directory = path.clone();
                session.continuity = TerminalContinuity::RelaunchAvailable {
                    recipe: session.launch.clone(),
                    last_exit: None,
                };
            }
            app.cards.insert(card.id, CardRuntime::Loading);
            card
        })
        .collect::<Vec<_>>();
    let card_ids = cards.iter().map(|card| card.id).collect::<Vec<_>>();
    Arc::make_mut(&mut app.durable).cards = cards.into();
    let first_id = first.project.id;
    for loaded in [&first, &aliased, &linked_load] {
        app.repository_load.generations.insert(loaded.project.id, 1);
    }
    let complete = |loaded: LoadedRepository, generation| Message::RepositoryLoaded {
        open_cards: true,
        project_id: loaded.project.id,
        generation,
        result: Ok(Box::new(loaded)),
    };
    drop(app.update(complete(first.clone(), 1)));
    app.sidebar_model.projects[0].github_status = "newer pending refresh".into();
    let expected_project = app.sidebar_model.projects[0].clone();
    for loaded in [aliased, linked_load] {
        drop(app.update(complete(loaded, 1)));
        assert_eq!(*app.sidebar_model.projects, vec![expected_project.clone()]);
        assert_eq!(
            app.durable
                .cards
                .iter()
                .map(|card| card.id)
                .collect::<Vec<_>>(),
            card_ids
        );
    }
    assert_eq!(app.active_workspace.as_ref(), Some(&canonical_linked));
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![card_ids[1]]);

    // Re-adding is selection, not refresh; neither it nor a stale explicit
    // refresh may clear newer project data or change its generation fence.
    app.repository_load.generations.insert(first_id, 2);
    drop(app.update(Message::RepositorySelected(Ok(Some(root)))));
    assert_eq!(app.repository_load.generations[&first_id], 2);
    drop(app.update(complete(first, 1)));
    assert_eq!(*app.sidebar_model.projects, vec![expected_project]);
    assert_eq!(app.active_workspace.as_ref(), Some(&canonical_linked));
}

#[test]
fn a_later_launch_can_request_focus_without_a_mapped_window() {
    let mut app = context_inspector_test_app(false);
    let _ = app.update(Message::ActivateUi { token: None });
    let _ = app.update(Message::ActivateUi {
        token: Some("wayland-token".into()),
    });
}

#[test]
fn restored_terminal_retains_its_fraction_when_a_second_pane_opens() {
    let mut card = terminal_card_state();
    card.width_fraction = 0.125;
    let card_id = card.id;
    let durable = WorkspaceState {
        cards: vec![card].into(),
        focused: Some(card_id),
        ..WorkspaceState::default()
    };

    let mut workspace = Cagents::rebuild_workspace(&durable);
    workspace.resize_viewport(3_840.0);

    assert_eq!(
        workspace.card(card_id).unwrap().width,
        CardWidth::Fraction(0.125)
    );
    assert_eq!(workspace.geometry().card(card_id).unwrap().width(), 3_840.0);
    workspace.resize_viewport(800.0);
    assert_eq!(workspace.geometry().card(card_id).unwrap().width(), 800.0);
    workspace.resize_viewport(3_840.0);
    assert_eq!(workspace.geometry().card(card_id).unwrap().width(), 3_840.0);
    workspace
        .add_card(
            WorkspaceCard::new(CardId::new(), "Second", CardWidth::Fraction(0.5)).unwrap(),
            1,
            false,
        )
        .unwrap();
    assert_eq!(workspace.geometry().card(card_id).unwrap().width(), 768.0);
    assert_eq!(
        workspace.card(card_id).unwrap().width,
        CardWidth::Fraction(0.125)
    );
}
#[test]

fn terminal_resize_updates_rendered_and_durable_width_within_bounds() {
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    app.workspace.resize_viewport(1_000.0);
    app.workspace
        .add_card(
            WorkspaceCard::new(CardId::new(), "Second", CardWidth::Fraction(0.5)).unwrap(),
            1,
            false,
        )
        .unwrap();
    let limits = app.workspace.fractional_width_limits();

    let _ = app.update(Message::ResizeCard { card, width: 640.0 });
    assert_eq!(app.workspace.geometry().card(card).unwrap().width(), 640.0);
    assert_eq!(app.card_state(card).unwrap().width_fraction, 0.64);

    let _ = app.update(Message::ResizeCard { card, width: 10.0 });
    assert_eq!(
        app.workspace.geometry().card(card).unwrap().width(),
        limits.minimum
    );
    // Beside the other pane's 500, the strip widens both to fill it, so the
    // preference stored for the minimum is narrower than the minimum.
    let preferred = limits.minimum * 500.0 / (1_000.0 - limits.minimum) / 1_000.0;
    assert!((app.card_state(card).unwrap().width_fraction - preferred).abs() < 0.000_001);

    let _ = app.update(Message::ResizeCard {
        card,
        width: 5_000.0,
    });
    assert_eq!(
        app.workspace.geometry().card(card).unwrap().width(),
        limits.maximum
    );
    assert_eq!(
        app.card_state(card).unwrap().width_fraction,
        limits.maximum / 1_000.0
    );
}

#[test]
fn a_shared_resize_finishes_once_when_the_workspace_is_writable() {
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    app.shared_views.attached.insert(card);
    app.workspace.resize_viewport(1_000.0);
    app.workspace
        .add_card(
            WorkspaceCard::new(CardId::new(), "Second", CardWidth::Fraction(0.5)).unwrap(),
            1,
            false,
        )
        .unwrap();
    let old = app.card_state(card).unwrap().width_fraction;
    drop(app.update(Message::ResizeCard { card, width: 640.0 }));
    let pending = app.card_state(card).unwrap().width_fraction;
    assert_ne!(old, pending);
    app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));
    drop(app.update(Message::ResizeCard { card, width: 530.0 }));
    assert_eq!(app.card_state(card).unwrap().width_fraction, pending);
    drop(app.update(Message::ResizeCardFinished(card)));
    assert!(app.held_workspace_resizes.contains_key(&card));

    app.card_state_mut(card).unwrap().width_fraction = old;
    app.set_workspace_reopening(None);
    drop(app.resume_workspace_pane_layouts());
    assert_eq!(app.card_state(card).unwrap().width_fraction, pending);
    assert!(app.held_workspace_resizes.is_empty());
    assert_eq!(app.resume_workspace_pane_layouts().units(), 0);
}

#[test]
fn a_terminal_id_refill_waits_for_the_writable_workspace() {
    let mut app = context_inspector_test_app(true);
    app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));
    assert_eq!(
        app.refill_terminal_ids(crate::device::DeviceKey::Primary)
            .units(),
        0
    );
    assert!(
        app.terminal_ids
            .is_waiting(crate::device::DeviceKey::Primary)
    );
    assert!(
        !app.terminal_ids
            .is_inflight(crate::device::DeviceKey::Primary)
    );

    app.set_workspace_reopening(None);
    assert!(app.resume_workspace_chat_transitions().units() > 0);
    assert!(
        !app.terminal_ids
            .is_waiting(crate::device::DeviceKey::Primary)
    );
    assert!(
        app.terminal_ids
            .is_inflight(crate::device::DeviceKey::Primary)
    );
    assert_eq!(app.resume_workspace_chat_transitions().units(), 0);
}

/// Fitting resizes every pane, saves the widths as a manual resize does and
/// keeps the focused pane in view; while the workspace cannot take a shared
/// pane's layout it changes nothing and says why.
#[test]
fn fitting_panes_saves_every_width_and_waits_for_a_writable_workspace() {
    let mut app = context_inspector_test_app(false);
    let panes = (0..6).map(|_| terminal_card_state()).collect::<Vec<_>>();
    let ids = panes.iter().map(|pane| pane.id).collect::<Vec<_>>();
    install_workspace(&mut app, panes, Some(ids[5]));
    app.workspace.resize_viewport(2_280.0);
    app.shared_views.attached.insert(ids[0]);

    app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));
    drop(app.update(Message::FitPanes));
    for id in &ids {
        assert_eq!(app.card_state(*id).unwrap().width_fraction, 0.7);
        assert_eq!(
            app.workspace.card(*id).unwrap().width,
            CardWidth::Fraction(0.7)
        );
    }
    assert_eq!(
        app.notices.recent().next().unwrap().notice.message,
        chat_ui::WAITING_FOR_WORKSPACE
    );

    app.set_workspace_reopening(None);
    // Five readable panes fit 2280 px; the person allows four.
    app.settings.panes_side_by_side = 4;
    drop(app.update(Message::FitPanes));
    let saved: WorkspaceState =
        serde_json::from_slice(&serde_json::to_vec(app.durable.as_ref()).unwrap()).unwrap();
    for id in &ids {
        assert_eq!(
            app.workspace.card(*id).unwrap().width,
            CardWidth::Fraction(0.25)
        );
        let card = saved.cards.iter().find(|card| card.id == *id).unwrap();
        assert_eq!(card.width_fraction, 0.25);
    }
    // Four share the view; the focused last pane ends it.
    assert_eq!(app.workspace.camera().target(), 2.0 * 570.0);
    let last = app.workspace.geometry().card(ids[5]).unwrap();
    assert!((last.end - (2.0 * 570.0 + 2_280.0)).abs() < 0.01);
}

#[test]
fn pane_width_cycle_survives_serialization_and_scope_rebuilds_for_every_kind() {
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let mut terminal = app.card_state(card).unwrap().kind.clone();
    if let CardKind::Terminal(session) = &mut terminal {
        session.launch.working_directory = PathBuf::from("/repo");
        session.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: session.launch.clone(),
            last_exit: None,
        };
    }
    let url = Url::parse("about:blank").unwrap();
    let kinds = [
        terminal,
        CardKind::Repository(RepositoryView {
            selected_file: None,
            project: ProjectId::new(),
            repository: PathBuf::from("/repo"),
            worktree: PathBuf::from("/repo"),
            reveal: None,
        }),
        CardKind::Browser(crate::model::BrowserSession {
            id: crate::model::BrowserId::new(),
            current_url: url.clone(),
            history: vec![url],
            history_index: 0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            fidelity: crate::model::BrowserRestoreFidelity::ExactLive,
        }),
        CardKind::PullRequests(crate::model::PullRequestView {
            repository: PathBuf::from("/repo"),
            selected_number: None,
            file_panel_width: None,
            file_panel_collapsed: None,
        }),
    ];
    for kind in kinds {
        app.card_state_mut(card).unwrap().kind = kind;
        app.card_state_mut(card).unwrap().width_fraction = 0.61;
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        // Wide enough that every preset resolves to a readable width, so
        // the cycle visits all of them rather than skipping the narrow
        // ones a smaller strip could not show.
        app.workspace.resize_viewport(1500.0);
        for fraction in [2.0 / 3.0, 1.0, 1.0 / 3.0, 0.5, 2.0 / 3.0] {
            let _ = app.update(Message::CyclePaneWidth);
            let saved = serde_json::to_vec(app.durable.as_ref()).unwrap();
            app.durable = Arc::new(serde_json::from_slice(&saved).unwrap());
            let _ = app.select_worktree(PathBuf::from("/other"), false);
            let _ = app.select_worktree(PathBuf::from("/repo"), false);
            assert_eq!(app.workspace.focused(), Some(card));
            assert_eq!(app.card_state(card).unwrap().width_fraction, fraction);
            assert_eq!(
                app.workspace.card(card).unwrap().width,
                CardWidth::Fraction(fraction)
            );
            assert_eq!(app.workspace.geometry().card(card).unwrap().width(), 1500.0);
        }
    }
}

#[test]
fn pointer_activation_keeps_the_clicked_child_keyboard_focus() {
    let mut app = context_inspector_test_app(true);
    let first = app.workspace.focused().unwrap();
    let second = WorkspaceCard::new(CardId::new(), "Editor", CardWidth::Fraction(0.5)).unwrap();
    let id = second.id;
    app.workspace.add_card(second, 1, false).unwrap();
    app.workspace.take_widget_focus_request();
    let (update, _) = update_workspace_viewport(
        &mut app.workspace,
        WorkspaceViewportEvent::PointerFocused {
            card: id,
            primary: true,
        },
    );
    assert_eq!(app.workspace.focused(), Some(id));
    assert_eq!(app.workspace.take_widget_focus_request(), None);
    let _ = app.apply_viewport(update, true, DurableChange::None);
    assert_ne!(app.workspace.focused(), Some(first));
}

#[test]
fn notification_activation_unminimizes_and_focuses_actual_x11_window() {
    use cosmic::app::cosmic::WindowingSystem;
    use iced::runtime::{Action, window::Action as WindowAction};
    let mut app = context_inspector_test_app(true);
    let window = window::Id::RESERVED;
    app.core.set_main_window_id(Some(window));
    for backend in [
        Some(WindowingSystem::Xlib),
        Some(WindowingSystem::Xcb),
        None,
    ] {
        let task = app.activate_main_window_on_backend(backend, Some("portal-token".into()));
        let stream = iced::runtime::task::into_stream(task).unwrap();
        let effects = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(stream.collect::<Vec<_>>());
        assert_eq!(effects.len(), 2);
        assert!(
            matches!(effects[0], Action::Window(WindowAction::Minimize(id, false)) if id == window)
        );
        assert!(matches!(effects[1], Action::Window(WindowAction::GainFocus(id)) if id == window));
    }
}

#[test]
fn notification_activation_keeps_actual_wayland_token_and_refusal_semantics() {
    use cosmic::app::cosmic::WindowingSystem;
    let mut app = context_inspector_test_app(true);
    app.core.set_main_window_id(Some(window::Id::RESERVED));
    for token in [Some("portal-token".to_owned()), None] {
        let expected = token.clone().unwrap_or_default();
        let task = app.activate_main_window_on_backend(Some(WindowingSystem::Wayland), token);
        let stream = iced::runtime::task::into_stream(task).unwrap();
        let effects = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(stream.collect::<Vec<_>>());
        assert_eq!(effects.len(), 1);
        assert!(
            matches!(&effects[0], iced::runtime::Action::Output(cosmic::Action::Cosmic(cosmic::app::Action::Activate(actual))) if actual == &expected)
        );
    }
    app.core.set_main_window_id(None);
    assert!(
        iced::runtime::task::into_stream(app.activate_main_window_on_backend(
            Some(WindowingSystem::Wayland),
            Some("portal-token".into())
        ))
        .is_none()
    );
}

#[test]
fn save_and_close_prepares_original_read_custody_without_prior_save() {
    if crate::repository_widget::test_support::isolated_test(
        "app::tests::save_and_close_prepares_original_read_custody_without_prior_save",
    ) {
        return;
    }
    for overwrite in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let checkout = directory.path().join("checkout");
        std::fs::create_dir(&checkout).unwrap();
        let path = checkout.join("file.txt");
        std::fs::write(&path, "baseline").unwrap();
        let card = CardId::new();
        let mut runtime = RepositoryRuntime::new_directory(RepositoryView {
            project: ProjectId::new(),
            repository: checkout.clone(),
            worktree: checkout.clone(),
            selected_file: None,
            reveal: None,
        });
        runtime.set_auto_save(false);
        let open = runtime.update(RepositoryAction::OpenFile {
            card,
            path: "file.txt".into(),
        });
        assert!(
            current_thread_runtime().block_on(runtime.settle_document_read(open)),
            "actual file read callback"
        );
        drop(runtime.update(RepositoryAction::EditorAction {
            card,
            action: repository_widget::EditorAction::Edit(repository_widget::EditorEdit::Insert(
                '!',
            )),
        }));
        let expected = runtime.editor_text().unwrap();
        assert!(runtime.is_dirty());
        let mut app = context_inspector_test_app(false);
        app.cards
            .insert(card, CardRuntime::Repository(Box::new(runtime)));
        app.dialogs.dirty_repository_close = Some(DirtyRepositoryClose {
            card,
            remaining: VecDeque::new(),
            intent: DirtyCloseIntent::Card(card),
        });
        let task = app.update(if overwrite {
            Message::OverwriteAndCloseRepository(card)
        } else {
            Message::SaveAndCloseRepository(card)
        });
        assert!(
            matches!(app.cards.get(&card), Some(CardRuntime::Repository(runtime)) if runtime.is_saving())
        );
        assert!(app.operation_recovery_pending());
        let completed = task_app_message(task);
        assert!(matches!(
            &completed,
            Message::Repository(RepositoryAction::RetainedSaveFinished { result: Ok(_), .. })
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        assert!(!app.operation_recovery_pending());
        // Completion is intentionally not routed into card-close effects;
        // this regression owns Save admission/publication from the close dialog.
    }
}

/// Drives a repository load through the app as the shell would. A read
/// the runtime discards because its watch saw an event, including one
/// from before the read was armed, is followed by the re-read it starts.
/// Returns whether the real file worker answered, and the remaining
/// follow-up tasks for the test to run or drop.
fn settle_repository_read(
    app: &mut Cagents,
    card: CardId,
    load: iced::Task<RepositoryAction>,
) -> (bool, Vec<Task<Message>>) {
    // A fixture whose file keeps changing fails instead of hanging.
    const REREAD_LIMIT: usize = 16;
    let executor = current_thread_runtime();
    let mut answered = false;
    let mut rereads = 0;
    let mut remaining = Vec::new();
    let mut pending = vec![repository_task(load)];
    while let Some(task) = pending.pop() {
        let Some(mut stream) = iced::runtime::task::into_stream(task) else {
            continue;
        };
        while let Some(action) = executor.block_on(stream.next()) {
            let iced::runtime::Action::Output(cosmic::Action::App(Message::Repository(action))) =
                action
            else {
                continue;
            };
            let read = repository_runtime(app, card).accepts_document_read(&action);
            answered |= read;
            let follow_up = app.update(Message::Repository(action));
            if read && repository_runtime(app, card).rereading_document() {
                rereads += 1;
                assert!(
                    rereads <= REREAD_LIMIT,
                    "the document kept changing while it was read"
                );
                pending.push(follow_up);
            } else {
                remaining.push(follow_up);
            }
        }
    }
    (answered, remaining)
}

/// The first message `task` gives the application. The start page follows
/// every update with messages of its own, which are not the answer to one.
pub(super) fn task_app_message(task: Task<Message>) -> Message {
    let mut stream = iced::runtime::task::into_stream(task).expect("task has an output");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    loop {
        match runtime.block_on(stream.next()) {
            Some(iced::runtime::Action::Output(cosmic::Action::App(Message::Start(_)))) => {}
            Some(iced::runtime::Action::Output(cosmic::Action::App(message))) => return message,
            Some(_) => panic!("task did not produce an application message"),
            None => panic!("task produced no message but the start page's"),
        }
    }
}

#[test]
fn moving_the_camera_and_exposing_panes_leave_the_workspace_uncopied() {
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    app.set_exposure(card, Exposure::Visible);
    // The writer holds the last snapshot, as it does between saves.
    let held = Arc::clone(&app.durable);
    drop(app.apply_viewport(
        ViewportUpdate {
            offset_changed: true,
            transitions: vec![VisibilityTransition {
                id: card,
                from: VisibilityClass::Visible,
                to: VisibilityClass::Offscreen,
            }],
        },
        false,
        DurableChange::None,
    ));
    assert_eq!(app.exposure(card), Exposure::Offscreen);
    assert!(Arc::ptr_eq(&held, &app.durable));
}

#[test]
fn a_change_of_focus_is_kept_in_the_workspace() {
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    Arc::make_mut(&mut app.durable).focused = None;
    let held = Arc::clone(&app.durable);
    drop(app.apply_viewport(ViewportUpdate::unchanged(), false, DurableChange::None));
    assert_eq!(app.durable.focused, Some(card));
    assert_eq!(held.focused, None);
}

#[test]
fn restored_offscreen_terminal_waits_for_lifecycle_hydration() {
    let state = terminal_card_state();
    let card = state.id;
    let expected_session = match &state.kind {
        CardKind::Terminal(session) => session.clone(),
        _ => unreachable!(),
    };

    let restored = restored_runtime_residency(&state.kind, Exposure::Offscreen, &Residency::Cold);
    assert_eq!(restored, Residency::Hibernated);

    let now = Instant::now();
    let mut lifecycle = LifecycleManager::new(LifecycleBudget::default());
    lifecycle.register(card, Exposure::Offscreen, restored, now);
    assert!(
        lifecycle
            .reconcile(&HashSet::new(), &HashSet::new(), now)
            .iter()
            .all(|action| !matches!(action, LifecycleAction::Hydrate { .. }))
    );

    let actions = lifecycle.reconcile(&HashSet::from([card]), &HashSet::new(), now);
    assert!(
        actions.iter().any(
            |action| matches!(action, LifecycleAction::Hydrate { card: id, .. } if *id == card)
        )
    );
    assert_eq!(
        deferred_terminal_session(Some(&state), true),
        Some(expected_session)
    );
    assert!(deferred_terminal_session(Some(&state), false).is_none());
}

/// A lifecycle that keeps one pane hot, with zero offscreen grace.
fn one_hot_lifecycle() -> LifecycleManager {
    LifecycleManager::new(LifecycleBudget {
        max_hot_cards: 1,
        offscreen_grace: Duration::ZERO,
    })
}

#[test]
fn initial_terminal_hydration_prioritizes_visible_cards_within_budget() {
    let visible = CardId::new();
    let prefetch = CardId::new();
    let now = Instant::now();
    let mut lifecycle = one_hot_lifecycle();
    lifecycle.register(visible, Exposure::Visible, Residency::Hibernated, now);
    lifecycle.register(prefetch, Exposure::Prefetch, Residency::Hibernated, now);

    let actions = lifecycle.reconcile(&HashSet::from([visible]), &HashSet::from([prefetch]), now);
    assert!(
        actions.iter().any(
            |action| matches!(action, LifecycleAction::Hydrate { card, .. } if *card == visible)
        )
    );
    assert!(actions.iter().all(
        |action| !matches!(action, LifecycleAction::Hydrate { card, .. } if *card == prefetch)
    ));
}

#[test]
fn restored_static_cards_do_not_block_visible_terminal_admission() {
    let static_kind = CardKind::Repository(RepositoryView {
        selected_file: None,
        project: ProjectId::new(),
        repository: PathBuf::from("/repository"),
        worktree: PathBuf::from("/repository/worktree"),
        reveal: None,
    });
    let now = Instant::now();
    let mut lifecycle = one_hot_lifecycle();
    for static_card in (0..8).map(|_| CardId::new()) {
        if let Some(residency) =
            restored_terminal_residency(&static_kind, Exposure::Visible, &Residency::Hot)
        {
            lifecycle.register(static_card, Exposure::Visible, residency, now);
        }
    }

    let terminal = terminal_card_state();
    let residency = restored_terminal_residency(
        &terminal.kind,
        Exposure::Visible,
        &Residency::Hydrating { epoch: 1 },
    )
    .unwrap();
    lifecycle.register(terminal.id, Exposure::Visible, residency, now);
    let actions = lifecycle.reconcile(&HashSet::from([terminal.id]), &HashSet::new(), now);

    assert!(actions.iter().any(
        |action| matches!(action, LifecycleAction::Hydrate { card, .. } if *card == terminal.id)
    ));
}

#[test]
fn late_terminal_start_is_rejected_after_card_close() {
    let mut state = terminal_card_state();
    assert!(can_accept_terminal_start(Some(&state), true, true));

    state.existence = Existence::Closed {
        tombstone: crate::model::Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: Some("test close".into()),
        },
    };
    assert!(!can_accept_terminal_start(Some(&state), true, true));
    assert!(!can_accept_terminal_start(Some(&state), false, true));
}

#[test]
fn completed_terminal_start_uses_current_exposure_for_visibility() {
    let mut app = context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    app.set_exposure(card, Exposure::Visible);
    assert_eq!(app.terminal_start_visibility(card), Some(true));

    app.set_exposure(card, Exposure::Prefetch);
    assert_eq!(app.terminal_start_visibility(card), Some(false));
    app.set_exposure(card, Exposure::Offscreen);
    assert_eq!(app.terminal_start_visibility(card), Some(false));
    assert_eq!(app.terminal_start_visibility(CardId::new()), None);
}

#[test]
fn failed_terminal_hydration_frees_budget_for_an_immediate_sweep() {
    let failed = CardId::new();
    let waiting = CardId::new();
    let now = Instant::now();
    let mut lifecycle = one_hot_lifecycle();
    lifecycle.register(
        failed,
        Exposure::Visible,
        Residency::Hydrating { epoch: 7 },
        now,
    );
    lifecycle.register(waiting, Exposure::Visible, Residency::Hibernated, now);
    assert!(lifecycle.hydration_finished(
        failed,
        7,
        Err(RuntimeError {
            code: "start_failed".into(),
            message: "could not start".into(),
        }),
    ));

    let actions = lifecycle.reconcile(&HashSet::from([failed, waiting]), &HashSet::new(), now);
    assert!(
        actions.iter().any(
            |action| matches!(action, LifecycleAction::Hydrate { card, .. } if *card == waiting)
        )
    );
}

/// Four terminal panes with the first focused, as the window restores them.
pub(super) fn four_terminals() -> (Cagents, Vec<CardId>) {
    let mut app = context_inspector_test_app(false);
    let cards: Vec<CardState> = (0..4).map(|_| terminal_card_state()).collect();
    let ids: Vec<CardId> = cards.iter().map(|card| card.id).collect();
    install_workspace(&mut app, cards, Some(ids[0]));
    app.workspace.resize_viewport(1_000.0);
    for id in &ids {
        app.cards.insert(*id, CardRuntime::Loading);
    }
    assert_eq!(app.workspace.focused(), Some(ids[0]));
    (app, ids)
}

/// Settings, Accounts and the other application pages close as any pane
/// does, by the close shortcut, the tab's Close or the tab menu's Close
/// pane, and the keyboard goes back to the pane they were opened from rather
/// than to whatever pane follows them in the strip (#5551).
#[test]
fn an_application_page_closes_back_to_the_pane_it_was_opened_from() {
    let pages = [
        CardKind::Settings,
        CardKind::Accounts,
        CardKind::Automations,
        CardKind::Work,
    ];
    for kind in pages {
        for by_keyboard in [true, false] {
            let (mut app, ids) = four_terminals();
            drop(app.update(Message::FocusCard(ids[1])));
            drop(app.open_utility_card(kind.clone()));
            let page = app.utility_card(&kind).unwrap();
            assert_eq!(app.workspace.focused(), Some(page));
            assert_eq!(
                app.workspace.order().collect::<Vec<_>>(),
                [ids[0], ids[1], page, ids[2], ids[3]],
                "{kind:?} opens beside the pane it was opened from"
            );
            drop(app.update(if by_keyboard {
                Message::RunCommand(workspace_widget::GlobalShortcut::CloseFocusedCard)
            } else {
                Message::CloseCard(page)
            }));
            assert_eq!(
                app.workspace
                    .pending_close()
                    .map(|pending| pending.unmounting),
                Some(page),
                "{kind:?} starts closing"
            );
            drop(app.update(Message::CommitClose(page)));
            assert!(!app.card_state(page).unwrap().existence.is_open());
            assert_eq!(app.workspace.order().collect::<Vec<_>>(), ids);
            assert_eq!(
                app.workspace.focused(),
                Some(ids[1]),
                "closing {kind:?} returns to where it was opened"
            );
        }
    }
}

/// A page the user left and came back to from another pane closes back to
/// that pane, the one they were on before they came to it, even when it is
/// along the strip out of view. Once that pane is gone the page steps further
/// back, to the pane they were on before that one; with no such pane left it
/// closes to its neighbour as any pane does.
#[test]
fn an_application_page_closes_back_to_where_the_user_last_came_from() {
    let (mut app, ids) = four_terminals();
    drop(app.update(Message::FocusCard(ids[0])));
    drop(app.open_utility_card(CardKind::Settings));
    let page = app.utility_card(&CardKind::Settings).unwrap();
    drop(app.update(Message::FocusCard(ids[3])));
    drop(app.open_utility_card(CardKind::Settings));
    assert_eq!(app.utility_card(&CardKind::Settings), Some(page));
    // Asked for again while it has the keyboard, it keeps where it came from.
    drop(app.open_utility_card(CardKind::Settings));
    drop(app.update(Message::RunCommand(
        workspace_widget::GlobalShortcut::CloseFocusedCard,
    )));
    drop(app.update(Message::CommitClose(page)));
    assert!(!app.card_state(page).unwrap().existence.is_open());
    assert_eq!(app.workspace.focused(), Some(ids[3]));

    // From a pane that has since closed.
    drop(app.update(Message::FocusCard(ids[0])));
    drop(app.open_utility_card(CardKind::Accounts));
    let page = app.utility_card(&CardKind::Accounts).unwrap();
    drop(app.update(Message::CloseCard(ids[0])));
    drop(app.update(Message::CommitClose(ids[0])));
    drop(app.update(Message::FocusCard(page)));
    drop(app.update(Message::CloseCard(page)));
    drop(app.update(Message::CommitClose(page)));
    assert_eq!(app.workspace.focused(), Some(ids[3]));

    // From panes that have all since closed.
    drop(app.update(Message::FocusCard(ids[1])));
    drop(app.open_utility_card(CardKind::Accounts));
    let page = app.utility_card(&CardKind::Accounts).unwrap();
    for closed in [ids[1], ids[3]] {
        drop(app.update(Message::CloseCard(closed)));
        drop(app.update(Message::CommitClose(closed)));
    }
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), [page, ids[2]]);
    drop(app.update(Message::RunCommand(
        workspace_widget::GlobalShortcut::CloseFocusedCard,
    )));
    drop(app.update(Message::CommitClose(page)));
    assert_eq!(app.workspace.focused(), Some(ids[2]));
}

/// A pull request or a file closes back to the pane the user last came to it
/// from, as a page does, whichever pane it was first opened from. A strip built
/// again on it, as after a restart, has no such pane, so it closes to its
/// neighbour.
#[test]
fn a_pane_to_read_in_closes_back_to_where_the_user_last_came_from() {
    let close = |app: &mut Cagents, card| {
        drop(app.update(Message::CloseCard(card)));
        drop(app.update(Message::CommitClose(card)));
        assert!(!app.card_state(card).unwrap().existence.is_open());
    };
    let (mut app, ids) = four_terminals();
    drop(app.update(Message::FocusCard(ids[1])));
    drop(app.add_pull_requests_card("/repo".into()));
    let review = app.workspace.focused().unwrap();
    assert_eq!(
        app.workspace.order().collect::<Vec<_>>(),
        [ids[0], ids[1], review, ids[2], ids[3]]
    );
    drop(app.update(Message::FocusCard(ids[3])));
    drop(app.update(Message::FocusCard(review)));
    close(&mut app, review);
    assert_eq!(app.workspace.focused(), Some(ids[3]));

    let folder = PathBuf::from("/repo");
    let open = |app: &mut Cagents, opener| {
        drop(app.add_repository_card(
            ProjectId::new(),
            folder.clone(),
            folder.clone(),
            Some(opener),
        ));
        app.workspace.focused().unwrap()
    };
    let file = open(&mut app, ids[0]);
    close(&mut app, file);
    assert_eq!(app.workspace.focused(), Some(ids[3]));

    let file = open(&mut app, ids[1]);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.workspace.resize_viewport(1_000.0);
    assert_eq!(app.workspace.focused(), Some(file));
    close(&mut app, file);
    assert_eq!(app.workspace.focused(), Some(ids[2]));
}

/// With focus following the mouse, the pointer crosses other panes on its
/// way to open a page. Closing the page goes back to the pane the user was
/// working in, not one the pointer passed over.
#[test]
fn an_application_page_closes_back_past_panes_the_pointer_crossed() {
    let (mut app, ids) = four_terminals();
    app.settings.focus_follows_mouse = true;
    drop(app.update(Message::FocusCard(ids[1])));
    viewport(&mut app, WorkspaceViewportEvent::PointerEntered(ids[0]));
    assert_eq!(app.workspace.focused(), Some(ids[0]));
    drop(app.open_utility_card(CardKind::Accounts));
    let page = app.utility_card(&CardKind::Accounts).unwrap();
    assert_eq!(app.workspace.focused(), Some(page));
    drop(app.update(Message::RunCommand(
        workspace_widget::GlobalShortcut::CloseFocusedCard,
    )));
    drop(app.update(Message::CommitClose(page)));
    assert_eq!(app.workspace.focused(), Some(ids[1]));
}

/// Settings opened from the sidebar, then Accounts opened from Settings:
/// closing each in turn steps back through them to the pane where it began.
/// The palette's Settings command opens it the same way.
#[test]
fn closing_a_chain_of_pages_steps_back_to_where_it_began() {
    for open_settings in [
        Message::Sidebar(SidebarAction::OpenSettings),
        Message::RunCommand(workspace_widget::GlobalShortcut::OpenSettings),
    ] {
        let (mut app, ids) = four_terminals();
        drop(app.update(Message::FocusCard(ids[1])));
        drop(app.update(open_settings));
        let settings = app.utility_card(&CardKind::Settings).unwrap();
        assert_eq!(app.workspace.focused(), Some(settings));
        drop(app.update(Message::AccountUi(account_ui::Action::OpenPane)));
        let accounts = app.utility_card(&CardKind::Accounts).unwrap();
        assert_eq!(app.workspace.focused(), Some(accounts));
        for (page, back) in [(accounts, settings), (settings, ids[1])] {
            drop(app.update(Message::RunCommand(
                workspace_widget::GlobalShortcut::CloseFocusedCard,
            )));
            drop(app.update(Message::CommitClose(page)));
            assert!(!app.card_state(page).unwrap().existence.is_open());
            assert_eq!(app.workspace.focused(), Some(back));
            assert!(!app.has_landing(), "the next chord closes the next one");
        }
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), ids);
    }
}

fn viewport(app: &mut Cagents, event: WorkspaceViewportEvent) {
    drop(app.update(Message::Viewport {
        generation: app.workspace_view_generation,
        event,
    }));
}

fn type_key(app: &mut Cagents, key: keyboard::Key, modifiers: keyboard::Modifiers) {
    drop(app.update(KeyPress::new(key).modifiers(modifiers).message(true)));
}

/// A pane opened from the sidebar or a menu opens after the pane last
/// clicked or typed in, never after one the pointer crossed on its way to
/// the sidebar, however many it crossed.
#[test]
fn a_pane_opened_without_an_opener_follows_the_chosen_pane_not_the_hovered_one() {
    let (mut app, ids) = four_terminals();
    app.settings.focus_follows_mouse = true;
    viewport(&mut app, WorkspaceViewportEvent::PointerEntered(ids[2]));
    viewport(&mut app, WorkspaceViewportEvent::PointerEntered(ids[3]));
    assert_eq!(app.workspace.focused(), Some(ids[3]), "hover focuses");

    let (review, _) = app.add_pull_requests_card("/repo".into());
    assert_eq!(
        app.workspace.order().collect::<Vec<_>>(),
        [ids[0], review, ids[1], ids[2], ids[3]]
    );
    assert_eq!(app.durable.cards[1].id, review);

    // A shortcut typed while hovering chooses nothing; typing does.
    viewport(&mut app, WorkspaceViewportEvent::PointerEntered(ids[2]));
    type_key(
        &mut app,
        keyboard::Key::Named(keyboard::key::Named::Shift),
        keyboard::Modifiers::SHIFT,
    );
    assert_eq!(app.placement_anchor(), Some(review));
    type_key(
        &mut app,
        keyboard::Key::Character("a".into()),
        keyboard::Modifiers::empty(),
    );
    assert_eq!(app.placement_anchor(), Some(ids[2]));

    // So does a press, even in the pane hover already focused.
    viewport(&mut app, WorkspaceViewportEvent::PointerEntered(ids[1]));
    assert_eq!(app.placement_anchor(), Some(ids[2]));
    viewport(
        &mut app,
        WorkspaceViewportEvent::PointerFocused {
            card: ids[1],
            primary: true,
        },
    );
    assert_eq!(app.placement_anchor(), Some(ids[1]));

    // Choosing the hovered pane by its tab, a row or a command chooses it;
    // its own widget taking the keyboard, as a hover handoff does, does not.
    viewport(&mut app, WorkspaceViewportEvent::PointerEntered(ids[3]));
    drop(app.update(Message::PaneWidgetFocused(ids[3])));
    assert_eq!(app.placement_anchor(), Some(ids[1]));
    drop(app.update(Message::FocusCard(ids[3])));
    assert_eq!(app.placement_anchor(), Some(ids[3]));
}

/// Tab into a pane brings it into view and makes it the pane shortcuts act
/// on, leaving the keyboard on the control Tab reached. The keyboard moved
/// by the app, as a hover handoff does, scrolls nothing.
#[test]
fn the_view_follows_tab_into_a_pane() {
    let (mut app, ids) = four_terminals();
    app.workspace.resize_viewport(700.0);
    for id in &ids {
        let _ = app
            .workspace
            .set_card_width(*id, crate::workspace::CardWidth::Fixed(500.0));
    }
    let shown = |app: &Cagents, id| {
        let pane = app.workspace.geometry().card(id).unwrap();
        let offset = app.workspace.camera().target();
        pane.start >= offset - 0.5 && pane.end <= offset + 700.5
    };
    assert!(!shown(&app, ids[1]));

    app.settings.focus_follows_mouse = true;
    viewport(&mut app, WorkspaceViewportEvent::PointerEntered(ids[1]));
    assert!(!shown(&app, ids[1]), "the pointer scrolls nothing");
    drop(app.update(Message::FocusCard(ids[0])));

    let stepped = |card| WorkspaceViewportEvent::KeyboardStepped {
        card,
        from: 0.0,
        to: 40.0,
    };
    viewport(&mut app, stepped(ids[1]));
    assert_eq!(app.workspace.focused(), Some(ids[1]));
    assert_eq!(app.durable.focused, Some(ids[1]));
    assert_eq!(app.placement_anchor(), Some(ids[1]), "Tab chooses it");
    assert!(shown(&app, ids[1]));
    assert_eq!(app.workspace.take_widget_focus_request(), None);

    // Queued by a strip no longer shown, it moves nothing.
    drop(app.update(Message::Viewport {
        generation: app.workspace_view_generation + 1,
        event: stepped(ids[2]),
    }));
    assert_eq!(app.workspace.focused(), Some(ids[1]));
}

/// Every Tab the runtime answers asks which pane it reached, and so does the
/// one the window answers for it.
#[test]
fn a_tab_reports_the_pane_it_reached() {
    let (mut app, _) = four_terminals();
    drop(app.open_utility_card(CardKind::Settings));
    let settings = app.utility_card(&CardKind::Settings).unwrap();
    for by_window in [false, true] {
        let step = if by_window {
            app.update(Message::FocusStepped)
        } else {
            cosmic::Application::on_focus_step(&mut app)
        };
        let reached = iced::widget::operation::focus(app.card_keyboard_focus(settings))
            .map(cosmic::Action::App);
        let messages = messages_over(&app, reached.chain(step));
        assert!(
            messages.iter().any(|message| matches!(
                message,
                Message::Viewport {
                    event: WorkspaceViewportEvent::KeyboardStepped { card, .. },
                    ..
                } if *card == settings
            )),
            "by_window={by_window}: {messages:?}"
        );
    }
}

/// Typing goes to a field outside the strip, such as sidebar search, when it
/// kept the keyboard as the pointer crossed a pane; that typing chooses no
/// pane.
#[test]
fn typing_in_a_field_outside_the_strip_chooses_no_pane() {
    let (mut app, ids) = four_terminals();
    app.settings.focus_follows_mouse = true;
    viewport(&mut app, WorkspaceViewportEvent::PointerEntered(ids[2]));
    drop(app.update(Message::HoverKeyboardHeldOutside(ids[2])));
    type_key(
        &mut app,
        keyboard::Key::Character("a".into()),
        keyboard::Modifiers::empty(),
    );
    assert_eq!(app.placement_anchor(), Some(ids[0]));
}

/// A copy sits beside the pane it copies, even one the pointer focused.
#[test]
fn a_clone_opens_beside_its_source_not_the_chosen_pane() {
    let (mut app, ids) = four_terminals();
    app.settings.focus_follows_mouse = true;
    viewport(&mut app, WorkspaceViewportEvent::PointerEntered(ids[2]));
    drop(app.clone_focused_pane());
    let copy = app.workspace.focused().unwrap();
    assert!(!ids.contains(&copy));
    assert_eq!(
        app.workspace.order().collect::<Vec<_>>(),
        [ids[0], ids[1], ids[2], copy, ids[3]]
    );
}

/// When no pane in the strip was chosen, because the chosen one closed
/// while the pointer held focus elsewhere, a pane opened from the sidebar
/// goes at the end.
#[test]
fn a_pane_opened_without_a_chosen_pane_goes_at_the_end() {
    let (mut app, ids) = four_terminals();
    app.settings.focus_follows_mouse = true;
    viewport(&mut app, WorkspaceViewportEvent::PointerEntered(ids[2]));
    let _ = app.update(Message::CloseCard(ids[0]));
    let _ = app.update(Message::CommitClose(ids[0]));
    assert!(app.workspace.card(ids[0]).is_none());
    assert_eq!(app.workspace.focused(), Some(ids[2]));
    let (review, _) = app.add_pull_requests_card("/repo".into());
    assert_eq!(app.workspace.order().last(), Some(review));
    assert_eq!(app.durable.cards.last().map(|card| card.id), Some(review));
}

/// A browser opened from the sidebar or a menu opens beside the pane last
/// chosen, like every other pane, not the one the pointer crossed.
#[cfg(target_os = "linux")]
#[test]
fn a_browser_opens_after_the_focused_pane() {
    let (mut app, ids) = four_terminals();
    app.settings.focus_follows_mouse = true;
    drop(app.update(Message::FocusCard(ids[1])));
    viewport(&mut app, WorkspaceViewportEvent::PointerEntered(ids[3]));
    let _ = app.add_browser(Url::parse("https://example.com").unwrap());
    let browser = app.workspace.focused().unwrap();
    assert!(!ids.contains(&browser));
    assert_eq!(
        app.workspace.order().collect::<Vec<_>>(),
        [ids[0], ids[1], browser, ids[2], ids[3]]
    );
    assert_eq!(app.durable.cards[2].id, browser);
}

#[cfg(target_os = "linux")]
#[test]
fn browser_created_before_factory_is_requeued_for_hydration() {
    let mut app = context_inspector_test_app(false);
    let _ = app.add_browser(Url::parse("https://example.com").unwrap());
    let card = app.workspace.focused().unwrap();
    assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));
    assert!(matches!(
        app.lifecycle.state(card),
        Some((_, Residency::Hydrating { .. }))
    ));
    app.register_deferred_browsers();
    assert!(matches!(
        app.lifecycle.state(card),
        Some((_, Residency::Hibernated))
    ));
    assert_eq!(*app.residency(card), Residency::Hibernated);
}

#[cfg(target_os = "linux")]
#[test]
fn restored_nonvisible_browser_waits_for_visible_lifecycle_hydration() {
    let url = Url::parse("about:blank").unwrap();
    let kind = CardKind::Browser(BrowserSession {
        id: BrowserId::new(),
        current_url: url.clone(),
        history: vec![url],
        history_index: 0,
        scroll_x: 0.0,
        scroll_y: 0.0,
        fidelity: BrowserRestoreFidelity::ExactLive,
    });
    assert_eq!(
        restored_runtime_residency(&kind, Exposure::Offscreen, &Residency::Cold),
        Residency::Hibernated
    );
    assert_eq!(
        restored_runtime_residency(&kind, Exposure::Prefetch, &Residency::Hot),
        Residency::Hibernated
    );
    assert_eq!(
        restored_runtime_residency(&kind, Exposure::Visible, &Residency::Hot),
        Residency::Hibernated
    );

    let card = CardId::new();
    let state = CardState {
        id: card,
        generation: 0,
        title: "Browser".into(),
        width_fraction: 0.9,
        existence: Existence::Open,
        kind,
    };
    assert!(can_register_deferred_browser(&state, true));

    let now = Instant::now();
    let mut lifecycle = LifecycleManager::new(LifecycleBudget::default());
    lifecycle.register(card, Exposure::Prefetch, Residency::Hibernated, now);
    assert!(
        lifecycle
            .reconcile(&HashSet::new(), &HashSet::new(), now)
            .iter()
            .all(|action| !matches!(action, LifecycleAction::Hydrate { .. }))
    );
    let actions = lifecycle.reconcile(&HashSet::from([card]), &HashSet::new(), now);
    assert!(
        actions.iter().any(
            |action| matches!(action, LifecycleAction::Hydrate { card: id, .. } if *id == card)
        )
    );
}

#[test]
fn restored_terminal_and_browser_share_the_startup_hot_budget() {
    let terminal = CardId::new();
    let browser = CardId::new();
    let now = Instant::now();
    let mut lifecycle = one_hot_lifecycle();
    lifecycle.register(
        terminal,
        Exposure::Visible,
        Residency::Hydrating { epoch: 1 },
        now,
    );
    lifecycle.register(browser, Exposure::Visible, Residency::Hibernated, now);

    let actions = lifecycle.reconcile(&HashSet::from([terminal, browser]), &HashSet::new(), now);
    assert!(actions.iter().all(
        |action| !matches!(action, LifecycleAction::Hydrate { card, .. } if *card == browser)
    ));
}

#[test]
fn crashed_browser_frees_budget_for_immediate_reconciliation() {
    let crashed = CardId::new();
    let waiting = CardId::new();
    let now = Instant::now();
    let mut lifecycle = one_hot_lifecycle();
    lifecycle.register(crashed, Exposure::Visible, Residency::Hot, now);
    lifecycle.register(waiting, Exposure::Visible, Residency::Hibernated, now);
    lifecycle.register(
        crashed,
        Exposure::Visible,
        Residency::Failed {
            typed_error: RuntimeError {
                code: "browser_crashed".into(),
                message: "crashed".into(),
            },
            retryable: true,
        },
        now,
    );

    let actions = lifecycle.reconcile(&HashSet::from([crashed, waiting]), &HashSet::new(), now);
    assert!(
        actions.iter().any(
            |action| matches!(action, LifecycleAction::Hydrate { card, .. } if *card == waiting)
        )
    );
}

#[test]
fn failed_eviction_rolls_back_to_retryable_hot_state() {
    let now = Instant::now();
    let card = CardId::new();
    let mut lifecycle = one_hot_lifecycle();
    lifecycle.register(card, Exposure::Offscreen, Residency::Hot, now);
    let epoch = lifecycle
        .reconcile(&HashSet::new(), &HashSet::new(), now)
        .into_iter()
        .find_map(|action| match action {
            LifecycleAction::Hibernate {
                card: candidate,
                epoch,
            } if candidate == card => Some(epoch),
            _ => None,
        })
        .unwrap();

    assert_eq!(
        rollback_failed_hibernation(&mut lifecycle, card, epoch, now),
        Some(Residency::Hot)
    );
    assert!(
        lifecycle
            .reconcile(&HashSet::new(), &HashSet::new(), now)
            .iter()
            .any(|action| matches!(
                action,
                LifecycleAction::Hibernate {
                    card: candidate,
                    ..
                } if *candidate == card
            ))
    );
}

#[test]
fn control_tab_uses_history_and_respects_blocking_surfaces() {
    let mut app = context_inspector_test_app(false);
    let cards = vec![
        terminal_card_state(),
        terminal_card_state(),
        terminal_card_state(),
    ];
    let ids: Vec<_> = cards.iter().map(|card| card.id).collect();
    install_workspace(&mut app, cards, Some(ids[0]));
    for id in &ids {
        drop(app.update(Message::FocusCard(*id)));
    }
    let next = || {
        KeyPress::named(keyboard::key::Named::Tab)
            .code(keyboard::key::Code::Tab)
            .modifiers(keyboard::Modifiers::CTRL)
            .message(true)
    };
    drop(app.update(next()));
    assert_eq!(app.workspace.focused(), Some(ids[1]));
    drop(app.update(next()));
    assert_eq!(app.workspace.focused(), Some(ids[0]));
    app.core.set_main_window_id(Some(window::Id::RESERVED));
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
        window::Id::RESERVED,
        false,
    ))));
    drop(app.update(next()));
    assert_eq!(app.workspace.focused(), Some(ids[2]));
    app.settings_ui.reset_confirm = true;
    drop(app.update(next()));
    assert_eq!(app.workspace.focused(), Some(ids[2]));
}

#[test]
fn staging_shortcut_works_on_a_non_latin_layout() {
    let mut app = context_inspector_test_app(true);
    let worktree = install_panel(&mut app);
    let card = app.workspace.focused().unwrap();
    let (mut runtime, _) = RepositoryRuntime::selection_fixture(card, "notes.txt");
    runtime.descriptor.worktree = worktree.canonical_path.clone();
    app.cards
        .insert(card, CardRuntime::Repository(Box::new(runtime)));
    // Ctrl+Shift+S on a Russian layout, where the S key types "ы".
    drop(
        app.update(
            KeyPress::character("ы")
                .modified("Ы")
                .code(keyboard::key::Code::KeyS)
                .modifiers(keyboard::Modifiers::COMMAND | keyboard::Modifiers::SHIFT)
                .message(false),
        ),
    );
    assert_eq!(
        app.source_control_mutations[&worktree.canonical_path].kind,
        MutationKind::Stage
    );
}

#[test]
fn a_diffs_stage_acts_on_its_own_worktree_whatever_the_panel_shows() {
    let sibling = Path::new("/repo/fix-sidebar");
    let staged = |act: &dyn Fn(CardId, &RepositoryRuntime) -> RepositoryAction, worktree: &Path| {
        let mut app = context_inspector_test_app(true);
        let shown = install_panel(&mut app);
        let card = app.workspace.focused().unwrap();
        let mut runtime = RepositoryRuntime::shown_diff_fixture(card);
        runtime.descriptor.worktree = worktree.to_path_buf();
        drop(runtime.working_diff_task(card));
        let action = act(card, &runtime);
        app.cards
            .insert(card, CardRuntime::Repository(Box::new(runtime)));
        assert!(app.source_control_is_bound(&shown));
        drop(app.update(Message::Repository(action)));
        assert!(
            !app.source_control_mutations
                .contains_key(&shown.canonical_path)
        );
        (
            app.source_control_mutations
                .get(worktree)
                .map(|mutation| mutation.kind),
            app.notices
                .recent()
                .any(|entry| entry.notice.message.contains("isn’t in an open project")),
        )
    };
    let hunk = |card, runtime: &RepositoryRuntime| RepositoryAction::StageHunk {
        card,
        hunk: runtime.shown_hunk(0).unwrap(),
        stage: true,
    };
    let file = |card, _: &RepositoryRuntime| RepositoryAction::StageSelected { card, stage: true };
    assert_eq!(staged(&hunk, sibling), (Some(MutationKind::Stage), false));
    assert_eq!(staged(&file, sibling), (Some(MutationKind::Stage), false));
    // No open project lists this one, and the press is answered.
    assert_eq!(staged(&hunk, Path::new("/gone")), (None, true));
}

#[test]
fn a_conflict_is_resolved_in_its_own_worktree_and_offers_undo() {
    let mut app = context_inspector_test_app(true);
    let shown = install_panel(&mut app);
    let sibling = app
        .sidebar_model
        .worktree_at(Path::new("/repo/fix-sidebar"))
        .unwrap();
    let card = app.workspace.focused().unwrap();
    let (mut runtime, conflict) = RepositoryRuntime::shown_conflict_fixture(card);
    runtime.descriptor.worktree = sibling.canonical_path.clone();
    app.cards
        .insert(card, CardRuntime::Repository(Box::new(runtime)));
    drop(
        app.update(Message::Repository(RepositoryAction::ResolveConflict {
            card,
            shown: Box::new(conflict),
            keep: crate::repository::ConflictSide::Theirs,
        })),
    );
    assert!(
        !app.source_control_mutations
            .contains_key(&shown.canonical_path)
    );
    let mutation = &app.source_control_mutations[&sibling.canonical_path];
    assert_eq!(mutation.kind, MutationKind::ResolveConflict);
    let operation = mutation.id;
    drop(app.update(Message::SourceControlDiscarded {
        key: sibling.clone(),
        operation,
        report: None,
        undo: Ok(Some(crate::repository::SavedDiscard {
            recovery: "1".into(),
            paths: vec![RepoPath::parse("notes.txt").unwrap()],
            conflict: true,
        })),
    }));
    assert!(app.sidebar_state.discard_undo(&sibling).is_some());
    assert_eq!(
        latest_notice(&app).message,
        "Resolved notes.txt. You can undo it in Changes."
    );
    assert!(
        !app.source_control_mutations
            .contains_key(&sibling.canonical_path)
    );
}

#[test]
fn undo_in_a_diff_brings_back_the_change_reverted_there() {
    let mut app = context_inspector_test_app(true);
    install_panel(&mut app);
    let card = app.workspace.focused().unwrap();
    let mut runtime = RepositoryRuntime::shown_diff_fixture(card);
    drop(runtime.working_diff_task(card));
    let hunk = runtime.shown_hunk(0).unwrap();
    app.cards
        .insert(card, CardRuntime::Repository(Box::new(runtime)));
    let text = |app: &Cagents| match &app.cards[&card] {
        CardRuntime::Repository(runtime) => runtime.editor_text().unwrap(),
        _ => panic!("the diff's pane"),
    };
    drop(
        app.update(Message::Repository(RepositoryAction::RevertHunk {
            card,
            hunk,
        })),
    );
    assert_eq!(text(&app), "removed\nkept\n");
    let undo = || {
        KeyPress::character("z")
            .code(keyboard::key::Code::KeyZ)
            .modifiers(keyboard::Modifiers::COMMAND)
    };
    // A field that took the chord keeps it.
    drop(app.update(undo().message(true)));
    assert_eq!(text(&app), "removed\nkept\n");
    drop(app.update(undo().message(false)));
    assert_eq!(text(&app), "added\nkept\n");
}

#[test]
fn configured_command_takes_priority_over_the_editor_staging_shortcut() {
    let mut app = context_inspector_test_app(true);
    let worktree = install_panel(&mut app);
    let card = app.workspace.focused().unwrap();
    let (mut runtime, _) = RepositoryRuntime::selection_fixture(card, "notes.txt");
    runtime.descriptor.worktree = worktree.canonical_path.clone();
    assert!(runtime.selected_staging_selection(true).is_some());
    app.cards
        .insert(card, CardRuntime::Repository(Box::new(runtime)));
    let key = || {
        KeyPress::character("s")
            .modified("S")
            .code(keyboard::key::Code::KeyS)
            .modifiers(keyboard::Modifiers::COMMAND | keyboard::Modifiers::SHIFT)
            .message(false)
    };
    // The shortcut stages the selection within its own update.
    drop(app.update(key()));
    assert_eq!(
        app.source_control_mutations[&worktree.canonical_path].kind,
        MutationKind::Stage
    );
    assert!(!app.palette.is_open());
    app.source_control_mutations.clear();
    app.settings.keyboard_shortcuts.command_palette = settings::parse_chords(&format!(
        "{}+Shift+S",
        settings::ModifierNames::CURRENT.primary
    ));
    drop(app.update(key()));
    assert!(app.palette.is_open());
    assert!(app.source_control_mutations.is_empty(), "nothing is staged");
}

#[test]
fn ctrl_w_closes_the_focused_card_and_is_a_no_op_without_cards() {
    let mut workspace = Workspace::default();
    assert!(close_focused_message(&workspace).is_none());

    let card = CardId::new();
    workspace
        .add_card(
            WorkspaceCard::new(card, "Terminal", CardWidth::Fixed(320.0)).unwrap(),
            0,
            false,
        )
        .unwrap();
    assert!(matches!(
        close_focused_message(&workspace),
        Some(Message::CloseCard(id)) if id == card
    ));
}

#[test]
fn shared_preferences_read_before_a_local_save_cannot_revert_it_after_acknowledgment() {
    use settings::AccountUsageDisplay::{Left, Used};
    use settings::SidebarWorktrees::{Expanded, Grouped, Hidden};
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let path = writable_settings(&mut app, directory.path());
    // Checkouts start hidden; show them so hiding them is a change.
    app.settings.set_sidebar_worktrees(Grouped);
    app.save_settings_now().unwrap();
    let stale = Message::SharedPreferencesObserved {
        generation: app.settings_persistence.ack_generation,
        settings: Box::new(settings::load(&path).unwrap()),
    };
    let project = ProjectId::new();
    app.settings
        .sidebar_worktree_overrides
        .insert(project, Expanded);
    drop(app.update(Message::SettingsChanged {
        field: SettingsField::SidebarWorktrees,
        value: "hidden".into(),
    }));
    let task = app.update(Message::SettingsChanged {
        field: SettingsField::AccountUsageDisplay,
        value: "used".into(),
    });
    settle_settings_task(&mut app, task);
    assert_eq!(
        app.settings_persistence.save_generation,
        app.settings_persistence.ack_generation
    );
    let saved = settings::load(&path).unwrap();
    assert_eq!(saved.account_usage_display, Used);
    assert_eq!(saved.sidebar_worktrees, Hidden);

    // Deliver the old watcher output after the successful save. Neither
    // visible settings nor any baseline used by a later save may regress.
    drop(app.update(stale));
    assert_eq!(app.settings.account_usage_display, Used);
    assert_eq!(app.settings_ui.draft.account_usage_display(), Used);
    assert_eq!(app.settings_ui.draft.sidebar_worktrees(), Hidden);
    for settings in [&app.settings, &*app.settings_persistence.base] {
        assert_eq!(settings.account_usage_display, Used);
        assert_eq!(settings.sidebar_worktrees, Hidden);
        assert_eq!(
            settings.sidebar_worktree_overrides.get(&project),
            Some(&Expanded)
        );
    }
    {
        let lane = app.settings_persistence.save_lane.lock().unwrap();
        let baseline = &lane.as_ref().unwrap().settings;
        assert_eq!(baseline.account_usage_display, Used);
        assert_eq!(baseline.sidebar_worktrees, Hidden);
        assert_eq!(
            baseline.sidebar_worktree_overrides.get(&project),
            Some(&Expanded)
        );
    }
    // A hidden default hides every project's checkouts, the project
    // with its own mode included; that mode is kept for when they show.
    assert_eq!(app.sidebar_state.worktree_display(project), Hidden);
    assert_eq!(app.sidebar_state.worktree_display(ProjectId::new()), Hidden);

    // The next click back to Left must persist a change, rather than look
    // unchanged because the stale observation already changed local state.
    let task = app.update(Message::SettingsChanged {
        field: SettingsField::AccountUsageDisplay,
        value: "left".into(),
    });
    settle_settings_task(&mut app, task);
    let saved = settings::load(&path).unwrap();
    assert_eq!(saved.account_usage_display, Left);
    assert_eq!(saved.sidebar_worktrees, Hidden);

    // A current-generation external observation is still accepted.
    let mut external = saved;
    external.sidebar_worktrees = Grouped;
    external.account_usage_display = Used;
    drop(app.update(Message::SharedPreferencesObserved {
        generation: app.settings_persistence.ack_generation,
        settings: Box::new(external),
    }));
    assert_eq!(app.settings.account_usage_display, Used);
    assert_eq!(app.settings_ui.draft.sidebar_worktrees(), Grouped);
}

/// A window that works with a device passes these on for the device's notices,
/// so one that kept its own would turn away what the others still want.
#[test]
fn notification_settings_changed_in_another_window_reach_this_one() {
    let mut app = context_inspector_test_app(false);
    let mut settings = AppSettings::clone(&app.settings);
    settings.notifications.success = false;
    let wanted = settings.notifications;
    drop(app.update(Message::SharedPreferencesObserved {
        generation: app.settings_persistence.ack_generation,
        settings: Box::new(settings),
    }));
    assert_eq!(app.settings.notifications, wanted);
    assert_eq!(app.notification_ui.pending_preferences(), Some(wanted));
}

#[test]
fn account_usage_display_syncs_between_windows_and_keeps_local_edits_until_saved() {
    use settings::AccountUsageDisplay::{Left, Used};
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.toml");
    let mut first = context_inspector_test_app(false);
    let mut second = context_inspector_test_app(false);
    for app in [&mut first, &mut second] {
        app.settings_path = Some(path.clone());
        app.settings_write_blocked = false;
    }
    let task = first.update(Message::SettingsChanged {
        field: SettingsField::AccountUsageDisplay,
        value: "used".into(),
    });
    settle_settings_task(&mut first, task);
    let observed = settings::load(&path).unwrap();
    assert_eq!(observed.account_usage_display, Used);
    drop(second.update(Message::SharedPreferencesObserved {
        generation: second.settings_persistence.ack_generation,
        settings: Box::new(observed),
    }));
    assert_eq!(second.settings.account_usage_display, Used);
    assert_eq!(second.settings_ui.draft.account_usage_display(), Used);
    assert_eq!(second.settings_persistence.base.account_usage_display, Used);

    // A later unrelated save must retain the observed preference, including
    // the baseline cached in this window's save lane.
    let task = second.update(Message::SettingsChanged {
        field: SettingsField::TerminalFontSize,
        value: "18".into(),
    });
    settle_settings_task(&mut second, task);
    assert_eq!(settings::load(&path).unwrap().account_usage_display, Used);
    let task = second.update(Message::SettingsChanged {
        field: SettingsField::AccountUsageDisplay,
        value: "left".into(),
    });
    drop(second.update(Message::SharedPreferencesObserved {
        generation: second.settings_persistence.ack_generation,
        settings: Box::new(settings::load(&path).unwrap()),
    }));
    assert_eq!(second.settings.account_usage_display, Left);
    assert_eq!(second.settings_ui.draft.account_usage_display(), Left);
    settle_settings_task(&mut second, task);
    drop(first.update(Message::SharedPreferencesObserved {
        generation: first.settings_persistence.ack_generation,
        settings: Box::new(settings::load(&path).unwrap()),
    }));
    assert_eq!(first.settings.account_usage_display, Left);
    assert_eq!(first.settings_ui.draft.account_usage_display(), Left);
    assert_eq!(first.settings_persistence.base.account_usage_display, Left);
    first.save_settings_now().unwrap();
    let saved = settings::load(&path).unwrap();
    assert_eq!(saved.account_usage_display, Left);
    assert_eq!(saved.terminal_font_size, 18.0);
}

#[test]
fn composer_status_bar_syncs_between_windows_and_keeps_local_edits_until_saved() {
    use settings::ComposerStatusBarItem::{Branch, Cost};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.toml");
    let mut first = context_inspector_test_app(false);
    let mut second = context_inspector_test_app(false);
    for app in [&mut first, &mut second] {
        app.settings_path = Some(path.clone());
        app.settings_write_blocked = false;
    }

    let task = first.update(Message::SettingsChanged {
        field: SettingsField::ComposerStatusBar(Cost),
        value: "true".into(),
    });
    settle_settings_task(&mut first, task);
    let observed = settings::load(&path).unwrap();
    assert!(observed.composer_status_bar.cost);
    assert!(!observed.composer_status_bar.branch);

    drop(second.update(Message::SharedPreferencesObserved {
        generation: second.settings_persistence.ack_generation,
        settings: Box::new(observed),
    }));
    assert!(second.settings.composer_status_bar.cost);
    assert!(second.settings_ui.draft.composer_status_bar().cost);
    assert!(second.settings_persistence.base.composer_status_bar.cost);

    // An unrelated save in the sibling window retains the synced preference.
    let task = second.update(Message::SettingsChanged {
        field: SettingsField::TerminalFontSize,
        value: "18".into(),
    });
    settle_settings_task(&mut second, task);
    assert!(settings::load(&path).unwrap().composer_status_bar.cost);

    // Toggling the synced preference back off in the sibling window must persist
    // and survive a stale observation while its own save is still in flight.
    let task = second.update(Message::SettingsChanged {
        field: SettingsField::ComposerStatusBar(Cost),
        value: "false".into(),
    });
    drop(second.update(Message::SharedPreferencesObserved {
        generation: second.settings_persistence.ack_generation,
        settings: Box::new(settings::load(&path).unwrap()),
    }));
    assert!(!second.settings.composer_status_bar.cost);
    assert!(!second.settings_ui.draft.composer_status_bar().cost);
    settle_settings_task(&mut second, task);

    // Turning Branch on in the sibling window syncs back to the first window.
    let task = second.update(Message::SettingsChanged {
        field: SettingsField::ComposerStatusBar(Branch),
        value: "true".into(),
    });
    settle_settings_task(&mut second, task);
    drop(first.update(Message::SharedPreferencesObserved {
        generation: first.settings_persistence.ack_generation,
        settings: Box::new(settings::load(&path).unwrap()),
    }));
    assert!(first.settings.composer_status_bar.branch);
    assert!(first.settings_ui.draft.composer_status_bar().branch);
    assert!(first.settings_persistence.base.composer_status_bar.branch);
    assert!(!first.settings.composer_status_bar.cost);
    first.save_settings_now().unwrap();
    let saved = settings::load(&path).unwrap();
    assert!(saved.composer_status_bar.branch);
    assert!(!saved.composer_status_bar.cost);
    assert_eq!(saved.terminal_font_size, 18.0);
}

#[test]
fn rapid_interface_scale_changes_use_the_last_preference_before_cosmic_catches_up() {
    let mut app = context_inspector_test_app(true);
    let original_width = app.window_geometry.width;
    // Deliberately do not execute the returned COSMIC actions: input can
    // arrive before the runtime has applied the previous scale action.
    let _ = app.apply_setting_input(SettingsField::UiScale, "1.25".into());
    let _ = app.apply_setting_input(SettingsField::UiScale, "1.5".into());
    assert!((app.window_geometry.width - original_width / 1.5).abs() < 0.01);
    let _ = app.apply_setting_input(SettingsField::UiScale, "NaN".into());
    assert!((app.window_geometry.width - original_width / 1.5).abs() < 0.01);
    assert_eq!(app.settings.ui_scale, 1.5);
    let _ = app.apply_setting_input(SettingsField::UiScale, "1.0".into());
    assert!((app.window_geometry.width - original_width).abs() < 0.01);
}

#[test]
fn dialog_transition_is_symmetric_and_reversible() {
    let started_at = Instant::now();
    let midpoint = started_at + DIALOG_TRANSITION_DURATION / 2;
    let finished = started_at + DIALOG_TRANSITION_DURATION;
    let opening = InspectorTransition {
        started_at,
        from: 0.0,
        to: 1.0,
    };
    let closing = InspectorTransition {
        started_at,
        from: 1.0,
        to: 0.0,
    };

    assert_eq!(opening.progress(started_at), 0.0);
    assert_eq!(opening.progress(midpoint), 0.5);
    assert_eq!(opening.progress(finished), 1.0);
    assert_eq!(closing.progress(started_at), 1.0);
    assert_eq!(closing.progress(midpoint), 0.5);
    assert_eq!(closing.progress(finished), 0.0);
    let reversal_started = started_at + DIALOG_TRANSITION_DURATION / 4;
    let reversal_from = opening.progress(reversal_started);
    let reversed = InspectorTransition {
        started_at: reversal_started,
        from: reversal_from,
        to: 0.0,
    };
    assert_eq!(reversed.progress(reversal_started), reversal_from);
    assert_eq!(
        reversed.progress(reversal_started + reversed.duration()),
        0.0
    );
}

#[test]
fn escape_dismisses_dialogs_only_on_the_initial_press() {
    let event = |repeat| {
        KeyPress::named(keyboard::key::Named::Escape)
            .code(keyboard::key::Code::Escape)
            .repeat(repeat)
            .event()
    };

    assert!(is_escape_press(&event(false)));
    assert!(!is_escape_press(&event(true)));
}

#[test]
fn a_sweep_is_rearmed_only_for_an_earlier_wakeup() {
    let now = Instant::now();
    let soon = now + Duration::from_secs(5);
    let later = now + Duration::from_secs(30);

    // Nothing pending: the request is the only wakeup there is.
    assert!(sweep_needs_rearming(None, later));
    // An earlier grace must pull the wakeup in, or the card that owns it
    // waits for a deadline belonging to a card that went offscreen later.
    assert!(sweep_needs_rearming(Some(later), soon));
    // A pending timer already covers a later request and re-arms itself for
    // the remainder, so a second timer would only duplicate it.
    assert!(!sweep_needs_rearming(Some(soon), later));
    assert!(!sweep_needs_rearming(Some(soon), soon));
}

#[test]
fn a_restored_title_is_normalised_before_it_reaches_any_surface() {
    // The state database predates the normaliser, and a process inside a
    // card can rewrite its own title before the write, so a restart must
    // not reinstate an unbounded or reordering one.
    let repository = |title: &str| CardState {
        id: CardId::new(),
        generation: 1,
        title: title.to_owned(),
        width_fraction: 0.7,
        existence: Existence::Open,
        kind: CardKind::Repository(RepositoryView {
            selected_file: None,
            project: ProjectId::new(),
            repository: PathBuf::from("/repo"),
            worktree: PathBuf::from("/repo"),
            reveal: None,
        }),
    };
    let mut state = WorkspaceState {
        cards: vec![
            repository(&"A".repeat(20_000_000)),
            repository("safe\u{202e}gnitiops"),
            repository("\u{202e}\u{7}"),
        ]
        .into(),
        ..WorkspaceState::default()
    };

    normalize_restored_titles(&mut state);

    assert_eq!(
        state.cards[0].title.chars().count(),
        crate::workspace::MAX_CARD_NAME_CHARS
    );
    assert_eq!(state.cards[1].title, "safegnitiops");
    // Nothing legible survived, so the card is named for its kind rather
    // than losing its header, its accessible name and the window title.
    assert_eq!(state.cards[2].title, "Repository");
}

/// A window seeds the daemon with what it restored, so a title an earlier
/// build saved must be gone before that.
#[test]
fn a_restored_browser_card_is_named_by_its_site() {
    let mut state = WorkspaceState {
        cards: vec![CardState {
            id: CardId::new(),
            generation: 1,
            title: "Reset code 4711".into(),
            width_fraction: 0.7,
            existence: Existence::Open,
            kind: CardKind::Browser(crate::model::BrowserSession {
                id: crate::model::BrowserId::new(),
                current_url: "https://www.example.test/mail?token=s".parse().unwrap(),
                history: vec![],
                history_index: 0,
                scroll_x: 0.,
                scroll_y: 0.,
                fidelity: crate::model::BrowserRestoreFidelity::UrlOnly,
            }),
        }]
        .into(),
        ..WorkspaceState::default()
    };

    normalize_restored_titles(&mut state);

    assert_eq!(state.cards[0].title, "example.test");
}

#[test]
fn a_path_outside_the_home_directory_is_shown_in_full() {
    // `~` is only an abbreviation when the prefix is actually the home
    // directory, and the home directory itself has no shorter tail.
    assert_eq!(display_path(Path::new("/etc/hosts")), "/etc/hosts");
    let home = directories::UserDirs::new().map(|dirs| dirs.home_dir().to_owned());
    if let Some(home) = home {
        assert_eq!(display_path(&home), home.to_string_lossy());
        assert_eq!(display_path(&home.join("src/x")), "~/src/x");
    }
}

pub(super) fn discard_key() -> ActiveWorktreeKey {
    ActiveWorktreeKey {
        project_id: ProjectId::default(),
        worktree_id: crate::model::WorktreeId::new(),
        canonical_path: PathBuf::from("/repo/main"),
    }
}

pub(super) fn discard_request(confirmed: bool) -> crate::repository::DiscardRequest {
    crate::repository::DiscardRequest {
        worktree: PathBuf::from("/repo/main"),
        tracked: Vec::new(),
        untracked: vec![RepoPath::parse("notes.txt").expect("a repository path")],
        confirmed,
    }
}

#[test]
fn only_the_discard_confirmations_own_answers_survive_the_modal_guard() {
    // `Message::Sidebar` is refused while any dialog is up, because the
    // pane keeps its focus behind the overlay and an accessibility Click
    // is not captured at all. The discard confirmation is mounted by
    // `dialog` rather than by `sidebar::view`, so its Cancel and Discard
    // arrive down this same route: refusing them would strand the dialog
    // with no way out.
    for action in [
        SidebarAction::ConfirmDiscard {
            key: discard_key(),
            request: discard_request(true),
        },
        SidebarAction::CancelDiscard,
    ] {
        assert!(
            action.answers_confirmation(),
            "{action:?} is one of the dialog's own two answers"
        );
        assert!(
            !user_workspace_message_blocked_while_modal(&Message::Sidebar(action.clone())),
            "{action:?} must also survive the deferred-navigation queue, which drops every \
                 message it decides a modal blocks"
        );
    }

    for action in [
        SidebarAction::RequestDiscard {
            key: discard_key(),
            request: discard_request(false),
        },
        SidebarAction::Stage {
            key: discard_key(),
            selection: Vec::new(),
        },
        SidebarAction::Commit {
            key: discard_key(),
            message: "wip".into(),
            amend: false,
        },
        SidebarAction::Refresh,
    ] {
        assert!(
            !action.answers_confirmation(),
            "{action:?} is a pane command and must stand down behind a dialog"
        );
        assert!(user_workspace_message_blocked_while_modal(
            &Message::Sidebar(action)
        ));
    }
}

#[test]
fn discard_confirmation_starts_on_discard_and_cancel_does_not_admit_a_mutation() {
    let mut app = context_inspector_test_app(false);
    let opening = app.update(Message::Sidebar(SidebarAction::RequestDiscard {
        key: discard_key(),
        request: discard_request(false),
    }));
    assert_eq!(
        focused_element(app.dialog().unwrap(), opening),
        Some(sidebar::discard_confirm_id())
    );
    let message =
        dialog_ui::tests::enter_control(app.dialog().unwrap(), sidebar::discard_cancel_id());
    assert!(matches!(
        message,
        Message::Sidebar(SidebarAction::CancelDiscard)
    ));
    drop(app.update(message));
    assert!(app.sidebar_state.pending_discard().is_none());
    assert!(app.source_control_mutations.is_empty());
}

#[test]
fn discard_reexposed_after_transient_close_still_focuses_discard() {
    let mut app = context_inspector_test_app(false);
    drop(app.update(Message::Sidebar(SidebarAction::RequestDiscard {
        key: discard_key(),
        request: discard_request(false),
    })));
    // The transient close owner is drawn above discard. Its actual Cancel
    // reducer must restore the lower confirmation's own focus target.
    app.dialogs.transient_work_close = Some(window::Id::unique());
    let cancel_upper = dialog_ui::tests::enter_control(
        app.dialog().unwrap(),
        widget::Id::new("dialog.transient-close.cancel"),
    );
    assert!(matches!(cancel_upper, Message::CancelTransientWorkClose));
    let restoring = app.update(cancel_upper);
    assert!(app.dialogs.transient_work_close.is_none());
    let cancel = sidebar::discard_cancel_id();
    assert_eq!(
        focused_element(app.dialog().unwrap(), restoring),
        Some(sidebar::discard_confirm_id())
    );
    let enter = dialog_ui::tests::enter_control(app.dialog().unwrap(), cancel);
    assert!(matches!(
        enter,
        Message::Sidebar(SidebarAction::CancelDiscard)
    ));
    drop(app.update(enter));
    assert!(app.sidebar_state.pending_discard().is_none());
    assert!(app.source_control_mutations.is_empty());
}

#[test]
fn a_pending_discard_reads_as_a_modal_and_mounts_its_own_confirmation() {
    let mut app = context_inspector_test_app(false);
    assert!(!app.modal_is_open());
    assert!(app.dialog().is_none());

    app.sidebar_state.apply(&SidebarAction::RequestDiscard {
        key: discard_key(),
        request: discard_request(false),
    });
    assert!(
        app.modal_is_open(),
        "the one dialog that is on screen because it is about to destroy work must not be \
             the one dialog the pane keeps its commands live behind"
    );
    assert!(
        app.dialog().is_some(),
        "a pending discard is mounted by `dialog`; nothing else mounts it"
    );

    app.sidebar_state.apply(&SidebarAction::CancelDiscard);
    assert!(!app.modal_is_open());
    assert!(app.dialog().is_none());
}

/// Every accessible label the dialog the runtime mounts exposes.
///
/// libcosmic's `view_main` puts `Application::dialog` in a popover popup,
/// and a popup is an overlay, so walking the frame's widget tree never
/// reaches it. The dialog element itself is what the runtime asks for, so
/// that is what these tests read.
fn dialog_labels(app: &Cagents, renderer: &cosmic::Renderer) -> Vec<String> {
    accessible_nodes(
        &mut app.dialog().expect("a mounted dialog"),
        renderer,
        iced::Size::new(1600.0, 1200.0),
    )
    .iter()
    .filter_map(|node| node.node().label().map(str::to_owned))
    .collect()
}

/// A project with one deletable worktree beside its primary one, and a
/// session to record the deletion against, which is what the pre-flight
/// refusal asks for first.
pub(super) fn deletable_worktree_app() -> (Cagents, tempfile::TempDir, ProjectId, WorktreeId) {
    let mut app = context_inspector_test_app(false);
    let directory = tempfile::tempdir().unwrap();
    let (session, _) = SessionRuntime::open(
        directory.path().join("state.sqlite3"),
        crate::model::BootId::new("boot-test"),
    )
    .unwrap();
    app.session = Some(session);
    let project = ProjectId::new();
    let worktree = WorktreeId::new();
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "repo".into(),
        "/repo".into(),
        vec![
            sidebar::SidebarWorktree::from_durable(
                WorktreeId::new(),
                "/repo".into(),
                Some("main".into()),
            ),
            sidebar::SidebarWorktree::from_durable(
                worktree,
                "/repo/feature".into(),
                Some("feature".into()),
            ),
        ],
        Vec::new(),
    ));
    (app, directory, project, worktree)
}

/// The question about a worktree says what stops: a terminal's program does,
/// while a chat that is at rest only closes and isn't worth a line.
#[test]
fn deleting_a_worktree_says_what_closes_only_when_a_terminal_would() {
    use crate::worktree_deletion::{Session, SessionKind};
    use worktree_deletion::Answer;
    let renderer = headless_renderer();
    for (kind, line) in [
        (SessionKind::Chat, None),
        (
            SessionKind::Terminal,
            Some("This closes 1 terminal in this worktree."),
        ),
    ] {
        let (mut app, _directory, project_id, worktree_id) = deletable_worktree_app();
        let _ = app.update(Message::Sidebar(SidebarAction::ProjectCommand {
            project_id,
            worktree_id: Some(worktree_id),
            command: sidebar::ProjectCommand::Delete,
        }));
        let Answer::Reviewed(review) = Answer::clean() else {
            unreachable!()
        };
        let mut review = std::sync::Arc::unwrap_or_clone(review);
        review.sessions = vec![Session {
            id: crate::model::TerminalId::new(),
            kind,
            working: false,
        }];
        app.project_ui
            .answer_deletion_check(worktree_id, Answer::Reviewed(std::sync::Arc::new(review)));
        let labels = dialog_labels(&app, &renderer);
        assert_eq!(
            labels.iter().find(|label| label.starts_with("This closes")),
            line.map(str::to_owned).as_ref(),
            "{labels:?}"
        );
    }
}

/// "Delete worktree…" is a request for a confirmation, and a confirmation
/// nobody can answer is the same as no command at all: the dialog the
/// runtime mounts has to carry the question and its confirming button,
/// and answering it has to start the deletion.
#[test]
fn deleting_a_worktree_mounts_its_confirmation_and_confirming_starts_the_deletion() {
    let renderer = headless_renderer();
    let (mut app, _directory, project_id, worktree_id) = deletable_worktree_app();

    let _ = app.update(Message::Sidebar(SidebarAction::ProjectCommand {
        project_id,
        worktree_id: Some(worktree_id),
        command: sidebar::ProjectCommand::Delete,
    }));
    assert!(
        app.modal_is_open(),
        "the command opens a modal rather than deleting outright"
    );
    let labels = dialog_labels(&app, &renderer);
    assert!(
        labels.iter().any(|label| label == "Delete worktree?"),
        "the confirmation the runtime mounts asks the question: {labels:?}"
    );
    assert!(
        labels.iter().any(|label| label == "Delete worktree"),
        "with nothing blocking it, the confirming button is offered: {labels:?}"
    );

    app.project_ui
        .answer_deletion_check(worktree_id, worktree_deletion::Answer::clean());
    let _ = app.update(Message::ProjectUi(project_ui::Action::ConfirmDelete));
    assert!(
        app.project_ui
            .deleting_directory(Path::new("/repo/feature")),
        "confirming hands the worktree to the deletion path"
    );
    assert!(
        !app.modal_is_open() && app.dialog().is_none(),
        "and the dialog goes once it is confirmed: the row reports the rest (#264)"
    );
    let row = app.sidebar_model.projects[0]
        .worktrees
        .iter()
        .find(|worktree| worktree.id == worktree_id)
        .unwrap();
    assert_eq!(row.deletion, Some(sidebar::RowDeletion::Deleting));
}

/// Dismissing candidates and deleting their worktrees from the candidates
/// list can delete the worktree the window is in. The window then moves to
/// the project, and the list the person was triaging from comes with it
/// rather than closing with the worktree's tabs.
#[test]
fn deleting_the_worktree_the_window_is_in_from_the_candidates_list_keeps_the_list() {
    let (mut app, _directory, project, worktree) = deletable_worktree_app();
    let _ = app.select_worktree("/repo/feature".into(), false);
    assert_eq!(
        app.active_workspace.as_deref(),
        Some(Path::new("/repo/feature"))
    );
    let _ = app.open_candidates(None);
    let candidate = crate::candidates::CandidateId::new_v4();
    app.candidates_selection_ui.confirmed.insert(
        candidate,
        (
            (project, worktree, "/repo/feature".into()),
            worktree_deletion::Answer::clean().consent(false).unwrap(),
        ),
    );

    let _ = app.delete_dismissed_worktrees(
        vec![candidate],
        "Dismissed 1 candidate".into(),
        None,
        false,
    );

    assert!(
        app.project_ui
            .deleting_directory(Path::new("/repo/feature")),
        "the worktree goes through the checked deletion"
    );
    assert_eq!(
        app.active_workspace.as_deref(),
        Some(Path::new("/repo")),
        "the window leaves the worktree being deleted"
    );
    let focused = app
        .workspace
        .focused()
        .and_then(|card| app.cards.get(&card));
    assert!(
        matches!(focused, Some(CardRuntime::Work)) && app.work_ui.shows_candidates(),
        "the candidates list is shown where the window lands"
    );
}

/// Turning candidates off stops reading them, not the changes asked for
/// before: a dismissal that answers afterwards still deletes the worktrees
/// it named and says how it went, while a read's answer is still dropped.
#[test]
fn a_dismissal_answered_after_candidates_are_turned_off_still_finishes() {
    use crate::candidates::{Candidate, CandidateId, State};
    use crate::candidates_ui::{Action, Listed};
    let (mut app, _directory, project, worktree) = deletable_worktree_app();
    let _ = app.open_candidates(None);
    let id = CandidateId::new_v4();
    let dismissed = Candidate {
        id,
        title: "Fix".into(),
        description: String::new(),
        project: "/repo/.git".into(),
        worktree: "/repo/feature".into(),
        branch: "feature".into(),
        base_branch: "refs/heads/main".into(),
        author: None,
        created_ms: 100,
        updated_ms: 100,
        state: State::Discarded,
        channel: None,
        last_viewed_ms: None,
        worktree_gone: false,
        session_ended: false,
    };
    app.candidates_selection_ui.confirmed.insert(
        id,
        (
            (project, worktree, "/repo/feature".into()),
            worktree_deletion::Answer::clean().consent(false).unwrap(),
        ),
    );
    app.settings.set_candidates_enabled(false);
    let _ = app.sync_candidates_enabled();
    assert!(!app.candidates_ui.reading());

    let _ = app.update(Message::CandidatesUi(Action::Dismissed {
        delete_worktrees: true,
        results: vec![(id, Ok(Box::new(dismissed.clone())))],
    }));
    assert!(
        app.project_ui
            .deleting_directory(Path::new("/repo/feature")),
        "the worktree the dismissal named is deleted"
    );
    let notice = app
        .notices
        .recent()
        .next()
        .map(|entry| entry.notice.message.clone());
    assert!(
        notice
            .as_deref()
            .is_some_and(|text| text.starts_with("Dismissed 1 candidate")),
        "{notice:?}"
    );
    assert!(
        app.candidates_ui.candidates().is_empty(),
        "nothing it listed is kept"
    );

    // A dismissal refused, in bulk or from a page since closed, says so.
    let _ = app.update(Message::CandidatesUi(Action::Dismissed {
        delete_worktrees: false,
        results: vec![(CandidateId::new_v4(), Err("refused in bulk".into()))],
    }));
    let notice = app
        .notices
        .recent()
        .next()
        .map(|entry| entry.notice.message.clone());
    assert!(
        notice
            .as_deref()
            .is_some_and(|text| text.ends_with("refused in bulk")),
        "{notice:?}"
    );
    let _ = app.update(Message::CandidatesUi(Action::Answer(
        0,
        crate::candidates_ui::page::Action::Discarded(false, Err("refused on its page".into())),
    )));
    let notice = app
        .notices
        .recent()
        .next()
        .map(|entry| entry.notice.clone());
    assert!(
        notice.as_ref().is_some_and(|notice| notice.message
            == "The candidate couldn’t be dismissed."
            && notice.details.as_deref() == Some("refused on its page")),
        "{notice:?}"
    );

    // A read's answer still lists nothing.
    let _ = app.update(Message::CandidatesUi(Action::Listed(
        crate::live_read::Ticket::outdated(),
        Ok(Some(Listed::new(vec![dismissed], Vec::new(), None))),
    )));
    assert!(app.candidates_ui.candidates().is_empty());

    // Turned back on, they are read again.
    app.settings.set_candidates_enabled(true);
    let _ = app.sync_candidates_enabled();
    let _ = app.freshen_candidates();
    assert!(app.candidates_ui.reading());
}

/// A dismissal deletes only the worktrees its confirmation named, and only
/// while the window lists them as it did then.
#[test]
fn dismissing_candidates_deletes_only_the_worktrees_confirmed() {
    let (mut app, _directory, project, worktree) = deletable_worktree_app();
    let named = crate::candidates::CandidateId::new_v4();
    let unnamed = crate::candidates::CandidateId::new_v4();

    // A candidate whose worktree the dialog never showed keeps it.
    let _ =
        app.delete_dismissed_worktrees(vec![unnamed], "Dismissed 1 candidate".into(), None, false);
    assert!(
        !app.project_ui
            .deleting_directory(Path::new("/repo/feature"))
    );

    // One confirmed under another identity is kept, and the notice says so
    // after the dismissal's own summary.
    app.candidates_selection_ui.confirmed.insert(
        named,
        (
            (project, WorktreeId::new(), "/repo/feature".into()),
            worktree_deletion::Answer::clean().consent(false).unwrap(),
        ),
    );
    let _ =
        app.delete_dismissed_worktrees(vec![named], "Dismissed 1 candidate".into(), None, false);
    assert!(
        !app.project_ui
            .deleting_directory(Path::new("/repo/feature"))
    );
    let notice = app.status.as_ref().map(|notice| notice.message.clone());
    assert!(
        notice
            .as_deref()
            .is_some_and(|text| text.starts_with("Dismissed 1 candidate. Kept 1 worktree.")),
        "{notice:?}"
    );

    // Two candidates confirmed with the same checkout delete it once.
    for id in [named, unnamed] {
        app.candidates_selection_ui.confirmed.insert(
            id,
            (
                (project, worktree, "/repo/feature".into()),
                worktree_deletion::Answer::clean().consent(false).unwrap(),
            ),
        );
    }
    let _ = app.delete_dismissed_worktrees(
        vec![named, unnamed],
        "Dismissed 2 candidates".into(),
        None,
        false,
    );
    assert!(
        app.project_ui
            .deleting_directory(Path::new("/repo/feature"))
    );
    assert!(app.candidates_selection_ui.confirmed.is_empty());

    // Another batch's completion leaves this one's confirmation alone.
    let pending = crate::candidates::CandidateId::new_v4();
    app.candidates_selection_ui.confirmed.insert(
        pending,
        (
            (project, worktree, "/repo/feature".into()),
            worktree_deletion::Answer::clean().consent(false).unwrap(),
        ),
    );
    let _ =
        app.delete_dismissed_worktrees(vec![named], "Dismissed 1 candidate".into(), None, false);
    assert!(app.candidates_selection_ui.confirmed.contains_key(&pending));
}

/// Both rails speak for one worktree. The context rail's Changes and Pull
/// Request tabs read the indicators the navigation row draws, so a glance
/// at either rail reports the same thing.
#[test]
fn the_context_rail_indicates_what_the_navigation_row_indicates() {
    let mut app = context_inspector_test_app(false);
    let project = ProjectId::new();
    let worktree = WorktreeId::new();
    let path = PathBuf::from("/repo/feature");
    let mut row = sidebar::SidebarWorktree::new(
        worktree,
        path.clone(),
        Some("feature".into()),
        false,
        false,
        Some(crate::repository::DirtyState {
            staged: 1,
            unstaged: 2,
            untracked: 0,
            conflicted: 0,
            submodule: 0,
        }),
        None,
        None,
    );
    row.head_repository =
        Some(GitHubRepoKey::new("github.com", None, "example", "cagents").unwrap());
    let mut pull_request = SidebarPullRequest::new(
        project,
        42,
        "Polish the rail".into(),
        Url::parse("https://github.com/example/cagents/pull/42").unwrap(),
        "feature".into(),
        None,
        false,
        sidebar::CheckStatus::Pending,
    );
    pull_request.head_repository = row.head_repository.clone();
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "repo".into(),
        "/repo".into(),
        vec![
            sidebar::SidebarWorktree::from_durable(
                WorktreeId::new(),
                "/repo".into(),
                Some("main".into()),
            ),
            row,
        ],
        vec![pull_request],
    ));
    app.sidebar_state.sync_active_worktree(
        &app.sidebar_model,
        &SidebarFocus::Repository {
            worktree: path.clone(),
        },
    );

    let navigation = sidebar::worktree_indicators(&app.sidebar_model.projects[0].worktrees[1]);
    assert_eq!(
        navigation.dirty,
        Some("3 changes"),
        "the navigation row counts the worktree's changes"
    );
    assert!(
        navigation.pending_checks,
        "and reports its pull request's checks as in flight"
    );
    assert_eq!(
        app.context_rail_indicators(),
        navigation,
        "the context rail indicates exactly what the navigation row indicates"
    );
}

#[test]
fn a_mutation_that_did_not_do_all_of_what_it_was_asked_says_so() {
    let path = RepoPath::parse("src/app.rs").expect("a repository path");
    assert_eq!(
        mutation_report(
            MutationOperation::Stage,
            Ok(MutationOutcome::Applied {
                paths: vec![path.clone()]
            })
        ),
        None,
        "a mutation that did everything asked reports nothing: the refreshed rows are the \
             report"
    );

    let partial = mutation_report(
        MutationOperation::Stage,
        Ok(MutationOutcome::PartiallyApplied {
            paths: vec![path.clone()],
            failures: vec![crate::repository::MutationFailure::Rejected {
                reason: "pathspec did not match".into(),
            }],
        }),
    )
    .expect("a partial application is a failure with a known good half");
    let partial_headline = partial.headline_for(Some("~/repo"));
    assert!(partial_headline.contains("1 file"), "{partial_headline}");
    assert!(
        partial.cause.contains("pathspec did not match"),
        "{}",
        partial.cause
    );

    let unknown = mutation_report(
        MutationOperation::Stage,
        Ok(MutationOutcome::OutcomeUnknown {
            failure: crate::repository::MutationFailure::Rejected {
                reason: "git was killed".into(),
            },
        }),
    )
    .expect("an unknown outcome is not a success");
    let unknown_headline = unknown.headline_for(Some("~/repo"));
    assert!(
        unknown_headline.contains("may or may not"),
        "{unknown_headline}"
    );
    assert!(
        unknown_headline.contains("Checking what Git holds now."),
        "{unknown_headline}"
    );
    assert!(
        !unknown_headline.to_ascii_lowercase().contains("refresh"),
        "{unknown_headline}"
    );
    assert_eq!(unknown.cause, "git was killed");
}

#[test]
fn source_control_mutation_notices_lead_with_plain_headlines_and_keep_raw_report_in_details() {
    let mut app = context_inspector_test_app(false);
    let key = install_panel(&mut app);
    app.active_workspace = Some(key.canonical_path.clone());
    let shown = display_path(&key.canonical_path);

    // Failed commit -> plain headline, raw pre-commit stderr in details, inline error omits path.
    let op = app
        .begin_mutation(&key, MutationKind::Commit, None)
        .unwrap();
    let (report, committed) = commit_report(Ok(CommitOutcome::NotCreated {
        failure: crate::repository::MutationFailure::Rejected {
            reason: "pre-commit hook failed: exit status 1".into(),
        },
    }));
    source_control_mutated(&mut app, &key, op, report, committed);
    let notice = latest_notice(&app);
    assert_eq!(notice.severity, NoticeSeverity::Error);
    assert_eq!(notice.message, format!("Couldn't commit in {shown}."));
    assert_eq!(
        notice.details.as_deref(),
        Some("pre-commit hook failed: exit status 1")
    );
    assert_eq!(
        source_control(&app).error,
        Some(sidebar::MutationProblem {
            headline: "Couldn't commit.".into(),
            cause: "pre-commit hook failed: exit status 1".into(),
            output: None,
            behind: false,
        })
    );

    // Partial discard -> Warning with exact counts, raw per-path failure in details.
    let op = app
        .begin_mutation(&key, MutationKind::Discard, None)
        .unwrap();
    let report = mutation_report(
        MutationOperation::Discard,
        Ok(MutationOutcome::PartiallyApplied {
            paths: vec![
                RepoPath::parse("a.rs").unwrap(),
                RepoPath::parse("b.rs").unwrap(),
                RepoPath::parse("c.rs").unwrap(),
            ],
            failures: vec![crate::repository::MutationFailure::Path {
                path: RepoPath::parse("d.rs").unwrap(),
                reason: "Permission denied (os error 13)".into(),
            }],
        }),
    );
    source_control_mutated(&mut app, &key, op, report, false);
    let notice = latest_notice(&app);
    assert_eq!(notice.severity, NoticeSeverity::Warning);
    assert_eq!(
        notice.message,
        format!("Discarded 3 of 4 files in {shown}.")
    );
    assert!(
        notice
            .details
            .as_deref()
            .is_some_and(|details| details.contains("d.rs") && details.contains("os error 13"))
    );
    assert_eq!(
        source_control(&app)
            .error
            .as_ref()
            .map(|problem| problem.headline.as_str()),
        Some("Discarded 3 of 4 files.")
    );

    // A finished discard offers its undo, and the undo's outcome retires it.
    let op = app
        .begin_mutation(&key, MutationKind::Discard, None)
        .unwrap();
    drop(app.update(Message::SourceControlDiscarded {
        key: key.clone(),
        operation: op,
        report: None,
        undo: Ok(Some(crate::repository::SavedDiscard {
            recovery: "discard-1".into(),
            paths: vec![RepoPath::parse("a.rs").unwrap()],
            conflict: false,
        })),
    }));
    assert!(app.sidebar_state.discard_undo(&key).is_some());
    for (outcome, offered) in [
        (Err("the device is unreachable".to_owned()), true),
        (
            Ok(Box::new(crate::repository::Discarded::nothing_saved(
                MutationOutcome::Applied { paths: Vec::new() },
            ))),
            false,
        ),
    ] {
        let failed = outcome.is_err();
        drop(app.update(Message::Sidebar(SidebarAction::UndoDiscard {
            key: key.clone(),
        })));
        let op = app.source_control_mutations[&key.canonical_path].id;
        drop(app.update(Message::SourceControlDiscardUndone {
            key: key.clone(),
            operation: op,
            recovery: "discard-1".into(),
            outcome,
        }));
        assert_eq!(app.sidebar_state.discard_undo(&key).is_some(), offered);
        if failed {
            assert_eq!(
                latest_notice(&app).message,
                format!("Couldn't put the files back in {shown}.")
            );
        }
    }
}

#[test]
fn repository_discovery_failures_keep_raw_causes_out_of_inline_reasons() {
    let mut app = context_inspector_test_app(false);
    let project_id = ProjectId::new();
    let raw = "could not discover project /tmp/broken: fatal: bad config line 1";
    let err = repository_load::discover_checkout_error(
        Path::new("/tmp/broken"),
        crate::project_location::DiscoverError::GitDiscoveryFailed {
            directory: PathBuf::from("/tmp/broken"),
            diagnostic: "fatal: bad config line 1".into(),
        },
    );
    assert_eq!(
        err.summary,
        "Git couldn't read the project at /tmp/broken. Run git status there in a terminal to see why."
    );
    assert_eq!(err.cause.as_deref(), Some(raw));

    app.project_ui
        .resolving_picks
        .insert(project_id, HashMap::new());
    drop(app.update(Message::RepositoryLocationResolved {
        project_id,
        result: Err(err.clone()),
    }));
    let notice = latest_notice(&app);
    assert_eq!(notice.message, err.summary);
    assert_eq!(notice.details.as_deref(), Some(raw));
    assert!(!notice.message.contains("fatal:"));

    // InspectPath errors keep internal Git probe paths (HEAD/objects/refs) out
    // of the inline summary and strip a trailing `.git` segment.
    let inspect = repository_load::discover_checkout_error(
        Path::new("/tmp/broken/.git"),
        crate::project_location::DiscoverError::InspectPath {
            path: PathBuf::from("/tmp/parent/HEAD"),
            error: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"),
        },
    );
    assert_eq!(
        inspect.summary,
        "Your account isn't allowed to read all of /tmp/broken. Change its permissions, then try again."
    );
    assert!(!inspect.summary.contains("HEAD"));
    assert!(!inspect.summary.contains(".git"));
    assert!(
        inspect
            .cause
            .as_deref()
            .is_some_and(|cause| cause.contains("/tmp/parent/HEAD"))
    );
}

#[test]
fn a_folder_another_user_owns_says_how_to_trust_it() {
    let diagnostic = "fatal: detected dubious ownership in repository at '/srv/their app'\n\
                      To add an exception for this directory, call:\n\n\
                      \tgit config --global --add safe.directory '/srv/their app'";
    let error = repository_load::discover_checkout_error(
        Path::new("/srv/their app"),
        crate::project_location::DiscoverError::GitDiscoveryFailed {
            directory: PathBuf::from("/srv/their app"),
            diagnostic: diagnostic.into(),
        },
    );
    assert_eq!(
        error.summary,
        "Another user owns /srv/their app, so Git won't read it. If you trust it, run git config --global --add safe.directory '/srv/their app' in a terminal, then try again."
    );
    assert!(error.cause.unwrap().contains(diagnostic));
}

#[test]
fn a_trust_command_is_offered_for_exactly_one_folder() {
    for folder in ["/srv/*", "/srv/a*b"] {
        let error = repository_load::discover_checkout_error(
            Path::new(folder),
            crate::project_location::DiscoverError::GitDiscoveryFailed {
                directory: PathBuf::from(folder),
                diagnostic: format!(
                    "fatal: detected dubious ownership in repository at '{folder}'\n\
                     To add an exception for this directory, call:\n\n\
                     \tgit config --global --add safe.directory '{folder}'"
                ),
            },
        );
        assert_eq!(
            error.summary,
            format!(
                "Another user owns {folder}, so Git won't read it. Open a copy that you own instead."
            )
        );
        assert_eq!(error.cause, None);
    }
}

/// Whoever owns the folder chose its name, which Git repeats.
#[test]
fn a_folder_name_cannot_pass_a_command_off_as_gits() {
    let forged = "/srv/x\ngit config --global --add safe.directory x; touch PWNED #";
    for (folder, diagnostic) in [
        (
            forged,
            format!(
                "fatal: detected dubious ownership in repository at '{forged}'\n\
                 To add an exception for this directory, call:\n\n\
                 \tgit config --global --add safe.directory '{forged}'"
            ),
        ),
        // Git prints other control characters as question marks.
        (
            "/srv/a\rb",
            "fatal: detected dubious ownership in repository at '/srv/a?b'\n\
             To add an exception for this directory, call:\n\n\
             \tgit config --global --add safe.directory '/srv/a?b'"
                .to_owned(),
        ),
    ] {
        let error = repository_load::discover_checkout_error(
            Path::new(folder),
            crate::project_location::DiscoverError::GitDiscoveryFailed {
                directory: PathBuf::from(folder),
                diagnostic,
            },
        );
        assert_eq!(
            error.summary,
            format!(
                "Git couldn't read the project at {folder}. Run git status there in a terminal to see why."
            )
        );
    }
}

#[test]
fn a_failed_read_names_its_project_and_a_picked_folder_that_has_none() {
    let mut app = context_inspector_test_app(false);
    let picked = ProjectId::new();
    app.repository_load.generations.insert(picked, 1);
    drop(app.update(Message::RepositoryLoaded {
        open_cards: true,
        project_id: picked,
        generation: 1,
        result: Err("not readable".into()),
    }));
    assert_eq!(latest_notice(&app).message, "Couldn't open the folder.");

    let mut app = context_inspector_test_app(false);
    let listed = ProjectId::new();
    *app.sidebar_model.projects = vec![restored_sidebar_project(
        listed,
        "notes",
        Path::new("/tmp/notes"),
    )];
    app.repository_load.generations.insert(listed, 1);
    drop(app.update(repository_load_result(listed, Err("not readable".into()))));
    assert_eq!(
        latest_notice(&app).message,
        "Couldn't read notes. It stays in the sidebar."
    );
}

#[test]
fn only_a_created_commit_clears_the_message_the_user_typed() {
    let oid = crate::repository::Oid::parse("ab".repeat(20)).expect("a valid object id");
    assert_eq!(
        commit_report(Ok(CommitOutcome::Created {
            oid: oid.clone(),
            warnings: Vec::new()
        })),
        (None, true)
    );

    let (report, committed) = commit_report(Ok(CommitOutcome::Created {
        oid,
        warnings: vec![crate::repository::MutationFailure::Rejected {
            reason: "post-commit hook failed".into(),
        }],
    }));
    assert!(committed, "the commit exists; the hook ran after it");
    let warning = report.expect("a failing hook is reported");
    assert!(!warning.is_error());
    assert!(
        warning.cause.contains("hook"),
        "a warning that is not shown is a commit the user thinks was clean"
    );

    let (report, committed) = commit_report(Ok(CommitOutcome::NotCreated {
        failure: crate::repository::MutationFailure::Rejected {
            reason: "there are no staged changes to commit".into(),
        },
    }));
    assert!(
        !committed,
        "a commit that was not created must keep the message: the text is the user's work"
    );
    assert!(report.is_some());
}

/// An app with one project whose GitHub state lists the given open pull
/// requests, so a sidebar row can be resolved to a review target.
pub(super) fn pull_request_test_app(numbers: &[u64]) -> (Cagents, ProjectId) {
    let mut app = context_inspector_test_app(false);
    let project = ProjectId::new();
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "project".into(),
        "/repo".into(),
        vec![SidebarWorktree::from_durable(
            WorktreeId::new(),
            "/repo".into(),
            Some("main".into()),
        )],
        Vec::new(),
    ));
    let availability = GitHubAvailability::Ready {
        repository_key: GitHubRepoKey::new("github.com", None, "o", "r").unwrap(),
        pull_requests: numbers
            .iter()
            .map(|number| {
                (
                    crate::pull_request_review::test_support::pull_request(*number),
                    Vec::new(),
                )
            })
            .collect(),
        read: None,
    };
    app.update_review_binding(project, &availability, None);
    app.repository_load
        .github_availability
        .insert(project, availability);
    (app, project)
}

fn pull_request_cards(app: &Cagents) -> Vec<(CardId, Option<u64>)> {
    app.durable
        .cards
        .iter()
        .filter_map(|card| match &card.kind {
            CardKind::PullRequests(view) => Some((card.id, view.selected_number)),
            _ => None,
        })
        .collect()
}

fn reviewed_number(app: &Cagents, card: CardId) -> Option<u64> {
    match app.cards.get(&card) {
        Some(CardRuntime::PullRequests(pane)) => pane
            .review
            .target()
            .map(|target| target.pull_request.number),
        _ => None,
    }
}

fn open_pull_request(project_id: ProjectId, number: u64) -> Message {
    Message::Sidebar(SidebarAction::OpenPullRequest {
        project_id,
        number,
        url: Url::parse(&format!("https://github.com/o/r/pull/{number}")).unwrap(),
    })
}

#[test]
fn a_visible_pull_request_browser_refreshes_beside_the_focused_chat() {
    let (mut app, _) = pull_request_test_app(&[]);
    app.active_workspace = Some("/repo".into());
    let (browser, _) = app.add_pull_requests_card("/repo".into());
    if let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&browser) {
        crate::pull_request_review::test_support::ready_due_browser(&mut pane.review);
    }
    drop(app.new_native_chat(crate::agent::Provider::Codex, Some("/repo".into())));
    assert_ne!(app.workspace.focused(), Some(browser));
    app.workspace.resize_viewport(2400.0);
    app.workspace.native_scroll(0.0, 2400.0);
    assert_eq!(
        app.workspace.visibility(browser),
        Some(VisibilityClass::Visible)
    );
    app.refresh_ui.focused = true;
    drop(app.update_refresh(refresh_ui::Action::Tick));
    let Some(CardRuntime::PullRequests(pane)) = app.cards.get(&browser) else {
        panic!("PR browser")
    };
    // A started refresh cancels the prior generation's request: the new
    // page response must not be accepted by the prior browser surface.
    assert!(matches!(
        pane.review.list(),
        crate::pull_request_review::ListState::Ready(_)
    ));
    assert!(pane.review.browser_is_refreshing());
}

/// A pull request pane that comes into view, by scrolling, a change of
/// channel or a dialog closing, reads what is due at once rather than at
/// the next tick; one already in view, or one in an unfocused window, waits.
#[test]
fn a_pull_request_browser_coming_into_view_catches_up_at_once() {
    let (mut app, _) = pull_request_test_app(&[]);
    app.active_workspace = Some("/repo".into());
    let (browser, _) = app.add_pull_requests_card("/repo".into());
    let refreshing = |app: &Cagents| {
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get(&browser) else {
            panic!("PR browser")
        };
        pane.review.browser_is_refreshing()
    };
    if let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&browser) {
        crate::pull_request_review::test_support::ready_due_browser(&mut pane.review);
    }
    for _ in 0..3 {
        drop(app.new_native_chat(crate::agent::Provider::Codex, Some("/repo".into())));
    }
    app.refresh_ui.focused = true;
    // Narrow, and scrolled to the chats at the strip's end.
    app.workspace.resize_viewport(600.0);
    app.workspace.native_scroll(100_000.0, 600.0);
    assert_ne!(
        app.workspace.visibility(browser),
        Some(VisibilityClass::Visible)
    );
    assert!(app.catch_up_panes_shown_again().is_none());
    assert!(!refreshing(&app));

    // Out of view in an unfocused window it waits for focus.
    app.refresh_ui.focused = false;
    app.workspace.resize_viewport(2400.0);
    app.workspace.native_scroll(0.0, 2400.0);
    assert_eq!(
        app.workspace.visibility(browser),
        Some(VisibilityClass::Visible)
    );
    assert!(app.catch_up_panes_shown_again().is_none());
    assert!(!refreshing(&app));

    app.refresh_ui.focused = true;
    assert!(app.catch_up_panes_shown_again().is_some());
    assert!(
        refreshing(&app),
        "the stale list is read as it comes into view"
    );
    assert!(
        app.catch_up_panes_shown_again().is_none(),
        "a pane already in view waits for its cadence"
    );
}

/// Coming back to the window catches the Candidates view up at once when
/// its list is older than its poll, instead of at the poll's first tick.
#[test]
fn the_candidates_view_catches_up_when_the_window_returns() {
    use crate::candidates_ui::{Action, Listed};
    let mut app = context_inspector_test_app(false);
    let window = window::Id::RESERVED;
    app.core.set_main_window_id(Some(window));
    let focus = |app: &mut Cagents, focused| {
        drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
            window, focused,
        ))));
    };
    focus(&mut app, true);
    drop(app.update(Message::RunCommand(
        workspace_widget::GlobalShortcut::OpenCandidates,
    )));
    app.workspace.resize_viewport(2400.0);
    app.workspace.native_scroll(0.0, 2400.0);
    assert!(app.candidates_on_screen());
    let answer = |app: &mut Cagents| {
        let ticket = app
            .candidates_ui
            .reading_ticket()
            .expect("a read in flight");
        drop(app.update(Message::CandidatesUi(Action::Listed(
            ticket,
            Ok(Some(Listed::new(Vec::new(), Vec::new(), None))),
        ))));
        assert!(!app.candidates_ui.reading());
    };
    answer(&mut app);

    // Away briefly: the list is still fresh, so nothing is read.
    focus(&mut app, false);
    focus(&mut app, true);
    assert!(!app.candidates_ui.reading());

    // Away for longer than the poll: it is read on return.
    focus(&mut app, false);
    app.candidates_ui.age_list(crate::candidates_ui::LIST_POLL);
    focus(&mut app, true);
    assert!(app.candidates_ui.reading());
    answer(&mut app);

    // A read that fails keeps the list and backs off: the window returning
    // right after doesn't read it again, but the daemon answering again
    // after an outage does, at once.
    focus(&mut app, false);
    app.candidates_ui.age_list(crate::candidates_ui::LIST_POLL);
    focus(&mut app, true);
    let ticket = app.candidates_ui.reading_ticket().expect("a read");
    drop(app.update(Message::CandidatesUi(Action::Listed(
        ticket,
        Err("The daemon isn't running.".into()),
    ))));
    focus(&mut app, false);
    focus(&mut app, true);
    assert!(!app.candidates_ui.reading(), "backing off");
    drop(app.update(Message::DaemonHealth(
        crate::daemon_health::State::Unreachable {
            since: std::time::SystemTime::now(),
        },
    )));
    drop(app.update(Message::DaemonHealth(
        crate::daemon_health::State::Responsive,
    )));
    assert!(app.candidates_ui.reading(), "the daemon is back");
    answer(&mut app);

    // The computer woke: the timers stopped while it slept, so the list is
    // read now rather than a cadence later.
    drop(app.update(Message::ComputerWoke(Duration::from_secs(3600))));
    assert!(app.candidates_ui.reading(), "woke");
    answer(&mut app);
}

#[test]
fn pull_request_browser_expires_through_the_app_and_recovers_after_a_successful_read() {
    use crate::pull_request_review::{Action, test_support::browser_reply};
    use crate::sidebar::WorktreePullRequestState;

    let (mut app, _) = pull_request_test_app(&[]);
    app.active_workspace = Some("/repo".into());
    let (card, _) = app.add_pull_requests_card("/repo".into());
    let receive = |app: &mut Cagents, read_at, result| {
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&card) else {
            panic!("expected a PR browser");
        };
        let action = browser_reply(&mut pane.review, read_at, result);
        drop(app.update(Message::PullRequestReview { card, action }));
    };
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let name = |app: &Cagents| {
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get(&card) else {
            panic!("expected a PR browser");
        };
        assert!(pane.review.listed_target(20).is_some());
        accessible_nodes(
            &mut pane.review.browser(false),
            &renderer,
            iced::Size::new(400.0, 600.0),
        )
        .iter()
        .filter_map(|node| node.node().label())
        .find(|name| name.starts_with("Review pull request #20 "))
        .expect("browser row")
        .to_owned()
    };
    let page = || {
        Ok(crate::github::PullRequestPage {
            pull_requests: vec![crate::github::fixture_pull_request(20)],
            next_cursor: None,
        })
    };
    let first = unix_ms() - 1_000;
    receive(&mut app, first, page());
    assert!(name(&app).ends_with(", open"));

    drop(app.update(Message::PullRequestReview {
        card,
        action: Action::LoadList,
    }));
    receive(&mut app, unix_ms(), Err("GitHub is offline".into()));
    assert!(name(&app).ends_with(", open"));
    drop(app.update(Message::PullRequestReview {
        card,
        action: Action::BrowserLapsed(WorktreePullRequestState::Open.holds_until(Some(first))),
    }));
    let lapsed = name(&app);
    assert!(lapsed.contains(", open as of "), "{lapsed}");
    assert!(lapsed.ends_with(", not confirmed since"), "{lapsed}");

    drop(app.update(Message::PullRequestReview {
        card,
        action: Action::Select(20),
    }));
    assert_eq!(reviewed_number(&app, card), Some(20));
    drop(app.update(Message::PullRequestReview {
        card,
        action: Action::Close,
    }));
    drop(app.update(Message::PullRequestReview {
        card,
        action: Action::LoadList,
    }));
    receive(&mut app, unix_ms(), page());
    assert!(name(&app).ends_with(", open"));
}

#[test]
fn cross_view_pull_request_state_syncs_through_app_update_with_distinct_read_timestamps() {
    use crate::github::review_requests::{Current, Entry as RequestEntry, Page, Viewer, scan};
    use crate::pull_request_review::test_support::browser_reply_as;
    use crate::sidebar::WorktreePullRequestState;
    use crate::ui_controls::{ReferenceKind, ReferenceState};
    use crate::work::{
        Board, Checks, Column, Forge, Item, ItemKey, PullRequestState, Read, Review,
    };

    let (mut app, project) = pull_request_test_app(&[]);
    let repo_key = GitHubRepoKey::new("github.com", None, "o", "r").unwrap();
    let pr_key = crate::github::PullRequestKey::new(repo_key.clone(), 20).unwrap();
    let pr_url = "https://github.com/o/r/pull/20";
    let base = unix_ms() - 60_000;
    let project_at = base;
    let review_at = base + 200;
    let board_at = base + 500;
    let browser_at = base + 1_000;
    let fake_synced_at = base + 500_000;

    // Attach a checked-out worktree on PR #20's branch so sidebar and Projects
    // (worktrees_ui) both display it.
    let mut feature = SidebarWorktree::from_durable(
        WorktreeId::new(),
        "/repo/fix".into(),
        Some("change-20".into()),
    );
    feature.head_repository = Some(repo_key.clone());
    app.sidebar_model.projects[0].worktrees.push(feature);
    app.repository_load.generations.insert(project, 1);
    app.active_workspace = Some("/repo".into());
    drop(app.open_work(true));
    let (browser_card, _) = app.add_pull_requests_card("/repo".into());
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();

    let mut github_pr = crate::pull_request_review::test_support::pull_request(20);
    github_pr.head_ref_name = "change-20".into();
    github_pr.head_ref_oid = "head-20".into();
    github_pr.head_repository = Some(crate::github::GitHubHeadRepository { name: "r".into() });
    github_pr.head_repository_owner = Some(crate::github::GitHubActor {
        login: "o".into(),
        name: None,
        is_bot: false,
    });
    github_pr.updated_at = "2026-12-01T00:00:01Z".into();
    github_pr.status_check_rollup =
        Some(vec![crate::github::PullRequestCheckRollup::StatusContext {
            context: "CI".into(),
            state: crate::github::RemoteValue("SUCCESS".into()),
            target_url: None,
            created_at: None,
        }]);

    // 1. Project listing arrives at `project_at` under credentials "me".
    let availability = GitHubAvailability::Ready {
        repository_key: repo_key.clone(),
        pull_requests: vec![(github_pr.clone(), Vec::new())],
        read: Some(Read::new("me", project_at)),
    };
    drop(app.update(Message::GitUi(git_ui::Action::Remote {
        project,
        generation: 1,
        result: Ok(git_ui::RemoteRead {
            availability,
            archived: Default::default(),
            binding: None,
        }),
    })));
    let listed_pr = app.sidebar_model.projects[0].display_pull_requests()[0].clone();
    app.sidebar_model.projects[0].worktrees[1].set_pull_request(listed_pr);

    // 2. Review-request monitor confirms PR #20 needs review at `review_at`.
    app.refresh_ui.review_requests.make_due_for_test();
    drop(app.update(Message::ReviewRequests(review_request_ui::Action::Tick)));
    let (watched_repo, rr_gen) = app
        .refresh_ui
        .review_requests
        .in_flight_for_test()
        .cloned()
        .expect("review request read in flight");
    let mut scan = scan::Scan::default();
    let current = Current {
        id: "req-20".into(),
        as_code_owner: false,
        requested_reviewer: None,
    };
    scan.page(
        &scan::Work::Page { cursor: None },
        Page {
            viewer: Viewer {
                id: "viewer".into(),
                login: "viewer".into(),
            },
            entries: vec![RequestEntry {
                number: 20,
                title: github_pr.title.clone(),
                url: pr_url.parse().unwrap(),
                author: None,
                is_draft: false,
                viewer_latest_review_request: Some(current),
            }],
            next_cursor: None,
        },
    )
    .unwrap();
    drop(app.update(Message::ReviewRequests(
        review_request_ui::Action::SharedLoaded {
            repository: watched_repo,
            generation: rr_gen,
            result: Ok(Box::new(
                crate::github::review_requests::shared::PollResult {
                    scan,
                    error: None,
                    due: crate::github::polling::now() + 60,
                    observation: ("incarnation".into(), 1),
                    observation_floor: 0,
                    observed: Vec::new(),
                    census: None,
                    confirmed_at_unix_ms: Some(review_at),
                },
            )),
        },
    )));

    // 3. Work board arrives with PR #20 read at `board_at` AND a much newer
    // `Forge::Synced` timestamp (simulating a cached branch lookup).
    let work_board = |app: &Cagents, read: Read, rev: u64| {
        let generation = app.work_ui.watch_generation();
        Message::WorkUi(crate::work_ui::Action::Watched(
            generation,
            crate::work_ui::Watch::Board {
                version: crate::work_ui::BoardVersion {
                    daemon: Arc::new(HostSessionProof {
                        host_session_id: crate::model::HostSessionId::new("host"),
                        boot_id: crate::model::BootId::new("boot"),
                        host_incarnation: crate::model::HostIncarnation::new("incarnation"),
                    }),
                    revision: rev,
                },
                board: Arc::new(Board {
                    generated_at_unix_ms: read.at_unix_ms,
                    stale_after_days: 7,
                    projects: vec![crate::work::Project {
                        repository: "/repo".into(),
                        name: "project".into(),
                        root: Some("/repo".into()),
                        base: Some("main".into()),
                        scanned_at_unix_ms: Some(read.at_unix_ms),
                        scan_error: None,
                        forge: Forge::Synced {
                            at_unix_ms: fake_synced_at,
                            error: None,
                        },
                    }],
                    items: vec![Item {
                        project: "/repo".into(),
                        project_name: "project".into(),
                        key: ItemKey::Branch("change-20".into()),
                        branch: Some("change-20".into()),
                        worktree: None,
                        head: None,
                        comparison: None,
                        dirty: None,
                        pull_request: Some(crate::work::PullRequest {
                            number: 20,
                            title: github_pr.title.clone(),
                            url: pr_url.into(),
                            state: PullRequestState::Open,
                            draft: false,
                            head_oid: "head-20".into(),
                            contains_local_head: true,
                            checks: Some(Checks {
                                failed: 1,
                                ..Default::default()
                            }),
                            review: Some(Review::Approved),
                            updated_at: github_pr.updated_at.clone(),
                            read: Some(read),
                            size: None,
                            created_at: None,
                            mergeable: None,
                        }),
                        linear: None,
                        sessions: Vec::new(),
                        last_activity: None,
                        error: None,
                        column: Column::InReview,
                        derived: Column::InReview,
                        pinned: false,
                        head_comparison: None,
                        subject: None,
                        summary: None,
                        size: None,
                    }],
                    linear_unavailable: None,
                }),
                first: rev == 1,
            },
        ))
    };
    let msg = work_board(&app, Read::new("me", board_at), 1);
    drop(app.update(msg));

    // 4. PR browser loads PR #20 at `browser_at` under the same credentials "me".
    {
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&browser_card) else {
            panic!("expected PR browser");
        };
        let action = browser_reply_as(
            &mut pane.review,
            Some(Read::new("me", browser_at)),
            Ok(crate::github::PullRequestPage {
                pull_requests: vec![github_pr.clone()],
                next_cursor: None,
            }),
        );
        drop(app.update(Message::PullRequestReview {
            card: browser_card,
            action,
        }));
    }

    let advance_to = |app: &mut Cagents, now: u64| {
        app.hold_pull_requests(now);
        let github = &app.repository_load.github_availability;
        let refresh = &app.refresh_ui;
        app.pull_request_board.refresh(
            &app.sidebar_model.projects,
            |id| github.get(&id).and_then(GitHubAvailability::repository_key),
            |id| refresh.listed_at(id),
            now,
        );
    };
    let browser_name = |app: &Cagents| {
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get(&browser_card) else {
            panic!("expected PR browser");
        };
        accessible_nodes(
            &mut pane.review.browser(false),
            &renderer,
            iced::Size::new(400.0, 600.0),
        )
        .iter()
        .filter_map(|node| node.node().label())
        .find(|label| label.starts_with("Review pull request #20 "))
        .expect("browser row")
        .to_owned()
    };
    let work_names = |app: &Cagents| {
        let daemon = crate::daemon_health::State::default();
        accessible_nodes(
            &mut app
                .work_ui
                .view(false, &app.settings.keyboard_shortcuts, &daemon),
            &renderer,
            iced::Size::new(900.0, 600.0),
        )
        .into_iter()
        .filter_map(|node| node.node().label().map(str::to_owned))
        .collect::<Vec<_>>()
    };
    let projects_names = |app: &Cagents| {
        accessible_nodes(
            &mut app.worktrees_ui.view(
                &app.sidebar_model.projects,
                &app.sidebar_model.external_editors,
                None,
                None,
                false,
                false,
                &app.settings.keyboard_shortcuts,
            ),
            &renderer,
            iced::Size::new(900.0, 600.0),
        )
        .into_iter()
        .filter_map(|node| node.node().label().map(str::to_owned))
        .collect::<Vec<_>>()
    };
    let chat_card = |app: &Cagents| {
        app.pull_request_board
            .labels(
                Some(project),
                &cagents_ui_transcript::chat_ui::pull_request_links::Inspected::default(),
                &cagents_ui_transcript::chat_ui::pull_request_links::Tooled::default(),
                true,
            )
            .card(&pr_key, ReferenceKind::PullRequest, pr_url)
    };
    let chat_glyph = |app: &Cagents| chat_card(app).state;

    let review_lapse = WorktreePullRequestState::Open.holds_until(Some(review_at));
    let board_lapse = WorktreePullRequestState::Open.holds_until(Some(board_at));
    let browser_lapse = WorktreePullRequestState::Open.holds_until(Some(browser_at));

    // At `review_lapse`, review-request evidence expires independently while
    // PR #20 remains open everywhere (confirmed by `browser_at`).
    advance_to(&mut app, review_lapse);
    assert_eq!(
        app.sidebar_model.projects[0].worktrees[1]
            .pull_request()
            .unwrap()
            .shown_state(),
        Some(WorktreePullRequestState::Open)
    );
    assert_eq!(app.sidebar_model.projects[0].reviews_requested(), 0);
    assert!(
        !projects_names(&app)
            .iter()
            .any(|label| label.contains("review requested"))
    );

    // At `board_lapse` (past both `project_at` and `board_at`, before
    // `browser_at`), all 5 surfaces still show PR #20 as Open because the
    // browser read confirmed the same lifecycle under the same credentials —
    // while sidebar/Projects and Work board checks/review have expired!
    advance_to(&mut app, board_lapse);
    let sidebar_pr = app.sidebar_model.projects[0].worktrees[1]
        .pull_request()
        .unwrap();
    assert_eq!(
        sidebar_pr.shown_state(),
        Some(WorktreePullRequestState::Open)
    );
    assert_eq!(
        chat_glyph(&app),
        Some(ReferenceState::PullRequest(WorktreePullRequestState::Open))
    );
    assert!(browser_name(&app).ends_with(", open"));
    let board_labels = work_names(&app);
    assert!(
        board_labels
            .iter()
            .any(|label| label.contains("open pull request")),
        "{board_labels:?}"
    );
    assert!(
        !board_labels
            .iter()
            .any(|label| label.contains("Checks:") || label.contains("Approved")),
        "Work board checks and review must expire on board_at, not Forge::Synced or browser_at: {board_labels:?}"
    );
    // Chat hover card also reflects the extended per-PR confirmation time
    // while dropping expired project-list checks.
    let card = chat_card(&app);
    assert_eq!(
        card.state,
        Some(ReferenceState::PullRequest(WorktreePullRequestState::Open))
    );
    assert_eq!(card.read_at, Some(browser_at));
    assert!(card.status.checks.is_none());

    // At `browser_lapse`, ALL 5 surfaces agree PR #20 has expired, and every
    // accessible sentence uses lowercase state names.
    advance_to(&mut app, browser_lapse);
    let sidebar_pr = app.sidebar_model.projects[0].worktrees[1]
        .pull_request()
        .unwrap();
    assert_eq!(sidebar_pr.shown_state(), None);
    assert!(matches!(
        sidebar_pr.state_words(),
        std::borrow::Cow::Borrowed(_)
    ));
    assert!(matches!(
        sidebar_pr.state_words_in_sentence(),
        std::borrow::Cow::Borrowed(_)
    ));
    let projects_row = projects_names(&app)
        .into_iter()
        .find(|label| label.contains("pull request #20"))
        .expect("Projects worktree row");
    assert!(
        projects_row.contains("pull request #20, open as of "),
        "{projects_row}"
    );
    assert_eq!(chat_glyph(&app), None);
    let work_card = work_names(&app)
        .into_iter()
        .find(|label| label.starts_with("Open ") && label.contains("#20"))
        .expect("Work board card");
    assert!(work_card.contains(", open as of "), "{work_card}");
    let lapsed_browser = browser_name(&app);
    assert!(lapsed_browser.contains(", open as of "), "{lapsed_browser}");
    assert!(
        lapsed_browser.ends_with(", not confirmed since"),
        "{lapsed_browser}"
    );

    // A newer read under DIFFERENT credentials must NOT restore any surface.
    let msg = work_board(&app, Read::new("other", browser_lapse + 100), 2);
    drop(app.update(msg));
    advance_to(&mut app, browser_lapse + 200);
    assert_eq!(
        app.sidebar_model.projects[0].worktrees[1]
            .pull_request()
            .unwrap()
            .shown_state(),
        None
    );
    assert_eq!(chat_glyph(&app), None);
    assert!(browser_name(&app).contains(", open as of "));

    // A newer read under the SAME credentials confirming the SAME lifecycle
    // restores all 5 surfaces through `app.update(...)`.
    let msg = work_board(&app, Read::new("me", browser_lapse + 500), 3);
    drop(app.update(msg));
    advance_to(&mut app, browser_lapse + 600);
    assert_eq!(
        app.sidebar_model.projects[0].worktrees[1]
            .pull_request()
            .unwrap()
            .shown_state(),
        Some(WorktreePullRequestState::Open)
    );
    assert!(
        projects_names(&app)
            .iter()
            .any(|label| label.contains("pull request #20 open"))
    );
    assert_eq!(
        chat_glyph(&app),
        Some(ReferenceState::PullRequest(WorktreePullRequestState::Open))
    );
    assert!(
        work_names(&app)
            .iter()
            .any(|label| label.contains("open pull request"))
    );
    assert!(browser_name(&app).ends_with(", open"));
}

#[test]
fn a_sidebar_pull_request_opens_one_review_pane_per_repository() {
    let (mut app, project) = pull_request_test_app(&[7, 8]);

    let _ = app.update(open_pull_request(project, 7));
    let cards = pull_request_cards(&app);
    assert_eq!(cards.len(), 1, "one pull request card for the repository");
    let (card, selected) = cards[0];
    assert_eq!(selected, Some(7), "the card remembers its pull request");
    assert_eq!(reviewed_number(&app, card), Some(7));
    assert_eq!(app.workspace.focused(), Some(card));

    let _ = app.update(open_pull_request(project, 8));
    let cards = pull_request_cards(&app);
    assert_eq!(cards.len(), 1, "a second pull request reuses the card");
    assert_eq!(cards[0], (card, Some(8)));
    assert_eq!(reviewed_number(&app, card), Some(8));

    // A pull request the project's GitHub state does not list cannot be
    // reviewed here and is left to the browser.
    let _ = app.update(open_pull_request(project, 9));
    assert_eq!(pull_request_cards(&app)[0], (card, Some(8)));
    assert_eq!(reviewed_number(&app, card), Some(8));
}

/// The panel that holds a review's files holds the pull requests to choose
/// from once it closes, so hiding the files doesn't leave those hidden.
#[test]
fn closing_a_review_shows_the_pull_requests_its_hidden_files_covered() {
    let (mut app, project) = pull_request_test_app(&[7, 8]);
    drop(app.update(open_pull_request(project, 7)));
    let card = pull_request_cards(&app)[0].0;
    drop(app.update(Message::ReviewFilePanelToggle {
        card,
        collapsed: true,
    }));
    let choice = |app: &Cagents| {
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get(&card) else {
            panic!("a pull request pane")
        };
        let saved = app.durable.cards.iter().find(|state| state.id == card);
        let Some(CardKind::PullRequests(view)) = saved.map(|state| &state.kind) else {
            panic!("a saved pull request pane")
        };
        assert_eq!(pane.file_panel_collapsed, view.file_panel_collapsed);
        pane.file_panel_collapsed
    };

    drop(app.update(open_pull_request(project, 8)));
    assert_eq!(reviewed_number(&app, card), Some(8));
    assert_eq!(
        choice(&app),
        Some(true),
        "the next review keeps its files hidden"
    );

    drop(app.update(Message::PullRequestReview {
        card,
        action: crate::pull_request_review::Action::Close,
    }));
    assert_eq!(reviewed_number(&app, card), None);
    assert_eq!(choice(&app), None);
}

#[test]
fn the_link_setting_keeps_pull_requests_in_the_browser() {
    let (mut app, project) = pull_request_test_app(&[7]);
    app.settings.pull_request_open_target = PullRequestOpenTarget::Link;

    let _ = app.update(open_pull_request(project, 7));

    assert!(
        pull_request_cards(&app).is_empty(),
        "a link setting opens no review pane"
    );
}

/// "Open pull request" in a worktree's menu goes where its pull request
/// opens from anywhere else.
#[test]
fn a_worktrees_menu_opens_its_pull_request_for_review() {
    for (opens_in, reviewed) in [
        (PullRequestOpenTarget::Review, Some(7)),
        (PullRequestOpenTarget::Link, None),
    ] {
        let (mut app, project) = pull_request_test_app(&[7, 8]);
        app.settings.pull_request_open_target = opens_in;
        let availability = &app.repository_load.github_availability[&project];
        let GitHubAvailability::Ready { pull_requests, .. } = availability else {
            unreachable!()
        };
        let row = sidebar::SidebarPullRequest::from_github(project, &pull_requests[0].0);
        let worktree = &mut app.sidebar_model.projects[0].worktrees[0];
        worktree.set_pull_request(row);
        let worktree_id = Some(worktree.id);

        drop(app.update(Message::Sidebar(SidebarAction::ProjectCommand {
            project_id: project,
            worktree_id,
            command: sidebar::ProjectCommand::PullRequest,
        })));

        assert_eq!(
            pull_request_cards(&app)
                .into_iter()
                .map(|(_, number)| number)
                .collect::<Vec<_>>(),
            reviewed.map(Some).into_iter().collect::<Vec<_>>(),
        );
    }
}

#[test]
fn pull_request_panes_stay_in_the_worktree_where_the_user_opened_them() {
    let (mut app, project) = pull_request_test_app(&[7]);
    // Restoring a session admits only a worktree whose directory still
    // exists; a missing one falls back as a removed worktree.
    let checkouts = tempfile::tempdir().unwrap();
    let feature_path = checkouts.path().join("feature");
    let other_path = checkouts.path().join("other");
    for path in [&feature_path, &other_path] {
        std::fs::create_dir(path).unwrap();
    }
    let terminal = |path: &Path| {
        let mut card = terminal_card_state();
        let CardKind::Terminal(session) = &mut card.kind else {
            unreachable!();
        };
        session.launch.working_directory = path.into();
        card
    };
    let feature = terminal(&feature_path);
    let other = terminal(&other_path);
    Arc::make_mut(&mut app.durable).cards = vec![feature.clone(), other.clone()].into();
    let rows = &mut app.sidebar_model.projects[0].worktrees;
    rows.extend([&feature_path, &other_path].map(|path| {
        SidebarWorktree::from_durable(WorktreeId::new(), path.clone(), Some("feature".into()))
    }));

    drop(app.select_worktree(feature_path.clone(), false));
    drop(app.update(open_pull_request(project, 7)));
    let review = pull_request_cards(&app)[0].0;
    assert_eq!(app.durable.card_scopes[&review], feature_path);

    drop(app.select_worktree(other_path.clone(), false));
    assert!(app.workspace.card(review).is_none());
    assert_eq!(app.workspace.focused(), Some(other.id));
    // Repository refreshes reselect the active worktree after discovery.
    drop(app.select_worktree(other_path.clone(), false));
    app.repository_load.generations.insert(project, 1);
    let availability = app.repository_load.github_availability[&project].clone();
    drop(app.update(Message::GitUi(git_ui::Action::Remote {
        project,
        generation: 1,
        result: Ok(git_ui::RemoteRead {
            availability,
            archived: Default::default(),
            binding: None,
        }),
    })));
    assert!(app.workspace.card(review).is_none());
    assert_eq!(app.workspace.focused(), Some(other.id));
    assert_eq!(pull_request_cards(&app).len(), 1);

    drop(app.update(open_pull_request(project, 7)));
    let other_review = app.workspace.focused().unwrap();
    assert_ne!(
        other_review, review,
        "explicit opening belongs to this worktree"
    );
    assert_eq!(app.durable.card_scopes[&other_review], other_path);
    drop(app.browse_pull_requests(project));
    assert_eq!(
        pull_request_cards(&app).len(),
        2,
        "browsing reuses the visible card"
    );

    // Persisted filing also controls a rebuilt session's strip.
    Arc::make_mut(&mut app.durable).active_worktree = Some(feature_path.clone());
    app.worktree_owners.clear();
    drop(app.restore_worktree_scope());
    assert!(app.workspace.card(review).is_some());
    assert!(app.workspace.card(other_review).is_none());
}

#[test]
fn dismissing_a_pending_restored_review_prevents_background_reopening() {
    let (mut app, project) = pull_request_test_app(&[7]);
    let (card, _) = app.add_pull_requests_card("/repo".into());
    if let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&card) {
        pane.pending_number = Some(7);
    }
    let CardKind::PullRequests(view) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!();
    };
    view.selected_number = Some(7);

    drop(app.update(Message::PullRequestReview {
        card,
        action: pull_request_review::Action::Close,
    }));
    drop(app.open_pending_pull_requests(project));
    assert_eq!(reviewed_number(&app, card), None);
    assert_eq!(pull_request_cards(&app), vec![(card, None)]);
    let Some(CardRuntime::PullRequests(pane)) = app.cards.get(&card) else {
        unreachable!();
    };
    assert_eq!(pane.pending_number, None);
}

#[test]
fn a_restored_pull_request_card_reopens_its_pull_request_when_github_loads() {
    let (mut app, project) = pull_request_test_app(&[7]);
    let (card, _) = app.add_pull_requests_card("/repo".into());
    if let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&card) {
        pane.pending_number = Some(7);
    }
    assert_eq!(reviewed_number(&app, card), None);

    let _ = app.open_pending_pull_requests(project);

    assert_eq!(reviewed_number(&app, card), Some(7));
    assert_eq!(pull_request_cards(&app), vec![(card, Some(7))]);

    // A card restored with a pull request that has since been merged or
    // closed stops waiting: the listing is settled and will not gain it.
    let (mut app, project) = pull_request_test_app(&[7]);
    let (card, _) = app.add_pull_requests_card("/repo".into());
    if let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&card) {
        pane.pending_number = Some(42);
    }
    let _ = app.open_pending_pull_requests(project);
    assert_eq!(reviewed_number(&app, card), None);
    match app.cards.get(&card) {
        Some(CardRuntime::PullRequests(pane)) => assert_eq!(pane.pending_number, None),
        _ => panic!("the pull request card is missing"),
    }
}

#[test]
fn a_restored_review_can_read_its_cache_when_the_sidebar_list_is_offline() {
    let (mut app, project) = pull_request_test_app(&[]);
    let key = GitHubRepoKey::new("github.com", None, "o", "r").unwrap();
    app.repository_load.github_availability.insert(
        project,
        GitHubAvailability::Failed {
            detail: "offline".into(),
        },
    );
    app.repository_load
        .review_repositories
        .insert(project, key.clone());
    let (card, _) = app.add_pull_requests_card("/repo".into());
    if let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&card) {
        pane.pending_number = Some(42);
    }
    drop(app.open_pending_pull_requests(project));
    let Some(CardRuntime::PullRequests(pane)) = app.cards.get(&card) else {
        panic!("missing review")
    };
    assert_eq!(
        pane.review.source().map(|source| &source.repository),
        Some(&key)
    );
    assert_eq!(
        pane.pending_number, None,
        "exact cache lookup was dispatched"
    );
    assert!(
        app.repository_load.github_availability[&project]
            .repository_key()
            .is_none(),
        "local read identity never grants sidebar mutation authority"
    );
}

/// A fork's checkout names the fork until gh says whose pull requests it
/// shows, and the fork hasn't the one the pane was left on.
#[test]
fn a_restored_review_opens_once_a_forks_parent_is_known() {
    let (mut app, project) = pull_request_test_app(&[7]);
    let answered = app
        .repository_load
        .github_availability
        .remove(&project)
        .unwrap();
    app.repository_load.review_watches.remove(&project);
    let fork = GitHubRepoKey::new("github.com", None, "me", "r").unwrap();
    app.repository_load
        .review_repositories
        .insert(project, fork.clone());
    let (card, _) = app.add_pull_requests_card("/repo".into());
    if let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&card) {
        pane.pending_number = Some(7);
    }
    drop(app.open_pending_pull_requests(project));
    let Some(CardRuntime::PullRequests(pane)) = app.cards.get(&card) else {
        panic!("missing review")
    };
    assert_eq!(pane.review.unfound(), Some(7), "looked up in the fork");

    app.repository_load
        .github_availability
        .insert(project, answered);
    drop(app.open_pending_pull_requests(project));

    assert_eq!(reviewed_number(&app, card), Some(7));
    let Some(CardRuntime::PullRequests(pane)) = app.cards.get(&card) else {
        panic!("missing review")
    };
    assert_eq!(pane.pending_number, None);
    assert!(
        !pane
            .review
            .source()
            .unwrap()
            .repository
            .same_repository(&fork)
    );
}

/// The pane's surfaces each add and remove named controls (the refresh
/// spinner, the viewed marks, the file toolbar), which is the condition
/// that strands a named node; see the repository surface test above.
#[test]
fn moving_through_the_pull_request_pane_repaints_the_window() {
    use crate::pull_request_review::{Action, test_support as review};
    use crate::repository::ChangeKind;
    use cosmic::iced::advanced::widget::Tree;

    let (mut app, _) = pull_request_test_app(&[7, 8]);
    let (card, _) = app.add_pull_requests_card("/repo".into());
    let mut renderer = headless_renderer();
    let mut tree = Tree::empty();
    present(&app, &mut renderer, &mut tree);
    assert_frame_is_faithful(&app, &tree);

    let review_action = |action| Message::PullRequestReview { card, action };
    let _ = app.update(review_action(Action::Select(7)));
    present(&app, &mut renderer, &mut tree);
    assert_frame_is_faithful(&app, &tree);

    if let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&card) {
        review::finish_load(
            &mut pane.review,
            review::loaded(
                vec![
                    review::entry("src/lib.rs", ChangeKind::Modified),
                    review::entry("src/new.rs", ChangeKind::Added),
                    review::entry("docs/guide.md", ChangeKind::Deleted),
                ],
                vec![review::remote_file("src/lib.rs", true)],
            ),
        );
    }
    for action in [
        Action::SelectFile(RepoPath::parse("src/new.rs").unwrap()),
        Action::ToggleViewed(RepoPath::parse("src/new.rs").unwrap()),
        Action::NextFile,
        Action::PreviousFile,
        Action::Refresh,
        Action::Close,
        Action::Select(8),
    ] {
        let _ = app.update(review_action(action));
        present(&app, &mut renderer, &mut tree);
        assert_frame_is_faithful(&app, &tree);
    }
}

#[test]
fn thousand_file_review_mounts_a_bounded_tree_and_draws_repeated_frames() {
    use crate::pull_request_review::{Action, test_support as review};
    use cosmic::iced::advanced::widget::Tree;
    let (mut app, project) = pull_request_test_app(&[1]);
    drop(app.update(open_pull_request(project, 1)));
    let card = pull_request_cards(&app)[0].0;
    let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&card) else {
        panic!("review pane")
    };
    let mut snapshot = review::loaded(
        (0..1000)
            .map(|i| {
                review::entry(
                    &format!("src/file-{i:04}.rs"),
                    crate::repository::ChangeKind::Modified,
                )
            })
            .collect(),
        (0..100)
            .map(|i| review::remote_file(&format!("src/file-{i:04}.rs"), false))
            .collect(),
    );
    snapshot.next_file_cursor = Some("page-2".into());
    review::finish_load(&mut pane.review, snapshot);
    let mut renderer = headless_renderer();
    let mut tree = Tree::empty();
    fn nodes(tree: &Tree) -> usize {
        1 + tree.children.iter().map(nodes).sum::<usize>()
    }
    let mut timings = Vec::new();
    for frame in 0..12 {
        let start = Instant::now();
        present(&app, &mut renderer, &mut tree);
        timings.push(start.elapsed());
        assert!(
            nodes(&tree) < 5000,
            "offscreen file widgets must not be mounted: {}",
            nodes(&tree)
        );
        drop(app.update(Message::PullRequestReview {
            card,
            action: Action::FilePage(
                crate::pull_request_review::file_pages::PageAction::Viewport {
                    offset: frame as f32 * 70.0 * design::DENSE_ROW_HEIGHT,
                    height: 1000.0,
                },
            ),
        }));
    }
    timings.sort();
    eprintln!(
        "1000-file review, full layout/draw: median {:?}, max {:?}, mounted nodes {}",
        timings[6],
        timings[11],
        nodes(&tree)
    );
}

/// Restoring is the shell's doing, not a keystroke aimed at a dialog, so
/// a dialog on screen when the project loads must not swallow it.
#[test]
fn a_restored_pull_request_reopens_even_under_a_dialog() {
    let (mut app, project) = pull_request_test_app(&[7]);
    let (card, _) = app.add_pull_requests_card("/repo".into());
    if let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&card) {
        pane.pending_number = Some(7);
    }
    app.settings_ui.reset_confirm = true;
    assert!(app.modal_is_open());

    let _ = app.open_pending_pull_requests(project);

    assert_eq!(reviewed_number(&app, card), Some(7));
}

/// What a review pane shows can change without the durable workspace
/// changing, as when a restored card opens the pull request it already
/// names. The alert focus the daemon sees must follow the pane anyway.
#[test]
fn a_review_opened_without_a_durable_change_republishes_its_alert_focus() {
    let (mut app, project) = pull_request_test_app(&[7]);
    app.core.set_main_window_id(Some(window::Id::RESERVED));
    app.refresh_ui.focused = true;
    let (card, _) = app.add_pull_requests_card("/repo".into());
    app.complete_review_read_for_test(&[7]);
    app.sync_notification_presence();
    let before = app
        .notification_ui
        .take_pending_presence_for_test()
        .expect("the focused pane's presence");
    assert_eq!(before.focused_target, None, "no review is open yet");

    let durable = Arc::as_ptr(&app.durable);
    let target = app
        .pull_request_target(project, 7)
        .expect("a listed target");
    let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&card) else {
        panic!("a pull request pane");
    };
    drop(
        pane.review
            .update(crate::pull_request_review::Action::Open(target)),
    );
    assert_eq!(reviewed_number(&app, card), Some(7));
    app.sync_notification_presence();
    assert_eq!(Arc::as_ptr(&app.durable), durable);
    let presence = app
        .notification_ui
        .take_pending_presence_for_test()
        .expect("opening a review changes what the window focuses");
    assert!(matches!(
        presence.focused_target,
        Some(crate::notifications::Target::PullRequest(request))
            if request.number == 7 && request.request == "request-7"
    ));
}

#[test]
fn choosing_a_listed_pull_request_in_the_pane_opens_it() {
    let (mut app, project) = pull_request_test_app(&[7]);
    let (card, _) = app.add_pull_requests_card("/repo".into());

    let _ = app.update(Message::PullRequestReview {
        card,
        action: crate::pull_request_review::Action::Select(7),
    });
    assert_eq!(reviewed_number(&app, card), Some(7));
    assert_eq!(pull_request_cards(&app), vec![(card, Some(7))]);

    let _ = app.update(Message::PullRequestReview {
        card,
        action: crate::pull_request_review::Action::Close,
    });
    assert_eq!(reviewed_number(&app, card), None);
    assert_eq!(
        pull_request_cards(&app),
        vec![(card, None)],
        "closing the review forgets the pull request"
    );
    let _ = project;
}

/// A notice's details are held to their lines by the text engine's own
/// ellipsis, which the vendored patch makes keep ordinary word wrapping up to
/// the last line. Exercise the engine the UI reexports, so removing or
/// bypassing that patch fails here.
#[test]
fn notice_detail_ellipsis_preserves_ordinary_word_wrap_geometry() {
    use cosmic::iced::advanced::graphics::text::cosmic_text::{
        Attrs, AttrsList, Ellipsize, EllipsizeHeightLimit, Family, FontSystem, Hinting,
        ShapeBuffer, ShapeLine, Shaping, Wrap, fontdb,
    };

    let mut db = fontdb::Database::new();
    db.load_font_data(
        include_bytes!("../../../../vendor/libcosmic/res/open-sans/OpenSans-Regular.ttf").to_vec(),
    );
    let mut fonts = FontSystem::new_with_locale_and_db("en-US".into(), db);
    let text = "Pack my box with five dozen liquor jugs. Sphinx of black quartz, judge my vow. \
                The five boxing wizards jump quickly.";
    let attrs = AttrsList::new(&Attrs::new().family(Family::Name("Open Sans")));
    let shaped = ShapeLine::new(&mut fonts, text, &attrs, Shaping::Advanced, 8);
    let layout = |ellipsize| {
        let mut lines = Vec::new();
        shaped.layout_to_buffer(
            &mut ShapeBuffer::default(),
            18.0,
            Some(110.0),
            Wrap::WordOrGlyph,
            ellipsize,
            None,
            &mut lines,
            None,
            Hinting::Disabled,
        );
        lines
    };
    let ordinary = layout(Ellipsize::None);
    let limited = layout(Ellipsize::End(EllipsizeHeightLimit::Lines(
        NOTICE_DETAIL_LINES,
    )));
    assert!(ordinary.len() > NOTICE_DETAIL_LINES);
    assert_eq!(limited.len(), NOTICE_DETAIL_LINES);
    let expected = &ordinary[NOTICE_DETAIL_LINES - 1].glyphs[0];
    let actual = &limited[NOTICE_DETAIL_LINES - 1].glyphs[0];
    assert_eq!(actual.start, expected.start);
    assert_eq!(actual.x, expected.x);
    assert!(!text[actual.start..actual.end].starts_with(' '));
}

/// The traffic lights' room is measured in AppKit points and laid out in
/// interface units; the header gives up only what the projects pane beside
/// them does not already cover, or their whole width at the trailing edge.
#[test]
fn the_header_leaves_the_window_controls_only_what_the_projects_pane_does_not() {
    use crate::sidebar::{WindowControls, WindowControlsEdge};
    let mut app = context_inspector_test_app(false);
    assert_eq!(app.window_controls_reach(WindowControlsEdge::Leading), 0.0);

    let rail = design::NAVIGATION_RAIL_WIDTH;
    app.settings.ui_scale = 2.0;
    app.window_geometry.controls_points = Some(WindowControls {
        width: 2.0 * (rail + 20.0),
        height: 60.0,
        edge: WindowControlsEdge::Leading,
    });
    app.chrome_ui.projects_collapsed = true;
    assert_eq!(app.window_controls_reach(WindowControlsEdge::Leading), 20.0);
    assert_eq!(app.window_controls_reach(WindowControlsEdge::Trailing), 0.0);
    app.chrome_ui.projects_collapsed = false;
    assert_eq!(app.window_controls_reach(WindowControlsEdge::Leading), 0.0);

    app.window_geometry.controls_points = Some(WindowControls {
        width: 140.0,
        height: 60.0,
        edge: WindowControlsEdge::Trailing,
    });
    assert_eq!(app.window_controls_reach(WindowControlsEdge::Leading), 0.0);
    assert_eq!(
        app.window_controls_reach(WindowControlsEdge::Trailing),
        70.0
    );
    // The sidebar keeps its leading-edge layout; the trailing lights are
    // the header's to avoid.
    assert!(
        app.window_controls()
            .is_some_and(|controls| controls.edge == WindowControlsEdge::Trailing)
    );
}

/// A stage Git refused because a conflicted file still holds conflict
/// markers ends the mutation without a failure report and asks instead;
/// only the confirmation it raised may then run, and a stale one is refused.
#[test]
fn a_stage_refused_for_conflict_markers_asks_before_marking_resolved() {
    let mut app = context_inspector_test_app(false);
    let key = install_panel(&mut app);
    app.active_workspace = Some(key.canonical_path.clone());
    drop(app.rebind_source_control());
    let operation = app.begin_mutation(&key, MutationKind::Stage, None).unwrap();
    let selection = vec![crate::repository::PathSelection::new(
        crate::repository::RepoPath::parse("f.txt").unwrap(),
    )];
    drop(app.update(Message::StageNeedsConfirmation {
        key: key.clone(),
        operation,
        selection: selection.clone(),
        paths: vec![crate::repository::RepoPath::parse("f.txt").unwrap()],
    }));
    assert!(
        !app.source_control_mutations
            .contains_key(&key.canonical_path)
    );
    let source = source_control(&app);
    assert!(source.mutation.is_none() && source.error.is_none());
    assert!(app.modal_is_open(), "the question is asked over the window");
    assert!(cosmic::Application::dialog(&app).is_some());

    // A confirmation for a different selection than the one asked about
    // runs nothing and leaves the question up.
    drop(app.update(Message::Sidebar(
        SidebarAction::ConfirmStageConflictMarkers {
            key: key.clone(),
            selection: Vec::new(),
        },
    )));
    assert!(app.sidebar_state.pending_git_confirmation().is_some());
    assert!(
        !app.source_control_mutations
            .contains_key(&key.canonical_path)
    );

    drop(app.update(Message::Sidebar(
        SidebarAction::ConfirmStageConflictMarkers {
            key: key.clone(),
            selection,
        },
    )));
    assert!(app.sidebar_state.pending_git_confirmation().is_none());
    assert_eq!(
        app.source_control_mutations
            .get(&key.canonical_path)
            .map(|mutation| mutation.kind),
        Some(MutationKind::Stage)
    );
}

/// Whether `task` asks for the keyboard to go to `control`.
///
/// Focus is a widget operation, not a message. Each operation the task
/// issues is shown two controls the way a widget tree would show them:
/// the one asked about, and another that holds the keyboard.
pub(in crate::app) fn task_focuses(task: Task<Message>, control: &widget::Id) -> (bool, bool) {
    task_focuses_from(task, control, &widget::Id::new("the control in use"))
}

/// Whether `task` focuses `control` while `holder` has the keyboard, and
/// whether `holder` still has it after, following chained operations.
pub(in crate::app) fn task_focuses_from(
    task: Task<Message>,
    control: &widget::Id,
    elsewhere: &widget::Id,
) -> (bool, bool) {
    task_focuses_with(task, control, Some(elsewhere))
}

/// Whether `task` focuses `control` once nothing has the keyboard, as when
/// the control that had it has gone.
pub(in crate::app) fn task_focuses_unheld(task: Task<Message>, control: &widget::Id) -> bool {
    task_focuses_with(task, control, None).0
}

fn task_focuses_with(
    task: Task<Message>,
    control: &widget::Id,
    holder_id: Option<&widget::Id>,
) -> (bool, bool) {
    use cosmic::iced::advanced::widget::operation::Focusable;
    use cosmic::iced::futures::StreamExt;

    struct Control(bool);
    impl Focusable for Control {
        fn is_focused(&self) -> bool {
            self.0
        }
        fn focus(&mut self) {
            self.0 = true;
        }
        fn unfocus(&mut self) {
            self.0 = false;
        }
    }

    let mut asked = Control(false);
    let mut holder = Control(holder_id.is_some());
    let runtime = current_thread_runtime();
    runtime.block_on(async {
        let Some(mut stream) = cosmic::iced::runtime::task::into_stream(task) else {
            return;
        };
        // Whatever else the task carries may wait on a daemon that is not
        // there. A focus operation is ready at once, so a short quiet
        // spell means there is none still to come.
        while let Ok(Some(action)) =
            tokio::time::timeout(Duration::from_millis(250), stream.next()).await
        {
            if let cosmic::iced::runtime::Action::Widget(mut operation) = action {
                loop {
                    let bounds = cosmic::iced::Rectangle::default();
                    operation.focusable(Some(control), bounds, &mut asked);
                    if holder_id.is_some() {
                        operation.focusable(holder_id, bounds, &mut holder);
                    }
                    match operation.finish() {
                        cosmic::iced::advanced::widget::operation::Outcome::Chain(next) => {
                            operation = next;
                        }
                        _ => break,
                    }
                }
            }
        }
    });
    runtime.shutdown_background();
    (asked.0, holder.0)
}

/// A pane's widget taking focus from a press beneath the open palette
/// focuses no pane: the palette keeps the keyboard, and the pane that was
/// focused stays so (#7381).
#[test]
fn a_pane_pressed_beneath_the_palette_takes_no_focus() {
    let (mut app, ids) = four_terminals();
    drop(app.update(Message::FocusCard(ids[0])));
    assert_eq!(app.workspace.focused(), Some(ids[0]));
    drop(app.update(Message::Palette(palette_ui::Action::Open)));
    drop(app.update(Message::PaneWidgetFocused(ids[2])));
    assert_eq!(app.workspace.focused(), Some(ids[0]));
    assert!(app.palette.is_open());
    drop(app.update(Message::Palette(palette_ui::Action::Close)));
    drop(app.update(Message::PaneWidgetFocused(ids[2])));
    assert_eq!(app.workspace.focused(), Some(ids[2]));
}

/// Every message is as large as the enum's largest variant, and every one is
/// moved through `update`, queued in tasks and held by widgets. A few rare
/// payloads stored inline once made each keystroke and frame message 2160
/// bytes (#7842).
#[test]
fn a_message_stays_within_its_size_budget() {
    const BUDGET: usize = 256;
    let size = std::mem::size_of::<Message>();
    assert!(
        size <= BUDGET,
        "Message is {size} bytes, over its {BUDGET}-byte budget. A variant you added or \
         grew carries a large payload inline, possibly inside a nested action enum. Box it \
         where it enters the message, as in `Result<Box<T>, E>`, rather than raising the \
         budget."
    );
}

#[test]
fn teardown_removed_card_clears_all_per_card_side_tables() {
    let (mut app, ids) = four_terminals();
    let card = ids[0];
    let other = ids[1];
    let proof = HostSessionProof {
        boot_id: "boot-1".into(),
        host_session_id: crate::model::HostSessionId::new("sess-1"),
        host_incarnation: crate::model::HostIncarnation::new("inc-1"),
    };
    app.terminal_ui
        .working_directories
        .insert(card, PathBuf::from("/tmp/card"));
    app.terminal_ui
        .working_directories
        .insert(other, PathBuf::from("/tmp/other"));
    app.terminal_ui
        .find
        .insert(card, terminal_ui::Find::default());
    app.card_chrome.insert(
        card,
        CardChrome::new(card, "Terminal", "shell", "/tmp/card"),
    );
    app.presence.insert(card, PanePresence::default());
    app.released_repository_navigation.insert(
        card,
        crate::model::RepositoryNavigation {
            project: ProjectId::new(),
            worktree: PathBuf::from("/tmp/card"),
            selected_file: None,
            editor: None,
        },
    );
    app.held_workspace_resizes.insert(
        card,
        (
            uuid::Uuid::new_v4(),
            app.card_state(card).unwrap().kind.clone(),
            640.0,
        ),
    );
    app.terminal_adoption
        .crash_notices
        .insert(card, proof.clone());
    app.terminal_close_state
        .uncertain_proofs
        .insert(card, proof);
    app.preparing_pr_checkouts
        .insert(card, crate::model::OperationId::new());
    app.terminal_close_state.hidden.insert(card);
    app.terminal_close_state.closed_cards.insert(card);
    app.terminal_close_state.proven_gone_cards.insert(card);
    app.pull_request_inspector
        .searches
        .insert(card, "filter".into());
    app.pull_request_inspector
        .searches
        .insert(other, "keep".into());
    app.input_focus.keyboard_owed = Some(card);
    app.latency_focus = Some(card);
    app.set_terminal_review_owner(Some(card));
    app.workspace_resize = Some((
        card,
        uuid::Uuid::new_v4(),
        app.card_state(card).unwrap().kind.clone(),
        640.0,
    ));
    app.terminal_adoption
        .restored_agent_attaches
        .push_back(card);
    app.terminal_adoption
        .restored_agent_attaches
        .push_back(other);
    app.slots_ui.recent_panes.push(card);
    app.slots_ui.recent_panes.push(other);
    app.tab_history = crate::tab_history::TabHistory::from_recent([card, other]);

    app.teardown_removed_card(card);

    assert!(!app.cards.contains_key(&card));
    assert!(!app.terminal_ui.working_directories.contains_key(&card));
    assert!(app.terminal_ui.working_directories.contains_key(&other));
    assert!(!app.terminal_ui.find.contains_key(&card));
    assert!(!app.card_chrome.contains_key(&card));
    assert!(!app.presence.contains_key(&card));
    assert!(!app.released_repository_navigation.contains_key(&card));
    assert!(!app.held_workspace_resizes.contains_key(&card));
    assert!(!app.terminal_adoption.crash_notices.contains_key(&card));
    assert!(
        !app.terminal_close_state
            .uncertain_proofs
            .contains_key(&card)
    );
    assert!(!app.preparing_pr_checkouts.contains_key(&card));
    assert!(!app.terminal_close_state.hidden.contains(&card));
    assert!(!app.terminal_close_state.closed_cards.contains(&card));
    assert!(!app.terminal_close_state.proven_gone_cards.contains(&card));
    assert!(!app.pull_request_inspector.searches.contains_key(&card));
    assert!(app.pull_request_inspector.searches.contains_key(&other));
    assert_eq!(app.input_focus.keyboard_owed, None);
    assert_eq!(app.latency_focus, None);
    assert_eq!(app.terminal_ui.review_card, None);
    assert!(app.workspace_resize.is_none());
    assert!(
        !app.terminal_adoption
            .restored_agent_attaches
            .contains(&card)
    );
    assert!(
        app.terminal_adoption
            .restored_agent_attaches
            .contains(&other)
    );
    assert!(!app.slots_ui.recent_panes.contains(&card));
    assert!(app.slots_ui.recent_panes.contains(&other));
    assert!(!app.tab_history.recent().contains(&card));
    assert!(app.tab_history.recent().contains(&other));
}
