use super::*;

fn gone(name: &str, at_unix_ms: u64) -> FinishedDeletion {
    FinishedDeletion {
        project: "/repo/.git".into(),
        path: format!("/worktrees/{name}").into(),
        branch: Some(name.into()),
        snapshot: format!("refs/cagents/snapshots/{name}"),
        at_unix_ms,
    }
}

/// A window that has seen what was deleted before `seen_ms`.
fn window(seen_ms: u64) -> Cagents {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.project_ui.finished.seen_ms = Some(seen_ms);
    app
}

fn list(app: &mut Cagents, listed: &[FinishedDeletion]) {
    drop(app.update(Message::WorktreeRestore(Action::Listed(Some(
        listed.to_vec(),
    )))));
}

fn messages(app: &Cagents) -> Vec<String> {
    app.notices
        .recent()
        .map(|entry| entry.notice.message.clone())
        .collect()
}

#[test]
fn finished_worktrees_are_told_of_once() {
    let mut app = window(5);
    let mut listed = vec![gone("old", 5), gone("first", 6)];
    list(&mut app, &listed);
    assert_eq!(
        messages(&app),
        ["Deleted finished worktree first. Its branch is kept."]
    );
    let entry = app.notices.recent().next().unwrap();
    assert!(entry.notice.kept);
    let details = entry.notice.details.as_deref().unwrap();
    assert!(details.contains("everything but ignored files"));
    assert_eq!(app.entry_actions(entry)[0].label, "Restore");

    // Until it is seen, the next one joins it.
    listed.push(gone("second", 7));
    list(&mut app, &listed);
    list(&mut app, &listed);
    assert_eq!(
        messages(&app),
        ["Deleted 2 finished worktrees. Their branches are kept."]
    );
    let entry = app.notices.recent().next().unwrap();
    assert_eq!(entry.repeats, 1);
    let details = entry.notice.details.as_deref().unwrap();
    assert!(details.starts_with("first\nsecond\n"), "{details}");
    assert!(details.contains("cagents work snapshots"));
    assert_eq!(app.entry_actions(entry)[0].label, "Restore all");

    let entry = entry.id;
    drop(app.acknowledge_notices(Some(entry)));
    assert_eq!(app.project_ui.finished.seen_ms, Some(7));
    list(&mut app, &listed);
    assert_eq!(messages(&app).len(), 1);

    // What goes after that is told apart from what was seen.
    listed.push(gone("third", 8));
    list(&mut app, &listed);
    assert_eq!(
        messages(&app),
        [
            "Deleted finished worktree third. Its branch is kept.",
            "Deleted 2 finished worktrees. Their branches are kept.",
        ]
    );
}

/// What went before the window was there isn't news in it, and a daemon that
/// can't say has said nothing.
#[test]
fn a_new_window_starts_from_what_is_already_gone() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    drop(app.update(Message::WorktreeRestore(Action::Listed(None))));
    assert_eq!(app.project_ui.finished.seen_ms, None);
    list(&mut app, &[gone("old", 5)]);
    assert!(messages(&app).is_empty());
    list(&mut app, &[gone("old", 5), gone("new", 6)]);
    assert_eq!(
        messages(&app),
        ["Deleted finished worktree new. Its branch is kept."]
    );

    let mut app = crate::app::tests::context_inspector_test_app(false);
    list(&mut app, &[]);
    list(&mut app, &[gone("first", 6)]);
    assert_eq!(messages(&app).len(), 1, "nothing had gone before it");
}

#[test]
fn restoring_a_finished_worktree_reads_its_notice() {
    let mut app = window(5);
    list(&mut app, &[gone("feature", 6)]);
    let Some(NoticeKey::WorktreeRestore(offer)) = app.notices.recent().next().unwrap().notice.key
    else {
        panic!("nothing to restore from");
    };
    let deleted = app.project_ui.restorable[&offer].clone();
    assert_eq!(deleted[0].repository, PathBuf::from("/repo/.git"));
    assert_eq!(
        deleted[0].saved.refname.as_deref(),
        Some("refs/cagents/snapshots/feature")
    );

    drop(app.update(Message::WorktreeRestore(Action::Restore(offer))));
    assert_eq!(app.project_ui.finished.seen_ms, Some(6));
    let restored = Restored {
        path: "/worktrees/feature".into(),
        branch: Some("feature".into()),
        note: None,
    };
    drop(app.update(Message::WorktreeRestore(Action::Finished {
        offer,
        results: vec![(deleted[0].clone(), Ok(restored))],
    })));
    assert_eq!(messages(&app), ["Restored feature."]);
}

#[test]
fn a_long_list_is_cut_short() {
    let deleted: Vec<_> = (0..12)
        .map(|index| Deleted {
            project: ProjectId::new(),
            repository: "/repo/.git".into(),
            label: format!("w{index}"),
            saved: Saved::finished(format!("refs/cagents/snapshots/w{index}")),
        })
        .collect();
    let details = report(&deleted).details.unwrap();
    assert!(details.contains("\nw9\nand 2 more\n"), "{details}");
}
