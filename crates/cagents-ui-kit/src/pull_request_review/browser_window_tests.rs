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

/// Which pull request a step from the open one goes to.
#[test]
fn a_step_opens_the_neighbor_in_the_list_as_it_is_filtered() {
    let (mut state, _) = test_support::state();
    state.browser_filter = BrowserFilter::All;
    test_support::list(&mut state, &[90, 70, 50, 30]);
    let steps = |state: &State, forward| match state.neighbor(forward) {
        Some(Action::Select(number)) => Some(number),
        Some(Action::LoadMore) | None => None,
        Some(other) => panic!("{other:?}"),
    };
    assert_eq!(steps(&state, true), Some(90), "nothing is open yet");

    state.target = Some(test_support::target(70));
    assert_eq!(steps(&state, true), Some(50));
    assert_eq!(steps(&state, false), Some(90));

    // Merged, it left the list, but not its place in it.
    state.target = Some(test_support::target(60));
    assert_eq!(steps(&state, true), Some(50));
    assert_eq!(steps(&state, false), Some(70));

    // The ends of the list: more may follow the last one.
    state.target = Some(test_support::target(30));
    assert!(matches!(state.neighbor(true), Some(Action::LoadMore)));
    state.target = Some(test_support::target(90));
    assert!(state.neighbor(false).is_none());

    // A search narrows what it steps through.
    state.browser_query = "#30".into();
    assert_eq!(steps(&state, true), Some(30));
}

/// A step past the rows in view scrolls the list to the one it opens.
#[test]
fn the_open_pull_request_comes_into_view() {
    let (mut state, _) = test_support::state();
    test_support::list(&mut state, &(1..=100).rev().collect::<Vec<_>>());
    state.target = Some(test_support::target(100));
    drop(state.reveal_open());
    assert_eq!(state.browser_viewport.current(), 0.0);
    state.target = Some(test_support::target(20));
    drop(state.reveal_open());
    let top = 80.0 * design::PULL_REQUEST_BROWSER_ROW_HEIGHT;
    let shown = state.browser_viewport.current();
    assert!(shown <= top && top < shown + BROWSER_VIEW, "{shown}");
}
