use super::*;
use crate::worktree_deletion::Content;

fn deleted(label: &str) -> Deleted {
    deleted_holding(label, |_| {})
}

fn deleted_holding(
    label: &str,
    holding: impl FnOnce(&mut crate::worktree_content::Inspection),
) -> Deleted {
    let worktree_deletion::Answer::Reviewed(review) = worktree_deletion::Answer::clean() else {
        unreachable!()
    };
    let mut review = Arc::unwrap_or_clone(review);
    let Content::Inspected(inspection) = &mut review.content else {
        unreachable!()
    };
    inspection.modified = 1;
    inspection.verdict = crate::worktree_content::Verdict::Unsaved {
        uncommitted: true,
        unreachable: false,
        beyond_snapshot: false,
    };
    holding(inspection);
    let refname = format!("refs/cagents/snapshots/{label}");
    Deleted {
        project: ProjectId::new(),
        repository: "/repo/.git".into(),
        label: label.into(),
        saved: Saved::from_review(&review, Some(refname)).unwrap(),
    }
}

fn refused() -> Unrestored {
    Unrestored::Refused("something is there".into())
}

fn restored(note: Option<&str>) -> Restored {
    Restored {
        path: "/repo/feature".into(),
        branch: Some("feature".into()),
        note: note.map(Into::into),
    }
}

/// The notice's buttons, as Notices and the status bar show them.
fn offered(app: &Cagents) -> Vec<String> {
    app.notices
        .recent()
        .next()
        .map(|entry| app.entry_actions(entry))
        .unwrap_or_default()
        .into_iter()
        .map(|action| action.label.into_owned())
        .collect()
}

fn offer(app: &mut Cagents, deleted: Vec<Deleted>) -> Option<uuid::Uuid> {
    let notice =
        worktree_deletion::report(&saved(&deleted), &worktree_deletion::BranchOutcome::Kept);
    let notice = app.offer_worktree_restore(notice, deleted);
    let key = notice.key.clone();
    app.report_notice(notice);
    match key {
        Some(NoticeKey::WorktreeRestore(offer)) => Some(offer),
        _ => None,
    }
}

#[test]
fn each_snapshot_is_asked_for_by_name_and_one_refusal_stops_no_other() {
    let mut lost = deleted("lost");
    lost.saved.refname = None;
    let mut asked = Vec::new();
    let results = restore_each(
        vec![deleted("first"), deleted("second"), lost, deleted("old")],
        |request| {
            assert_eq!(request.project, PathBuf::from("/repo/.git"));
            asked.push(request.snapshot.clone());
            match asked.len() {
                1 => Err(refused()),
                2 => Ok(Some(restored(None))),
                _ => Ok(None),
            }
        },
    );
    assert_eq!(
        asked,
        ["first", "second", "old"].map(|name| format!("refs/cagents/snapshots/{name}"))
    );
    let results: Vec<_> = results.into_iter().map(|(_, result)| result).collect();
    assert_eq!(results[0], Err(refused()));
    assert_eq!(results[1], Ok(restored(None)));
    assert!(results[2].is_err());
    assert_eq!(results[3], Err(Unrestored::Refused(OUTDATED.into())));
}

/// Pressed once it runs once; a refusal leaves the way to try again.
#[test]
fn a_deletion_that_saved_work_can_be_undone_from_its_notice() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let feature = deleted("feature");
    let id = offer(&mut app, vec![feature.clone()]).unwrap();
    assert_eq!(offered(&app), ["Restore"]);

    drop(app.update(Message::WorktreeRestore(Action::Restore(id))));
    assert!(offered(&app).is_empty(), "it is under way");

    drop(app.update(Message::WorktreeRestore(Action::Finished {
        offer: id,
        results: vec![(feature.clone(), Err(refused()))],
    })));
    let entry = app.notices.recent().next().unwrap();
    assert_eq!(
        entry.notice.message.to_string(),
        "Couldn't restore feature."
    );
    let details = entry.notice.details.as_deref().unwrap();
    assert!(details.starts_with("Something is there\n"), "{details}");
    assert!(details.contains("cagents work restore feature"));
    assert_eq!(offered(&app), ["Restore"]);

    drop(app.update(Message::WorktreeRestore(Action::Restore(id))));
    drop(app.update(Message::WorktreeRestore(Action::Finished {
        offer: id,
        results: vec![(feature, Ok(restored(None)))],
    })));
    let entry = app.notices.recent().next().unwrap();
    assert_eq!(
        entry.notice.message.to_string(),
        "Restored feature with the unsaved work."
    );
    assert!(offered(&app).is_empty());
}

/// Each deletion of several reports all of them so far.
#[test]
fn two_notices_never_offer_the_same_worktree() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (first, second) = (deleted("first"), deleted("second"));
    let one = offer(&mut app, vec![first.clone()]).unwrap();
    app.project_ui.saved_work = vec![first.clone(), second.clone()];
    let so_far = app.project_ui.saved_work.clone();
    let both = offer(&mut app, so_far);
    assert_eq!(both, Some(one));
    assert_eq!(app.notices.recent().count(), 1);
    assert_eq!(offered(&app), ["Restore all"]);

    drop(app.update(Message::WorktreeRestore(Action::Restore(one))));
    // One that ends meanwhile offers only what isn't being restored.
    assert!(app.project_ui.saved_work.is_empty());
    let later = offer(&mut app, vec![deleted("later")]).unwrap();
    assert_ne!(later, one);
    drop(app.update(Message::WorktreeRestore(Action::Finished {
        offer: one,
        results: vec![
            (first, Ok(restored(None))),
            (second.clone(), Err(refused())),
        ],
    })));
    assert_eq!(app.project_ui.restorable[&one], [second]);
    assert_eq!(app.project_ui.restorable[&later].len(), 1);
}

/// It may be there by now, and a second try would only be refused.
#[test]
fn a_restore_without_an_answer_is_not_called_a_failure() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let feature = deleted("feature");
    let id = offer(&mut app, vec![feature.clone()]).unwrap();
    drop(app.update(Message::WorktreeRestore(Action::Restore(id))));
    drop(app.update(Message::WorktreeRestore(Action::Finished {
        offer: id,
        results: vec![(feature, Err(Unrestored::Unanswered("timed out".into())))],
    })));
    let entry = app.notices.recent().next().unwrap();
    assert_eq!(
        entry.notice.message.to_string(),
        "No answer came for feature, which may still come back. Look there before you try again."
    );
    assert!(offered(&app).is_empty());
}

#[test]
fn only_a_snapshot_whose_name_is_known_is_offered() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let mut lost = deleted("lost");
    lost.saved.refname = None;
    assert_eq!(offer(&mut app, vec![lost.clone()]), None);
    assert!(offered(&app).is_empty());
    assert!(offer(&mut app, vec![deleted("a"), lost]).is_some());
    assert_eq!(offered(&app), ["Restore"]);
    assert!(offer(&mut app, vec![deleted("a"), deleted("b")]).is_some());
    assert_eq!(offered(&app), ["Restore all"]);
}

#[test]
fn the_report_says_what_came_back_and_what_did_not() {
    let mixed = report(&[
        (deleted("a"), Ok(restored(Some("a has moved on")))),
        (deleted("b"), Err(refused())),
    ]);
    assert_eq!(mixed.message.to_string(), "Restored a, but not b.");
    let details = mixed.details.unwrap();
    assert!(
        details.starts_with("b: Something is there\na: a has moved on.\n"),
        "{details}"
    );
    assert!(!details.contains("work restore a"), "{details}");

    let moved = report(&[(deleted("a"), Ok(restored(Some("a has moved on"))))]);
    assert_eq!(moved.details.as_deref(), Some("a: a has moved on."));
}

/// The deletion said these would be lost; restoring the rest doesn't undo it.
#[test]
fn the_report_names_what_the_snapshot_could_not_hold() {
    let ignoring = |label: &str, path: &str, directory| {
        deleted_holding(label, |inspection| {
            inspection.ignored = vec![crate::worktree_content::IgnoredEntry {
                path: path.into(),
                directory,
            }];
            inspection.ignored_total = 1;
        })
    };
    let back = |deleted| (deleted, Ok(restored(None)));
    let said = |results: &[_]| report(results).message.to_string();
    let env = || ignoring("feature", ".env", false);
    assert_eq!(
        said(&[back(env())]),
        "Restored feature with the unsaved work. Ignored files weren't kept: .env."
    );
    assert_eq!(
        said(&[
            back(env()),
            back(ignoring("b", "notes.txt", false)),
            back(deleted("c")),
        ]),
        "Restored 3 worktrees with the unsaved work. Ignored files weren't kept."
    );
    assert_eq!(
        said(&[back(env()), (deleted("b"), Err(refused()))]),
        "Restored feature, but not b. Ignored files weren't kept: .env."
    );
    // What didn't come back lost nothing yet, and tools fill this one again.
    assert_eq!(
        said(&[
            back(ignoring("a", "node_modules", true)),
            (env(), Err(refused())),
        ]),
        "Restored a, but not feature."
    );
    let nesting = |label| {
        deleted_holding(label, |inspection| {
            inspection.nested = vec!["vendor/".into()];
            inspection.filtered = vec!["plot.ipynb".into()];
        })
    };
    assert_eq!(
        said(&[back(nesting("feature"))]),
        "Restored feature with the unsaved work. The Git repository inside feature, vendor/, wasn't \
         kept. Git doesn't store all of plot.ipynb. What it leaves out wasn't kept."
    );
    // The repository is in the one that came back, not the one just named.
    assert_eq!(
        said(&[back(nesting("feature")), (deleted("b"), Err(refused()))]),
        "Restored feature, but not b. The Git repository inside feature, vendor/, wasn't kept. \
         Git doesn't store all of plot.ipynb. What it leaves out wasn't kept."
    );
    assert_eq!(
        said(&[
            back(nesting("feature")),
            back(nesting("b")),
            (deleted("c"), Err(refused())),
        ]),
        "Restored 2 worktrees, but not c. Git repositories inside the restored worktrees weren't \
         kept. Some files came back incomplete, because Git doesn't store all of them."
    );

    // What is lost for good waits to be read.
    let stays = |deleted| {
        let mut log = NoticeLog::default();
        log.record_at(report(&[back(deleted)]), std::time::Instant::now());
        log.next_expiry().is_none()
    };
    assert!(stays(env()));
    assert!(!stays(deleted("feature")));
}
