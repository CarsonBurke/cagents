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
