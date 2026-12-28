use super::super::tests::{context_inspector_test_app, install_panel, source_control};
use super::*;
use crate::repository::{
    HeadState, InProgressOperation, OperationKind, RepoPath, ShownCheckout, ShownStep,
};

fn selection(path: &str) -> Vec<PathSelection> {
    vec![PathSelection::new(RepoPath::parse(path).unwrap())]
}

fn click(app: &mut Cagents, key: &ActiveWorktreeKey, path: &str, stage: bool) {
    let (key, selection) = (key.clone(), selection(path));
    drop(app.update(Message::Sidebar(if stage {
        SidebarAction::Stage { key, selection }
    } else {
        SidebarAction::Unstage { key, selection }
    })));
}

fn settle(app: &mut Cagents, key: &ActiveWorktreeKey, report: Option<MutationReport>) {
    let operation = app.source_control_mutations[&key.canonical_path].id;
    drop(app.update(Message::SourceControlMutated {
        key: key.clone(),
        operation,
        report,
        committed: false,
    }));
}

/// The commands waiting behind the running one, each with its paths.
fn waiting(app: &Cagents, key: &ActiveWorktreeKey) -> Vec<(IndexChangeKind, Vec<String>)> {
    app.source_control_mutations[&key.canonical_path]
        .queue
        .waiting
        .iter()
        .map(|change| {
            let paths = change
                .selected()
                .map(|path| path.display().to_string())
                .collect();
            (change.kind, paths)
        })
        .collect()
}

fn panel() -> (Cagents, ActiveWorktreeKey) {
    let mut app = context_inspector_test_app(false);
    let key = install_panel(&mut app);
    app.active_workspace = Some(key.canonical_path.clone());
    (app, key)
}

#[test]
fn clicks_made_while_one_stages_run_together_and_are_read_back_once() {
    let (mut app, key) = panel();
    for path in ["a", "b", "c", "b"] {
        click(&mut app, &key, path, true);
    }
    click(&mut app, &key, "d", false);
    click(&mut app, &key, "e", true);
    assert_eq!(
        waiting(&app, &key),
        [
            (IndexChangeKind::Stage, vec!["b".into(), "c".into()]),
            (IndexChangeKind::Unstage, vec!["d".into()]),
            (IndexChangeKind::Stage, vec!["e".into()]),
        ]
    );

    let reads = app.refresh_ui.source_generation;
    for left in [2, 1, 0] {
        settle(&mut app, &key, None);
        assert_eq!(waiting(&app, &key).len(), left);
        assert_eq!(app.refresh_ui.source_generation, reads);
    }
    settle(&mut app, &key, None);
    assert!(app.source_control_mutations.is_empty());
    assert_eq!(
        app.refresh_ui.source_generation,
        reads + 1,
        "one read shows all of it"
    );
}

/// Each result is said, the same one twice in a row included: the last goes
/// as the next begins, so a screen reader hears it come again.
#[test]
fn staging_and_unstaging_say_that_they_worked() {
    let (mut app, key) = panel();
    let said = |app: &Cagents| {
        app.notices
            .recent()
            .map(|entry| entry.notice.message.clone())
            .collect::<Vec<_>>()
    };
    for (path, stage, words) in [
        ("a", true, "Staged the changes"),
        ("b", true, "Staged the changes"),
        ("a", false, "Unstaged the changes"),
    ] {
        click(&mut app, &key, path, stage);
        assert!(said(&app).is_empty(), "{words}");
        settle(&mut app, &key, None);
        assert_eq!(said(&app), [words]);
    }
}

#[test]
fn a_failed_stage_is_reported_after_the_rest_of_the_queue_ran() {
    let (mut app, key) = panel();
    click(&mut app, &key, "a", true);
    click(&mut app, &key, "b", true);
    let report = MutationReport::worker_failed(MutationOperation::Stage, "index.lock exists");
    settle(&mut app, &key, Some(report));
    let source = app.sidebar_model.source_control.as_ref().unwrap();
    assert!(source.busy() && source.error.is_none());
    settle(&mut app, &key, None);
    let source = app.sidebar_model.source_control.as_ref().unwrap();
    let problem = source.error.as_ref().unwrap();
    assert!(problem.cause.contains("index.lock exists"), "{problem:?}");
    assert!(!source.busy());
    assert_eq!(app.notices.len(), 1);
}

#[test]
fn one_refused_file_does_not_take_the_others_clicked_with_it() {
    let (mut app, key) = panel();
    for path in ["first", "a", "gone", "c"] {
        click(&mut app, &key, path, true);
    }
    settle(&mut app, &key, None);
    let refusal = || {
        mutation_report(
            MutationOperation::Stage,
            Ok(MutationOutcome::NotApplied {
                failure: crate::repository::MutationFailure::Rejected {
                    reason: "gone: path does not match anything known to git".into(),
                },
            }),
        )
    };
    settle(&mut app, &key, refusal());
    assert_eq!(
        waiting(&app, &key),
        [
            (IndexChangeKind::Stage, vec!["gone".into()]),
            (IndexChangeKind::Stage, vec!["c".into()]),
        ],
        "`a` runs by itself"
    );
    settle(&mut app, &key, None);
    settle(&mut app, &key, refusal());
    settle(&mut app, &key, None);
    let source = app.sidebar_model.source_control.as_ref().unwrap();
    assert!(!source.busy());
    let problem = source.error.as_ref().unwrap();
    assert!(problem.cause.contains("gone"), "{problem:?}");
}

#[test]
fn an_amend_keeps_to_the_commit_its_message_was_written_for() {
    let (mut app, key) = panel();
    let (first, second) = ("1".repeat(40), "2".repeat(40));
    let head = |app: &mut Cagents, head: &str| {
        app.sidebar_model.source_control.as_mut().unwrap().head_oid = Some(head.into());
        drop(app.load_amended_message(&key));
    };
    head(&mut app, &first);
    drop(app.update(Message::Sidebar(SidebarAction::AmendChanged {
        key: key.clone(),
        amend: true,
    })));
    // The answer arrives while a dialog is open.
    app.device_ui.open = true;
    assert!(app.modal_is_open());
    drop(
        app.update(Message::Sidebar(SidebarAction::AmendedMessageRead {
            key: key.clone(),
            head: first.clone(),
            message: Some("First".into()),
        })),
    );
    app.device_ui.open = false;
    assert_eq!(app.sidebar_state.commit_message_for(&key), "First");
    drop(
        app.update(Message::Sidebar(SidebarAction::CommitMessageChanged {
            key: key.clone(),
            message: "First, better".into(),
        })),
    );

    head(&mut app, &second);
    assert_eq!(app.commit_to_amend(&key).unwrap().as_str(), first);
}

/// An agent may switch branches or continue a rebase before the click arrives.
#[test]
fn a_commit_and_a_continue_say_what_the_panel_showed() {
    let (mut app, key) = panel();
    let oid = "1111111111111111111111111111111111111111";
    let detached = HeadState::Detached { oid: oid.into() };
    let source = app.sidebar_model.source_control.as_mut().unwrap();
    source.head = detached.clone();
    source.head_oid = Some(oid.into());
    source.operation = Some(InProgressOperation {
        kind: OperationKind::Rebase,
        pending_commit: false,
        sequence: false,
        subject: None,
        progress: Some((2, 5)),
        message: None,
        extra_changed_files: 0,
    });
    let RepositoryRequest::Commit { shown, amends, .. } =
        app.commit_request(&key, "Subject".into(), false)
    else {
        panic!("a commit");
    };
    assert_eq!(
        shown,
        Some(ShownCheckout {
            head: detached,
            operation: Some(OperationKind::Rebase),
        })
    );
    assert_eq!(amends, None);
    let RepositoryRequest::Continue { shown, .. } =
        app.continue_request(&key, OperationKind::Rebase, None)
    else {
        panic!("a continue");
    };
    assert_eq!(
        shown,
        Some(ShownStep {
            head: Some(oid.into()),
            progress: Some((2, 5)),
        })
    );
}

#[test]
fn a_question_about_conflict_markers_lets_the_waiting_clicks_run() {
    let (mut app, key) = panel();
    click(&mut app, &key, "conflicted", true);
    click(&mut app, &key, "b", true);
    let operation = app.source_control_mutations[&key.canonical_path].id;
    drop(app.update(Message::StageNeedsConfirmation {
        key: key.clone(),
        operation,
        selection: selection("conflicted"),
        paths: vec![RepoPath::parse("conflicted").unwrap()],
    }));
    assert!(app.sidebar_state.pending_git_confirmation().is_some());
    assert_ne!(
        app.source_control_mutations[&key.canonical_path].id, operation,
        "`b` is being staged"
    );
    assert!(waiting(&app, &key).is_empty());
    settle(&mut app, &key, None);
    assert!(app.source_control_mutations.is_empty());
    assert_eq!(app.notices.len(), 0, "the question is the answer");
}

/// #8937: by the time a push ends the person is doing something else, so the
/// markers are reported in the panel rather than asked about over the window.
#[test]
fn conflict_markers_found_after_a_push_are_reported_and_not_asked_about() {
    let (mut app, key) = panel();
    let refuse = |app: &mut Cagents| {
        let operation = app.source_control_mutations[&key.canonical_path].id;
        drop(app.update(Message::StageNeedsConfirmation {
            key: key.clone(),
            operation,
            selection: selection("conflicted"),
            paths: vec![RepoPath::parse("conflicted").unwrap()],
        }));
    };
    app.begin_mutation(&key, MutationKind::Push, None).unwrap();
    click(&mut app, &key, "conflicted", true);
    settle(&mut app, &key, None);
    refuse(&mut app);
    assert!(app.sidebar_state.pending_git_confirmation().is_none());
    assert!(!app.modal_is_open());
    assert!(app.source_control_mutations.is_empty());
    let error = source_control(&app).error.as_ref().expect("it is reported");
    assert_eq!(
        error.cause,
        "conflicted still has conflict markers. Stage it in the Changes panel to mark it resolved."
    );

    click(&mut app, &key, "conflicted", true);
    refuse(&mut app);
    assert!(app.sidebar_state.pending_git_confirmation().is_some());
}

/// The question would be refused under a menu opened while the file was read,
/// so the markers are reported instead.
#[test]
fn conflict_markers_found_under_a_menu_are_reported() {
    let (mut app, key) = panel();
    click(&mut app, &key, "conflicted", true);
    let operation = app.source_control_mutations[&key.canonical_path].id;
    drop(app.update_chrome(chrome_ui::Action::ToggleNewTab));
    assert!(app.chrome_ui.is_open());
    drop(app.update(Message::StageNeedsConfirmation {
        key: key.clone(),
        operation,
        selection: selection("conflicted"),
        paths: vec![RepoPath::parse("conflicted").unwrap()],
    }));
    assert!(app.sidebar_state.pending_git_confirmation().is_none());
    assert!(app.source_control_mutations.is_empty());
    assert!(source_control(&app).error.is_some(), "it is reported");
    assert!(app.chrome_ui.is_open());
}

#[test]
fn a_push_keeps_stage_clicks_and_a_commit_refuses_them() {
    let (mut app, key) = panel();
    let push = app.begin_mutation(&key, MutationKind::Push, None).unwrap();
    click(&mut app, &key, "a", true);
    assert_eq!(waiting(&app, &key).len(), 1);
    assert_eq!(
        app.source_control_mutations[&key.canonical_path].id, push,
        "the push goes on"
    );
    settle(&mut app, &key, None);
    settle(&mut app, &key, None);

    app.begin_mutation(&key, MutationKind::Commit, None)
        .unwrap();
    click(&mut app, &key, "a", true);
    assert!(waiting(&app, &key).is_empty());
}

/// Files staged during a push run after it, under the same hold on the
/// worktree, which must not make the push's outcome theirs.
#[test]
fn a_push_with_files_staged_behind_it_still_clears_its_earlier_refusal() {
    let (mut app, key) = panel();
    let notice = NoticeKey::GitPush(key.clone());
    let refusal = MutationReport::worker_failed(MutationOperation::Push, "fixture refusal");
    for report in [Some(refusal), None] {
        let refused = report.is_some();
        app.begin_mutation(&key, MutationKind::Push, None).unwrap();
        click(&mut app, &key, "a", true);
        settle(&mut app, &key, report);
        settle(&mut app, &key, None);
        assert!(app.source_control_mutations.is_empty());
        assert_eq!(app.notices.has(notice.clone()), refused);
    }
}
