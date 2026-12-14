use iced_winit::visibility::Visibility;

// A window that has never presented draws even while occluded: the update
// probe, which confirms a new version can show a window, waits for a present
// when the app opens hidden, behind a locked screen or on another space.
#[test]
fn an_occluded_window_still_presents_its_first_frame() {
    let mut visibility = Visibility::default();

    assert!(!visibility.set_occluded(true));
    assert!(!visibility.skips_frames());

    visibility.presented();
    assert!(visibility.skips_frames());
}

#[test]
fn a_presented_window_skips_frames_only_while_occluded() {
    let mut visibility = Visibility::default();
    visibility.presented();
    assert!(!visibility.skips_frames());

    assert!(!visibility.set_occluded(true));
    assert!(visibility.skips_frames());

    assert!(visibility.set_occluded(false));
    assert!(!visibility.skips_frames());
}

// Only a window that was occluded owes a full draw when it is reported
// visible; a repeated or initial visible report draws nothing extra.
#[test]
fn only_an_occluded_to_visible_transition_asks_for_a_draw() {
    let mut visibility = Visibility::default();
    visibility.presented();

    assert!(!visibility.set_occluded(false));
    assert!(!visibility.set_occluded(true));
    assert!(!visibility.set_occluded(true));
    assert!(visibility.set_occluded(false));
    assert!(!visibility.set_occluded(false));
}
