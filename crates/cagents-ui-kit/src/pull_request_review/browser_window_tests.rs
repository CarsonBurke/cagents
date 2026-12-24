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
