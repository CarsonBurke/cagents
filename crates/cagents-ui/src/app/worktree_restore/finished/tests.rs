use super::*;

fn gone(name: &str, at_unix_ms: u64) -> FinishedDeletion {
    FinishedDeletion {
        project: "/repo/.git".into(),
        path: format!("/worktrees/{name}").into(),
        branch: Some(name.into()),
        snapshot: format!("refs/cagents/finished/{name}"),
        at_unix_ms,
    }
}

fn deletions(gone: &[FinishedDeletion]) -> Deletions {
    gone.iter()
        .map(|one| (one.snapshot.clone(), one.at_unix_ms))
        .collect()
}

/// A window in which the person has seen `seen` to be gone.
fn window(seen: &[FinishedDeletion]) -> Cagents {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.project_ui.finished.known = Some(deletions(seen));
    app
}

fn see_all(app: &mut Cagents) {
    drop(app.acknowledge_notices(None));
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
    let mut app = window(&[gone("old", 5)]);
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
    assert_eq!(app.project_ui.finished.known, Some(deletions(&listed)));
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
    assert_eq!(app.project_ui.finished.known, None);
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
    let mut app = window(&[]);
    list(&mut app, &[gone("feature", 6)]);
    let Some(NoticeKey::WorktreeRestore(offer)) = app.notices.recent().next().unwrap().notice.key
    else {
        panic!("nothing to restore from");
    };
    let deleted = app.project_ui.restorable[&offer].clone();
    assert_eq!(deleted[0].repository, PathBuf::from("/repo/.git"));
    assert_eq!(
        deleted[0].saved.refname.as_deref(),
        Some("refs/cagents/finished/feature")
    );

    drop(app.update(Message::WorktreeRestore(Action::Restore(offer))));
    let seen = Some(deletions(&[gone("feature", 6)]));
    assert_eq!(app.project_ui.finished.known, seen);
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
    // That it is back takes nothing from that.
    list(&mut app, &[]);
    assert_eq!(messages(&app), ["Restored feature."]);
}

/// Neither newer ones of another project nor a clock that was ahead stand in
/// for having seen one.
#[test]
fn each_deletion_is_told_of_until_it_was_seen_itself() {
    let now = unix_ms();
    let mut app = window(&[]);
    // The project of `hidden` can't be read just now.
    let ahead = gone("ahead", now + 90 * DAY_MS);
    list(&mut app, std::slice::from_ref(&ahead));
    see_all(&mut app);
    let hidden = gone("hidden", now - 5 * DAY_MS);
    list(&mut app, &[ahead.clone(), hidden.clone()]);
    assert_eq!(
        messages(&app)[0],
        "Deleted finished worktree hidden. Its branch is kept."
    );
    see_all(&mut app);

    // Nor is one told of again that couldn't be read in between.
    let told = messages(&app);
    list(&mut app, std::slice::from_ref(&ahead));
    list(&mut app, &[ahead, hidden]);
    assert!(
        messages(&app).len() < told.len(),
        "{:?} was told again",
        messages(&app)
    );
}

#[test]
fn only_what_may_be_listed_again_is_remembered() {
    let now = 100 * DAY_MS;
    let seen = [
        gone("old", now - 40 * DAY_MS),
        gone("listed", now - 40 * DAY_MS),
        gone("recent", now - 30 * DAY_MS),
    ];
    let mut finished = Finished {
        known: Some(deletions(&seen)),
        told: Vec::new(),
    };
    let news = finished.news(&deletions(&seen[1..2]), now);
    assert!(news.is_empty());
    assert_eq!(finished.known, Some(deletions(&seen[1..])));
}

/// As from another window, which leaves nothing here to restore.
#[test]
fn a_notice_goes_once_all_it_tells_of_are_back() {
    for seen in [false, true] {
        let mut app = window(&[]);
        let listed = [gone("first", 6), gone("second", 7)];
        list(&mut app, &listed);
        assert!(app.project_ui.finished.is_told());
        if seen {
            see_all(&mut app);
        }
        list(&mut app, &listed[1..]);
        assert_eq!(messages(&app).len(), 1);
        list(&mut app, &[]);
        assert!(messages(&app).is_empty());
        assert!(app.project_ui.restorable.is_empty());
        assert!(!app.project_ui.finished.is_told());
    }
}

#[test]
fn many_are_not_brought_back_in_one_click() {
    let mut listed: Vec<_> = (0..NAMED)
        .map(|index| gone(&format!("w{index}"), 6))
        .collect();
    let mut app = window(&[]);
    list(&mut app, &listed);
    let actions = |app: &Cagents| {
        let entry = app.notices.recent().next().unwrap();
        app.entry_actions(entry)
            .into_iter()
            .map(|action| action.label.into_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(actions(&app), ["Restore all"]);

    listed.push(gone("one more", 7));
    list(&mut app, &listed);
    assert_eq!(
        messages(&app),
        ["Deleted 11 finished worktrees. Their branches are kept."]
    );
    assert_eq!(actions(&app), Vec::<String>::new());
    let entry = app.notices.recent().next().unwrap();
    let details = entry.notice.details.as_deref().unwrap();
    assert!(
        details.contains("cagents work restore SNAPSHOT"),
        "{details}"
    );
}

#[test]
fn a_long_list_is_cut_short() {
    let deleted: Vec<_> = (0..12)
        .map(|index| Deleted {
            project: ProjectId::new(),
            repository: "/repo/.git".into(),
            label: format!("w{index}"),
            saved: Saved::finished(format!("refs/cagents/finished/w{index}")),
        })
        .collect();
    let details = report(&deleted).details.unwrap();
    assert!(details.contains("\nw9\nand 2 more\n"), "{details}");
}
