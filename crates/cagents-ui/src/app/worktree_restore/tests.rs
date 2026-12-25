use super::*;
use crate::worktree_deletion::Content;

fn deleted(label: &str) -> Deleted {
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
    let refname = format!("refs/cagents/snapshots/{label}");
    Deleted {
        project: ProjectId::new(),
        repository: "/repo/.git".into(),
        label: label.into(),
        saved: Saved::from_review(&review, Some(refname)).unwrap(),
    }
}

/// One whose snapshot holds only commits it had moved away from.
fn nothing_unsaved(label: &str) -> Deleted {
    let worktree_deletion::Answer::Reviewed(clean) = worktree_deletion::Answer::clean() else {
        unreachable!()
    };
    let mut deleted = deleted(label);
    deleted.saved = Saved::from_review(&clean, deleted.saved.refname.take()).unwrap();
    deleted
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
    let gone: Vec<_> = deleted
        .iter()
        .map(|deleted| worktree_deletion::Gone {
            project: deleted.project,
            label: deleted.label.clone(),
            branch: worktree_deletion::BranchOutcome::Kept,
            snapshot: deleted.saved.refname.clone(),
        })
        .collect();
    let (latest, earlier) = gone.split_last().unwrap();
    let notice = worktree_deletion::report(earlier, latest, &saved(&deleted));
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

    let back = report(&[(nothing_unsaved("a"), Ok(restored(None)))]);
    assert_eq!(back.message.to_string(), "Restored a.");
}

/// Ignored files are in no snapshot, so the result names those that didn't
/// come back, and stays until it is read.
#[test]
fn a_restored_worktree_says_which_ignored_files_are_still_gone() {
    let without = |label: &str, ignored: &str| {
        let mut deleted = deleted(label);
        deleted.saved.ignored = Some(ignored.into());
        deleted
    };
    let one = report(&[(without("a", ".env and node_modules/"), Ok(restored(None)))]);
    assert_eq!(
        one.message,
        "Restored a with the unsaved work, but not its ignored files: .env and node_modules/."
    );
    assert_eq!(one.details, None);
    assert!(one.kept);

    let two = report(&[
        (without("a", ".env"), Ok(restored(None))),
        (deleted("b"), Ok(restored(None))),
    ]);
    assert_eq!(
        two.message,
        "Restored 2 worktrees with the unsaved work, but not their ignored files."
    );
    assert_eq!(
        two.details.as_deref(),
        Some("a: its ignored files didn't come back: .env.")
    );

    // Nothing was left out, so nothing is said of it.
    let whole = report(&[(deleted("a"), Ok(restored(None)))]);
    assert_eq!(whole.message, "Restored a with the unsaved work.");
    assert!(!whole.kept);
}

/// The ignored files are named even if there was no unsaved work to bring back.
#[test]
fn a_restore_without_unsaved_work_still_names_the_ignored_files() {
    let without = |mut deleted: Deleted| {
        deleted.saved.ignored = Some(".env".into());
        (deleted, Ok(restored(None)))
    };
    let one = report(&[without(nothing_unsaved("a"))]);
    assert_eq!(one.message, "Restored a, but not its ignored files: .env.");
    assert!(one.kept);

    let neither = report(&[
        without(nothing_unsaved("a")),
        (nothing_unsaved("b"), Ok(restored(None))),
    ]);
    assert_eq!(
        neither.message,
        "Restored 2 worktrees, but not their ignored files."
    );
    let mixed = report(&[
        without(nothing_unsaved("a")),
        (deleted("b"), Ok(restored(None))),
    ]);
    assert_eq!(
        mixed.message,
        "Restored 2 worktrees with the unsaved work, but not their ignored files."
    );
    assert_eq!(
        mixed.details.as_deref(),
        Some("a: its ignored files didn't come back: .env.")
    );
}

/// A worktree made again and deleted again has the same name, so restoring one
/// leaves the other among those the next report names.
#[test]
fn restoring_one_of_two_namesakes_leaves_the_other_deleted() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let first = deleted("feature");
    let mut second = first.clone();
    second.saved.refname = Some("refs/cagents/snapshots/feature-2".into());
    app.project_ui.deleted = [&first, &second]
        .map(|deleted| worktree_deletion::Gone {
            project: deleted.project,
            label: deleted.label.clone(),
            branch: worktree_deletion::BranchOutcome::Kept,
            snapshot: deleted.saved.refname.clone(),
        })
        .into();
    let id = offer(&mut app, vec![second]).unwrap();
    drop(app.update(Message::WorktreeRestore(Action::Restore(id))));
    let left: Vec<_> = app
        .project_ui
        .deleted
        .iter()
        .map(|gone| gone.snapshot.clone())
        .collect();
    assert_eq!(left, [first.saved.refname]);
}

/// Restore is gone from the status bar once pressed, and the pane in front
/// has the keyboard then, unless the person has gone elsewhere.
#[test]
fn restoring_gives_the_pane_in_front_the_keyboard() {
    use crate::app::tests::Keyboard;
    use keyboard::key::Named;

    for left in [false, true] {
        // Its project gives the sidebar a search to go to.
        let (mut app, _) = crate::app::tests::pull_request_test_app(&[]);
        drop(app.new_native_chat(crate::agent::Provider::Claude, Some("/repo".into())));
        drop(app.workspace.resize_viewport(1600.0));
        let chat = app.workspace.focused().unwrap();
        let id = offer(&mut app, vec![deleted("feature")]).unwrap();
        let entry = app.notices.recent().next().unwrap().id;
        let button = widget::Id::from(format!("row.{}", chrome_ui::notice_restore_id(entry)));
        let mut window = Keyboard::new(&mut app);
        window.press(Named::Shift);
        window.focus(&button);
        if left {
            window.update(Message::FocusProjectSearch);
        }
        let (keyboard, restored) = window.app.restore_offered(id);
        drop(restored);
        window.run_operations(keyboard);
        let expected = if left {
            crate::sidebar::search_focus_id()
        } else {
            window.app.card_keyboard_focus(chat)
        };
        assert_eq!(window.focused(), Some(expected), "left: {left}");
    }
}
