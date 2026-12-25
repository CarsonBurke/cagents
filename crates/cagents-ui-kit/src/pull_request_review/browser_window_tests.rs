use super::*;
#[test]
fn loaded_pr_window_is_bounded_and_reaches_the_end() {
    let row = design::PULL_REQUEST_BROWSER_ROW_HEIGHT;
    let window = BROWSER_ROWS.built(5000.0 * row, BROWSER_VIEW, 10_000);
    // A view's worth either side of the view.
    assert!(
        window.len() as f32 <= 3.0 * BROWSER_VIEW / row + 2.0,
        "{window:?}"
    );
    assert!(window.contains(&5000));
    assert_eq!(
        BROWSER_ROWS.built(f32::MAX, BROWSER_VIEW, 10_000).end,
        10_000
    );
    assert!(BROWSER_ROWS.built(10.0, BROWSER_VIEW, 0).is_empty());
}

/// Which pull request a step from the one opened last goes to.
#[test]
fn a_step_opens_the_neighbor_in_the_list_as_it_is_filtered() {
    let (mut state, _) = test_support::state();
    test_support::list(&mut state, &[90, 70, 50, 30]);
    let to = |state: &State, forward| match state.step(forward) {
        Step::Open(number) => Some(number),
        Step::End => None,
        other => panic!("{other:?}"),
    };
    assert_eq!(to(&state, true), Some(90), "nothing was opened yet");

    state.last_opened = Some(70);
    assert_eq!(to(&state, true), Some(50));
    assert_eq!(to(&state, false), Some(90));

    // Merged, it left the list, but not its place in it.
    state.last_opened = Some(60);
    assert_eq!(to(&state, true), Some(50));
    assert_eq!(to(&state, false), Some(70));

    state.last_opened = Some(90);
    assert_eq!(to(&state, false), None);
    state.last_opened = Some(30);
    assert_eq!(to(&state, true), None);
    state.list_cursor = Some("next".into());
    assert!(matches!(state.step(true), Step::More));
    assert_eq!(to(&state, false), Some(50));

    // A search narrows what it steps through.
    state.last_opened = Some(90);
    drop(state.update(Action::BrowserQuery("#30".into())));
    assert_eq!(to(&state, true), Some(30));
    drop(state.update(Action::BrowserQuery("#4".into())));
    assert_eq!(state.step(true), Step::Empty);
}

/// What a step says that opens nothing is so.
#[test]
fn a_step_that_opens_nothing_says_why() {
    let (mut state, _) = test_support::state();
    test_support::list(&mut state, &[90]);
    state.last_opened = Some(90);
    let says = |state: &State, forward| state.stopped(state.step(forward), forward);
    assert_eq!(
        says(&state, true),
        "That’s the last pull request in the list."
    );
    assert_eq!(
        says(&state, false),
        "That’s the first pull request in the list."
    );

    state.list = ListState::Ready(Vec::new());
    assert_eq!(says(&state, true), "The list has no other pull request.");
    state.list_request.loading = true;
    let loading = "Loading pull requests. Try again in a moment.";
    assert_eq!(says(&state, false), loading);
    test_support::list(&mut state, &[90]);
    state.list_cursor = Some("next".into());
    assert_eq!(says(&state, true), loading);
    state.list_request.loading = false;
    state.list_request.error = Some("GitHub didn’t answer.".into());
    assert_eq!(
        says(&state, true),
        "Couldn’t list more pull requests. GitHub didn’t answer."
    );
}

/// Closing a pull request, or failing to open one, goes back to its row.
#[test]
fn the_list_comes_back_at_the_pull_request_that_was_open() {
    let (mut state, _) = test_support::state();
    test_support::list(&mut state, &(1..=100).rev().collect::<Vec<_>>());
    let shows = |state: &State, number: u64| {
        let top = (100 - number) as f32 * design::PULL_REQUEST_BROWSER_ROW_HEIGHT;
        let offset = state.browser_viewport.current();
        offset <= top && top < offset + BROWSER_VIEW
    };
    drop(state.open(test_support::target(20)));
    assert!(shows(&state, 100), "nothing moves a list that is covered");
    drop(state.update(Action::Close));
    assert!(shows(&state, 20));
    assert_eq!(state.last_opened, Some(20));

    // A row in view is left where it is.
    let offset = state.browser_viewport.current();
    drop(state.open(test_support::target(21)));
    drop(state.update(Action::Close));
    assert_eq!(state.browser_viewport.current(), offset);

    let target = test_support::target(21);
    state.source = Some(ReviewSource {
        repository: target.repository,
        worktree: target.worktree,
    });
    drop(state.open_number(60));
    drop(state.update(Action::TargetLoaded {
        generation: state.generation,
        number: 60,
        result: Err("gone".into()),
    }));
    assert!(shows(&state, 60));
}

#[test]
fn browser_rows_surface_review_verdicts_conflicts_and_draft_state() {
    use crate::github::{GitHubActor, PullRequestCheckRollup, RemoteValue};

    let read_at = 1_000;
    let holds = Holds::at(read_at + 100, Some(read_at));
    let expired_at = WorktreePullRequestState::Open.holds_until(Some(read_at));
    let expired = Holds::at(expired_at, Some(read_at));

    let passing_pr = |number: u64| {
        let mut pr = test_support::pull_request(number);
        pr.author = Some(GitHubActor {
            login: "alice".into(),
            name: None,
            is_bot: false,
        });
        pr.status_check_rollup = Some(vec![PullRequestCheckRollup::StatusContext {
            context: "CI".into(),
            state: RemoteValue("SUCCESS".into()),
            target_url: None,
            created_at: None,
        }]);
        pr
    };

    let row_caption = |pr: &PullRequest, holds: RowHolds, request: Option<&str>| {
        tests::element_texts(browser_row(pr, holds, request, false, false))
            .into_iter()
            .find(|text| text.starts_with(&format!("#{}", pr.number)))
            .expect("browser row caption")
    };
    let caption = |pr: &PullRequest, holds: Holds, request: Option<&str>| {
        let holds = RowHolds {
            state: holds,
            evidence: holds,
            checks: holds,
            request: holds,
        };
        row_caption(pr, holds, request)
    };

    // Approved PR surfaces Approved alongside passing checks.
    let mut approved = passing_pr(55);
    approved.review_decision = Some(RemoteValue("APPROVED".into()));
    assert_eq!(
        caption(&approved, holds, None),
        "#55 · alice · Approved · Checks passing"
    );
    // Checks read earlier than the listing lapse alone.
    let checks_lapsed = RowHolds {
        checks: expired,
        ..RowHolds::default()
    };
    assert_eq!(
        row_caption(&approved, checks_lapsed, None),
        "#55 · alice · Approved"
    );

    // Changes requested PR surfaces Changes requested.
    let mut changes_requested = passing_pr(54);
    changes_requested.review_decision = Some(RemoteValue("CHANGES_REQUESTED".into()));
    assert_eq!(
        caption(&changes_requested, holds, None),
        "#54 · alice · Changes requested · Checks passing"
    );

    // Conflicting PR surfaces Conflicts ahead of review verdict and checks.
    let mut conflicting = passing_pr(53);
    conflicting.mergeable = Some(RemoteValue("CONFLICTING".into()));
    conflicting.review_decision = Some(RemoteValue("APPROVED".into()));
    assert_eq!(
        caption(&conflicting, holds, None),
        "#53 · alice · Conflicts · Approved · Checks passing"
    );

    // DIRTY merge_state_status also surfaces Conflicts when mergeable is unset.
    let mut dirty = passing_pr(52);
    dirty.merge_state_status = Some(RemoteValue("DIRTY".into()));
    assert_eq!(
        caption(&dirty, holds, None),
        "#52 · alice · Conflicts · Checks passing"
    );

    // Review required PR surfaces Review required, unless a viewer-specific
    // review request label already says so.
    let mut needs_review = passing_pr(51);
    needs_review.review_decision = Some(RemoteValue("REVIEW_REQUIRED".into()));
    assert_eq!(
        caption(&needs_review, holds, None),
        "#51 · alice · Review required · Checks passing"
    );
    assert_eq!(
        caption(&needs_review, holds, Some("Needs your review")),
        "#51 · alice · Needs your review · Checks passing"
    );

    // Draft PR surfaces Draft clearly.
    let mut draft = passing_pr(50);
    draft.is_draft = true;
    assert_eq!(
        caption(&draft, holds, None),
        "#50 · alice · Draft · Checks passing"
    );

    // Plain open PR without review decision, conflicts, or draft stays compact.
    let plain = passing_pr(49);
    assert_eq!(caption(&plain, holds, None), "#49 · alice · Checks passing");

    // Expired holds drop conflicts, review verdict, draft state, and checks.
    assert_eq!(caption(&conflicting, expired, None), "#53 · alice");
    assert_eq!(caption(&draft, expired, None), "#50 · alice");

    // Terminal states suppress all open-only indicators even when stale fields remain.
    for (number, state_name) in [(48, "MERGED"), (47, "CLOSED")] {
        let mut terminal = passing_pr(number);
        terminal.state = RemoteValue(state_name.into());
        terminal.is_draft = true;
        terminal.mergeable = Some(RemoteValue("CONFLICTING".into()));
        terminal.merge_state_status = Some(RemoteValue("DIRTY".into()));
        terminal.review_decision = Some(RemoteValue("REVIEW_REQUIRED".into()));
        assert_eq!(
            caption(&terminal, holds, Some("Needs your review")),
            format!("#{number} · alice")
        );
    }

    // A row with only review/conflict evidence (no checks) still schedules a
    // lapse at its browser read time even if lifecycle confirmation is newer.
    let mut review_only = test_support::pull_request(60);
    review_only.review_decision = Some(RemoteValue("APPROVED".into()));
    let mut listed = ListedPullRequest::new(review_only, read_at, None);
    assert!(listed.extend_confirmed_at(read_at + 10_000));
    assert_eq!(listed.lapses_at(read_at + 100), Some(expired_at));
}

#[test]
fn closing_review_clears_selected_browser_row_highlight() {
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};

    let selected_rows = |state: &State| -> Vec<String> {
        let mut element = state.browser(false);
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(320.0, 600.0)),
        );
        let nodes =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        nodes
            .root()
            .iter()
            .chain(nodes.children())
            .filter(|entry| entry.node().is_selected() == Some(true))
            .filter_map(|entry| entry.node().label().map(str::to_owned))
            .collect()
    };

    let (mut state, _) = test_support::state();
    let target = test_support::target(41);
    drop(state.set_source(Some(ReviewSource {
        repository: target.repository.clone(),
        worktree: target.worktree.clone(),
    })));
    test_support::list(&mut state, &[42, 41]);

    assert!(selected_rows(&state).is_empty());

    drop(state.open(target));
    let open_selected = selected_rows(&state);
    assert_eq!(open_selected.len(), 1, "{open_selected:?}");
    assert!(
        open_selected[0].starts_with("Review pull request #41 "),
        "{open_selected:?}"
    );

    drop(state.update(Action::Close));
    assert!(!state.is_open());
    assert_eq!(state.last_opened, Some(41));
    assert!(
        selected_rows(&state).is_empty(),
        "closing review must clear browser row selection: {:?}",
        selected_rows(&state)
    );

    // Opening by number selects the row while loading and clears it on failure.
    drop(state.open_number(42));
    let opening_selected = selected_rows(&state);
    assert_eq!(opening_selected.len(), 1, "{opening_selected:?}");
    assert!(
        opening_selected[0].starts_with("Review pull request #42 "),
        "{opening_selected:?}"
    );
    drop(state.update(Action::TargetLoaded {
        generation: state.generation,
        number: 42,
        result: Err("gone".into()),
    }));
    assert!(
        selected_rows(&state).is_empty(),
        "failed open must not leave browser row selected: {:?}",
        selected_rows(&state)
    );
}
