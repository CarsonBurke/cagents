use iced_winit::visibility::{
    InterfaceDecision, Visibility, X11FillState, X11HiddenState, X11RestoredFullscreen,
    ensure_all_interfaces_built, ensure_interface_built, rebuild_interfaces, reload_interface,
};
use std::collections::HashMap as FxHashMap;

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

// A window opened without being shown stays off the screen on Wayland only by
// not drawing, and appears with a finished first frame everywhere.
#[test]
fn a_withheld_window_draws_nothing_until_shown_and_appears_with_its_first_frame() {
    let mut visibility = Visibility::default();
    visibility.withhold();
    assert!(visibility.skips_frames());

    // What the platform reports about a window it doesn't show changes nothing.
    assert!(!visibility.set_hidden(true));
    assert!(visibility.skips_frames());

    assert!(visibility.show());
    assert!(!visibility.skips_frames());
    // Such as a window that is to fill the screen as well.
    assert!(visibility.show(), "nothing is on the screen yet");
    assert!(visibility.presented());

    assert!(!visibility.show());
    assert!(!visibility.presented());
}

#[test]
fn x11_withheld_window_notifies_presented_when_hidden_or_occluded() {
    // Hidden before the withheld first frame presents: no post-map frame will
    // run, so frame::presented must fire immediately.
    let mut hidden_before_map = Visibility::default();
    hidden_before_map.withhold();
    let _ = hidden_before_map.set_hidden(true);
    assert!(!hidden_before_map.notifies_when_obscured());
    assert!(hidden_before_map.show());
    let appears = hidden_before_map.presented();
    assert!(appears);
    assert!(hidden_before_map.notifies_presented(appears, true));

    // Mapped normally on X11, then reported hidden (minimized or on another
    // workspace) before the post-map frame draws: notifies_when_obscured must
    // release after_next waiters.
    let mut hidden_after_map = Visibility::default();
    hidden_after_map.withhold();
    assert!(hidden_after_map.show());
    let appears = hidden_after_map.presented();
    assert!(appears);
    assert!(!hidden_after_map.notifies_presented(appears, true));
    assert!(!hidden_after_map.set_hidden(true));
    assert!(hidden_after_map.notifies_when_obscured());
}

#[test]
fn a_window_hidden_before_its_first_frame_does_not_appear_with_it() {
    let mut visibility = Visibility::default();
    visibility.withhold();
    assert!(visibility.show());
    visibility.hide();
    assert!(visibility.skips_frames());

    assert!(visibility.show());
    assert!(visibility.presented());

    // What appeared is the platform's to hide.
    visibility.hide();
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

// Several updates can arrive between two frames, as from agents that stream at
// once. Each leaves the interface to the next frame, which builds it once.
#[test]
fn a_window_leaves_its_interface_to_the_next_frame() {
    let mut visibility = Visibility::default();
    assert!(
        visibility.defers_interface(false),
        "nothing shows an interface before the first frame"
    );
    visibility.presented();
    assert!(visibility.defers_interface(false));

    let mut built = FxHashMap::from([(1, "shown".to_owned())]);
    let mut parked = FxHashMap::new();
    for _ in 0..3 {
        built = rebuild_interfaces(built, &mut parked, |_, cache| {
            if visibility.defers_interface(false) {
                InterfaceDecision::Deferred(cache)
            } else {
                InterfaceDecision::Built(cache)
            }
        });
        assert!(built.is_empty(), "an update builds nothing");
    }
    let mut builds = 0;
    for expected in [Some(true), Some(false)] {
        assert_eq!(
            ensure_interface_built(1, &mut built, &mut parked, |cache| {
                builds += 1;
                cache
            }),
            expected
        );
    }
    assert_eq!(builds, 1);
}

// A surface sized by its content, such as a popup, learns its size from its
// interface, so that is built with the update; hidden, it needs none.
#[test]
fn a_window_that_fits_its_content_is_rebuilt_with_each_update() {
    let mut visibility = Visibility::default();
    assert!(!visibility.defers_interface(true));
    visibility.presented();
    assert!(!visibility.defers_interface(true));

    let _ = visibility.set_hidden(true);
    assert!(visibility.defers_interface(true));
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

    assert!(!X11HiddenState::property_contains(
        &[MAX_HORZ, MAX_VERT],
        HIDDEN_ATOM
    ));
    assert!(X11HiddenState::property_contains(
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

#[test]
fn occluded_window_defers_rebuilds_and_preserves_cache_until_visible() {
    #[derive(Debug, PartialEq, Eq)]
    struct Cache(u32);
    #[derive(Debug, PartialEq, Eq)]
    struct Built {
        cache: Cache,
        version: u32,
    }

    let mut vis = Visibility::default();
    let mut deferred: FxHashMap<u32, Cache> = FxHashMap::default();
    let mut builds = 0u32;

    // Before its first present, even an occluded window owes a frame, which
    // builds its interface.
    assert!(!vis.set_occluded(true));
    assert!(!vis.skips_frames());
    let mut built: FxHashMap<u32, Built> =
        rebuild_interfaces([(1, Cache(42))], &mut deferred, |_, cache| {
            if vis.skips_frames() {
                InterfaceDecision::Deferred(cache)
            } else {
                builds += 1;
                InterfaceDecision::Built(Built {
                    cache,
                    version: builds,
                })
            }
        });
    assert_eq!(builds, 1);
    assert!(built.contains_key(&1));
    assert!(deferred.is_empty());

    // Once presented while occluded, subsequent message updates park the cache
    // without calling `build` at all.
    vis.presented();
    assert!(vis.skips_frames());
    let drained: Vec<_> = built.drain().map(|(id, ui)| (id, ui.cache)).collect();
    built = rebuild_interfaces(drained, &mut deferred, |_, cache| {
        if vis.skips_frames() {
            InterfaceDecision::Deferred(cache)
        } else {
            builds += 1;
            InterfaceDecision::Built(Built {
                cache,
                version: builds,
            })
        }
    });
    assert_eq!(builds, 1);
    assert!(built.is_empty());
    assert_eq!(deferred.get(&1), Some(&Cache(42)));

    // Repeated updates while still occluded keep the exact parked cache and
    // run zero builds.
    for _ in 0..5 {
        built = rebuild_interfaces(Vec::<(u32, Cache)>::new(), &mut deferred, |_, cache| {
            if vis.skips_frames() {
                InterfaceDecision::Deferred(cache)
            } else {
                builds += 1;
                InterfaceDecision::Built(Built {
                    cache,
                    version: builds,
                })
            }
        });
    }
    assert_eq!(builds, 1);
    assert!(built.is_empty());
    assert_eq!(deferred.get(&1), Some(&Cache(42)));

    // Becoming visible materializes the interface on demand with the preserved
    // cache and clears the deferred entry.
    assert!(vis.set_occluded(false));
    let freshly = ensure_interface_built(1, &mut built, &mut deferred, |cache| {
        builds += 1;
        Built {
            cache,
            version: builds,
        }
    });
    assert_eq!(freshly, Some(true));
    assert_eq!(builds, 2);
    assert!(deferred.is_empty());
    assert_eq!(
        built.get(&1),
        Some(&Built {
            cache: Cache(42),
            version: 2,
        })
    );

    // Calling ensure again when already built is a no-op.
    assert_eq!(
        ensure_interface_built(1, &mut built, &mut deferred, |_| unreachable!()),
        Some(false)
    );
}

#[test]
fn multi_window_rebuild_defers_only_occluded_and_prunes_closed_windows() {
    let mut visible = Visibility::default();
    visible.presented();
    let mut hidden = Visibility::default();
    hidden.presented();
    hidden.set_hidden(true);

    let mut windows: FxHashMap<u32, Visibility> = FxHashMap::from_iter([(1, visible), (2, hidden)]);
    let mut deferred: FxHashMap<u32, u32> = FxHashMap::from_iter([(3, 999)]);
    let mut built_ids = Vec::new();

    let mut built: FxHashMap<u32, u32> =
        rebuild_interfaces([(1, 10), (2, 20)], &mut deferred, |id, cache| {
            let Some(vis) = windows.get(&id) else {
                return InterfaceDecision::Closed;
            };
            if vis.skips_frames() {
                InterfaceDecision::Deferred(cache)
            } else {
                built_ids.push(id);
                InterfaceDecision::Built(cache + 1)
            }
        });

    // Visible window 1 rebuilt, hidden window 2 parked, closed window 3 pruned.
    assert_eq!(built_ids, vec![1]);
    assert_eq!(built.get(&1), Some(&11));
    assert!(!built.contains_key(&2));
    assert_eq!(deferred.get(&2), Some(&20));
    assert!(!deferred.contains_key(&3));

    // Action::Widget materializes hidden window 2 so operations complete.
    ensure_all_interfaces_built(&mut built, &mut deferred, |id, cache| {
        windows.contains_key(&id).then_some(cache + 100)
    });
    assert!(deferred.is_empty());
    assert_eq!(built.get(&2), Some(&120));

    // Action::Reload parks hidden window 2 without rebuilding, and rebuilds
    // visible window 1 immediately.
    assert!(!reload_interface(
        2,
        true,
        &mut built,
        &mut deferred,
        |ui| ui,
        |_| unreachable!("hidden reload must not build"),
    ));
    assert_eq!(deferred.get(&2), Some(&120));
    assert!(!built.contains_key(&2));

    assert!(reload_interface(
        1,
        false,
        &mut built,
        &mut deferred,
        |ui| ui,
        |cache| cache + 1,
    ));
    assert_eq!(built.get(&1), Some(&12));

    // Closing hidden window 2 drops its deferred cache on the next cycle.
    windows.remove(&2);
    let drained: Vec<_> = built.drain().collect();
    built = rebuild_interfaces(drained, &mut deferred, |id, cache| {
        let Some(vis) = windows.get(&id) else {
            return InterfaceDecision::Closed;
        };
        if vis.skips_frames() {
            InterfaceDecision::Deferred(cache)
        } else {
            InterfaceDecision::Built(cache)
        }
    });
    assert!(deferred.is_empty());
    assert!(built.contains_key(&1));
}

#[test]
fn deferred_interface_edge_cases_cover_missing_reload_unhide_and_pruning() {
    let mut built: FxHashMap<u32, u32> = FxHashMap::from_iter([(1, 10)]);
    let mut deferred: FxHashMap<u32, u32> = FxHashMap::from_iter([(2, 20), (3, 30)]);

    // Unknown window ID returns None without invoking builder.
    assert_eq!(
        ensure_interface_built(99, &mut built, &mut deferred, |_| {
            unreachable!("unknown window must not build")
        }),
        None
    );

    // Reloading an already-deferred hidden window keeps it parked without building.
    assert!(!reload_interface(
        2,
        true,
        &mut built,
        &mut deferred,
        |_| unreachable!("deferred window has no active interface"),
        |_| unreachable!("hidden reload must not build"),
    ));
    assert_eq!(deferred.get(&2), Some(&20));

    // Reloading a deferred window that is now visible builds it from the parked cache.
    assert!(reload_interface(
        2,
        false,
        &mut built,
        &mut deferred,
        |_| unreachable!("deferred window has no active interface"),
        |cache| cache + 5,
    ));
    assert_eq!(built.get(&2), Some(&25));
    assert!(!deferred.contains_key(&2));

    // Reloading an absent window returns false cleanly.
    assert!(!reload_interface(
        77,
        false,
        &mut built,
        &mut deferred,
        |ui| ui,
        |cache| cache,
    ));

    // `ensure_all_interfaces_built` prunes closed windows (builder returns None)
    // and leaves already-built entries untouched.
    deferred.insert(1, 999);
    ensure_all_interfaces_built(&mut built, &mut deferred, |id, cache| {
        (id != 3).then_some(cache + 1)
    });
    assert!(deferred.is_empty());
    assert_eq!(built.get(&1), Some(&10));
    assert!(!built.contains_key(&3));

    // A deferred window becoming visible before `RedrawRequested` transitions
    // directly back to Built during `rebuild_interfaces`, and a live
    // cached entry takes precedence over a stale deferred entry for the same ID.
    deferred.insert(4, 40);
    deferred.insert(5, 500);
    let rebuilt: FxHashMap<u32, u32> = rebuild_interfaces([(5, 50)], &mut deferred, |_, cache| {
        InterfaceDecision::Built(cache + 1)
    });
    assert!(deferred.is_empty());
    assert_eq!(rebuilt.get(&4), Some(&41));
    assert_eq!(rebuilt.get(&5), Some(&51));
}

#[test]
fn visibility_reports_combined_obscured_transitions_once_per_change() {
    let mut visibility = Visibility::default();

    // First platform report (visible) announces false once, then deduplicates.
    assert!(!visibility.set_occluded(false));
    assert_eq!(visibility.take_reported_obscured(), Some(false));
    assert_eq!(visibility.take_reported_obscured(), None);

    // Becoming occluded announces true once; setting hidden while already
    // occluded does not re-emit.
    assert!(!visibility.set_occluded(true));
    assert_eq!(visibility.take_reported_obscured(), Some(true));
    assert!(!visibility.set_hidden(true));
    assert_eq!(visibility.take_reported_obscured(), None);

    // Clearing only occlusion keeps the window obscured until hidden clears.
    assert!(!visibility.set_occluded(false));
    assert_eq!(visibility.take_reported_obscured(), None);
    assert!(visibility.set_hidden(false));
    assert_eq!(visibility.take_reported_obscured(), Some(false));
    assert_eq!(visibility.take_reported_obscured(), None);
}

#[test]
fn x11_fill_state_tracks_maximize_and_fullscreen_and_ignores_unrelated_atoms() {
    const MAX_HORZ: u32 = 310;
    const MAX_VERT: u32 = 311;
    const FULLSCREEN: u32 = 312;
    const FOCUSED: u32 = 313;

    let from = |atoms: &[u32]| X11FillState::from_atoms(atoms, MAX_HORZ, MAX_VERT, FULLSCREEN);

    let mut state = X11FillState::default();
    assert!(!state.maximized());
    assert!(!state.fullscreen());

    // Unrelated `_NET_WM_STATE` updates (such as focus) and single-axis
    // maximization do not change fill state.
    assert!(!state.update(from(&[FOCUSED])));
    assert!(!state.update(from(&[MAX_HORZ, FOCUSED])));
    assert!(!state.update(from(&[MAX_VERT])));
    assert!(!state.maximized());

    // Both maximize axes flip maximized on; focus churn while maximized stays quiet.
    assert!(state.update(from(&[MAX_HORZ, MAX_VERT])));
    assert!(state.maximized() && !state.fullscreen());
    assert!(!state.update(from(&[MAX_HORZ, MAX_VERT, FOCUSED])));

    // Maximized -> fullscreen (same size on a panel-less monitor) is detected.
    assert!(state.update(from(&[MAX_HORZ, MAX_VERT, FULLSCREEN])));
    assert!(state.maximized() && state.fullscreen());

    // Fullscreen -> maximized is detected, then maximized -> free (or property delete).
    assert!(state.update(from(&[MAX_HORZ, MAX_VERT])));
    assert!(state.maximized() && !state.fullscreen());
    assert!(state.update(from(&[])));
    assert!(!state.maximized() && !state.fullscreen());
    assert!(!state.update(from(&[])));
}

#[test]
fn x11_restored_fullscreen_moves_to_saved_position_once_when_first_fullscreen_ends() {
    use iced_core::{Point, window::Position};

    const MAX_HORZ: u32 = 310;
    const MAX_VERT: u32 = 311;
    const FULLSCREEN: u32 = 312;

    let free = X11FillState::from_atoms(&[], MAX_HORZ, MAX_VERT, FULLSCREEN);
    let maximized = X11FillState::from_atoms(&[MAX_HORZ, MAX_VERT], MAX_HORZ, MAX_VERT, FULLSCREEN);
    let fullscreen = X11FillState::from_atoms(&[FULLSCREEN], MAX_HORZ, MAX_VERT, FULLSCREEN);
    let corner = Point::new(300.0, 80.0);

    // Opening fullscreen with a specific corner waits until fullscreen is
    // observed, then restores that corner once when fullscreen ends free.
    let mut restored = X11RestoredFullscreen::new(true, Position::Specific(corner));
    assert_eq!(restored.on_fill(free), None);
    assert_eq!(restored.on_fill(fullscreen), None);
    assert_eq!(restored.on_fill(fullscreen), None);
    // Input while Active does not cancel the pending exit move.
    restored.cancel_pending();
    assert_eq!(restored.on_fill(free), Some(corner));
    // A second fullscreen cycle must not jump back to the startup corner.
    assert_eq!(restored.on_fill(fullscreen), None);
    assert_eq!(restored.on_fill(free), None);

    // Leaving restored fullscreen into a maximized window does not move it
    // and consumes the one-shot restore.
    let mut to_maximized = X11RestoredFullscreen::new(true, Position::Specific(corner));
    assert_eq!(to_maximized.on_fill(fullscreen), None);
    assert_eq!(to_maximized.on_fill(maximized), None);
    assert_eq!(to_maximized.on_fill(free), None);

    // Input before fullscreen is ever observed drops a pending restore.
    let mut ignored = X11RestoredFullscreen::new(true, Position::Specific(corner));
    ignored.cancel_pending();
    assert_eq!(ignored.on_fill(fullscreen), None);
    assert_eq!(ignored.on_fill(free), None);

    // An explicit move clears even an active restore.
    let mut moved = X11RestoredFullscreen::new(true, Position::Specific(corner));
    assert_eq!(moved.on_fill(fullscreen), None);
    moved.clear();
    assert_eq!(moved.on_fill(free), None);

    // Non-fullscreen or non-specific positions never arm a restore.
    for mut inert in [
        X11RestoredFullscreen::new(false, Position::Specific(corner)),
        X11RestoredFullscreen::new(true, Position::Default),
        X11RestoredFullscreen::new(true, Position::Centered),
    ] {
        assert_eq!(inert.on_fill(fullscreen), None);
        assert_eq!(inert.on_fill(free), None);
    }
}
