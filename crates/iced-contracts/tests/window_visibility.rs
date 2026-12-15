use iced_winit::visibility::{Visibility, X11HiddenState};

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
fn a_hidden_window_still_presents_its_first_frame() {
    let mut visibility = Visibility::default();

    assert!(!visibility.set_hidden(true));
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

#[test]
fn a_presented_window_skips_frames_while_hidden_and_draws_on_restore() {
    let mut visibility = Visibility::default();
    visibility.presented();
    assert!(!visibility.skips_frames());

    assert!(!visibility.set_hidden(false));
    assert!(!visibility.set_hidden(true));
    assert!(!visibility.set_hidden(true));
    assert!(visibility.skips_frames());

    assert!(visibility.set_hidden(false));
    assert!(!visibility.skips_frames());
    assert!(!visibility.set_hidden(false));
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

// Occlusion (VisibilityNotify) and window-manager hidden state
// (_NET_WM_STATE_HIDDEN / unmap) are independent signals: frames stay skipped
// while either holds, and a draw is requested only when the last one clears.
#[test]
fn occluded_and_hidden_stay_paused_until_both_clear() {
    let mut visibility = Visibility::default();
    visibility.presented();

    assert!(!visibility.set_occluded(true));
    assert!(visibility.skips_frames());

    assert!(!visibility.set_hidden(true));
    assert!(visibility.skips_frames());

    assert!(!visibility.set_occluded(false));
    assert!(visibility.skips_frames());

    assert!(visibility.set_hidden(false));
    assert!(!visibility.skips_frames());

    // Reverse order: hidden first, then occluded, then unhidden while still occluded.
    assert!(!visibility.set_hidden(true));
    assert!(!visibility.set_occluded(true));
    assert!(!visibility.set_hidden(false));
    assert!(visibility.skips_frames());
    assert!(visibility.set_occluded(false));
    assert!(!visibility.skips_frames());
}

#[test]
fn x11_hidden_state_combines_ewmh_hidden_and_unmap_signals() {
    const HIDDEN_ATOM: u32 = 312;
    const MAX_HORZ: u32 = 310;
    const MAX_VERT: u32 = 311;

    assert!(!X11HiddenState::property_contains_hidden(
        &[MAX_HORZ, MAX_VERT],
        HIDDEN_ATOM
    ));
    assert!(X11HiddenState::property_contains_hidden(
        &[MAX_HORZ, HIDDEN_ATOM, MAX_VERT],
        HIDDEN_ATOM
    ));

    let mut state = X11HiddenState::default();
    assert!(!state.is_hidden());

    state.set_wm_state_hidden(true);
    assert!(state.is_hidden());

    state.set_unmapped(true);
    assert!(state.is_hidden());

    state.set_wm_state_hidden(false);
    assert!(state.is_hidden());

    state.set_unmapped(false);
    assert!(!state.is_hidden());
}
