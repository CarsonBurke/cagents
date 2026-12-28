use super::*;
use crate::repository::{DiscardRequest, Discarded, KeptDiscards, MutationOutcome, SavedDiscard};
use std::cell::RefCell;

/// The connection that lost the answer is often still down just afterwards.
#[test]
fn a_lost_discard_is_looked_for_until_the_worktree_answers() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.sidebar_model = sidebar::test_support::panel_model();
    app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
    let key = app.sidebar_state.active_worktree().unwrap().clone();
    app.active_workspace = Some(key.canonical_path.clone());
    let operation = app
        .begin_mutation(&key, MutationKind::Discard, None)
        .unwrap();
    let lost = LostDiscard {
        before: HashSet::new(),
        selected: [path("a.rs")].into(),
        problem: None,
    };
    drop(app.update(Message::SourceControlDiscarded {
        key: key.clone(),
        operation,
        report: mutation_report(
            MutationOperation::Discard,
            Err("the connection closed".to_owned()),
        ),
        undo: Err(Box::new(lost)),
    }));
    let source = |app: &Cagents| app.source_control_model(&key).unwrap().error.clone();
    let problem = source(&app).expect("the discard is reported as failed");
    let lost = app.lost_discards[&key].clone();
    assert_eq!(lost[0].problem.as_ref(), Some(&problem));
    let waits = |app: &Cagents| app.lost_discards.contains_key(&key);
    let read = |app: &mut Cagents, result| {
        drop(app.update(Message::SourceControlLoaded {
            key: key.clone(),
            request: app.refresh_ui.source_generation,
            result,
        }));
    };
    let answers = || {
        Ok(source_control_ui::source_control_read(
            key.clone(),
            None,
            sidebar::test_support::snapshot(),
            None,
            FileTree::Deferred,
        ))
    };
    read(&mut app, Err("the device is unreachable".into()));
    assert!(waits(&app));
    read(&mut app, answers());
    assert!(!waits(&app), "it was asked for");

    let found = |app: &mut Cagents, result| {
        drop(app.update(Message::LostDiscardsRead {
            key: key.clone(),
            lost: lost.clone(),
            result,
        }));
    };
    found(&mut app, Err("the connection closed again".into()));
    assert!(waits(&app));
    assert!(app.sidebar_state.discard_undo(&key).is_none());
    read(&mut app, answers());
    let kept = saved("1", &["a.rs"]);
    app.source_control_model_mut(&key)
        .unwrap()
        .set_error(Some(problem));
    found(&mut app, Ok(vec![kept.clone()]));
    assert_eq!(app.sidebar_state.discard_undo(&key), Some(&kept));
    assert_eq!(source(&app), None, "it did discard them");
    assert!(!waits(&app));
}

/// Only the store beside the worktree remembers a discard once the window
/// that made it has closed.
#[test]
fn a_new_window_looks_for_the_discards_a_worktree_kept() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.sidebar_model = sidebar::test_support::panel_model();
    app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
    let key = app.sidebar_state.active_worktree().unwrap().clone();
    app.active_workspace = Some(key.canonical_path.clone());
    let asked = |app: &Cagents| app.kept_discards_asked.contains(&key);
    let read = |app: &mut Cagents, result| {
        drop(app.update(Message::SourceControlLoaded {
            key: key.clone(),
            request: app.refresh_ui.source_generation,
            result,
        }));
    };
    let changed = || {
        Ok(source_control_ui::source_control_read(
            key.clone(),
            None,
            sidebar::test_support::snapshot(),
            None,
            FileTree::Deferred,
        ))
    };
    let answered = |app: &mut Cagents, result| {
        drop(app.update(Message::KeptDiscardsRead {
            key: key.clone(),
            result,
        }));
    };
    read(&mut app, Err("the device is unreachable".into()));
    assert!(!asked(&app));
    read(&mut app, changed());
    assert!(asked(&app));

    answered(&mut app, Err("the connection closed".into()));
    assert!(!asked(&app), "the next read asks again");
    read(&mut app, changed());
    let refusal = format!("{}: unknown variant", crate::repository::UNREADABLE_REQUEST);
    answered(&mut app, Err(refusal));
    assert!(asked(&app), "an older device is asked once");

    let kept = saved("1", &["a.rs"]);
    answered(
        &mut app,
        Ok(KeptDiscards {
            undoable: vec![kept.clone()],
            stranded: Vec::new(),
        }),
    );
    assert_eq!(app.sidebar_state.discard_undo(&key), Some(&kept));
}

fn path(name: &str) -> RepoPath {
    RepoPath::parse(name).unwrap()
}

fn saved(recovery: &str, names: &[&str]) -> SavedDiscard {
    SavedDiscard {
        recovery: recovery.into(),
        paths: names.iter().copied().map(path).collect(),
        conflict: false,
    }
}

/// Discards `a.rs` and `new.rs` with the answers given in order, and returns
/// what came of it with how many requests were sent.
fn discard(
    answers: Vec<Result<RepositoryReply, String>>,
) -> (
    Result<MutationOutcome, String>,
    Result<Option<SavedDiscard>, LostDiscard>,
    usize,
) {
    let answers = RefCell::new(answers.into_iter());
    let asked = RefCell::new(Vec::new());
    let request = DiscardRequest {
        worktree: "/project".into(),
        tracked: vec![crate::repository::PathSelection {
            path: path("a.rs"),
            old_path: None,
        }],
        untracked: vec![path("new.rs")],
        confirmed: true,
    };
    let (outcome, undo) = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(discard_undoably(request.clone(), |sent| {
            asked.borrow_mut().push(sent);
            std::future::ready(answers.borrow_mut().next().expect("another request"))
        }));
    let asked = asked.into_inner();
    let expected = [
        RepositoryRequest::SavedDiscards {
            worktree: "/project".into(),
        },
        RepositoryRequest::DiscardUndoably(request),
    ];
    assert_eq!(asked, expected[..asked.len()]);
    (outcome, undo, asked.len())
}

fn listed(saved: &[SavedDiscard]) -> Result<RepositoryReply, String> {
    Ok(RepositoryReply::SavedDiscards(saved.to_vec()))
}

#[test]
fn an_older_device_is_not_asked_to_discard() {
    let refusal = format!("{}: unknown variant", crate::repository::UNREADABLE_REQUEST);
    let (outcome, undo, asked) = discard(vec![Err(refusal)]);
    assert_eq!(outcome, Err(UPDATE_TO_DISCARD.to_owned()));
    assert_eq!(undo, Ok(None));
    assert_eq!(asked, 1);
}

#[test]
fn a_finished_discard_offers_what_it_saved() {
    let applied = MutationOutcome::Applied {
        paths: vec![path("a.rs")],
    };
    let (outcome, undo, asked) = discard(vec![
        listed(&[]),
        Ok(RepositoryReply::Discarded(Discarded {
            outcome: applied.clone(),
            recovery: Some("2".into()),
            conflict: false,
        })),
    ]);
    assert_eq!(outcome, Ok(applied));
    assert_eq!(undo, Ok(Some(saved("2", &["a.rs"]))));
    assert_eq!(asked, 2);
}

/// Restoring an earlier discard of the same files would put back older work.
#[test]
fn a_lost_answer_offers_only_what_that_discard_saved() {
    let lost = || Err("the connection closed".to_owned());
    let earlier = saved("1", &["a.rs"]);
    let (outcome, undo, _) = discard(vec![listed(&[earlier.clone()]), lost()]);
    assert_eq!(outcome, Err("the connection closed".to_owned()));
    let discard_lost = undo.unwrap_err();
    // It never ran.
    assert_eq!(discard_lost.find(&[earlier.clone()]), None);
    let this = saved("2", &["a.rs", "new.rs"]);
    let find = |saved: &[&SavedDiscard]| {
        discard_lost.find(&saved.iter().copied().cloned().collect::<Vec<_>>())
    };
    assert_eq!(find(&[&this, &earlier]), Some(this.clone()));
    // The same files, discarded again before it was found.
    let later = saved("4", &["a.rs", "new.rs"]);
    assert_eq!(find(&[&later, &this, &earlier]), Some(this.clone()));
    // Another window's, of other files.
    let other = saved("3", &["a.rs", "elsewhere.rs"]);
    assert_eq!(find(&[&other, &this]), Some(this.clone()));
    // A full list left this one out before.
    let oldest = saved("0", &["a.rs"]);
    assert_eq!(find(&[&earlier, &oldest]), None);

    // Without knowing what was there before, none can be told to be this one's.
    let (_, undo, asked) = discard(vec![lost(), lost()]);
    assert_eq!(undo, Ok(None));
    assert_eq!(asked, 2);
}

/// Aborting with edits beyond the operation offers a Restore action on the
/// post-abort notice, locks the worktree against concurrent Git mutations
/// while restoring, keeps the offer if restoring fails, and clears it once
/// restoring succeeds.
#[test]
fn aborting_with_saved_changes_offers_restore_in_the_notice() {
    use crate::repository::{InProgressOperation, MutationFailure, OperationKind};
    use crate::worktree_content::Snapshot;

    let mut app = super::super::tests::context_inspector_test_app(false);
    app.sidebar_model = sidebar::test_support::panel_model();
    app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
    let key = app.sidebar_state.active_worktree().unwrap().clone();
    app.active_workspace = Some(key.canonical_path.clone());
    app.sidebar_model.source_control.as_mut().unwrap().operation = Some(InProgressOperation {
        kind: OperationKind::Rebase,
        pending_commit: false,
        sequence: true,
        subject: None,
        progress: None,
        message: None,
        extra_changed_files: 2,
    });
    app.notices.clear();

    let operation = app.begin_mutation(&key, MutationKind::Abort, None).unwrap();
    let snapshot = Snapshot {
        refname: "refs/cagents/snapshots/1000-abcdef123456".into(),
        oid: "1".repeat(40),
    };
    drop(app.update(Message::SourceControlAborted {
        key: key.clone(),
        operation,
        kind: OperationKind::Rebase,
        report: None,
        snapshot: Some(snapshot.clone()),
        restorable_files: 2,
        conflicted: Vec::new(),
    }));

    let (message, actions, _) = app.notice_row_says().expect("post-abort notice");
    assert!(message.contains("Aborted the rebase"), "{message}");
    assert!(message.contains("2 files"), "{message}");
    assert_eq!(actions, vec!["Restore".to_owned()]);
    let entry = app.notices.recent().next().expect("logged abort notice");
    assert!(
        entry
            .notice
            .details
            .as_deref()
            .is_some_and(|details| details.contains(&snapshot.refname)),
        "{:?}",
        entry.notice.details
    );
    let Some(NoticeKey::AbortRestore(offer)) = entry.notice.key else {
        panic!(
            "expected AbortRestore notice key, got {:?}",
            entry.notice.key
        );
    };
    let offered = app
        .abort_restores
        .get(&offer)
        .expect("abort restore offer registered")
        .clone();
    assert_eq!(offered.snapshot, snapshot);

    // Pressing Restore takes the offer off the map and holds the worktree's
    // mutation slot so concurrent Git commands cannot race against it.
    drop(app.update(Message::RestoreAbortSnapshot(offer)));
    assert!(!app.abort_restores.contains_key(&offer));
    let restore_op = app
        .source_control_mutations
        .get(&key.canonical_path)
        .expect("restore holds the worktree mutation slot")
        .id;
    assert!(
        app.begin_mutation(&key, MutationKind::Stage, None)
            .is_none()
    );

    // A refused restore releases the mutation slot and keeps the offer available.
    drop(app.update(Message::AbortSnapshotRestored {
        offer,
        operation: restore_op,
        data: Box::new(offered.clone()),
        result: Ok(MutationOutcome::NotApplied {
            failure: MutationFailure::Rejected {
                reason: "a conflict stands in the way".into(),
            },
        }),
    }));
    assert!(
        !app.source_control_mutations
            .contains_key(&key.canonical_path)
    );
    assert!(app.abort_restores.contains_key(&offer));
    let (failed_message, failed_actions, _) = app.notice_row_says().expect("failure notice");
    assert!(
        failed_message.contains("Couldn't restore"),
        "{failed_message}"
    );
    assert_eq!(failed_actions, vec!["Restore".to_owned()]);

    // One that ended without an answer may have written files, so the worktree
    // is read again too.
    drop(app.update(Message::RestoreAbortSnapshot(offer)));
    let restore_op = app
        .source_control_mutations
        .get(&key.canonical_path)
        .expect("another restore holds the worktree mutation slot")
        .id;
    let refresh = app.update(Message::AbortSnapshotRestored {
        offer,
        operation: restore_op,
        data: Box::new(offered.clone()),
        result: Err("the connection closed".into()),
    });
    assert!(refresh.units() > 0);
    assert!(app.abort_restores.contains_key(&offer));

    // A clean restore releases the slot, settles the notice, and drops Restore.
    drop(app.update(Message::RestoreAbortSnapshot(offer)));
    let restore_op = app
        .source_control_mutations
        .get(&key.canonical_path)
        .expect("second restore holds the worktree mutation slot")
        .id;
    drop(app.update(Message::AbortSnapshotRestored {
        offer,
        operation: restore_op,
        data: Box::new(offered),
        result: Ok(MutationOutcome::Applied {
            paths: vec![path("a.rs")],
        }),
    }));
    assert!(
        !app.source_control_mutations
            .contains_key(&key.canonical_path)
    );
    assert!(!app.abort_restores.contains_key(&offer));
    let (done_message, done_actions, _) = app.notice_row_says().expect("success notice");
    assert!(done_message.contains("Restored"), "{done_message}");
    assert!(done_actions.is_empty(), "{done_actions:?}");
}

/// An abort that may have stopped halfway can have discarded the edits, so the
/// saved ones are offered beside the failure.
#[test]
fn an_abort_that_may_not_have_finished_still_offers_restore() {
    use crate::repository::{MutationFailure, OperationKind};
    use crate::worktree_content::Snapshot;

    let mut app = super::super::tests::context_inspector_test_app(false);
    app.sidebar_model = sidebar::test_support::panel_model();
    app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
    let key = app.sidebar_state.active_worktree().unwrap().clone();
    app.active_workspace = Some(key.canonical_path.clone());
    app.notices.clear();

    let operation = app.begin_mutation(&key, MutationKind::Abort, None).unwrap();
    let report = mutation_report(
        MutationOperation::Abort(Some(OperationKind::Rebase)),
        Ok(MutationOutcome::OutcomeUnknown {
            failure: MutationFailure::Rejected {
                reason: "timed out".into(),
            },
        }),
    );
    assert!(report.is_some());
    drop(app.update(Message::SourceControlAborted {
        key,
        operation,
        kind: OperationKind::Rebase,
        report,
        snapshot: Some(Snapshot {
            refname: "refs/cagents/snapshots/1002-abcdef123456".into(),
            oid: "3".repeat(40),
        }),
        restorable_files: 1,
        conflicted: Vec::new(),
    }));

    let (message, actions, _) = app.notice_row_says().expect("notice");
    assert!(message.contains("may not have finished"), "{message}");
    assert!(message.contains("1 file "), "{message}");
    assert_eq!(actions, vec!["Restore".to_owned()]);
}

/// Files that were still in conflict are named with a way to read them, and
/// Restore is offered only when there is something else to put back.
#[test]
fn an_abort_names_the_conflicted_files_it_saved() {
    use crate::repository::OperationKind;
    use crate::worktree_content::Snapshot;

    for (restorable_files, says, offered) in [
        (0, "Your conflicted version of 1 file is saved.", vec![]),
        (
            2,
            "Your changes in 2 files are saved.",
            vec!["Restore".to_owned()],
        ),
    ] {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.sidebar_model = sidebar::test_support::panel_model();
        app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
        let key = app.sidebar_state.active_worktree().unwrap().clone();
        app.active_workspace = Some(key.canonical_path.clone());
        app.notices.clear();
        let operation = app.begin_mutation(&key, MutationKind::Abort, None).unwrap();
        drop(app.update(Message::SourceControlAborted {
            key,
            operation,
            kind: OperationKind::Merge,
            report: None,
            snapshot: Some(Snapshot {
                refname: "refs/cagents/snapshots/1003-abcdef123456".into(),
                oid: "4".repeat(40),
            }),
            restorable_files,
            conflicted: vec![path("a.rs")],
        }));

        let (message, actions, _) = app.notice_row_says().expect("notice");
        assert!(message.contains(says), "{message}");
        assert_eq!(actions, offered);
        let entry = app.notices.recent().next().expect("logged abort notice");
        let details = entry.notice.details.as_deref().unwrap_or_default();
        assert!(
            details.contains("git show 'refs/cagents/snapshots/1003-abcdef123456:a.rs'"),
            "{details}"
        );
    }
}

/// Aborting with no edits beyond the operation's own keeps the plain abort
/// confirmation notice without an empty Restore button. What was saved all the
/// same is named in the details.
#[test]
fn aborting_without_extra_changes_omits_restore_action() {
    use crate::repository::{InProgressOperation, OperationKind};
    use crate::worktree_content::Snapshot;

    let mut app = super::super::tests::context_inspector_test_app(false);
    app.sidebar_model = sidebar::test_support::panel_model();
    app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
    let key = app.sidebar_state.active_worktree().unwrap().clone();
    app.active_workspace = Some(key.canonical_path.clone());
    app.sidebar_model.source_control.as_mut().unwrap().operation = Some(InProgressOperation {
        kind: OperationKind::Merge,
        pending_commit: true,
        sequence: false,
        subject: None,
        progress: None,
        message: None,
        extra_changed_files: 0,
    });
    app.notices.clear();

    let operation = app.begin_mutation(&key, MutationKind::Abort, None).unwrap();
    drop(app.update(Message::SourceControlAborted {
        key,
        operation,
        kind: OperationKind::Merge,
        report: None,
        snapshot: Some(Snapshot {
            refname: "refs/cagents/snapshots/1004-abcdef123456".into(),
            oid: "5".repeat(40),
        }),
        restorable_files: 0,
        conflicted: Vec::new(),
    }));

    let (message, actions, _) = app.notice_row_says().expect("post-abort notice");
    assert_eq!(message, "Aborted the merge");
    assert!(actions.is_empty(), "{actions:?}");
    let entry = app.notices.recent().next().expect("logged abort notice");
    let details = entry.notice.details.as_deref().unwrap_or_default();
    assert!(
        details.contains("refs/cagents/snapshots/1004-abcdef123456"),
        "{details}"
    );
    assert!(app.abort_restores.is_empty());
}
