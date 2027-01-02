use super::rebuilds::*;
use super::*;

fn card(width: CardWidth) -> WorkspaceCard {
    WorkspaceCard::new(CardId::new(), "Test card", width).unwrap()
}

#[test]
fn a_strip_built_whole_matches_one_built_card_by_card_and_lays_out_once() {
    let cards = (0..64)
        .map(|index| card(CardWidth::Fraction(0.25 + (index % 3) as f32 * 0.25)))
        .collect::<Vec<_>>();
    let mut added = Workspace::default();
    for (index, card) in cards.iter().cloned().enumerate() {
        added.add_card(card, index, false).unwrap();
    }

    let (indexed, laid_out) = (CARD_INDEX_BUILDS.get(), GEOMETRY_BUILDS.get());
    let whole = Workspace::with_cards(WorkspaceConfig::default(), cards.clone()).unwrap();
    assert_eq!(CARD_INDEX_BUILDS.get() - indexed, 1, "indexed once");
    assert_eq!(GEOMETRY_BUILDS.get() - laid_out, 1, "laid out once");

    assert_eq!(whole.cards(), added.cards());
    assert_eq!(whole.card_indices(), added.card_indices());
    assert_eq!(whole.focused(), Some(cards[0].id));
    assert_eq!(whole.focused(), added.focused());
    assert_eq!(whole.pending_widget_focus, added.pending_widget_focus);
    assert_eq!(whole.geometry(), added.geometry());
    for card in &cards {
        assert_eq!(whole.visibility(card.id), added.visibility(card.id));
    }
}

#[test]
fn a_strip_built_whole_refuses_a_repeated_card() {
    let repeated = card(CardWidth::Fraction(0.5));
    let error = Workspace::with_cards(
        WorkspaceConfig::default(),
        [
            repeated.clone(),
            card(CardWidth::Fraction(0.5)),
            repeated.clone(),
        ],
    )
    .unwrap_err();
    assert_eq!(error, WorkspaceError::DuplicateCard(repeated.id));
    let empty = Workspace::with_cards(WorkspaceConfig::default(), []).unwrap();
    assert!(empty.cards().is_empty() && empty.focused().is_none());
}

fn workspace_with_widths(widths: &[CardWidth], viewport: f32) -> Workspace {
    let mut workspace = Workspace::default();
    workspace.resize_viewport(viewport);
    for (index, width) in widths.iter().copied().enumerate() {
        workspace.add_card(card(width), index, index == 0).unwrap();
    }
    workspace
}

/// A pane rests in view when all of it is, wherever the camera is on its way
/// from.
#[test]
fn a_pane_rests_in_view_only_whole() {
    let halves = [CardWidth::Fraction(0.5); 3];
    let mut workspace = workspace_with_widths(&halves, 1_000.0);
    let ids: Vec<_> = workspace.order().collect();
    let resting = |workspace: &Workspace| {
        ids.iter()
            .map(|id| workspace.rests_in_view(*id))
            .collect::<Vec<_>>()
    };
    workspace.focus(ids[1]).unwrap();
    assert_eq!(resting(&workspace), [true, true, false]);
    workspace.focus(ids[2]).unwrap();
    assert_eq!(resting(&workspace), [false, true, true]);
    let whole = workspace_with_widths(&[CardWidth::Fraction(1.0); 2], 600.0);
    let ids: Vec<_> = whole.order().collect();
    assert!(whole.rests_in_view(ids[0]) && !whole.rests_in_view(ids[1]));
}

fn renamed(card: &WorkspaceCard, name: &str) -> WorkspaceCard {
    WorkspaceCard::new(card.id, name, card.width).unwrap()
}

/// What a passive projection did before [`Workspace::arrange`]: one
/// close, insertion, resize or reorder per card.
fn arrange_one_card_at_a_time(workspace: &mut Workspace, cards: &[WorkspaceCard]) {
    let focus = workspace.focused();
    let kept = cards.iter().map(|card| card.id).collect::<HashSet<_>>();
    let removed = workspace
        .order()
        .filter(|id| !kept.contains(id))
        .collect::<Vec<_>>();
    for id in removed {
        workspace.request_close(id).unwrap();
        workspace.commit_close(id).unwrap();
    }
    for (index, card) in cards.iter().enumerate() {
        if workspace.card(card.id).is_none() {
            let index = index.min(workspace.cards().len());
            workspace.add_card(card.clone(), index, false).unwrap();
            continue;
        }
        workspace
            .rename_card(card.id, card.accessible_name.clone())
            .unwrap();
        if workspace.card(card.id).unwrap().width != card.width {
            workspace.set_card_width(card.id, card.width).unwrap();
        }
        if workspace.order().nth(index) != Some(card.id) {
            workspace.reorder(card.id, index).unwrap();
        }
    }
    if let Some(focus) = focus.filter(|id| workspace.card(*id).is_some()) {
        workspace.focus_without_scrolling(focus).unwrap();
    }
}

/// A passive projection: anchored, edited, restored.
fn project(workspace: &mut Workspace, edit: impl FnOnce(&mut Workspace)) -> ViewportUpdate {
    let anchor = workspace.capture_viewport_anchor();
    edit(workspace);
    workspace.restore_viewport_anchor(anchor)
}

#[test]
fn arranging_a_strip_matches_editing_it_card_by_card_when_focus_stays() {
    // A small deterministic generator: every case is reproducible.
    let seed = std::cell::Cell::new(0x9e37_79b9_7f4a_7c15_u64);
    let next = |bound: usize| {
        let mut state = seed.get();
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        seed.set(state);
        (state % bound as u64) as usize
    };
    let widths = [
        CardWidth::Fraction(0.5),
        CardWidth::Fraction(1.0),
        CardWidth::Fraction(1.0 / 3.0),
        CardWidth::Fixed(300.0),
        CardWidth::Fixed(900.0),
    ];
    let mut exact = 0;
    for case in 0..400 {
        let len = 1 + next(7);
        let strip = (0..len)
            .map(|_| widths[next(widths.len())])
            .collect::<Vec<_>>();
        let mut workspace = workspace_with_widths(&strip, 800.0);
        let ids = workspace.order().collect::<Vec<_>>();
        let focused = ids[next(len)];
        workspace.focus(focused).unwrap();
        // Settled, moving, or scrolled away from the selection.
        match next(3) {
            0 => {
                for _ in 0..600 {
                    workspace.tick(Duration::from_millis(16));
                }
            }
            1 => {
                workspace.tick(Duration::from_millis(16));
            }
            _ => {
                for _ in 0..600 {
                    workspace.tick(Duration::from_millis(16));
                }
                let maximum = workspace.geometry().max_offset(800.0);
                workspace.native_scroll(maximum * next(5) as f32 / 4.0, 800.0);
            }
        }
        workspace.take_widget_focus_request();

        // Keep the focused card; drop, resize and move others; insert new.
        let mut cards = workspace
            .cards()
            .iter()
            .filter(|card| card.id == focused || next(4) != 0)
            .map(|card| {
                let width = if next(3) == 0 {
                    widths[next(widths.len())]
                } else {
                    card.width
                };
                WorkspaceCard::new(card.id, format!("Card {case}"), width).unwrap()
            })
            .collect::<Vec<_>>();
        if next(2) == 0 {
            for index in (1..cards.len()).rev() {
                cards.swap(index, next(index + 1));
            }
        }
        for _ in 0..next(4) {
            let index = next(cards.len() + 1);
            cards.insert(index, card(widths[next(widths.len())]));
        }

        // Where the reading position or the navigation destination was
        // in a pane that goes, the camera falls back to the edit's own
        // reveal of the selection. One card at a time, that reveal starts
        // from wherever the previous step left the camera, so only the
        // final strip can say where it should be.
        let anchor = workspace.capture_viewport_anchor();
        let kept = cards.iter().map(|card| card.id).collect::<HashSet<_>>();
        let path_independent = [anchor.position, anchor.destination]
            .into_iter()
            .flatten()
            .all(|point| kept.contains(&point.card.id));
        exact += usize::from(path_independent);
        let mut sequential = workspace.clone();
        let sequential_update = project(&mut sequential, |workspace| {
            arrange_one_card_at_a_time(workspace, &cards)
        });
        let batched_update = project(&mut workspace, |workspace| {
            workspace.arrange(cards.clone()).unwrap();
        });

        let context = format!("case {case}: {strip:?} -> {cards:?}");
        assert_eq!(workspace.cards(), sequential.cards(), "{context}");
        assert_eq!(
            workspace.card_indices(),
            sequential.card_indices(),
            "{context}"
        );
        assert_eq!(workspace.focused(), Some(focused), "{context}");
        assert_eq!(workspace.focused(), sequential.focused(), "{context}");
        assert_eq!(
            workspace.pending_widget_focus, sequential.pending_widget_focus,
            "{context}"
        );
        assert_eq!(workspace.geometry(), sequential.geometry(), "{context}");
        assert_eq!(
            workspace.presentation_geometry(),
            sequential.presentation_geometry(),
            "{context}"
        );
        if path_independent {
            assert_eq!(workspace.camera(), sequential.camera(), "{context}");
            assert_eq!(workspace.visibility, sequential.visibility, "{context}");
            assert_eq!(batched_update, sequential_update, "{context}");
        } else if anchor
            .position
            .is_some_and(|point| kept.contains(&point.card.id))
        {
            // The reading position still holds; only where the camera is
            // bound can follow the path the edit took.
            assert_eq!(
                workspace.camera().offset(),
                sequential.camera().offset(),
                "{context}"
            );
        }
        workspace.check_invariants().unwrap();
    }
    assert!(exact > 300, "only {exact} cases compared exactly");
}

#[test]
fn arranging_a_strip_rebuilds_it_once_whatever_it_changes() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.5); 64], 1_000.0);
    let mut cards = workspace
        .cards()
        .iter()
        .enumerate()
        .filter(|(index, _)| index % 4 != 1)
        .map(|(index, card)| {
            let width = if index % 3 == 0 {
                CardWidth::Fraction(1.0)
            } else {
                card.width
            };
            WorkspaceCard::new(card.id, "Renamed", width).unwrap()
        })
        .collect::<Vec<_>>();
    cards.reverse();
    for index in (0..cards.len()).step_by(3) {
        cards.insert(index, card(CardWidth::Fraction(0.5)));
    }
    let builds = Workspace::rebuild_counts;

    let before = builds();
    workspace.arrange(cards.clone()).unwrap();
    let after = builds();
    assert_eq!(after.0 - before.0, 1, "indexed once");
    assert_eq!(after.1 - before.1, 1, "laid out once");
    assert_eq!(after.2 - before.2, 1, "classed by visibility once");
    assert_eq!(workspace.cards(), cards.as_slice());

    // Names lay nothing out.
    let renamed = cards
        .iter()
        .map(|card| renamed(card, "Renamed again"))
        .collect::<Vec<_>>();
    workspace.arrange(renamed.clone()).unwrap();
    assert_eq!(builds(), after);
    assert_eq!(workspace.cards(), renamed.as_slice());
    workspace.check_invariants().unwrap();
}

#[test]
fn arranging_away_the_focused_pane_hands_focus_to_its_surviving_neighbour() {
    // The pane after it, past any others that go; then the one before.
    for (focused, removed, expected) in [
        (1, &[1, 2][..], 3),
        (0, &[0, 1, 2][..], 3),
        (3, &[2, 3][..], 1),
        (2, &[1, 2, 3][..], 0),
    ] {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(400.0); 4], 1_000.0);
        let ids = workspace.order().collect::<Vec<_>>();
        workspace.focus(ids[focused]).unwrap();
        workspace.take_widget_focus_request();
        let cards = workspace
            .cards()
            .iter()
            .enumerate()
            .filter(|(index, _)| !removed.contains(index))
            .map(|(_, card)| card.clone())
            .collect::<Vec<_>>();

        project(&mut workspace, |workspace| {
            workspace.arrange(cards).unwrap();
        });
        assert_eq!(
            workspace.focused(),
            Some(ids[expected]),
            "{focused} {removed:?}"
        );
        assert_eq!(workspace.take_widget_focus_request(), Some(ids[expected]));
        assert_eq!(workspace.take_widget_focus_request(), None, "asked once");
        workspace.check_invariants().unwrap();
    }
}

#[test]
fn a_strip_arranged_to_new_panes_only_focuses_the_first_of_them() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(400.0); 2], 1_000.0);
    workspace.take_widget_focus_request();
    let cards = [card(CardWidth::Fixed(400.0)), card(CardWidth::Fixed(400.0))];
    project(&mut workspace, |workspace| {
        workspace.arrange(cards.clone()).unwrap();
    });
    assert_eq!(workspace.focused(), Some(cards[0].id));
    assert_eq!(workspace.take_widget_focus_request(), Some(cards[0].id));

    project(&mut workspace, |workspace| {
        workspace.arrange([]).unwrap();
    });
    assert_eq!(workspace.focused(), None);
    assert_eq!(workspace.take_widget_focus_request(), None);
    workspace.check_invariants().unwrap();
}

#[test]
fn a_focus_handoff_is_decided_by_the_final_strip_not_an_intermediate_one() {
    // One card at a time, the second close saw the third pane mounted by
    // the first close's layout and handed the keyboard to it without a
    // request (800-wide panes), or saw it offscreen and fell back to the
    // toolbar (1000-wide). Only the final strip matters: the one pane
    // left takes focus, the keyboard is asked for once, and it is shown.
    for width in [800.0, 1_000.0] {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(width); 3], 1_000.0);
        let ids = workspace.order().collect::<Vec<_>>();
        assert_eq!(workspace.take_widget_focus_request(), Some(ids[0]));
        assert_eq!(
            workspace.visibility(ids[2]),
            Some(VisibilityClass::Offscreen)
        );
        let last = workspace.cards()[2].clone();

        project(&mut workspace, |workspace| {
            workspace.arrange([last]).unwrap();
        });
        assert_eq!(workspace.order().collect::<Vec<_>>(), [ids[2]]);
        assert_eq!(workspace.focused(), Some(ids[2]));
        assert_eq!(workspace.pending_close(), None);
        assert_eq!(workspace.visibility(ids[2]), Some(VisibilityClass::Visible));
        assert_eq!(workspace.take_widget_focus_request(), Some(ids[2]));
        assert_eq!(workspace.take_widget_focus_request(), None);
    }
}

#[test]
fn a_focus_handoff_out_of_view_brings_its_pane_into_view() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 5], 500.0);
    let ids = workspace.order().collect::<Vec<_>>();
    workspace.take_widget_focus_request();
    // Reading the last pane, far from the selected first one.
    workspace.native_scroll(2_000.0, 500.0);
    assert!(
        !workspace
            .visibility(ids[1])
            .is_some_and(VisibilityClass::is_mounted)
    );
    let cards = workspace.cards()[1..].to_vec();

    project(&mut workspace, |workspace| {
        workspace.arrange(cards).unwrap();
    });
    assert_eq!(workspace.focused(), Some(ids[1]));
    // The reading pane keeps its place until the camera moves to the
    // handoff, which mounts as the camera's destination.
    assert_eq!(workspace.camera().offset(), 1_500.0);
    assert_eq!(workspace.camera().target(), 0.0);
    assert!(
        workspace
            .visibility(ids[1])
            .is_some_and(VisibilityClass::is_mounted)
    );
    assert_eq!(workspace.take_widget_focus_request(), Some(ids[1]));

    // A handoff already in view leaves the camera where the reader was.
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 3], 1_000.0);
    let ids = workspace.order().collect::<Vec<_>>();
    workspace.take_widget_focus_request();
    let before = workspace.camera();
    let cards = workspace.cards()[1..].to_vec();
    project(&mut workspace, |workspace| {
        workspace.arrange(cards).unwrap();
    });
    assert_eq!(workspace.focused(), Some(ids[1]));
    assert_eq!(workspace.camera(), before);
    assert_eq!(workspace.take_widget_focus_request(), Some(ids[1]));
}

#[test]
fn arranging_away_a_pane_ends_its_close_and_resize() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(400.0); 3], 1_000.0);
    let ids = workspace.order().collect::<Vec<_>>();
    workspace.request_close(ids[1]).unwrap();
    workspace.begin_card_resize(ids[1]);
    let cards = [workspace.cards()[0].clone(), workspace.cards()[2].clone()];
    workspace.arrange(cards.clone()).unwrap();
    assert_eq!(workspace.pending_close(), None);
    assert!(workspace.resize_limits.is_none() && workspace.held_fill.is_none());
    assert_eq!(workspace.visibility(ids[1]), None);

    // A close of a pane that stays is still the user's to finish.
    workspace.request_close(ids[2]).unwrap();
    workspace
        .arrange([cards[1].clone(), cards[0].clone()])
        .unwrap();
    assert_eq!(workspace.pending_close().unwrap().unmounting, ids[2]);
    workspace.commit_close(ids[2]).unwrap();
    assert_eq!(workspace.order().collect::<Vec<_>>(), [ids[0]]);
}

#[test]
fn a_focus_handoff_passes_over_a_pane_the_user_is_closing() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(400.0); 3], 1_000.0);
    let ids = workspace.order().collect::<Vec<_>>();
    workspace.request_close(ids[1]).unwrap();
    let cards = workspace.cards()[1..].to_vec();
    workspace.arrange(cards).unwrap();
    assert_eq!(workspace.focused(), Some(ids[2]));
    workspace.commit_close(ids[1]).unwrap();
    assert_eq!(workspace.focused(), Some(ids[2]));
    workspace.check_invariants().unwrap();

    // With only the closing pane left, it holds focus until its close
    // hands focus on, to a pane that arrived meanwhile or to none.
    for arrives in [false, true] {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(400.0); 2], 1_000.0);
        let ids = workspace.order().collect::<Vec<_>>();
        workspace.request_close(ids[1]).unwrap();
        workspace.arrange([workspace.cards()[1].clone()]).unwrap();
        assert_eq!(workspace.focused(), Some(ids[1]));
        let arrived = card(CardWidth::Fixed(400.0));
        if arrives {
            workspace.add_card(arrived.clone(), 1, false).unwrap();
        }
        workspace.take_widget_focus_request();
        workspace.commit_close(ids[1]).unwrap();
        let expected = arrives.then_some(arrived.id);
        assert_eq!(workspace.focused(), expected);
        assert_eq!(workspace.take_widget_focus_request(), expected);
        workspace.check_invariants().unwrap();
    }
}

/// An arranged strip hands focus only to a pane in sight, and forgets a
/// hidden pane it no longer holds.
#[test]
fn a_focus_handoff_passes_over_a_hidden_pane() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 3], 1_000.0);
    let ids = workspace.order().collect::<Vec<_>>();
    workspace.hide_card(ids[1]).unwrap();
    let cards = workspace.cards()[1..].to_vec();
    project(&mut workspace, |workspace| {
        workspace.arrange(cards.clone()).unwrap();
    });
    assert_eq!(workspace.focused(), Some(ids[2]), "never the hidden pane");
    workspace.check_invariants().unwrap();

    // With only the hidden pane left, nothing has the keyboard.
    project(&mut workspace, |workspace| {
        workspace.arrange([cards[0].clone()]).unwrap();
    });
    assert_eq!(workspace.focused(), None);
    workspace.check_invariants().unwrap();
    // A pane the strip arrives at takes it, not the hidden one.
    let arrived = card(CardWidth::Fixed(300.0));
    project(&mut workspace, |workspace| {
        workspace
            .arrange([cards[0].clone(), arrived.clone()])
            .unwrap();
    });
    assert_eq!(workspace.focused(), Some(arrived.id));
    workspace.check_invariants().unwrap();

    // Arranged away, the hidden pane is forgotten.
    project(&mut workspace, |workspace| {
        workspace.arrange([arrived.clone()]).unwrap();
    });
    assert!(!workspace.is_hidden(ids[1]));
    assert!(workspace.show_card(ids[1]).is_none());
    workspace.check_invariants().unwrap();
}

#[test]
fn arranging_a_strip_refuses_a_repeated_card() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(400.0); 2], 1_000.0);
    let cards = workspace.cards().to_vec();
    let error = workspace
        .arrange([cards[0].clone(), cards[1].clone(), cards[0].clone()])
        .unwrap_err();
    assert_eq!(error, WorkspaceError::DuplicateCard(cards[0].id));
    assert_eq!(workspace.cards(), cards.as_slice());
}

#[test]
fn passive_insertion_keeps_the_visible_pane_and_ignores_scroll_acknowledgments() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fraction(1.0)], 800.0);
    let original = workspace.focused().unwrap();
    workspace.take_widget_focus_request();
    // This coordinate may already be in the native acknowledgment ring.
    // Reanchoring is a model change, not feedback to recognize and ignore.
    workspace.record_programmatic_scroll(300.0);
    let anchor = workspace.capture_viewport_anchor();
    workspace
        .add_card(card(CardWidth::Fixed(300.0)), 0, false)
        .unwrap();

    let update = workspace.restore_viewport_anchor(anchor);
    // The inserted pane resolves to at least the minimum pane width.
    let start = workspace.geometry().card(original).unwrap().start;
    assert!(start > 0.0);
    assert!(update.offset_changed);
    assert!(
        update
            .transitions
            .iter()
            .all(|change| change.id != original)
    );
    assert_eq!(workspace.camera().offset(), start);
    assert_eq!(workspace.camera().target(), start);
    assert!(!workspace.camera().is_animating());
    assert_eq!(workspace.focused(), Some(original));
    assert_eq!(workspace.focused_index(), Some(1));
    assert_eq!(workspace.pending_widget_focus, None);
    assert_eq!(
        workspace.visibility(original),
        Some(VisibilityClass::Visible)
    );
    let projection = workspace.projection(800.0);
    let body = projection
        .mounted
        .iter()
        .find(|card| card.id == original)
        .unwrap();
    assert_eq!(body.start, projection.offset);
    assert_eq!(body.end(), projection.offset + 800.0);
}

#[test]
fn passive_insertion_beside_a_visible_selection_keeps_the_selection_in_place() {
    // A third pane keeps the strip wider than the viewport, so no pane is
    // stretched to fill it and every width survives the insertion.
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 3], 1100.0);
    let selected = workspace.order().nth(1).unwrap();
    workspace.focus(selected).unwrap();
    while workspace.camera().is_animating() {
        workspace.tick(Duration::from_millis(16));
    }
    workspace.take_widget_focus_request();
    let before = workspace.geometry().card(selected).unwrap();
    let on_screen = before.start - workspace.camera().offset();
    assert!(before.end - workspace.camera().offset() <= 1100.0);
    let anchor = workspace.capture_viewport_anchor();
    // A peer pane lands between the leftmost visible pane and the
    // selection; keeping the leftmost pane would push the selection out.
    workspace
        .add_card(card(CardWidth::Fixed(500.0)), 1, false)
        .unwrap();

    workspace.restore_viewport_anchor(anchor);
    let after = workspace.geometry().card(selected).unwrap();
    assert_eq!(after.width(), before.width());
    assert!(after.start > before.start);
    assert_eq!(after.start - workspace.camera().offset(), on_screen);
    assert_eq!(workspace.focused(), Some(selected));
    assert_eq!(workspace.pending_widget_focus, None);
    assert_eq!(
        workspace.visibility(selected),
        Some(VisibilityClass::Visible)
    );
}

#[test]
fn a_resized_selection_beside_the_reading_edge_stays_fully_in_view() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 3], 1100.0);
    let selected = workspace.order().nth(1).unwrap();
    workspace.focus(selected).unwrap();
    while workspace.camera().is_animating() {
        workspace.tick(Duration::from_millis(16));
    }
    workspace.take_widget_focus_request();
    let before = workspace.geometry().card(selected).unwrap();
    let on_screen = before.start - workspace.camera().offset();
    assert!(on_screen > 0.0, "the selection is not the leftmost pane");
    let anchor = workspace.capture_viewport_anchor();
    // A peer widens the selection; scaling its negative fraction would
    // move the camera far left and leave the selection offscreen.
    workspace
        .set_card_width(selected, CardWidth::Fixed(900.0))
        .unwrap();

    workspace.restore_viewport_anchor(anchor);
    let after = workspace.geometry().card(selected).unwrap();
    assert_eq!(after.width(), 900.0);
    let offset = workspace.camera().offset();
    assert!(after.start >= offset && after.end <= offset + 1100.0);
    assert_eq!(workspace.focused(), Some(selected));
    assert_eq!(workspace.pending_widget_focus, None);

    // Narrowing it keeps its on-screen start.
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 3], 1100.0);
    let selected = workspace.order().nth(1).unwrap();
    workspace.focus(selected).unwrap();
    while workspace.camera().is_animating() {
        workspace.tick(Duration::from_millis(16));
    }
    workspace.take_widget_focus_request();
    let before = workspace.geometry().card(selected).unwrap();
    let on_screen = before.start - workspace.camera().offset();
    let anchor = workspace.capture_viewport_anchor();
    workspace
        .set_card_width(selected, CardWidth::Fixed(480.0))
        .unwrap();
    workspace.restore_viewport_anchor(anchor);
    let after = workspace.geometry().card(selected).unwrap();
    assert_eq!(after.start - workspace.camera().offset(), on_screen);
    assert_eq!(workspace.pending_widget_focus, None);
}

#[test]
fn an_unrelated_insertion_leaves_a_partly_visible_selection_where_it_is() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 3], 1100.0);
    let selected = workspace.order().nth(2).unwrap();
    workspace.focus(selected).unwrap();
    while workspace.camera().is_animating() {
        workspace.tick(Duration::from_millis(16));
    }
    workspace.native_scroll(0.0, 1100.0);
    workspace.take_widget_focus_request();
    let pane = workspace.geometry().card(selected).unwrap();
    assert!(pane.start < 1100.0 && pane.end > 1100.0);
    let anchor = workspace.capture_viewport_anchor();
    // A peer appends a pane past the selection. Nothing near the reader
    // changed, so the camera does not reveal the rest of the selection.
    workspace
        .add_card(card(CardWidth::Fixed(500.0)), 3, false)
        .unwrap();

    workspace.restore_viewport_anchor(anchor);
    assert_eq!(workspace.camera().offset(), 0.0);
    assert_eq!(workspace.focused(), Some(selected));
    assert_eq!(workspace.pending_widget_focus, None);
}

#[test]
fn passive_projection_keeps_the_visible_fraction_when_selection_is_elsewhere() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(600.0); 4], 400.0);
    let selected = workspace.focused().unwrap();
    let reading = workspace.order().nth(1).unwrap();
    workspace.take_widget_focus_request();
    workspace.native_scroll(750.0, 400.0);
    let anchor = workspace.capture_viewport_anchor();
    workspace
        .set_card_width(reading, CardWidth::Fixed(900.0))
        .unwrap();
    workspace
        .add_card(card(CardWidth::Fixed(300.0)), 0, false)
        .unwrap();

    let update = workspace.restore_viewport_anchor(anchor);
    let pane = workspace.geometry().card(reading).unwrap();
    assert!(update.offset_changed);
    assert_eq!(
        workspace.camera().offset(),
        pane.start + pane.width() * 0.25
    );
    assert_eq!(workspace.camera().target(), workspace.camera().offset());
    assert!(!workspace.camera().is_animating());
    assert_eq!(workspace.focused(), Some(selected));
    assert_eq!(workspace.pending_widget_focus, None);
    assert_eq!(
        workspace.visibility(reading),
        Some(VisibilityClass::Visible)
    );
}

#[test]
fn a_noop_projection_preserves_the_exact_camera_spring_and_next_frame() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 4], 400.0);
    let destination = workspace.order().last().unwrap();
    workspace.focus(destination).unwrap();
    workspace.tick(Duration::from_millis(16));
    workspace.take_widget_focus_request();
    assert!(workspace.camera().is_animating());
    assert!(workspace.camera().velocity() > 0.0);
    let before = workspace.camera();
    let mut control = workspace.clone();
    let anchor = workspace.capture_viewport_anchor();
    workspace
        .rename_card(destination, "Renamed by peer")
        .unwrap();

    assert_eq!(
        workspace.restore_viewport_anchor(anchor),
        ViewportUpdate::unchanged()
    );
    assert_eq!(workspace.camera(), before);
    assert_eq!(workspace.pending_widget_focus, None);
    workspace.tick(Duration::from_millis(16));
    control.tick(Duration::from_millis(16));
    assert_eq!(workspace.camera(), control.camera());
}

#[test]
fn a_noop_projection_keeps_an_existing_layout_animation() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 4], 400.0);
    let reading = workspace.order().nth(2).unwrap();
    workspace.native_scroll(1_100.0, 400.0);
    workspace
        .animate_card_width(reading, CardWidth::Fixed(700.0))
        .unwrap();
    workspace.tick(Duration::from_millis(32));
    let mut control = workspace.clone();
    let anchor = workspace.capture_viewport_anchor();
    workspace.rename_card(reading, "New title").unwrap();

    assert_eq!(
        workspace.restore_viewport_anchor(anchor),
        ViewportUpdate::unchanged()
    );
    assert!(workspace.layout_transition.is_some());
    assert_eq!(workspace.camera(), control.camera());
    workspace.tick(Duration::from_millis(32));
    control.tick(Duration::from_millis(32));
    assert_eq!(workspace.camera(), control.camera());
    assert_eq!(
        workspace.presentation_geometry(),
        control.presentation_geometry()
    );
}

#[test]
fn an_equivalent_width_preference_keeps_a_running_close_layout() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.5); 2], 400.0);
    let removed = workspace.order().next().unwrap();
    let remaining = workspace.order().last().unwrap();
    workspace.request_close(removed).unwrap();
    workspace.commit_close(removed).unwrap();
    workspace.tick(Duration::from_millis(32));
    assert!(workspace.layout_transition.is_some());
    let mut control = workspace.clone();
    let anchor = workspace.capture_viewport_anchor();
    workspace
        .set_card_width(remaining, CardWidth::Fraction(1.0))
        .unwrap();

    assert_eq!(
        workspace.restore_viewport_anchor(anchor),
        ViewportUpdate::unchanged()
    );
    assert!(workspace.layout_transition.is_some());
    assert_eq!(workspace.camera(), control.camera());
    workspace.tick(Duration::from_millis(32));
    control.tick(Duration::from_millis(32));
    assert_eq!(workspace.camera(), control.camera());
    assert_eq!(
        workspace.presentation_geometry(),
        control.presentation_geometry()
    );
}

#[test]
fn passive_reordering_preserves_the_reading_fraction_in_final_geometry() {
    for move_reading in [false, true] {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 4], 400.0);
        let selected = workspace.focused().unwrap();
        let reading = workspace.order().nth(2).unwrap();
        workspace.take_widget_focus_request();
        workspace.native_scroll(1_100.0, 400.0);
        let anchor = workspace.capture_viewport_anchor();
        workspace
            .reorder(if move_reading { reading } else { selected }, 3)
            .unwrap();

        workspace.restore_viewport_anchor(anchor);
        let expected = workspace.geometry().card(reading).unwrap().start + 100.0;
        assert_eq!(workspace.camera().offset(), expected);
        assert_eq!(workspace.camera().target(), expected);
        assert_eq!(workspace.focused(), Some(selected));
        assert_eq!(workspace.pending_widget_focus, None);
        workspace.tick(Duration::from_millis(300));
        assert_eq!(workspace.camera().offset(), expected);
    }
}

#[test]
fn passive_insertion_maps_a_moving_camera_and_its_destination_by_pane_identity() {
    for inserted_at in [0, 2] {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 4], 400.0);
        let destination = workspace.order().last().unwrap();
        workspace.focus(destination).unwrap();
        workspace.tick(Duration::from_millis(16));
        workspace.take_widget_focus_request();
        let before = workspace.camera();
        assert!(before.offset() < 500.0);
        let anchor = workspace.capture_viewport_anchor();
        workspace
            .add_card(card(CardWidth::Fixed(300.0)), inserted_at, false)
            .unwrap();

        let update = workspace.restore_viewport_anchor(anchor);
        let inserted = workspace.geometry().card_at(inserted_at).unwrap().width();
        let offset_shift = if inserted_at == 0 { inserted } else { 0.0 };
        assert_eq!(update.offset_changed, inserted_at == 0);
        assert_eq!(workspace.camera().offset(), before.offset() + offset_shift);
        assert_eq!(workspace.camera().target(), before.target() + inserted);
        assert_eq!(workspace.camera().velocity(), before.velocity());
        assert!(workspace.camera().is_animating());
        assert_eq!(workspace.focused(), Some(destination));
        assert_eq!(workspace.pending_widget_focus, None);
        workspace.tick(Duration::from_millis(16));
        assert!(workspace.camera().offset() > before.offset() + offset_shift);
    }
}

#[test]
fn a_resized_navigation_destination_still_reveals_its_selected_pane() {
    for fraction in [1.0, 0.4] {
        let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.6); 4], 500.0);
        let destination = workspace.order().last().unwrap();
        workspace.focus(destination).unwrap();
        workspace.tick(Duration::from_millis(16));
        workspace.take_widget_focus_request();
        let before = workspace.camera();
        let original = workspace.geometry().card(destination).unwrap();
        assert!(original.start >= before.target() && original.end <= before.target() + 500.0);
        let anchor = workspace.capture_viewport_anchor();
        workspace
            .set_card_width(destination, CardWidth::Fraction(fraction))
            .unwrap();

        workspace.restore_viewport_anchor(anchor);
        let pane = workspace.geometry().card(destination).unwrap();
        assert_eq!(workspace.camera().offset(), before.offset());
        assert_eq!(workspace.camera().velocity(), before.velocity());
        assert_eq!(workspace.pending_widget_focus, None);
        let target = workspace.camera().target();
        assert!(pane.start >= target && pane.end <= target + 500.0);
        if fraction == 1.0 {
            assert_eq!(target, pane.start);
        }
        for _ in 0..600 {
            if !workspace.camera().is_animating() {
                break;
            }
            workspace.tick(Duration::from_millis(16));
        }
        assert!(!workspace.camera().is_animating());
        assert!(pane.start >= workspace.camera().offset());
        assert!(pane.end <= workspace.camera().offset() + 500.0);
    }
}

#[test]
fn a_moving_destination_survives_removal_of_its_leading_viewport_neighbour() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 4], 500.0);
    let neighbour = workspace.order().nth(2).unwrap();
    let destination = workspace.order().last().unwrap();
    workspace.focus(destination).unwrap();
    workspace.tick(Duration::from_millis(16));
    workspace.take_widget_focus_request();
    let before = workspace.camera();
    // The target starts in the neighbour, but navigation belongs to the
    // selected pane at its trailing edge. Closing the neighbour cannot
    // cancel or reset the surviving destination's spring.
    let leading = workspace.geometry().card(neighbour).unwrap();
    assert!(before.target() >= leading.start && before.target() < leading.end);
    let anchor = workspace.capture_viewport_anchor();
    workspace.request_close(neighbour).unwrap();
    workspace.commit_close(neighbour).unwrap();

    workspace.restore_viewport_anchor(anchor);
    let pane = workspace.geometry().card(destination).unwrap();
    assert_eq!(workspace.camera().offset(), before.offset());
    assert!((workspace.camera().target() - (pane.end - 500.0)).abs() < 0.001);
    assert_eq!(workspace.camera().velocity(), before.velocity());
    assert!(workspace.camera().is_animating());
    assert_eq!(workspace.pending_widget_focus, None);
}

#[test]
fn removal_resolves_reading_and_navigation_anchors_independently() {
    for remove_destination in [false, true] {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 4], 400.0);
        let first = workspace.order().next().unwrap();
        let destination = workspace.order().last().unwrap();
        workspace.focus(destination).unwrap();
        workspace.tick(Duration::from_millis(16));
        workspace.take_widget_focus_request();
        let before = workspace.camera();
        let anchor = workspace.capture_viewport_anchor();
        let removed = if remove_destination {
            destination
        } else {
            first
        };
        workspace.request_close(removed).unwrap();
        workspace.commit_close(removed).unwrap();
        let camera = workspace.camera();
        let focus = workspace.focused();
        let keyboard = workspace.pending_widget_focus;

        workspace.restore_viewport_anchor(anchor);
        if remove_destination {
            // The reading pane survives: don't discard it just because
            // the destination was closed. Keep the close's new target.
            assert_eq!(workspace.camera().offset(), before.offset());
            assert_eq!(workspace.camera().target(), camera.target());
            assert_eq!(workspace.camera().velocity(), camera.velocity());
        } else {
            // The reading pane was removed, but the navigation survives.
            assert_eq!(workspace.camera().offset(), camera.offset());
            assert_eq!(workspace.camera().target(), before.target() - 500.0);
            assert_eq!(workspace.camera().velocity(), before.velocity());
        }
        assert_eq!(workspace.focused(), focus);
        assert_eq!(workspace.pending_widget_focus, keyboard);
        assert!(workspace.layout_transition.is_none());
        workspace.check_invariants().unwrap();
    }
}

#[test]
fn a_removed_destination_keeps_its_close_handoff_after_a_later_insertion() {
    for moving in [false, true] {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 2], 400.0);
        let reading = workspace.order().next().unwrap();
        let destination = workspace.order().last().unwrap();
        workspace.focus(destination).unwrap();
        if moving {
            workspace.tick(Duration::from_millis(16));
        }
        let before = workspace.camera();
        assert!(before.is_animating());
        let anchor = workspace.capture_viewport_anchor();
        workspace.request_close(destination).unwrap();
        workspace.commit_close(destination).unwrap();
        let fallback = workspace.camera();
        assert_eq!(fallback.is_animating(), moving);
        workspace
            .add_card(card(CardWidth::Fixed(500.0)), 0, false)
            .unwrap();

        workspace.restore_viewport_anchor(anchor);
        assert_eq!(workspace.focused(), Some(reading));
        assert_eq!(workspace.camera().offset(), 500.0 + before.offset());
        assert_eq!(workspace.camera().target(), 500.0);
        assert_eq!(workspace.camera().is_animating(), moving);
        assert_eq!(workspace.camera().velocity(), fallback.velocity());
        for _ in 0..600 {
            if !workspace.camera().is_animating() {
                break;
            }
            workspace.tick(Duration::from_millis(16));
        }
        assert!(!workspace.camera().is_animating());
        assert_eq!(workspace.camera().offset(), 500.0);
    }
}

#[test]
fn a_removed_reading_pane_keeps_the_settled_close_handoff_after_insertion() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 2], 400.0);
    let reading = workspace.order().next().unwrap();
    let next = workspace.order().last().unwrap();
    let anchor = workspace.capture_viewport_anchor();
    workspace.request_close(reading).unwrap();
    workspace.commit_close(reading).unwrap();
    assert!(!workspace.camera().is_animating());
    workspace
        .add_card(card(CardWidth::Fixed(500.0)), 0, false)
        .unwrap();

    workspace.restore_viewport_anchor(anchor);
    assert_eq!(workspace.focused(), Some(next));
    assert_eq!(workspace.camera().offset(), 500.0);
    assert_eq!(workspace.camera().target(), 500.0);
    assert!(!workspace.camera().is_animating());
}

#[test]
fn a_passive_close_keeps_surviving_reading_and_the_intended_focus_handoff() {
    for close_selected in [false, true] {
        let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 4], 500.0);
        let selected = workspace.focused().unwrap();
        let neighbour = workspace.order().nth(1).unwrap();
        let reading = workspace.order().nth(2).unwrap();
        workspace.take_widget_focus_request();
        workspace.native_scroll(1_000.0, 500.0);
        let anchor = workspace.capture_viewport_anchor();
        let removed = if close_selected { selected } else { neighbour };
        workspace.request_close(removed).unwrap();
        workspace.commit_close(removed).unwrap();
        let focus = workspace.focused();
        let keyboard = workspace.pending_widget_focus;

        workspace.restore_viewport_anchor(anchor);
        assert_eq!(workspace.camera().offset(), 500.0);
        assert_eq!(workspace.camera().target(), 500.0);
        assert!(!workspace.camera().is_animating());
        assert_eq!(workspace.focused(), focus);
        assert_eq!(workspace.pending_widget_focus, keyboard);
        assert_eq!(workspace.geometry().card(reading).unwrap().start, 500.0);
        assert_eq!(workspace.presentation_geometry(), workspace.geometry());
        workspace.tick(Duration::from_millis(300));
        assert_eq!(workspace.camera().offset(), 500.0);
    }
}

/// A second pane gives the strip its gaps, and so another width, just as the
/// pane starts to open.
#[test]
fn a_strip_resized_while_a_pane_opens_keeps_opening_it() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.5)], 800.0);
    let second = card(CardWidth::Fraction(0.5));
    let id = second.id;
    workspace.add_card(second, 1, true).unwrap();
    workspace.tick(Duration::from_millis(40));
    let opened = workspace.presentation_geometry().card(id).unwrap().width();
    assert!(opened < 400.0);

    // The native scrollable reports the new width before the surface does.
    workspace.native_layout_scroll(0.0, 792.0);
    workspace.resize_viewport(792.0);
    let resized = workspace.presentation_geometry().card(id).unwrap().width();
    assert!((resized - opened).abs() < 8.0, "{opened} then {resized}");
    assert_eq!(workspace.geometry().card(id).unwrap().width(), 396.0);

    workspace.tick(LAYOUT_DURATION);
    assert_eq!(
        workspace.presentation_geometry().card(id).unwrap().width(),
        396.0
    );
}

/// Closing the second of two panes takes the strip's gaps away, and so
/// changes its width, while the last pane still slides into view.
#[test]
fn a_strip_resized_while_a_pane_closes_keeps_sliding() {
    for native in [false, true] {
        let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.8); 2], 792.0);
        let ids = workspace.order().collect::<Vec<_>>();
        workspace.focus(ids[1]).unwrap();
        workspace.tick(Duration::from_secs(2));
        workspace.tick(Duration::from_secs(2));
        assert!(!workspace.is_animating());
        workspace.request_close(ids[1]).unwrap();
        workspace.commit_close(ids[1]).unwrap();
        workspace.tick(Duration::from_millis(16));
        let sliding = workspace.camera().offset();
        assert!(sliding > 100.0, "{sliding}");

        if native {
            workspace.record_programmatic_scroll(sliding);
            workspace.native_layout_scroll(sliding, 800.0);
        } else {
            workspace.resize_viewport(800.0);
        }
        let resized = workspace.camera().offset();
        assert!((resized - sliding).abs() < 12.0, "{sliding} then {resized}");

        for _ in 0..200 {
            workspace.tick(Duration::from_millis(16));
        }
        assert_eq!(workspace.camera().offset(), 0.0);
        assert!(!workspace.is_animating());
        workspace.check_invariants().unwrap();
    }
}

#[test]
fn width_animation_preserves_targets_retargets_continuously_and_stops() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.5); 2], 800.0);
    let id = workspace.focused().unwrap();
    workspace
        .animate_card_width(id, CardWidth::Fraction(1.0))
        .unwrap();
    assert_eq!(workspace.card(id).unwrap().width, CardWidth::Fraction(1.0));
    assert_eq!(workspace.geometry().card(id).unwrap().width(), 800.0);
    assert_eq!(
        workspace.presentation_geometry().card(id).unwrap().width(),
        400.0
    );
    workspace.tick(Duration::from_millis(80));
    let intermediate = workspace.presentation_geometry().card(id).unwrap().width();
    assert!(intermediate > 400.0 && intermediate < 800.0);
    assert!(workspace.projection(800.0).mounted_are_disjoint());
    workspace
        .animate_card_width(id, CardWidth::Fraction(1.0 / 3.0))
        .unwrap();
    assert_eq!(
        workspace.presentation_geometry().card(id).unwrap().width(),
        intermediate
    );
    workspace.tick(LAYOUT_DURATION);
    assert_eq!(workspace.presentation_geometry(), workspace.geometry());
    assert!(!workspace.is_animating());
    let settled = workspace.projection(800.0);
    assert_eq!(
        workspace.tick(Duration::from_secs(1)),
        ViewportUpdate::unchanged()
    );
    assert_eq!(workspace.projection(800.0), settled);
}

#[test]
fn closing_a_pane_collapses_its_gap_without_teleporting_its_neighbors() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.4); 3], 800.0);
    let removed = workspace.cards[1].id;
    let survivor = workspace.cards[2].id;
    let before = workspace
        .presentation_geometry()
        .card(survivor)
        .unwrap()
        .start;
    workspace.request_close(removed).unwrap();
    workspace.commit_close(removed).unwrap();
    let target = workspace.geometry().card(survivor).unwrap().start;
    assert!(target < before);
    assert_eq!(
        workspace
            .presentation_geometry()
            .card(survivor)
            .unwrap()
            .start,
        before
    );
    workspace.tick(Duration::from_millis(50));
    let moving = workspace
        .presentation_geometry()
        .card(survivor)
        .unwrap()
        .start;
    assert!(moving > target && moving < before);
    assert!(workspace.projection(800.0).mounted_are_disjoint());
    workspace.tick(LAYOUT_DURATION);
    assert_eq!(workspace.presentation_geometry(), workspace.geometry());
}

#[test]
fn restored_fractional_panes_remain_disjoint_through_every_close_frame() {
    // Restored from the native ten-pane layout that panicked while closing
    // its second pane. Keep the f32 values serialized by the workspace.
    let fractions: Vec<f32> = serde_json::from_str(
        "[0.66666668653488159,0.5,0.5634920597076416,0.579365074634552,
              0.5,0.3333333432674408,0.3333333432674408,0.3333333432674408,0.5,0.5]",
    )
    .unwrap();
    let widths = fractions
        .into_iter()
        .map(CardWidth::Fraction)
        .collect::<Vec<_>>();
    for viewport in [799.75, 1200.5, 1640.0, 1641.0, 1642.0, 1643.0, 1902.25] {
        for closing in 0..widths.len() {
            let mut workspace = workspace_with_widths(&widths, viewport);
            let removed = workspace.order().nth(closing).unwrap();
            workspace.focus(removed).unwrap();
            workspace.tick(LAYOUT_DURATION);
            workspace.request_close(removed).unwrap();
            workspace.commit_close(removed).unwrap();
            for frame in 0..=220 {
                let geometry = workspace.presentation_geometry();
                for pair in geometry.cards().windows(2) {
                    assert!(
                        pair[0].end <= pair[1].start,
                        "viewport {viewport}, closing {closing}, frame {frame}: {} > {}",
                        pair[0].end,
                        pair[1].start
                    );
                }
                assert!(workspace.projection(viewport).mounted_are_disjoint());
                workspace.tick(Duration::from_millis(1));
            }
            assert_eq!(workspace.presentation_geometry(), workspace.geometry());
            assert!(!workspace.order().any(|card| card == removed));
            workspace.check_invariants().unwrap();
        }
    }
}

#[test]
fn closing_a_narrow_pane_preserves_shared_projection_boundaries() {
    let mut workspace = workspace_with_widths(
        &[
            CardWidth::Fraction(0.2),
            CardWidth::Fraction(1.2),
            CardWidth::Fraction(0.6),
        ],
        1000.0,
    );
    let removed = workspace.order().next().unwrap();
    workspace.request_close(removed).unwrap();
    workspace.commit_close(removed).unwrap();
    for _ in 0..=220 {
        assert!(workspace.projection(1000.0).mounted_are_disjoint());
        workspace.tick(Duration::from_millis(1));
    }
}

#[test]
fn inserted_pane_moves_neighbors_without_overlapping_or_losing_focus() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 2], 900.0);
    let second = workspace.order().nth(1).unwrap();
    let inserted = card(CardWidth::Fixed(300.0));
    let inserted_id = inserted.id;
    let update = workspace.add_card(inserted, 1, true).unwrap();
    assert!(update.transitions.contains(&VisibilityTransition {
        id: inserted_id,
        from: VisibilityClass::Offscreen,
        to: VisibilityClass::Visible,
    }));
    let initial = workspace
        .presentation_geometry()
        .card(second)
        .unwrap()
        .start;
    let target = workspace.geometry().card(second).unwrap().start;
    assert!(initial < target);
    assert_eq!(workspace.focused(), Some(inserted_id));
    assert_eq!(workspace.take_widget_focus_request(), Some(inserted_id));
    // Only the opening pane is at a width it will keep; its neighbour is
    // still being moved by the same transition.
    assert!(workspace.width_is_settled(inserted_id));
    assert!(!workspace.width_is_settled(second));
    assert_eq!(
        workspace.visibility(inserted_id),
        Some(VisibilityClass::Visible)
    );
    let final_width = workspace
        .geometry()
        .card(inserted_id)
        .unwrap()
        .width_within_boundaries();
    let opening = |workspace: &Workspace| {
        workspace
            .projection(900.0)
            .mounted
            .into_iter()
            .find(|pane| pane.id == inserted_id)
            .unwrap()
    };
    assert!(opening(&workspace).width < final_width);
    assert_eq!(opening(&workspace).content_width, final_width);
    workspace.tick(Duration::from_millis(80));
    let intermediate = workspace
        .presentation_geometry()
        .card(second)
        .unwrap()
        .start;
    assert!(intermediate > initial && intermediate < target);
    assert!(workspace.projection(900.0).mounted_are_disjoint());
    assert!(opening(&workspace).width < final_width);
    assert_eq!(opening(&workspace).content_width, final_width);
    workspace.tick(LAYOUT_DURATION);
    assert_eq!(opening(&workspace).width, final_width);
    assert_eq!(opening(&workspace).content_width, final_width);
    assert_eq!(workspace.take_widget_focus_request(), None);
    assert!(workspace.width_is_settled(second));
    assert_eq!(
        workspace
            .presentation_geometry()
            .card(second)
            .unwrap()
            .start,
        target
    );
    for _ in 0..120 {
        if !workspace.is_animating() {
            break;
        }
        workspace.tick(Duration::from_millis(16));
        assert!(workspace.projection(900.0).mounted_are_disjoint());
    }
    assert!(!workspace.is_animating());
    assert_eq!(workspace.focused(), Some(inserted_id));
}

#[test]
fn opening_panes_mount_at_their_final_width_across_rapid_insertions_and_width_retargets() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(480.0)], 1200.0);
    let first = card(CardWidth::Fixed(480.0));
    let first_id = first.id;
    let update = workspace.add_card(first, 1, true).unwrap();
    assert!(
        update
            .transitions
            .iter()
            .any(|transition| transition.id == first_id && transition.to.is_mounted())
    );
    assert_eq!(workspace.take_widget_focus_request(), Some(first_id));
    workspace.tick(Duration::from_millis(80));
    let second = card(CardWidth::Fixed(480.0));
    let second_id = second.id;
    workspace.add_card(second, 2, true).unwrap();
    assert_eq!(workspace.take_widget_focus_request(), Some(second_id));
    workspace.tick(Duration::from_millis(80));
    workspace
        .animate_card_width(first_id, CardWidth::Fixed(520.0))
        .unwrap();
    let mounted = |workspace: &Workspace, id| {
        workspace
            .projection(1200.0)
            .mounted
            .into_iter()
            .find(|card| card.id == id)
            .expect("an opening pane is mounted")
    };
    let target = |workspace: &Workspace, id| {
        workspace
            .geometry()
            .card(id)
            .unwrap()
            .width_within_boundaries()
    };
    for _ in 0..13 {
        let update = workspace.tick(Duration::from_millis(16));
        assert!(workspace.projection(1200.0).mounted_are_disjoint());
        // Contents never reflow through the widths the slot passes.
        for id in [first_id, second_id] {
            let card = mounted(&workspace, id);
            assert!(card.width < target(&workspace, id));
            assert_eq!(card.content_width, target(&workspace, id));
        }
        assert!(update.transitions.is_empty());
    }
    workspace.tick(Duration::from_millis(12));
    for id in [first_id, second_id] {
        let card = mounted(&workspace, id);
        assert_eq!(card.width, target(&workspace, id));
        assert_eq!(card.content_width, target(&workspace, id));
    }
}

#[test]
fn a_pane_opened_past_the_viewport_edge_is_visible_while_the_camera_travels() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.5); 2], 800.0);
    let opened = card(CardWidth::Fraction(0.5));
    let id = opened.id;
    let update = workspace.add_card(opened, 2, true).unwrap();
    assert!(update.transitions.contains(&VisibilityTransition {
        id,
        from: VisibilityClass::Offscreen,
        to: VisibilityClass::Visible,
    }));
    let pane = workspace
        .projection(800.0)
        .mounted
        .into_iter()
        .find(|pane| pane.id == id)
        .unwrap();
    // Its slot has not been scrolled to yet.
    assert!(pane.start >= workspace.camera.offset() + 800.0);
    assert_eq!(pane.visibility, VisibilityClass::Visible);
    assert!(!workspace.is_in_viewport(id));
    for _ in 0..40 {
        let update = workspace.tick(Duration::from_millis(16));
        assert!(
            !update
                .transitions
                .iter()
                .any(|transition| transition.id == id)
        );
    }
    assert!(!workspace.is_animating());
    assert_eq!(workspace.visibility(id), Some(VisibilityClass::Visible));
    assert!(workspace.is_in_viewport(id));
}

#[test]
fn canceled_opening_mounts_at_full_size_and_removed_openings_never_reappear() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0)], 900.0);
    let opening = card(CardWidth::Fixed(300.0));
    let id = opening.id;
    workspace.add_card(opening, 1, true).unwrap();
    workspace.resize_viewport(1000.0);
    assert!(
        workspace
            .projection(1000.0)
            .mounted_ids()
            .any(|mounted| mounted == id)
    );
    assert_eq!(workspace.take_widget_focus_request(), Some(id));
    let removed = card(CardWidth::Fixed(300.0));
    let removed_id = removed.id;
    workspace.add_card(removed, 2, true).unwrap();
    workspace.request_close(removed_id).unwrap();
    workspace.commit_close(removed_id).unwrap();
    workspace.tick(LAYOUT_DURATION);
    assert!(workspace.card(removed_id).is_none());
    assert!(
        !workspace
            .projection(1000.0)
            .mounted_ids()
            .any(|mounted| mounted == removed_id)
    );
    assert!(workspace.opening.is_empty());
}

#[test]
fn a_pane_the_camera_only_passes_is_told_apart_from_its_destination() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 8], 600.0);
    let ids: Vec<_> = workspace.order().collect();
    assert!(!workspace.is_passing(ids[0]));
    workspace.focus(ids[7]).unwrap();
    // The pane being left is still on screen without being where the
    // camera is going. One in between is not on screen yet.
    assert!(workspace.is_passing(ids[0]));
    assert!(!workspace.stays_visible(ids[0]));
    assert!(!workspace.is_passing(ids[4]));
    assert!(!workspace.is_passing(ids[7]));
    assert!(workspace.stays_visible(ids[7]));
    let mut crossed = false;
    for _ in 0..240 {
        workspace.tick(Duration::from_millis(16));
        crossed |= workspace.is_passing(ids[4]);
        assert!(!workspace.is_passing(ids[7]));
    }
    assert!(crossed);
    assert!(!workspace.is_animating());
    assert!(ids.iter().all(|id| !workspace.is_passing(*id)));
}

#[test]
fn first_pane_has_its_space_immediately() {
    let mut workspace = Workspace::default();
    workspace.resize_viewport(900.0);
    let first = card(CardWidth::Fixed(300.0));
    let id = first.id;
    workspace.add_card(first, 0, true).unwrap();
    assert!(!workspace.is_animating());
    assert!(
        workspace
            .projection(900.0)
            .mounted_ids()
            .any(|mounted| mounted == id)
    );
    assert_eq!(workspace.take_widget_focus_request(), Some(id));
}
#[test]
fn held_navigation_reaches_the_strip_edge_without_restarting_the_camera() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 4], 400.0);
    for _ in 0..3 {
        workspace.focus_adjacent(FocusDirection::Right).unwrap();
        workspace.tick(Duration::from_millis(20));
    }
    let target = workspace.camera().target();
    for _ in 0..20 {
        workspace.focus_adjacent(FocusDirection::Right).unwrap();
        workspace.tick(Duration::from_millis(20));
    }
    assert_eq!(workspace.focused_index(), Some(3));
    assert!((workspace.camera().offset() - target).abs() < 1.0);

    workspace.native_scroll(0.0, 400.0);
    assert!(!workspace.camera().is_animating());
    // A boundary key must still reveal its focused column after manual
    // scrolling away, including a restored worktree's offscreen focus.
    workspace.focus_adjacent(FocusDirection::Right).unwrap();
    assert!(workspace.camera().is_animating());
    assert_eq!(workspace.camera().target(), target);
}

#[test]
fn visibility_tracks_identity_when_reordering_inside_the_same_bands() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 4], 600.0);
    let ids: Vec<_> = workspace.order().collect();
    assert_eq!(workspace.visibility(ids[0]), Some(VisibilityClass::Visible));
    assert_eq!(
        workspace.visibility(ids[3]),
        Some(VisibilityClass::Offscreen)
    );

    let update = workspace.reorder(ids[3], 0).unwrap();
    assert!(update.transitions.contains(&VisibilityTransition {
        id: ids[3],
        from: VisibilityClass::Offscreen,
        to: VisibilityClass::Visible,
    }));
    assert_eq!(workspace.card(ids[3]).unwrap().id, ids[3]);
    assert_eq!(workspace.focused_index(), Some(1));
    let projection = workspace.projection(600.0);
    for mounted in projection.mounted {
        assert_eq!(workspace.visibility(mounted.id), Some(mounted.visibility));
    }

    workspace.request_close(ids[3]).unwrap();
    workspace.commit_close(ids[3]).unwrap();
    assert_eq!(workspace.card(ids[3]), None);
    assert_eq!(workspace.visibility(ids[3]), None);
    assert_eq!(workspace.focused_index(), Some(0));
}

#[test]
fn scrolling_within_a_band_emits_no_duplicate_exposure_changes() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 6], 600.0);
    let initial: HashMap<_, _> = workspace.mounted_visibility().collect();
    for offset in [1.0, 2.0, 3.0] {
        let update = workspace.native_scroll(offset, 600.0);
        assert!(update.offset_changed);
        assert!(update.transitions.is_empty());
        assert_eq!(
            workspace.mounted_visibility().collect::<HashMap<_, _>>(),
            initial
        );
    }
    let update = workspace.native_scroll(2_000.0, 600.0);
    for (id, class) in initial {
        assert!(update.transitions.contains(&VisibilityTransition {
            id,
            from: class,
            to: VisibilityClass::Offscreen,
        }));
    }
    assert!(
        workspace
            .native_scroll(2_000.0, 600.0)
            .transitions
            .is_empty()
    );
}

#[test]
fn unchanged_width_does_not_restart_reveal_after_manual_scrolling() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 4], 600.0);
    workspace.native_scroll(700.0, 600.0);
    let camera = workspace.camera();
    assert_eq!(
        workspace.resize_viewport(600.0),
        ViewportUpdate::unchanged()
    );
    assert_eq!(workspace.camera(), camera);
    assert!(!workspace.camera().is_animating());
}

#[test]
fn a_card_name_is_bounded_and_stripped_of_formatting() {
    // The card's process chooses this string, and it reaches the card
    // header, five accessibility strings, the header bar, the compositor
    // toplevel title and the state database.
    assert_eq!(normalize_card_name("  fish  "), Some("fish".into()));
    assert_eq!(
        normalize_card_name("two\nlines\u{2028}and\tmore"),
        Some("two lines and more".into())
    );
    // A bidi override could reorder the window title around the
    // application name and make one card impersonate another.
    assert_eq!(
        normalize_card_name("safe\u{202e}gnitiops"),
        Some("safegnitiops".into())
    );
    assert_eq!(normalize_card_name("\u{7}\u{1b}"), None);
    assert_eq!(normalize_card_name(""), None);
    assert_eq!(normalize_card_name("   \n\t "), None);

    let flood = "A".repeat(20_000_000);
    let normalized = normalize_card_name(&flood).expect("letters survive");
    assert_eq!(normalized.chars().count(), MAX_CARD_NAME_CHARS);
    // Truncation counts characters, so a multi-byte name cannot smuggle
    // more than the bound past it either.
    let wide = "→".repeat(1_000);
    assert_eq!(
        normalize_card_name(&wide)
            .expect("arrows survive")
            .chars()
            .count(),
        MAX_CARD_NAME_CHARS
    );
}

#[test]
fn every_ingress_normalises_the_name_it_is_given() {
    // Names arrive from a reported title, a directory name and a restored
    // session. Normalising at both constructors is what makes the bound
    // hold for all of them, including the ones a restart replays.
    let hostile = format!("we\u{202e}b\n{}", "A".repeat(20_000_000));
    let card = WorkspaceCard::new(CardId::new(), hostile.clone(), CardWidth::Fixed(320.0))
        .expect("letters survive");
    assert_eq!(card.accessible_name.chars().count(), MAX_CARD_NAME_CHARS);
    assert!(!card.accessible_name.contains('\u{202e}'));

    let mut workspace = Workspace::default();
    workspace.resize_viewport(600.0);
    let id = card.id;
    workspace.add_card(card, 0, true).unwrap();
    workspace.rename_card(id, hostile).unwrap();
    let renamed = &workspace.cards()[0].accessible_name;
    assert_eq!(renamed.chars().count(), MAX_CARD_NAME_CHARS);
    assert!(!renamed.contains('\u{202e}'));

    // A name of nothing legible is refused, so a card keeps the one it had
    // rather than losing its header, its accessible name and the window
    // title at once.
    assert!(workspace.rename_card(id, "\u{202e}\u{7}").is_err());
    assert_eq!(
        workspace.cards()[0].accessible_name.chars().count(),
        MAX_CARD_NAME_CHARS
    );
}

#[test]
fn prefix_geometry_is_monotonic_and_exact_for_many_width_combinations() {
    let choices = [
        CardWidth::Fixed(240.0),
        CardWidth::Fixed(417.0),
        CardWidth::Fraction(0.5),
        CardWidth::Fraction(1.25),
    ];
    for a in choices {
        for b in choices {
            for c in choices {
                let workspace = workspace_with_widths(&[a, b, c], 800.0);
                let cards = workspace.geometry().cards();
                assert_eq!(cards.len(), 3);
                assert!(cards.windows(2).all(|pair| pair[0].end <= pair[1].start));
                assert_eq!(cards[1].start, cards[0].end + workspace.config.gap);
                assert_eq!(cards[2].start, cards[1].end + workspace.config.gap);
                assert_eq!(
                    workspace.geometry().total_width(),
                    (cards[2].end + workspace.config.trailing_padding).max(800.0)
                );
            }
        }
    }
}

#[test]
fn the_card_at_the_viewport_edge_follows_the_camera() {
    let mut filled = workspace_with_widths(&[CardWidth::Fraction(0.5); 4], 1_000.0);
    let cards: Vec<_> = filled
        .geometry()
        .cards()
        .iter()
        .map(|card| card.id)
        .collect();
    // Unscrolled, the second of four half-width cards meets the edge.
    assert_eq!(filled.card_at_viewport_edge(), Some(cards[1]));
    filled.camera.jump_to(250.0);
    assert_eq!(filled.card_at_viewport_edge(), None);
    filled.camera.jump_to(500.0);
    assert_eq!(filled.card_at_viewport_edge(), Some(cards[2]));

    let underfilled = workspace_with_widths(&[CardWidth::Fraction(0.3); 2], 800.0);
    assert_eq!(
        underfilled.card_at_viewport_edge(),
        Some(underfilled.cards()[1].id)
    );
    let lone = workspace_with_widths(&[CardWidth::Fraction(0.5)], 800.0);
    assert_eq!(lone.card_at_viewport_edge(), lone.focused());
}

#[test]
fn focus_offset_moves_only_far_enough_to_expose_a_hidden_edge() {
    let workspace = workspace_with_widths(
        &[
            CardWidth::Fixed(480.0),
            CardWidth::Fixed(480.0),
            CardWidth::Fixed(480.0),
        ],
        700.0,
    );
    let geometry = workspace.geometry();
    let ids: Vec<_> = workspace.order().collect();
    assert_eq!(geometry.focus_offset(ids[0], 700.0, 0.0), Some(0.0));
    assert_eq!(geometry.focus_offset(ids[1], 700.0, 0.0), Some(260.0));
    assert_eq!(geometry.focus_offset(ids[1], 700.0, 300.0), Some(300.0));
    assert_eq!(geometry.focus_offset(ids[1], 700.0, 700.0), Some(480.0));
    assert_eq!(geometry.focus_offset(ids[2], 700.0, 260.0), Some(740.0));
    assert_eq!(geometry.focus_offset(ids[0], 700.0, 260.0), Some(0.0));
}

#[test]
fn focus_never_rests_on_part_of_a_wide_pane_beside_a_narrow_pair() {
    for widths in [[1.0, 0.5, 0.5], [0.5, 0.5, 1.0]] {
        let mut workspace = workspace_with_widths(&widths.map(CardWidth::Fraction), 850.0);
        let ids: Vec<_> = workspace.order().collect();
        let geometry = workspace.geometry().clone();
        // The pair keeps its widths: neither half fills.
        assert_eq!(
            ids.iter()
                .map(|id| geometry.card(*id).unwrap().width())
                .collect::<Vec<_>>(),
            widths.map(|fraction| fraction * 850.0).to_vec(),
            "{widths:?}"
        );
        // Walk focus across the strip and back; wherever it rests, every
        // pane in view is whole.
        let walk = (0..ids.len()).chain((0..ids.len()).rev());
        for index in walk {
            workspace.focus(ids[index]).unwrap();
            workspace.tick(Duration::from_secs(2));
            let offset = workspace.camera().offset();
            let geometry = workspace.geometry();
            for id in &ids {
                let card = geometry.card(*id).unwrap();
                let shown = (card.end.min(offset + 850.0) - card.start.max(offset)).max(0.0);
                assert!(
                    shown <= 0.5 || (shown - card.width()).abs() <= 0.5,
                    "{widths:?}: focusing {index} rests at {offset} with {card:?} cut"
                );
            }
            let focused = geometry.card(ids[index]).unwrap();
            assert!(focused.start >= offset - 0.5 && focused.end <= offset + 850.5);
        }
    }
}

/// Panes someone sized rarely tile the strip. A pane that is already whole in
/// view then keeps the view where it is, however it takes the focus: tidying
/// what is cut beside it would throw the pane to the other side.
#[test]
fn focusing_a_pane_whole_in_view_never_moves_the_strip() {
    // Three panes and part of the fourth are in view. The third with the two
    // after it would fill the strip exactly.
    let widths = [600.0, 600.0, 720.0, 640.0, 640.0].map(CardWidth::Fixed);
    let ways: [fn(&mut Workspace, CardId); 3] = [
        |workspace, id| drop(workspace.focus(id).unwrap()),
        |workspace, id| drop(workspace.focus_pressed(id).unwrap()),
        |workspace, id| {
            let first = workspace.order().nth(1).unwrap();
            workspace.focus(first).unwrap();
            workspace.focus_adjacent(FocusDirection::Right).unwrap();
            assert_eq!(workspace.focused(), Some(id));
        },
    ];
    for way in ways {
        let mut workspace = workspace_with_widths(&widths, 2_000.0);
        let third = workspace.order().nth(2).unwrap();
        assert_eq!(workspace.camera().target(), 0.0);
        assert!(workspace.rests_in_view(third));
        way(&mut workspace, third);
        assert_eq!(workspace.focused(), Some(third));
        assert_eq!(workspace.camera().target(), 0.0);
    }
}

/// A press in a pane that is partly out of view shows the rest of it and
/// moves no further, so what was pressed stays near the pointer.
#[test]
fn a_press_in_a_cut_pane_shows_only_the_rest_of_it() {
    let widths = [600.0, 600.0, 920.0, 580.0, 500.0].map(CardWidth::Fixed);
    let mut workspace = workspace_with_widths(&widths, 2_000.0);
    let ids: Vec<_> = workspace.order().collect();
    workspace.focus_pressed(ids[2]).unwrap();
    assert_eq!(workspace.camera().target(), 120.0);
    // Its keyboard request arriving after the press asks for no more.
    workspace.focus(ids[2]).unwrap();
    assert_eq!(workspace.camera().target(), 120.0);
    workspace.focus_pressed(ids[0]).unwrap();
    assert_eq!(workspace.camera().target(), 0.0);
}

/// A pane wider than the strip stays where it was scrolled to when pressed,
/// rather than going back to its leading edge.
#[test]
fn a_press_in_a_pane_wider_than_the_view_leaves_it_where_it_was_scrolled() {
    let widths = [600.0, 1_500.0, 600.0].map(CardWidth::Fixed);
    let mut workspace = workspace_with_widths(&widths, 1_000.0);
    let wide = workspace.order().nth(1).unwrap();
    let card = workspace.geometry().card(wide).unwrap();
    for (from, to) in [(200.0, 200.0), (-100.0, 0.0), (700.0, 500.0)] {
        workspace.native_scroll(card.start + from, 1_000.0);
        workspace.focus_pressed(wide).unwrap();
        assert_eq!(workspace.camera().target(), card.start + to);
    }
}

#[test]
fn a_drag_through_a_tiling_width_leaves_the_camera_where_it_was() {
    // Three 500px panes overflow 800px, so focusing the middle one rests
    // with its neighbour partly shown. Dragging it to 300px would let
    // [500, 300] tile the viewport; mid-drag the camera stays put.
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 3], 800.0);
    let middle = workspace.order().nth(1).unwrap();
    workspace.focus(middle).unwrap();
    workspace.tick(Duration::from_secs(2));
    let before = workspace.camera().target();
    workspace.begin_card_resize(middle);
    workspace
        .set_card_width(middle, CardWidth::Fixed(300.0))
        .unwrap();
    workspace.tick(Duration::from_secs(2));
    let during = workspace.camera().target();
    let card = workspace.geometry().card(middle).unwrap();
    assert!(card.start >= during - 0.5 && card.end <= during + 800.5);
    assert_eq!(
        during,
        workspace
            .geometry()
            .focus_offset(middle, 800.0, before)
            .unwrap()
    );
    let _ = workspace.finish_card_resize(middle);
    workspace.tick(Duration::from_secs(2));
    let rest = workspace.camera().target();
    assert_eq!(
        Some(rest),
        workspace.geometry().rest_offset(middle, 800.0, during)
    );
}

/// Tab into a pane that is cut off or out of view brings all of it in and
/// gives it the focus. While all of it shows, the strip stays where the
/// person left it.
#[test]
fn the_view_follows_the_keyboard_into_a_pane_that_is_not_whole_in_view() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 3], 800.0);
    let [first, middle, last] = workspace.order().collect::<Vec<_>>()[..] else {
        panic!("three panes");
    };
    let _ = workspace.take_widget_focus_request();
    let whole = |workspace: &Workspace, id| {
        let card = workspace.geometry().card(id).unwrap();
        let offset = workspace.camera().target();
        card.start >= offset - 0.5 && card.end <= offset + 800.5
    };
    assert!(!whole(&workspace, middle), "the middle pane is cut off");

    workspace.follow_keyboard(middle, 0.0..40.0).unwrap();
    assert_eq!(workspace.focused(), Some(middle));
    assert!(whole(&workspace, middle));
    assert_eq!(
        workspace.take_widget_focus_request(),
        None,
        "the keyboard is already on the control Tab reached"
    );
    workspace.tick(Duration::from_secs(2));

    // On through the pane, and on into the next, out of view until now.
    let rest = workspace.camera().target();
    workspace.follow_keyboard(middle, 460.0..500.0).unwrap();
    assert_eq!(workspace.camera().target(), rest);
    workspace.follow_keyboard(last, 0.0..40.0).unwrap();
    assert!(whole(&workspace, last));
    workspace.tick(Duration::from_secs(2));

    // Scrolled half away by hand, the pane comes back with the next Tab in it.
    let _ = workspace.native_scroll(500.0, 800.0);
    assert!(!whole(&workspace, last));
    workspace.follow_keyboard(last, 0.0..40.0).unwrap();
    assert!(whole(&workspace, last));

    let mut roomy = workspace_with_widths(&[CardWidth::Fixed(500.0); 3], 1_100.0);
    let next = roomy.order().nth(1).unwrap();
    let before = roomy.camera().target();
    roomy.follow_keyboard(next, 0.0..40.0).unwrap();
    assert_eq!(roomy.focused(), Some(next));
    assert_eq!(roomy.camera().target(), before, "all of it already shows");

    let gone = CardId::new();
    assert_eq!(
        workspace.follow_keyboard(gone, 0.0..40.0),
        Err(WorkspaceError::UnknownCard(gone))
    );
    assert_ne!(workspace.focused(), Some(first));
}

/// A pane wider than the window can't show whole: Tab into it shows its
/// leading edge, and Tab within it moves the strip only for a control that
/// is out of view.
#[test]
fn the_view_follows_the_keyboard_across_a_pane_wider_than_the_window() {
    let mut workspace =
        workspace_with_widths(&[CardWidth::Fixed(500.0), CardWidth::Fixed(1_200.0)], 800.0);
    let [narrow, wide] = workspace.order().collect::<Vec<_>>()[..] else {
        panic!("two panes");
    };
    let start = workspace.geometry().card(wide).unwrap().start;
    let mut follow = |id, control| {
        workspace.follow_keyboard(id, control).unwrap();
        let target = workspace.camera().target();
        workspace.tick(Duration::from_secs(2));
        target - start
    };
    assert_eq!(follow(wide, 0.0..100.0), 0.0, "its leading edge");
    assert_eq!(follow(wide, 600.0..700.0), 0.0, "already in view");
    assert_eq!(follow(wide, 1_000.0..1_100.0), 300.0);
    assert_eq!(follow(wide, 400.0..500.0), 300.0, "still in view");
    assert_eq!(follow(wide, 0.0..100.0), 0.0);
    // Shift+Tab from after it arrives at its last control.
    follow(narrow, 0.0..100.0);
    assert_eq!(follow(wide, 1_100.0..1_200.0), 400.0);
}

/// The strip's work on the UI path at a long session's scale: 60 open
/// panes of mixed widths in an 850px strip. Each figure is the mean cost
/// of one call. Run it optimized:
///
/// ```sh
/// scripts/cargo-gate test --locked --profile local -p cagents-ui \
///     --lib -- --ignored --nocapture workspace::tests::strip_workload
/// ```
#[test]
#[ignore = "timing workload; run optimized with --ignored --nocapture"]
fn strip_workload() {
    use std::time::Instant;
    const PANES: usize = 60;
    const ROUNDS: usize = 50;
    let widths: Vec<_> = (0..PANES)
        .map(|index| CardWidth::Fraction([1.0, 0.5, 0.5, 1.0 / 3.0, 2.0 / 3.0][index % 5]))
        .collect();
    let mut workspace = workspace_with_widths(&widths, 850.0);
    let ids: Vec<_> = workspace.order().collect();
    let mean = |start: Instant, calls: usize| start.elapsed().as_secs_f64() * 1e6 / calls as f64;

    let start = Instant::now();
    for _ in 0..ROUNDS {
        for id in &ids {
            workspace.focus(*id).unwrap();
        }
    }
    let focus = mean(start, ROUNDS * PANES);

    let start = Instant::now();
    let mut presets = 0;
    for _ in 0..ROUNDS {
        for id in &ids {
            presets += usize::from(workspace.next_width_preset(*id, 6).is_some());
        }
    }
    let cycle = mean(start, ROUNDS * PANES);
    assert_eq!(presets, ROUNDS * PANES);

    let dragged = ids[PANES / 2];
    workspace.focus(dragged).unwrap();
    workspace.begin_card_resize(dragged);
    let start = Instant::now();
    for step in 0..ROUNDS * 20 {
        let width = 300.0 + (step % 500) as f32;
        workspace
            .set_card_width(dragged, CardWidth::Fixed(width))
            .unwrap();
    }
    let drag = mean(start, ROUNDS * 20);

    let start = Instant::now();
    for step in 0..ROUNDS * 20 {
        workspace.resize_viewport(850.0 + (step % 850) as f32);
    }
    let reflow = mean(start, ROUNDS * 20);

    eprintln!(
        "strip workload, {PANES} panes: focus {focus:.2} us, width preset {cycle:.2} us, \
             drag step {drag:.2} us, viewport reflow {reflow:.2} us"
    );
}

/// Full-width cycling sized a pane to the viewport, where rounding left
/// `end - viewport` an ulp above `start` and `clamp` panicked.
#[test]
fn focus_offset_tolerates_a_pane_rounded_to_the_viewport_width() {
    for viewport in [552.6667_f32, 700.0, 1023.3, 1658.0, 1919.7] {
        for fraction in [1.0_f32, 2.0 / 3.0, 0.5, 1.0 / 3.0] {
            let workspace = workspace_with_widths(
                &[
                    CardWidth::Fraction(fraction),
                    CardWidth::Fraction(fraction),
                    CardWidth::Fraction(fraction),
                ],
                viewport,
            );
            let geometry = workspace.geometry();
            for id in workspace.order() {
                let card = geometry.card(id).unwrap();
                for current in [0.0, card.start, card.end, f32::NAN, f32::INFINITY] {
                    let offset = geometry.focus_offset(id, viewport, current).unwrap();
                    assert!(
                        (0.0..=geometry.max_offset(viewport)).contains(&offset),
                        "offset {offset} outside the strip at viewport {viewport}"
                    );
                }
                assert!(geometry.focus_offset(id, f32::NAN, 0.0).is_some());
            }
        }
    }

    // In f32, this pane is exactly as wide as the viewport, yet
    // `end - viewport` is 100.30005, above `start`.
    let (start, viewport) = (100.3_f32, 1658.7_f32);
    let end = start + viewport;
    assert!(end - start <= viewport && end - viewport > start);
    let id = CardId::new();
    let geometry = StripGeometry {
        cards: vec![CardGeometry {
            id,
            index: 0,
            start,
            end,
        }],
        prefix_ends: vec![end],
        total_width: end + 8.0,
        filled: Vec::new(),
    };
    assert_eq!(geometry.focus_offset(id, viewport, 0.0), Some(start));
}

#[test]
fn the_camera_takes_its_target_once_the_rest_of_the_way_cannot_be_seen() {
    let frame = Duration::from_micros(16_667);
    let mut camera = Camera::new(WorkspaceConfig::default().animation_omega).unwrap();
    camera.animate_to(1_000.0);
    let mut elapsed = Duration::ZERO;
    let mut previous = camera.offset();
    while camera.is_animating() {
        previous = camera.offset();
        camera.step(frame);
        elapsed += frame;
        assert!(elapsed < Duration::from_secs(1), "the camera never settled");
    }
    assert_eq!(camera.offset(), 1_000.0);
    assert_eq!(camera.velocity(), 0.0);
    // The last frame is the one that closes the remaining half pixel, so
    // nothing jumps; and the strip stops rebuilding well before the old
    // quarter-pixel, half-pixel-per-second rule let it (some 460 ms).
    assert!(camera.offset() - previous < 1.0);
    assert!(elapsed < Duration::from_millis(360), "{elapsed:?}");
    assert!(!camera.step(frame));
}

#[test]
fn a_camera_passing_its_target_at_speed_is_not_stopped_on_it() {
    let mut camera = Camera::new(WorkspaceConfig::default().animation_omega).unwrap();
    camera.animate_to(1_000.0);
    camera.step(Duration::from_millis(40));
    let passing = camera.offset();
    assert!(camera.velocity() > SETTLE_SPEED);

    // Retargeted to where it already is, the camera is on its target but
    // still carrying its speed, and has to be let run on and come back.
    camera.animate_to(passing);
    assert!(camera.is_animating());
    camera.step(Duration::from_millis(4));
    assert!(camera.is_animating());
    assert!(camera.offset() > passing);
    for _ in 0..120 {
        camera.step(Duration::from_micros(16_667));
    }
    assert!(!camera.is_animating());
    assert_eq!(camera.offset(), passing);
}

#[test]
fn navigating_past_an_end_of_the_strip_leaves_the_keyboard_where_it_is() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 4], 1_000.0);
    let ids = workspace.order().collect::<Vec<_>>();
    for (end, direction) in [
        (ids[0], FocusDirection::Left),
        (ids[3], FocusDirection::Right),
    ] {
        workspace.focus(end).unwrap();
        while workspace.is_animating() {
            workspace.tick(Duration::from_millis(16));
        }
        assert_eq!(workspace.take_widget_focus_request(), Some(end));

        assert_eq!(
            workspace.focus_adjacent(direction).unwrap(),
            ViewportUpdate::unchanged()
        );
        assert_eq!(workspace.focused(), Some(end));
        assert_eq!(workspace.take_widget_focus_request(), None);
        assert!(!workspace.is_animating());
    }

    // A pane the user scrolled away from is still brought back.
    workspace.native_scroll(0.0, 1_000.0);
    workspace.focus_adjacent(FocusDirection::Right).unwrap();
    assert_eq!(workspace.camera().target(), 1_000.0);
    assert_eq!(workspace.take_widget_focus_request(), None);

    // Anywhere else the neighbour takes the keyboard as before.
    workspace.focus_adjacent(FocusDirection::Left).unwrap();
    assert_eq!(workspace.take_widget_focus_request(), Some(ids[2]));
}

#[test]
fn a_far_destination_mounts_and_takes_the_keyboard_before_the_camera_arrives() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 12], 1_000.0);
    let ids = workspace.order().collect::<Vec<_>>();
    workspace.take_widget_focus_request();
    let mounted = |workspace: &Workspace| -> Vec<usize> {
        workspace
            .projection(1_000.0)
            .mounted_ids()
            .map(|id| ids.iter().position(|candidate| *candidate == id).unwrap())
            .collect()
    };
    // Two panes fill the viewport and the overscan reaches one more.
    assert_eq!(mounted(&workspace), [0, 1, 2]);

    let update = workspace.focus(ids[9]).unwrap();
    // The camera has not moved, yet the destination is already what the
    // strip mounts, reveals and hands the keyboard to. The panes it will
    // pass on the way are not mounted for it.
    assert_eq!(workspace.camera().offset(), 0.0);
    assert_eq!(workspace.camera().target(), 4_000.0);
    assert_eq!(workspace.take_widget_focus_request(), Some(ids[9]));
    assert_eq!(mounted(&workspace), [0, 1, 2, 8, 9]);
    for index in [0, 1, 8, 9] {
        assert_eq!(
            workspace.visibility(ids[index]),
            Some(VisibilityClass::Visible)
        );
    }
    assert_eq!(
        workspace.visibility(ids[2]),
        Some(VisibilityClass::Overscan)
    );
    assert_eq!(
        update.transitions,
        [8, 9].map(|index| VisibilityTransition {
            id: ids[index],
            from: VisibilityClass::Offscreen,
            to: VisibilityClass::Visible,
        })
    );
    let projection = workspace.projection(1_000.0);
    assert!(projection.mounted_are_disjoint());
    assert_eq!(
        projection
            .mounted
            .iter()
            .map(|card| card.visibility)
            .collect::<Vec<_>>(),
        [
            VisibilityClass::Visible,
            VisibilityClass::Visible,
            VisibilityClass::Overscan,
            VisibilityClass::Visible,
            VisibilityClass::Visible,
        ]
    );

    // Arriving changes nothing about the destination: it never leaves the
    // mounted set or drops out of the visible class on the way.
    while workspace.is_animating() {
        let update = workspace.tick(Duration::from_millis(16));
        assert!(
            update
                .transitions
                .iter()
                .all(|transition| ![ids[8], ids[9]].contains(&transition.id))
        );
        assert!(workspace.projection(1_000.0).mounted_are_disjoint());
    }
    assert_eq!(mounted(&workspace), [7, 8, 9, 10]);
}

#[test]
fn a_destination_is_released_when_navigation_retargets_or_the_user_scrolls_away() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 12], 1_000.0);
    let ids = workspace.order().collect::<Vec<_>>();
    workspace.focus(ids[9]).unwrap();
    assert_eq!(workspace.visibility(ids[9]), Some(VisibilityClass::Visible));

    // Held navigation moves the destination on; the one it skipped holds
    // nothing.
    let update = workspace.focus(ids[5]).unwrap();
    assert_eq!(
        workspace.visibility(ids[9]),
        Some(VisibilityClass::Offscreen)
    );
    assert_eq!(workspace.visibility(ids[5]), Some(VisibilityClass::Visible));
    assert!(update.transitions.contains(&VisibilityTransition {
        id: ids[9],
        from: VisibilityClass::Visible,
        to: VisibilityClass::Offscreen,
    }));
    assert_eq!(workspace.take_widget_focus_request(), Some(ids[5]));

    // A scroll of the user's own cancels the journey, and with it the
    // claim of a destination the camera will no longer reach.
    workspace.tick(Duration::from_millis(16));
    let update = workspace.native_scroll(40.0, 1_000.0);
    assert!(!workspace.is_animating());
    assert_eq!(
        workspace.visibility(ids[5]),
        Some(VisibilityClass::Offscreen)
    );
    assert!(update.transitions.contains(&VisibilityTransition {
        id: ids[5],
        from: VisibilityClass::Visible,
        to: VisibilityClass::Offscreen,
    }));
    assert_eq!(
        workspace
            .projection(1_000.0)
            .mounted_ids()
            .collect::<Vec<_>>(),
        ids[..3]
    );
}

#[test]
fn a_destination_is_not_mounted_before_the_viewport_is_measured() {
    let mut workspace = Workspace::default();
    for index in 0..12 {
        workspace
            .add_card(card(CardWidth::Fixed(500.0)), index, index == 0)
            .unwrap();
    }
    let ids = workspace.order().collect::<Vec<_>>();
    workspace.focus(ids[9]).unwrap();
    // Nothing is on screen in a viewport with no width, so the keyboard
    // waits for the measurement rather than going to an unmounted pane.
    assert_eq!(
        workspace.visibility(ids[9]),
        Some(VisibilityClass::Offscreen)
    );
    assert_eq!(workspace.take_widget_focus_request(), None);
    workspace.resize_viewport(1_000.0);
    assert_eq!(workspace.take_widget_focus_request(), Some(ids[9]));
}

#[test]
fn hover_activation_preserves_the_camera_and_does_not_repeat_widget_focus() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.5); 3], 1_000.0);
    let ids = workspace.order().collect::<Vec<_>>();
    workspace.native_scroll(125.0, 1_000.0);
    workspace.take_widget_focus_request();
    let camera = workspace.camera();
    workspace.focus_without_scrolling(ids[1]).unwrap();
    assert_eq!(workspace.camera(), camera);
    assert_eq!(workspace.focused(), Some(ids[1]));
    assert_eq!(workspace.take_widget_focus_request(), Some(ids[1]));
    workspace.focus_without_scrolling(ids[1]).unwrap();
    assert_eq!(workspace.take_widget_focus_request(), None);
    workspace.focus(ids[2]).unwrap();
    let moving = workspace.camera();
    workspace.focus_without_scrolling(ids[0]).unwrap();
    assert_eq!(workspace.camera(), moving);
}

#[test]
fn cycled_fractional_columns_use_the_actual_viewport_and_fill_it_when_unreadable() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.61)], 320.0);
    let id = workspace.focused().unwrap();
    workspace
        .add_card(card(CardWidth::Fraction(1.0)), 1, false)
        .unwrap();
    for viewport in [320.0, 800.0, 3_840.0] {
        workspace.resize_viewport(viewport);
        workspace
            .set_card_width(id, CardWidth::Fraction(0.61))
            .unwrap();
        for fraction in [2.0 / 3.0, 1.0, 1.0 / 3.0, 0.5, 2.0 / 3.0] {
            let next = workspace.card(id).unwrap().width.next_preset(&BASE_PRESETS);
            workspace.set_card_width(id, next).unwrap();
            // Beside the full-width pane the strip overflows, so a preset
            // too narrow to read fills it rather than resting half shown.
            let expected = if viewport * fraction < READABLE_PANE_WIDTH.min(viewport) {
                viewport
            } else {
                viewport * fraction
            };
            assert!((workspace.geometry().card(id).unwrap().width() - expected).abs() < 0.001);
            assert_eq!(workspace.focused(), Some(id));
        }
    }
}

#[test]
fn a_narrow_strip_pages_whole_panes_instead_of_resting_on_half_of_one() {
    // A 1500px window with the sidebar and the inspector docked leaves an
    // 850px strip. A chat kept at half width and a pane opened at full
    // width used to rest as 425px of chat beside the first 425px of an
    // 850px pane, its text and switches cut off at the strip's edge.
    let mut workspace =
        workspace_with_widths(&[CardWidth::Fraction(0.5), CardWidth::Fraction(1.0)], 850.0);
    let [chat, settings] = [workspace.cards()[0].id, workspace.cards()[1].id];
    for focused in [chat, settings, chat] {
        workspace.focus(focused).unwrap();
        workspace.tick(Duration::from_secs(2));
        let offset = workspace.camera().offset();
        for card in workspace.geometry().cards() {
            let shown = (card.end.min(offset + 850.0) - card.start.max(offset)).max(0.0);
            assert!(
                shown == 0.0 || (shown - card.width()).abs() < 0.5,
                "{:?} rests {shown}px of {}px on screen",
                card.id,
                card.width()
            );
        }
        assert_eq!(workspace.geometry().card(focused).unwrap().width(), 850.0);
    }
    // Wide enough for both, each returns to its own width.
    workspace.resize_viewport(1_700.0);
    assert_eq!(workspace.geometry().card(chat).unwrap().width(), 850.0);
    assert_eq!(workspace.cards()[0].width, CardWidth::Fraction(0.5));
}

#[test]
fn narrow_panes_that_pair_up_keep_their_widths_when_the_strip_overflows() {
    // Three half-width terminals in an 850px strip page two at a time;
    // none of them is cut by the viewport the way a pane beside a
    // full-width one was.
    let workspace = workspace_with_widths(&[CardWidth::Fraction(0.5); 3], 850.0);
    for card in workspace.geometry().cards() {
        assert_eq!(card.width(), 425.0);
    }
    // Four 0.3 panes in a 1000px strip, likewise.
    let workspace = workspace_with_widths(&[CardWidth::Fraction(0.3); 4], 1_000.0);
    for card in workspace.geometry().cards() {
        assert_eq!(card.width(), 300.0);
    }
    // A narrow pane between two full-width ones pairs with neither.
    let workspace = workspace_with_widths(
        &[
            CardWidth::Fraction(1.0),
            CardWidth::Fraction(0.5),
            CardWidth::Fraction(1.0),
        ],
        850.0,
    );
    assert_eq!(workspace.geometry().card_at(1).unwrap().width(), 850.0);
}

#[test]
fn a_resize_keeps_each_neighbour_filled_or_not_until_it_ends() {
    // A chat at 0.35 beside a 0.6 pane fits a 1200px strip. Dragging the
    // pane wider overflows it, which would have made the chat jump to the
    // full strip under the pointer.
    let mut workspace = workspace_with_widths(
        &[CardWidth::Fraction(0.35), CardWidth::Fraction(0.6)],
        1_200.0,
    );
    let [chat, pane] = [workspace.cards()[0].id, workspace.cards()[1].id];
    let before = workspace.geometry().card(chat).unwrap().width();
    workspace.begin_card_resize(pane);
    workspace
        .set_card_width(pane, CardWidth::Fixed(900.0))
        .unwrap();
    // It returns to its own width as the strip stops expanding, but not
    // to the full strip.
    assert!(before > 420.0);
    assert_eq!(workspace.geometry().card(chat).unwrap().width(), 420.0);
    assert_eq!(workspace.geometry().card(pane).unwrap().width(), 900.0);
    // Released, the strip decides again: the chat cannot share the strip
    // with a 900px pane, so it fills it.
    workspace.finish_card_resize(pane);
    assert_eq!(workspace.geometry().card(chat).unwrap().width(), 1_200.0);
}

/// The pane being resized is the one looked at, though another has the
/// keyboard and keeps it.
#[test]
fn a_resize_shows_the_pane_it_resizes_and_leaves_the_focus() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 3], 800.0);
    let [resized, _, focused] = [0, 1, 2].map(|index| workspace.cards()[index].id);
    workspace.focus(resized).unwrap();
    settled(&mut workspace);
    workspace.focus(focused).unwrap();
    // Read on from the first pane, while the last one has the keyboard.
    workspace.begin_card_resize(resized);
    workspace
        .set_card_width(resized, CardWidth::Fixed(600.0))
        .unwrap();
    for finished in [false, true] {
        if finished {
            let _ = workspace.finish_card_resize(resized);
        }
        settled(&mut workspace);
        let offset = workspace.camera().target();
        let card = workspace.geometry().card(resized).unwrap();
        assert!(card.start >= offset - 0.5 && card.end <= offset + 800.5);
        assert_eq!(workspace.focused(), Some(focused));
    }
}

fn settled(workspace: &mut Workspace) {
    for _ in 0..600 {
        if !workspace.is_animating() {
            return;
        }
        workspace.tick(Duration::from_millis(16));
    }
    panic!("the strip never settled");
}

/// `count` half-width panes in a strip `viewport` wide, settled.
fn strip_to_fit(count: usize, viewport: f32) -> Workspace {
    let mut workspace = workspace_with_widths(&vec![CardWidth::Fraction(0.5); count], viewport);
    settled(&mut workspace);
    workspace
}

fn fitted(workspace: &mut Workspace) -> Vec<CardId> {
    workspace.fit_panes(6).expect("panes to fit");
    settled(workspace);
    let offset = workspace.camera().offset();
    let end = offset + workspace.viewport_width();
    workspace
        .geometry()
        .cards()
        .iter()
        .filter(|card| card.end > card.start)
        .filter(|card| card.start >= offset - WIDTH_TOLERANCE && card.end <= end + WIDTH_TOLERANCE)
        .map(|card| card.id)
        .collect()
}

#[test]
fn fitting_puts_as_many_panes_side_by_side_as_the_minimum_allows() {
    // 1920 / 480 fits four whole panes; the other two follow at the
    // same width.
    let mut workspace = strip_to_fit(6, 1_920.0);
    let ids = workspace.order().collect::<Vec<_>>();
    assert_eq!(fitted(&mut workspace), ids[..4]);
    for card in workspace.cards() {
        assert_eq!(card.width, CardWidth::Fraction(0.25));
    }
    for card in workspace.geometry().cards() {
        assert!((card.width() - 480.0).abs() < 0.01, "{card:?}");
    }
    assert!(workspace.geometry().max_offset(1_920.0) > 900.0);

    // Fewer panes than fit share the whole viewport.
    let mut few = strip_to_fit(3, 1_920.0);
    let ids = few.order().collect::<Vec<_>>();
    assert_eq!(fitted(&mut few), ids);
    assert_eq!(few.fitted_width(6), Some(CardWidth::Fraction(1.0 / 3.0)));
    assert_eq!(few.geometry().max_offset(1_920.0), 0.0);
}

#[test]
fn fitting_puts_no_more_side_by_side_than_the_person_allows() {
    // 3840 px fits eight readable panes; the person's limit decides.
    for (most, fitting) in [(8, 8), (6, 6), (4, 4), (2, 2)] {
        let mut workspace = strip_to_fit(8, 3_840.0);
        workspace.fit_panes(most).unwrap();
        settled(&mut workspace);
        let fraction = 1.0 / fitting as f32;
        for card in workspace.cards() {
            assert_eq!(card.width, CardWidth::Fraction(fraction), "{most}");
        }
    }
    // Where fewer are readable than the limit, readability wins.
    let narrow = strip_to_fit(8, 1_920.0);
    assert_eq!(narrow.fitted_width(8), Some(CardWidth::Fraction(0.25)));
}

#[test]
fn fitting_keeps_the_focused_pane_in_view() {
    // Focused first: the strip starts at the beginning.
    let mut workspace = strip_to_fit(6, 1_920.0);
    let ids = workspace.order().collect::<Vec<_>>();
    workspace.focus(ids[1]).unwrap();
    settled(&mut workspace);
    assert_eq!(fitted(&mut workspace), ids[..4], "the leftmost pane stays");

    // Focused past the window: it moves just far enough to show it at
    // the window's right edge.
    workspace.focus_without_scrolling(ids[5]).unwrap();
    assert_eq!(fitted(&mut workspace), ids[2..6]);

    // Focused before the leftmost pane: it becomes the leftmost.
    workspace.focus_without_scrolling(ids[0]).unwrap();
    assert_eq!(fitted(&mut workspace), ids[..4]);

    // The last pane focused in a strip scrolled to its end.
    let mut workspace = strip_to_fit(6, 1_920.0);
    workspace.focus(ids_of(&workspace)[5]).unwrap();
    settled(&mut workspace);
    let ids = ids_of(&workspace);
    assert_eq!(fitted(&mut workspace), ids[2..6]);
    assert_eq!(workspace.focused(), Some(ids[5]));
}

fn ids_of(workspace: &Workspace) -> Vec<CardId> {
    workspace.order().collect()
}

#[test]
fn fitting_leaves_hidden_panes_alone() {
    let mut workspace = strip_to_fit(5, 1_920.0);
    let ids = ids_of(&workspace);
    workspace.hide_card(ids[2]).unwrap();
    settled(&mut workspace);
    let shown = [ids[0], ids[1], ids[3], ids[4]];
    assert_eq!(fitted(&mut workspace), shown);
    assert_eq!(
        workspace.card(ids[2]).unwrap().width,
        CardWidth::Fraction(0.5)
    );
    for id in shown {
        assert_eq!(workspace.card(id).unwrap().width, CardWidth::Fraction(0.25));
    }
}

#[test]
fn fitting_keeps_the_widths_it_is_told_to() {
    let mut workspace = strip_to_fit(4, 1_920.0);
    let ids = ids_of(&workspace);
    workspace
        .set_card_width(ids[1], CardWidth::Fraction(0.4))
        .unwrap();
    settled(&mut workspace);
    workspace.fit_panes_keeping(6, |id| id == ids[1]).unwrap();
    assert_eq!(
        workspace.card(ids[1]).unwrap().width,
        CardWidth::Fraction(0.4)
    );
    let fitted = workspace.fitted_width(6).unwrap();
    for id in [ids[0], ids[2], ids[3]] {
        assert_eq!(workspace.card(id).unwrap().width, fitted);
    }
}

#[test]
fn fitting_a_lone_pane_or_a_narrow_viewport_shows_one_pane_whole() {
    let mut lone = strip_to_fit(1, 1_920.0);
    assert_eq!(fitted(&mut lone).len(), 1);
    assert_eq!(lone.cards()[0].width, CardWidth::Fraction(1.0));

    let mut narrow = strip_to_fit(3, 300.0);
    let ids = ids_of(&narrow);
    assert_eq!(fitted(&mut narrow), ids[..1]);
    assert_eq!(narrow.fitted_width(6), Some(CardWidth::Fraction(1.0)));

    // Exactly two minimums wide fits two, despite rounding.
    let mut exact = strip_to_fit(3, 960.0);
    assert_eq!(exact.fitted_width(6), Some(CardWidth::Fraction(0.5)));
    assert_eq!(fitted(&mut exact).len(), 2);

    assert_eq!(Workspace::default().fit_panes(6), None);
    let mut unmeasured = workspace_with_widths(&[CardWidth::Fraction(0.5)], 0.0);
    assert_eq!(unmeasured.fit_panes(6), None);
}

#[test]
fn fitting_a_fitted_strip_changes_nothing() {
    let mut workspace = strip_to_fit(6, 1_920.0);
    fitted(&mut workspace);
    let revision = workspace.geometry_revision();
    let update = workspace.fit_panes(6).unwrap();
    assert_eq!(update, ViewportUpdate::unchanged());
    assert_eq!(workspace.geometry_revision(), revision);
    assert!(!workspace.is_animating());
}

#[test]
fn fitting_animates_every_pane_in_one_transition() {
    let mut workspace = strip_to_fit(6, 1_920.0);
    workspace.fit_panes(6).unwrap();
    assert!(workspace.is_animating());
    let first = workspace.presentation_geometry().cards()[0].width();
    assert!(
        first > 570.0 + 1.0,
        "the transition starts from the old widths"
    );
    settled(&mut workspace);
    assert_eq!(workspace.presentation_geometry(), workspace.geometry());
}

#[test]
fn fitting_counts_gaps_and_padding() {
    let config = WorkspaceConfig {
        leading_padding: 12.0,
        trailing_padding: 18.0,
        gap: 6.0,
        ..WorkspaceConfig::default()
    };
    let mut workspace = Workspace::new(config).unwrap();
    // Three minimums and two gaps fit in 1482 of the 1512 inside.
    workspace.resize_viewport(1_512.0 + 30.0);
    for index in 0..5 {
        workspace
            .add_card(card(CardWidth::Fraction(0.5)), index, index == 0)
            .unwrap();
    }
    settled(&mut workspace);
    assert_eq!(fitted(&mut workspace).len(), 3);
    let cards = workspace.geometry().cards();
    assert!((cards[2].end + 18.0 - 1_542.0).abs() < 0.01, "{cards:?}");
    assert!(cards[0].width() >= 480.0);
    // The strip's start shows its leading padding. Its trailing padding
    // is wider than a gap, so the next pane's edge shows in it: only
    // padding no wider than the gap tiles every window exactly; see
    // `fitted_panes_fill_the_view_whole_with_padding_and_gaps`.
    assert_eq!(workspace.camera().offset(), 0.0);
}

/// A window of fitted panes, wherever it lies in the strip, shows them
/// whole and nothing of their neighbours, when padding matches the gap.
#[test]
fn fitted_panes_fill_the_view_whole_with_padding_and_gaps() {
    let config = WorkspaceConfig {
        leading_padding: 6.0,
        trailing_padding: 6.0,
        gap: 6.0,
        ..WorkspaceConfig::default()
    };
    let mut workspace = Workspace::new(config).unwrap();
    // 1500 inside the padding: three 496 px panes and two gaps.
    workspace.resize_viewport(1_512.0);
    for index in 0..7 {
        workspace
            .add_card(card(CardWidth::Fraction(0.5)), index, index == 0)
            .unwrap();
    }
    settled(&mut workspace);
    let ids = ids_of(&workspace);
    for (focus, window) in [(0, 0..3), (4, 2..5), (6, 4..7), (3, 3..6)] {
        workspace.focus_without_scrolling(ids[focus]).unwrap();
        assert_eq!(fitted(&mut workspace), ids[window.clone()], "focus {focus}");
        let offset = workspace.camera().offset();
        assert!(
            !workspace.geometry().cuts_a_pane(offset, 1_512.0),
            "focus {focus} at {offset}"
        );
        let first = workspace.geometry().card(ids[window.start]).unwrap();
        assert!((first.width() - 496.0).abs() < 0.01, "{first:?}");
    }
}

#[test]
fn cycling_judges_presets_by_the_width_they_draw() {
    // The chat is stored at half width but filled beside a full-width
    // pane. Its next drawn change is 2/3; when nothing would change what
    // is drawn, as for a lone pane, the stored preference still cycles.
    let workspace =
        workspace_with_widths(&[CardWidth::Fraction(0.5), CardWidth::Fraction(1.0)], 850.0);
    let chat = workspace.cards()[0].id;
    assert_eq!(
        workspace.next_width_preset(chat, 6),
        Some(CardWidth::Fraction(2.0 / 3.0))
    );
    let lone = workspace_with_widths(&[CardWidth::Fraction(0.5)], 850.0);
    let id = lone.cards()[0].id;
    assert_eq!(
        lone.next_width_preset(id, 6),
        Some(CardWidth::Fraction(0.5).next_preset(&lone.width_presets(6)))
    );
}

#[test]
fn panes_side_by_side_stay_readable_and_within_the_persons_limit() {
    let config = WorkspaceConfig::default();
    // A 2560 px window less the default sidebar, and wider ones.
    assert_eq!(panes_side_by_side(2_300.0, config, 6), 4);
    assert_eq!(panes_side_by_side(2_300.0, config, 3), 3);
    assert_eq!(panes_side_by_side(2_640.0, config, 6), 5);
    assert_eq!(panes_side_by_side(2_880.0, config, 6), 6);
    assert_eq!(panes_side_by_side(3_840.0, config, 6), 6);
    assert_eq!(panes_side_by_side(3_840.0, config, 8), 8);
    // Exactly the minimum each, and a hair under it.
    assert_eq!(panes_side_by_side(4.0 * READABLE_PANE_WIDTH, config, 6), 4);
    assert_eq!(
        panes_side_by_side(4.0 * READABLE_PANE_WIDTH - 1.0, config, 6),
        3
    );
    // Narrower than one readable pane, or unmeasured, still holds one.
    assert_eq!(panes_side_by_side(300.0, config, 6), 1);
    assert_eq!(panes_side_by_side(0.0, config, 6), 1);
    assert_eq!(panes_side_by_side(f32::NAN, config, 6), 1);
    // Gaps and padding take their room first.
    let spaced = WorkspaceConfig {
        gap: 24.0,
        leading_padding: 12.0,
        trailing_padding: 12.0,
        ..config
    };
    assert_eq!(panes_side_by_side(4.0 * READABLE_PANE_WIDTH, spaced, 6), 3);
    assert_eq!(
        panes_side_by_side(4.0 * READABLE_PANE_WIDTH + 3.0 * 24.0 + 24.0, spaced, 6),
        4
    );
}

#[test]
fn width_presets_reach_down_to_as_many_panes_as_fit() {
    let presets = |viewport: f32, most: usize| {
        let workspace = workspace_with_widths(&[CardWidth::Fraction(0.5); 2], viewport);
        workspace.width_presets(most)
    };
    let base = BASE_PRESETS.to_vec();
    let with = |counts: &[usize]| {
        counts
            .iter()
            .map(|count| 1.0 / *count as f32)
            .chain(BASE_PRESETS)
            .collect::<Vec<_>>()
    };
    assert_eq!(presets(1_760.0, 6), base, "too narrow for a quarter");
    assert_eq!(presets(1_920.0, 6), with(&[4]));
    assert_eq!(presets(2_400.0, 6), with(&[5, 4]));
    assert_eq!(presets(3_840.0, 6), with(&[6, 5, 4]));
    assert_eq!(presets(3_840.0, 8), with(&[8, 7, 6, 5, 4]));
    assert_eq!(presets(3_840.0, 4), with(&[4]));
    assert_eq!(presets(3_840.0, 3), base);
    assert_eq!(presets(3_840.0, 2), [0.5, 2.0 / 3.0, 1.0]);
}

#[test]
fn cycling_steps_through_the_narrow_presets_that_fit() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fraction(1.0); 6], 2_400.0);
    let id = workspace.cards()[0].id;
    let mut seen = Vec::new();
    for _ in 0..7 {
        let next = workspace.next_width_preset(id, 6).unwrap();
        workspace.animate_card_width(id, next).unwrap();
        seen.push(workspace.card(id).unwrap().width);
    }
    assert_eq!(
        seen,
        [0.2, 0.25, 1.0 / 3.0, 0.5, 2.0 / 3.0, 1.0, 0.2].map(CardWidth::Fraction)
    );
}

#[test]
fn cycling_skips_presets_too_narrow_to_read() {
    let mut workspace =
        workspace_with_widths(&[CardWidth::Fraction(1.0), CardWidth::Fraction(1.0)], 850.0);
    let id = workspace.cards()[0].id;
    let mut seen = Vec::new();
    for _ in 0..3 {
        let next = workspace.next_width_preset(id, 6).unwrap();
        workspace.set_card_width(id, next).unwrap();
        seen.push(workspace.card(id).unwrap().width);
    }
    assert_eq!(
        seen,
        [
            CardWidth::Fraction(2.0 / 3.0),
            CardWidth::Fraction(1.0),
            CardWidth::Fraction(2.0 / 3.0),
        ]
    );
}

#[test]
fn multiple_panes_fill_available_width_in_proportion_without_changing_preferences() {
    let config = WorkspaceConfig {
        leading_padding: 12.0,
        trailing_padding: 18.0,
        gap: 6.0,
        ..WorkspaceConfig::default()
    };
    let mut workspace = Workspace::new(config).unwrap();
    workspace.resize_viewport(1_200.0);
    for (index, fraction) in [0.2, 0.1, 0.1].into_iter().enumerate() {
        workspace
            .add_card(card(CardWidth::Fraction(fraction)), index, false)
            .unwrap();
    }
    let widths = workspace
        .geometry()
        .cards()
        .iter()
        .map(|card| card.width())
        .collect::<Vec<_>>();
    assert_eq!(widths, vec![579.0, 289.5, 289.5]);
    assert_eq!(workspace.geometry().cards()[0].start, 12.0);
    assert_eq!(workspace.geometry().cards()[2].end, 1_182.0);
    assert_eq!(workspace.geometry().max_offset(1_200.0), 0.0);
    assert_eq!(workspace.cards()[0].width, CardWidth::Fraction(0.2));
    workspace
        .add_card(card(CardWidth::Fraction(1.0)), 3, false)
        .unwrap();
    // Beside a full-width pane the strip overflows. The 240px pane can
    // still share the viewport whole with its 120px neighbour, so it
    // keeps its own width rather than filling the strip.
    assert_eq!(workspace.geometry().cards()[0].width(), 240.0);
    assert_eq!(workspace.cards()[0].width, CardWidth::Fraction(0.2));
    assert!(workspace.geometry().max_offset(1_200.0) > 0.0);
    workspace.resize_viewport(0.0);
    assert!(
        workspace
            .geometry()
            .cards()
            .iter()
            .all(|card| card.width().is_finite() && card.width() > 0.0)
    );
}

#[test]
fn dragging_expanded_panes_tracks_the_rendered_width_through_overflow() {
    let mut workspace = workspace_with_widths(
        &[CardWidth::Fraction(0.35), CardWidth::Fraction(0.35)],
        1_440.0,
    );
    let id = workspace.cards()[0].id;
    for visible in [720.0, 800.0, 900.0, 936.0, 1_000.0, 700.0] {
        let preferred = workspace.preferred_width_for_resize(id, visible);
        workspace
            .set_card_width(id, CardWidth::Fraction(preferred / 1_440.0))
            .unwrap();
        assert!((workspace.geometry().card(id).unwrap().width() - visible).abs() < 0.001);
        assert_eq!(workspace.cards()[1].width, CardWidth::Fraction(0.35));
    }
    workspace.resize_viewport(7_680.0);
    let rendered = workspace.geometry().card(id).unwrap().width();
    let limits = workspace.fractional_width_limits();
    assert!(rendered <= limits.maximum);
    let preferred = workspace.preferred_width_for_resize(id, rendered + 16.0);
    workspace
        .set_card_width(id, CardWidth::Fraction(preferred / 7_680.0))
        .unwrap();
    assert!((workspace.geometry().card(id).unwrap().width() - rendered - 16.0).abs() < 0.001);
}

#[test]
fn dragging_beside_a_hidden_pane_tracks_the_rendered_width() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.25); 3], 1_440.0);
    let ids = workspace.order().collect::<Vec<_>>();
    workspace.hide_card(ids[2]).unwrap();
    for id in [ids[0], ids[1]] {
        for visible in [600.0, 700.0, 500.0] {
            let preferred = workspace.preferred_width_for_resize(id, visible);
            workspace
                .set_card_width(id, CardWidth::Fraction(preferred / 1_440.0))
                .unwrap();
            assert!(
                (workspace.geometry().card(id).unwrap().width() - visible).abs() < 0.001,
                "the divider stays under the pointer"
            );
        }
    }
}

#[test]
fn resize_bounds_preserve_compact_and_full_width_gesture_origins() {
    for (fractions, viewport) in [([0.1, 0.2], 800.0), ([1.0, 0.5], 1_440.0)] {
        let mut workspace = workspace_with_widths(&fractions.map(CardWidth::Fraction), viewport);
        let id = workspace.cards()[0].id;
        let width = workspace.geometry().card(id).unwrap().width();
        let bounds = workspace.card_resize_limits(id);
        assert_eq!(width.clamp(bounds.minimum, bounds.maximum), width);
        let target = if width < READABLE_PANE_WIDTH {
            width + 1.0
        } else {
            width - 1.0
        };
        let preferred =
            workspace.preferred_width_for_resize(id, target.clamp(bounds.minimum, bounds.maximum));
        workspace
            .set_card_width(id, CardWidth::Fraction(preferred / viewport))
            .unwrap();
        assert!((workspace.geometry().card(id).unwrap().width() - target).abs() < 0.001);
    }
}

#[test]
fn compact_resize_can_backtrack_within_the_same_gesture() {
    let mut workspace =
        workspace_with_widths(&[CardWidth::Fraction(0.1), CardWidth::Fraction(0.2)], 800.0);
    let id = workspace.cards()[0].id;
    let origin = workspace.geometry().card(id).unwrap().width();
    for target in [300.0, 280.0, 500.0, 290.0, origin] {
        let bounds = workspace.begin_card_resize(id);
        assert_eq!(bounds.minimum, origin);
        let preferred =
            workspace.preferred_width_for_resize(id, target.clamp(bounds.minimum, bounds.maximum));
        workspace
            .set_card_width(id, CardWidth::Fraction(preferred / 800.0))
            .unwrap();
        assert!((workspace.geometry().card(id).unwrap().width() - target).abs() < 0.001);
    }
    workspace.finish_card_resize(id);
    assert!(workspace.resize_limits.is_none());
}

#[test]
fn lone_pane_fills_every_viewport_without_losing_its_saved_width() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.35)], 1_000.0);
    let first = workspace.focused().unwrap();
    for (width, expected) in [(960.0, 960.0), (1_440.0, 1_440.0), (800.0, 800.0)] {
        workspace.resize_viewport(width);
        let geometry = workspace.geometry();
        let card = geometry.card(first).unwrap();
        assert_eq!(card.start, workspace.config.leading_padding);
        assert!((card.width() - expected).abs() < 0.001);
        assert_eq!(geometry.max_offset(width), 0.0);
        assert_eq!(workspace.projection(width).mounted[0].start, card.start);
    }

    workspace.resize_viewport(1_440.0);
    workspace
        .add_card(card(CardWidth::Fraction(0.35)), 1, false)
        .unwrap();
    let geometry = workspace.geometry();
    assert_eq!(
        geometry.card(first).unwrap().start,
        workspace.config.leading_padding
    );
    assert!((geometry.card(first).unwrap().width() - 720.0).abs() < 0.001);
    assert_eq!(
        workspace.card(first).unwrap().width,
        CardWidth::Fraction(0.35)
    );
    assert_eq!(geometry.max_offset(workspace.viewport_width()), 0.0);
    assert_eq!(
        geometry.card_at(1).unwrap().start,
        geometry.card(first).unwrap().end + workspace.config.gap,
    );

    let second = geometry.card_at(1).unwrap().id;
    workspace.request_close(second).unwrap();
    workspace.commit_close(second).unwrap();
    assert!((workspace.geometry().card(first).unwrap().width() - 1_440.0).abs() < 0.001);

    workspace
        .set_card_width(first, CardWidth::Fraction(0.5))
        .unwrap();
    assert_eq!(workspace.geometry().card(first).unwrap().width(), 1_440.0);
    workspace.resize_viewport(800.0);
    assert_eq!(workspace.geometry().card(first).unwrap().width(), 800.0);
    workspace.resize_viewport(1_440.0);
    assert_eq!(workspace.geometry().card(first).unwrap().width(), 1_440.0);

    workspace.resize_viewport(959.0);
    let before = workspace.geometry().card(first).unwrap().width();
    workspace.resize_viewport(961.0);
    let after = workspace.geometry().card(first).unwrap().width();
    assert!((after - before).abs() < 3.0);

    let fixed = workspace_with_widths(&[CardWidth::Fixed(2_000.0)], 320.0);
    assert_eq!(fixed.geometry().card_at(0).unwrap().width(), 320.0);
    assert_eq!(fixed.geometry().max_offset(320.0), 0.0);

    let narrow = workspace_with_widths(&[CardWidth::Fraction(0.125)], 1_440.0);
    assert_eq!(narrow.geometry().card_at(0).unwrap().width(), 1_440.0);
}

#[test]
fn overflowing_strip_preserves_leading_gutter_and_neighbor_peek() {
    let workspace = workspace_with_widths(
        &[CardWidth::Fraction(0.7), CardWidth::Fraction(0.7)],
        1_000.0,
    );
    let geometry = workspace.geometry();
    let first = geometry.card_at(0).unwrap();
    let second = geometry.card_at(1).unwrap();

    assert_eq!(first.start, workspace.config.leading_padding);
    assert_eq!(second.start, first.end + workspace.config.gap);
    assert!(geometry.total_width() > 1_000.0);
    assert!(geometry.max_offset(1_000.0) > 0.0);
}

#[test]
fn every_projection_has_ordered_disjoint_mounted_columns() {
    let mut workspace = workspace_with_widths(
        &[
            CardWidth::Fraction(1.0),
            CardWidth::Fixed(900.0),
            CardWidth::Fraction(0.45),
            CardWidth::Fixed(480.0),
        ],
        700.0,
    );
    for width in [320.0, 700.0, 1_440.0] {
        workspace.resize_viewport(width);
        let maximum = workspace.geometry().max_offset(width);
        for offset in [0.0, maximum / 2.0, maximum] {
            workspace.native_scroll(offset, width);
            assert!(workspace.projection(width).mounted_are_disjoint());
        }
    }
}

#[test]
fn focus_offset_leading_aligns_an_oversized_column() {
    let workspace =
        workspace_with_widths(&[CardWidth::Fixed(900.0), CardWidth::Fixed(900.0)], 700.0);
    let geometry = workspace.geometry();
    let target = geometry.card_at(1).unwrap();
    assert_eq!(
        geometry.focus_offset(target.id, 700.0, 0.0),
        Some(target.start)
    );
}

#[test]
fn reorder_preserves_ids_focus_and_every_permutation() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(280.0); 5], 640.0);
    let original: Vec<_> = workspace.order().collect();
    workspace.focus(original[2]).unwrap();
    for destination in 0..original.len() {
        workspace.reorder(original[2], destination).unwrap();
        assert_eq!(workspace.focused(), Some(original[2]));
        let mut after: Vec<_> = workspace.order().collect();
        after.sort_by_key(|id| format!("{id:?}"));
        let mut expected = original.clone();
        expected.sort_by_key(|id| format!("{id:?}"));
        assert_eq!(after, expected);
        workspace.check_invariants().unwrap();
    }
}

#[test]
fn focus_navigation_stops_at_edges_and_close_keeps_focus_valid() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.6); 3], 900.0);
    let ids: Vec<_> = workspace.order().collect();
    workspace.focus_adjacent(FocusDirection::Left).unwrap();
    assert_eq!(workspace.focused(), Some(ids[0]));
    workspace.focus_adjacent(FocusDirection::Right).unwrap();
    assert_eq!(workspace.focused(), Some(ids[1]));
    let handoff = workspace.request_close(ids[1]).unwrap();
    assert_eq!(handoff.target, FocusTarget::Card(ids[2]));
    assert!(workspace.card(ids[1]).is_some());
    workspace.commit_close(ids[1]).unwrap();
    assert_eq!(workspace.focused(), Some(ids[2]));
    workspace.check_invariants().unwrap();
}

/// A pane closed with somewhere to go back to hands the keyboard there,
/// and to its neighbour as usual once that pane is hidden or gone.
#[test]
fn a_close_returns_to_the_pane_it_came_from_while_that_pane_is_shown() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 4], 1300.0);
    let ids: Vec<_> = workspace.order().collect();
    workspace.focus(ids[1]).unwrap();
    let handoff = workspace
        .request_close_returning_to(ids[1], Some(ids[3]))
        .unwrap();
    assert_eq!(handoff.target, FocusTarget::Card(ids[3]));
    workspace.commit_close(ids[1]).unwrap();
    assert_eq!(workspace.focused(), Some(ids[3]));
    workspace.check_invariants().unwrap();

    workspace.focus(ids[2]).unwrap();
    workspace.hide_card(ids[0]).unwrap();
    let handoff = workspace
        .request_close_returning_to(ids[2], Some(ids[0]))
        .unwrap();
    assert_eq!(handoff.target, FocusTarget::Card(ids[3]));
    workspace.commit_close(ids[2]).unwrap();
    let handoff = workspace
        .request_close_returning_to(ids[3], Some(ids[2]))
        .unwrap();
    assert_eq!(handoff.target, FocusTarget::WorkspaceToolbar);
    workspace.check_invariants().unwrap();
}

/// The pane to go back to may be out of view, too far along the strip
/// to take the keyboard as the close begins. The toolbar holds it until
/// the close lands, then the strip brings that pane into view and hands
/// it the keyboard, rather than to the closing pane's neighbour.
#[test]
fn a_close_returns_to_a_pane_out_of_view_once_it_lands() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(600.0); 6], 700.0);
    let ids: Vec<_> = workspace.order().collect();
    workspace.focus(ids[5]).unwrap();
    workspace.focus(ids[0]).unwrap();
    while workspace.is_animating() {
        workspace.tick(Duration::from_millis(16));
    }
    assert!(
        !workspace
            .visibility(ids[5])
            .is_some_and(VisibilityClass::is_mounted)
    );
    let back = workspace.arrived_from(ids[0]);
    assert_eq!(back, Some(ids[5]));
    let handoff = workspace.request_close_returning_to(ids[0], back).unwrap();
    assert_eq!(handoff.target, FocusTarget::WorkspaceToolbar);
    workspace.commit_close(ids[0]).unwrap();
    assert_eq!(workspace.focused(), Some(ids[5]));
    while workspace.is_animating() {
        workspace.tick(Duration::from_millis(16));
    }
    assert_eq!(workspace.take_widget_focus_request(), Some(ids[5]));
    workspace.check_invariants().unwrap();
}

/// Where the user was before a pane is the pane they chose before it,
/// by focus or by a pane added with the keyboard, and not one the
/// pointer passed over on its way.
#[test]
fn a_pane_knows_which_pane_the_user_came_to_it_from() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 3], 1300.0);
    let ids: Vec<_> = workspace.order().collect();
    workspace.focus(ids[0]).unwrap();
    assert_eq!(workspace.arrived_from(ids[0]), None);
    workspace.focus(ids[2]).unwrap();
    assert_eq!(workspace.arrived_from(ids[2]), Some(ids[0]));
    // Asking for the pane it is already on changes nothing.
    workspace.focus(ids[2]).unwrap();
    assert_eq!(workspace.arrived_from(ids[2]), Some(ids[0]));
    // Only the pane with the keyboard has come from anywhere.
    workspace.focus_adjacent(FocusDirection::Left).unwrap();
    assert_eq!(workspace.arrived_from(ids[2]), None);
    assert_eq!(workspace.arrived_from(ids[1]), Some(ids[2]));

    // The pointer crosses ids[0] on its way to add a pane: the pane
    // came from ids[1], where the user was working.
    workspace.focus_without_scrolling(ids[0]).unwrap();
    let added = CardId::new();
    workspace
        .add_card(
            WorkspaceCard::new(added, "Added", CardWidth::Fixed(300.0)).unwrap(),
            3,
            true,
        )
        .unwrap();
    assert_eq!(workspace.arrived_from(added), Some(ids[1]));
    // A pane the pointer rests on came from the pane last chosen.
    workspace.focus_without_scrolling(ids[2]).unwrap();
    assert_eq!(workspace.arrived_from(ids[2]), Some(added));
    workspace.check_invariants().unwrap();
}

/// Closing a page opened from a page opened from a pane steps back
/// through them: each close returns to the one before.
#[test]
fn closing_a_chain_of_panes_steps_back_through_them() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 3], 1600.0);
    let ids: Vec<_> = workspace.order().collect();
    workspace.focus(ids[0]).unwrap();
    let open = |workspace: &mut Workspace, index| {
        let id = CardId::new();
        workspace
            .add_card(
                WorkspaceCard::new(id, "Page", CardWidth::Fixed(300.0)).unwrap(),
                index,
                true,
            )
            .unwrap();
        id
    };
    let settings = open(&mut workspace, 1);
    let accounts = open(&mut workspace, 2);
    for (closing, back) in [(accounts, settings), (settings, ids[0])] {
        let from = workspace.arrived_from(closing);
        assert_eq!(from, Some(back));
        let handoff = workspace.request_close_returning_to(closing, from).unwrap();
        assert_eq!(handoff.target, FocusTarget::Card(back));
        workspace.commit_close(closing).unwrap();
        assert_eq!(workspace.focused(), Some(back));
    }
    workspace.check_invariants().unwrap();
}

/// A strip rebuilt with its saved focus has no past: the pane it
/// restores came from nowhere the user went.
#[test]
fn a_rebuilt_strip_restores_focus_without_a_past() {
    let cards: Vec<_> = (0..3).map(|_| card(CardWidth::Fixed(300.0))).collect();
    let ids: Vec<_> = cards.iter().map(|card| card.id).collect();
    let mut workspace = Workspace::with_cards(WorkspaceConfig::default(), cards).unwrap();
    workspace.resize_viewport(1300.0);
    workspace.focus(ids[2]).unwrap();
    assert_eq!(workspace.arrived_from(ids[2]), None);
}

#[test]
fn closing_an_unfocused_card_does_not_steal_focus() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 3], 700.0);
    let ids: Vec<_> = workspace.order().collect();
    let handoff = workspace.request_close(ids[2]).unwrap();
    assert_eq!(handoff.target, FocusTarget::Unchanged);
    assert_eq!(workspace.focused(), Some(ids[0]));
    workspace.commit_close(ids[2]).unwrap();
    assert_eq!(workspace.focused(), Some(ids[0]));
    workspace.check_invariants().unwrap();
}

/// Hiding takes a pane out of the strip at once: it takes no room, mounts
/// nothing and gives up the keyboard, while it keeps its place and
/// reserves nothing. Showing it puts it back as it was.
#[test]
fn a_hidden_pane_leaves_at_once_and_comes_back_as_it_was() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 3], 1000.0);
    let ids: Vec<_> = workspace.order().collect();
    workspace.focus(ids[1]).unwrap();
    let before = workspace.geometry().clone();
    let neighbour_start = before.card(ids[2]).unwrap().start;

    let update = workspace.hide_card(ids[1]).unwrap();
    assert!(workspace.is_hidden(ids[1]));
    assert!(workspace.pending_close().is_none(), "nothing is reserved");
    assert_eq!(workspace.focused(), Some(ids[2]), "the keyboard moves on");
    assert_eq!(
        workspace.take_widget_focus_request(),
        Some(ids[2]),
        "to the pane the model says has it"
    );
    let hidden = workspace.geometry().card(ids[1]).unwrap();
    assert_eq!(hidden.width(), 0.0, "it takes no room");
    assert_eq!(
        workspace.geometry().card(ids[2]).unwrap().start,
        workspace.geometry().card(ids[0]).unwrap().end + WorkspaceConfig::default().gap,
        "its neighbour closes over its slot, with no gap left behind"
    );
    assert!(
        !workspace
            .visibility(ids[1])
            .is_some_and(VisibilityClass::is_mounted),
        "nothing is mounted"
    );
    assert!(
        update
            .transitions
            .iter()
            .any(|transition| transition.id == ids[1])
    );
    assert!(
        workspace
            .projection(1000.0)
            .mounted
            .iter()
            .all(|mounted| mounted.id != ids[1])
    );
    assert_eq!(
        workspace.order().collect::<Vec<_>>(),
        ids,
        "it keeps its place"
    );
    assert_eq!(workspace.shown().collect::<Vec<_>>(), vec![ids[0], ids[2]]);
    assert!(matches!(
        workspace.focus(ids[1]),
        Err(WorkspaceError::CardClosing(_))
    ));

    workspace.show_card(ids[1]).unwrap();
    assert!(!workspace.is_hidden(ids[1]));
    assert_eq!(workspace.focused(), Some(ids[1]), "the keyboard comes back");
    assert_eq!(workspace.geometry(), &before);
    assert_eq!(
        workspace.geometry().card(ids[2]).unwrap().start,
        neighbour_start
    );
    assert!(
        workspace
            .visibility(ids[1])
            .is_some_and(VisibilityClass::is_mounted)
    );
    assert!(workspace.show_card(ids[1]).is_none(), "shown once");
    workspace.check_invariants().unwrap();
}

/// Wherever it stands, a pane that comes back has a slot to be drawn in from
/// the first frame, laid out as wide as it will be, and no frame overlaps.
#[test]
fn a_pane_that_comes_back_is_drawn_from_the_first_frame() {
    for place in 0..3 {
        let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.5); 3], 1000.0);
        let ids: Vec<_> = workspace.order().collect();
        let back = ids[place];
        workspace.focus(back).unwrap();
        workspace.hide_card(back).unwrap();
        while workspace.is_animating() {
            workspace.tick(Duration::from_millis(16));
        }
        workspace.show_card(back).unwrap();
        let settled = workspace.geometry().card(back).unwrap().width();
        let first = workspace.projection(1000.0);
        let pane = first.mounted.iter().find(|card| card.id == back).unwrap();
        assert!(pane.width > 0.0 && pane.content_width >= settled - 1.0);
        while workspace.is_animating() {
            assert!(workspace.projection(1000.0).mounted_are_disjoint());
            workspace.tick(Duration::from_millis(16));
        }
    }
}

/// A hidden pane reserves nothing: another pane's removal is requested
/// and committed around it, and the hidden pane's own removal commits
/// without bringing it back.
#[test]
fn a_hidden_pane_leaves_other_removals_free() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 3], 1000.0);
    let ids: Vec<_> = workspace.order().collect();
    workspace.focus(ids[1]).unwrap();
    workspace.hide_card(ids[1]).unwrap();
    assert_eq!(workspace.focused(), Some(ids[2]));

    let handoff = workspace.request_close(ids[2]).unwrap();
    assert_eq!(
        handoff.target,
        FocusTarget::Card(ids[0]),
        "the keyboard passes over the hidden pane"
    );
    workspace.commit_close(ids[2]).unwrap();
    assert_eq!(workspace.focused(), Some(ids[0]), "never the hidden pane");
    assert!(workspace.is_hidden(ids[1]));
    assert_eq!(workspace.geometry().card(ids[1]).unwrap().width(), 0.0);

    workspace.request_close(ids[1]).unwrap();
    workspace.commit_close(ids[1]).unwrap();
    assert!(!workspace.is_hidden(ids[1]));
    assert_eq!(workspace.order().collect::<Vec<_>>(), vec![ids[0]]);
    assert_eq!(workspace.focused(), Some(ids[0]));
    workspace.check_invariants().unwrap();
}

/// With every pane out of sight nothing in the strip has the keyboard,
/// and a hidden pane never takes it.
#[test]
fn a_strip_with_nothing_in_sight_has_no_focus() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 2], 1000.0);
    let ids: Vec<_> = workspace.order().collect();
    workspace.focus(ids[1]).unwrap();
    workspace.hide_card(ids[0]).unwrap();
    // The only pane in sight closes: the keyboard doesn't go to the hidden one.
    workspace.request_close(ids[1]).unwrap();
    workspace.commit_close(ids[1]).unwrap();
    assert_eq!(workspace.focused(), None);
    workspace.check_invariants().unwrap();
    workspace.show_card(ids[0]).unwrap();
    assert_eq!(
        workspace.focused(),
        Some(ids[0]),
        "a pane back in sight takes it"
    );
    workspace.check_invariants().unwrap();

    // Hiding the only pane in sight gives the keyboard up too.
    workspace.hide_card(ids[0]).unwrap();
    assert_eq!(workspace.focused(), None);
    assert_eq!(workspace.take_widget_focus_request(), None);
    workspace.check_invariants().unwrap();
    // With nothing in sight, moving along the strip goes nowhere.
    for direction in [FocusDirection::Left, FocusDirection::Right] {
        workspace.focus_adjacent(direction).unwrap();
        assert_eq!(workspace.focused(), None);
    }
    workspace.show_card(ids[0]).unwrap();
    assert_eq!(workspace.focused(), Some(ids[0]));
    workspace.check_invariants().unwrap();
}

/// Moving along the strip passes over a hidden pane.
#[test]
fn keyboard_navigation_passes_over_a_hidden_pane() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 3], 1000.0);
    let ids: Vec<_> = workspace.order().collect();
    workspace.hide_card(ids[1]).unwrap();
    assert_eq!(workspace.focused(), Some(ids[0]));
    workspace.focus_adjacent(FocusDirection::Right).unwrap();
    assert_eq!(workspace.focused(), Some(ids[2]));
    workspace.focus_adjacent(FocusDirection::Left).unwrap();
    assert_eq!(workspace.focused(), Some(ids[0]));
    workspace.move_focused(FocusDirection::Right).unwrap();
    assert_eq!(
        workspace.order().collect::<Vec<_>>(),
        vec![ids[1], ids[2], ids[0]]
    );
    workspace.check_invariants().unwrap();
}

/// A pane the reader moved to while another was hidden keeps the
/// keyboard when the other comes back.
#[test]
fn a_pane_that_comes_back_leaves_the_keyboard_where_the_reader_put_it() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(300.0); 3], 1000.0);
    let ids: Vec<_> = workspace.order().collect();
    workspace.focus(ids[1]).unwrap();
    workspace.hide_card(ids[1]).unwrap();
    workspace.focus(ids[0]).unwrap();
    workspace.show_card(ids[1]).unwrap();
    assert_eq!(workspace.focused(), Some(ids[0]));
    workspace.check_invariants().unwrap();
}

/// The keyboard leaving a hidden pane goes to the neighbour the strip
/// brings into view, even when that neighbour was not drawn, so the
/// focus the model records and the focus the window is asked for agree.
#[test]
fn a_hidden_pane_hands_the_keyboard_to_a_neighbour_brought_into_view() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(900.0); 3], 1000.0);
    let ids: Vec<_> = workspace.order().collect();
    workspace.focus(ids[1]).unwrap();
    for _ in 0..200 {
        workspace.tick(Duration::from_millis(16));
    }
    assert_ne!(workspace.visibility(ids[2]), Some(VisibilityClass::Visible));
    workspace.hide_card(ids[1]).unwrap();
    assert_eq!(workspace.focused(), Some(ids[2]));
    for _ in 0..200 {
        workspace.tick(Duration::from_millis(16));
    }
    assert!(
        workspace
            .visibility(ids[2])
            .is_some_and(VisibilityClass::is_mounted)
    );
    assert_eq!(workspace.take_widget_focus_request(), Some(ids[2]));
    workspace.check_invariants().unwrap();
}

#[test]
fn virtualization_uses_strict_half_open_boundaries() {
    let config = WorkspaceConfig {
        gap: 0.0,
        leading_padding: 0.0,
        trailing_padding: 0.0,
        overscan: 100.0,
        reveal_margin: 0.0,
        width_limits: WidthLimits::new(1.0, 10_000.0).unwrap(),
        ..WorkspaceConfig::default()
    };
    let mut workspace = Workspace::new(config).unwrap();
    workspace.resize_viewport(100.0);
    for index in 0..4 {
        workspace
            .add_card(card(CardWidth::Fixed(100.0)), index, false)
            .unwrap();
    }
    workspace.native_scroll(100.0, 100.0);
    let projection = workspace.projection(100.0);
    let classes: Vec<_> = workspace
        .order()
        .map(|id| workspace.visibility(id).unwrap())
        .collect();
    assert_eq!(
        classes,
        vec![
            VisibilityClass::Overscan,
            VisibilityClass::Visible,
            VisibilityClass::Overscan,
            VisibilityClass::Offscreen,
        ]
    );
    assert_eq!(projection.mounted.len(), 3);
    assert_eq!(
        VisibilityClass::Offscreen.hibernation_directive(),
        HibernationDirective::MayHibernate
    );
    assert_eq!(
        crate::model::Exposure::from(VisibilityClass::Overscan),
        crate::model::Exposure::Prefetch
    );
}

#[test]
fn critically_damped_animation_converges_without_overshoot() {
    let mut camera = Camera::new(18.0).unwrap();
    camera.animate_to(900.0);
    let mut previous = camera.offset();
    for _ in 0..240 {
        camera.step(Duration::from_secs_f32(1.0 / 120.0));
        assert!(camera.offset() >= previous);
        assert!(camera.offset() <= 900.0);
        previous = camera.offset();
    }
    assert_eq!(camera.offset(), 900.0);
    assert_eq!(camera.velocity(), 0.0);
    assert!(!camera.is_animating());
}

#[test]
fn visibility_transitions_are_explicit_and_do_not_repeat() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(400.0); 4], 400.0);
    let first = workspace.resize_viewport(400.0);
    assert!(first.transitions.is_empty());
    let moved = workspace.native_scroll(1_248.0, 400.0);
    assert!(moved.transitions.iter().any(|transition| {
        transition.from == VisibilityClass::Visible && transition.to == VisibilityClass::Offscreen
    }));
    let unchanged = workspace.native_scroll(1_248.0, 400.0);
    assert!(unchanged.transitions.is_empty());
}

#[test]
fn stale_layout_scroll_preserves_focus_across_remounts_and_viewport_changes() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.5); 7], 1_640.0);
    let focused = workspace.order().last().unwrap();
    workspace.focus(focused).unwrap();
    workspace.tick(Duration::from_secs(1));

    for width in [1_640.0, 800.0, 450.0, 900.0] {
        workspace.resize_viewport(width);
        let target = workspace.camera().target();
        // A remounted native scrollable starts at zero even though the
        // owner still holds the focused pane's camera position.
        workspace.native_layout_scroll(0.0, width);
        assert_eq!(workspace.camera().target(), target);
        workspace.tick(Duration::from_secs(1));
        let pane = workspace.geometry().card(focused).unwrap();
        let offset = workspace.camera().offset();
        assert!(pane.start >= offset - SCROLL_SYNC_EPSILON);
        assert!(pane.end <= offset + width + SCROLL_SYNC_EPSILON);
    }

    // Feedback can measure the new width before the resize message.
    workspace.native_layout_scroll(0.0, 600.0);
    let target = workspace.camera().target();
    workspace.resize_viewport(600.0);
    assert_eq!(workspace.camera().target(), target);
    assert!(target > 0.0);

    // An actual user scroll must still cancel the reveal immediately.
    workspace.native_scroll(0.0, 600.0);
    assert_eq!(workspace.camera().offset(), 0.0);
    assert_eq!(workspace.camera().target(), 0.0);
    assert!(!workspace.camera().is_animating());
}

#[test]
fn viewport_reflow_keeps_fractional_panes_and_camera_in_step() {
    for layout_first in [false, true] {
        let mut workspace = workspace_with_widths(&[CardWidth::Fraction(1.0); 3], 800.0);
        let focused = workspace.order().nth(1).unwrap();
        workspace.focus(focused).unwrap();
        workspace.tick(Duration::from_secs(1));
        for width in [820.0, 880.0, 1_000.0, 1_180.0, 1_200.0, 1_100.0, 800.0] {
            if layout_first {
                workspace.native_layout_scroll(workspace.camera().offset(), width);
            }
            workspace.resize_viewport(width);
            let pane = workspace.geometry().card(focused).unwrap();
            assert!((pane.start - workspace.camera().offset()).abs() < SCROLL_SYNC_EPSILON);
            assert!(
                !workspace.camera().is_animating(),
                "resize must not start a second animation"
            );
            let settled = workspace.camera().offset();
            workspace.tick(Duration::from_millis(16));
            assert_eq!(workspace.camera().offset(), settled);
        }
    }
}

#[test]
fn viewport_reflow_anchors_settled_last_pane_despite_native_clamping() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fraction(1.0); 3], 800.0);
    let focused = workspace.order().last().unwrap();
    workspace.focus(focused).unwrap();
    workspace.tick(Duration::from_secs(1));
    let offset = workspace.camera().offset();
    workspace.record_programmatic_scroll(offset);
    let clamped = workspace.geometry().max_offset(900.0);
    workspace.native_layout_scroll(clamped, 900.0);
    assert_eq!(
        workspace.camera().offset(),
        workspace.geometry().card(focused).unwrap().start
    );
    assert!(!workspace.camera().is_animating());
}

#[test]
fn viewport_reflow_keeps_fixed_pane_scroll_position() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 5], 800.0);
    let focused = workspace.order().nth(2).unwrap();
    workspace.focus(focused).unwrap();
    workspace.tick(Duration::from_secs(1));
    let offset = workspace.camera().offset();
    workspace.resize_viewport(1_000.0);
    assert_eq!(workspace.camera().offset(), offset);
    assert!(!workspace.camera().is_animating());
}

#[test]
fn viewport_resize_preserves_restored_focus_and_camera_animation() {
    let mut workspace = Workspace::default();
    let mut restored_focus = None;
    for index in 0..4 {
        let card = card(CardWidth::Fixed(500.0));
        let id = card.id;
        workspace.add_card(card, index, index == 3).unwrap();
        if index == 3 {
            restored_focus = Some(id);
        }
    }
    let restored_focus = restored_focus.unwrap();

    assert!(workspace.camera().is_animating());
    workspace.resize_viewport(600.0);
    assert_eq!(workspace.focused(), Some(restored_focus));
    assert_eq!(workspace.pending_widget_focus, Some(restored_focus));
    assert!(workspace.camera().is_animating());

    workspace.tick(Duration::from_millis(16));
    let animated_offset = workspace.camera().offset();
    workspace.resize_viewport(700.0);
    assert_eq!(workspace.camera().offset(), animated_offset);
    assert!(workspace.camera().is_animating());
    assert_eq!(workspace.pending_widget_focus, Some(restored_focus));
}

#[test]
fn layout_feedback_before_first_frame_preserves_new_card_reveal() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 2], 600.0);
    workspace.native_scroll(100.0, 600.0);
    let added = card(CardWidth::Fixed(500.0));
    let added_id = added.id;
    workspace.add_card(added, 2, true).unwrap();
    let target = workspace.camera().target();
    assert!(target > workspace.camera().offset());

    workspace.native_scroll(workspace.camera().offset(), 600.0);
    workspace.resize_viewport(600.0);
    workspace.tick(Duration::from_millis(16));

    assert_eq!(workspace.focused(), Some(added_id));
    assert_eq!(workspace.camera().target(), target);
    assert!(workspace.camera().offset() > 100.0);
    assert!(workspace.camera().is_animating());
}

#[test]
fn initial_scroll_feedback_retargets_restored_fractional_focus_for_measured_width() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.5); 7], 1_340.0);
    let last = workspace.order().last().unwrap();
    workspace.focus(last).unwrap();
    let restored = workspace.camera().target();
    workspace.native_scroll(restored, 1_340.0);
    workspace.record_programmatic_scroll(restored);
    assert!(!workspace.is_animating());

    workspace.native_scroll(restored, 1_642.0);
    workspace.resize_viewport(1_642.0);
    let target = workspace
        .geometry()
        .focus_offset(last, 1_642.0, restored)
        .unwrap();
    assert!(target > restored);
    assert_eq!(workspace.camera().target(), target);
    assert!(workspace.is_animating());
    workspace.tick(Duration::from_millis(16));
    assert!(workspace.camera().offset() > restored);
}

#[test]
fn initial_clamped_scroll_acknowledges_old_geometry_before_revealing_restored_focus() {
    let mut widths = [CardWidth::Fraction(0.5); 7];
    widths[4] = CardWidth::Fraction(2.0 / 3.0);
    let mut workspace = workspace_with_widths(&widths, 1_340.0);
    let last = workspace.order().last().unwrap();
    workspace.focus(last).unwrap();
    let restored = workspace.camera().target();
    assert!((restored - 3_573.333_5).abs() < SCROLL_SYNC_EPSILON);
    workspace.native_scroll(restored, 1_340.0);
    workspace.record_programmatic_scroll(restored);

    // Actual startup ordering: the native layout still has 1340px-based
    // pane widths, but its viewport is 1640px wide. The requested offset
    // is clamped before the model receives the measured width.
    let clamped = workspace.geometry().max_offset(1_640.0);
    assert!((clamped - 3_273.333_5).abs() < SCROLL_SYNC_EPSILON);
    workspace.native_scroll(clamped, 1_640.0);
    workspace.resize_viewport(1_640.0);
    let target = workspace
        .geometry()
        .focus_offset(last, 1_640.0, clamped)
        .unwrap();
    assert_eq!(workspace.camera().offset(), clamped);
    assert_eq!(workspace.camera().target(), target);
    assert!(target > restored);
    // A redraw can report the same native offset before the first frame.
    workspace.native_scroll(clamped, 1_640.0);
    assert_eq!(workspace.camera().target(), target);
    workspace.tick(Duration::from_millis(16));
    assert!(workspace.camera().offset() > clamped);

    // The acknowledgement was consumed, not a persistent permission to
    // disregard real user scrolling through the same coordinate later.
    workspace.native_scroll(clamped, 1_640.0);
    assert_eq!(workspace.camera().offset(), clamped);
    assert!(!workspace.is_animating());
}

#[test]
fn width_change_does_not_disguise_unmatched_user_scroll_as_clamped_feedback() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.5); 7], 1_340.0);
    let last = workspace.order().last().unwrap();
    workspace.focus(last).unwrap();
    let restored = workspace.camera().target();
    workspace.native_scroll(restored, 1_340.0);
    workspace.record_programmatic_scroll(restored);

    workspace.native_scroll(1_000.0, 1_640.0);
    assert_eq!(workspace.camera().offset(), 1_000.0);
    assert_eq!(workspace.camera().target(), 1_000.0);
    assert!(!workspace.is_animating());
}

#[test]
fn delayed_scroll_feedback_does_not_interrupt_camera_but_manual_scroll_does() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fixed(500.0); 4], 600.0);
    let last = workspace.order().last().unwrap();
    workspace.focus(last).unwrap();
    workspace.tick(Duration::from_millis(16));
    let delayed_offset = workspace.camera().offset();
    workspace.record_programmatic_scroll(delayed_offset);

    workspace.tick(Duration::from_millis(16));
    let advanced_offset = workspace.camera().offset();
    let target = workspace.camera().target();
    workspace.record_programmatic_scroll(advanced_offset);
    workspace.native_scroll(delayed_offset, 600.0);

    assert!(workspace.camera().is_animating());
    assert_eq!(workspace.camera().offset(), advanced_offset);
    assert_eq!(workspace.camera().target(), target);

    let manual_offset = (delayed_offset + advanced_offset) / 2.0;
    workspace.native_scroll(manual_offset, 600.0);
    assert!(!workspace.camera().is_animating());
    assert_eq!(workspace.camera().offset(), manual_offset);
}

#[test]
fn a_saved_pane_opens_whatever_its_title_and_width_say() {
    let id = CardId::new();
    let card = WorkspaceCard::from_saved(id, "Notes", 0.4);
    assert_eq!(
        card,
        WorkspaceCard::new(id, "Notes", CardWidth::Fraction(0.4)).unwrap()
    );
    let unreadable = WorkspaceCard::from_saved(id, " \u{7}\n", 0.4);
    assert_eq!(unreadable.accessible_name, "Pane");
    assert_eq!(unreadable.width, CardWidth::Fraction(0.4));
    for width in [f32::NAN, f32::INFINITY, 0.0, -1.0] {
        let card = WorkspaceCard::from_saved(id, "Notes", width);
        assert_eq!(card.width, CardWidth::Fraction(0.5));
    }
}

/// Whatever happens to a strip while it slides, the place it says it is going
/// to rest at is where it stops, and another strip of the same panes put there
/// shows the same.
#[test]
fn a_sliding_strip_knows_where_it_will_rest() {
    type Change = fn(&mut Workspace, &[CardId]);
    let changes: [(&str, Change); 8] = [
        ("nothing", |_, _| {}),
        ("another pane chosen", |workspace, ids| {
            workspace.focus(ids[1]).unwrap();
        }),
        ("scrolled by hand", |workspace, _| {
            workspace.native_scroll(130.0, 1_000.0);
        }),
        ("window narrowed", |workspace, _| {
            workspace.resize_viewport(800.0);
        }),
        ("pane widened", |workspace, ids| {
            workspace
                .animate_card_width(ids[0], CardWidth::Fraction(0.9))
                .unwrap();
        }),
        ("pane opened", |workspace, _| {
            workspace
                .add_card(card(CardWidth::Fraction(0.7)), 1, true)
                .unwrap();
        }),
        ("last pane closed", |workspace, ids| {
            workspace.request_close(ids[4]).unwrap();
            workspace.commit_close(ids[4]).unwrap();
        }),
        ("first pane hidden", |workspace, ids| {
            workspace.hide_card(ids[0]).unwrap();
        }),
    ];
    for (name, change) in changes {
        let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.7); 5], 1_000.0);
        let ids: Vec<_> = workspace.order().collect();
        workspace.focus(ids[4]).unwrap();
        workspace.tick(Duration::from_millis(50));
        assert!(workspace.camera().is_animating(), "{name}");
        assert!(
            workspace.camera().offset() < workspace.resting_offset(),
            "{name}"
        );

        change(&mut workspace, &ids);
        let resting = workspace.resting_offset();
        let mut returned =
            Workspace::with_cards(WorkspaceConfig::default(), workspace.cards().to_vec()).unwrap();
        returned.resize_viewport(workspace.viewport_width());
        for id in ids.iter().filter(|id| workspace.is_hidden(**id)) {
            returned.hide_card(*id).unwrap();
        }
        returned.rest_at(resting);
        assert!(!returned.is_animating(), "{name}");
        assert_eq!(
            returned.presentation_geometry(),
            workspace.geometry(),
            "{name}"
        );

        for _ in 0..240 {
            workspace.tick(Duration::from_millis(16));
        }
        assert!(!workspace.is_animating(), "{name}");
        assert_eq!(workspace.camera().offset(), resting, "{name}");
        assert_eq!(returned.camera().offset(), resting, "{name}");
    }
}

/// A strip of `cards` `width` wide, as another visit to it makes it.
fn returned(cards: Vec<WorkspaceCard>, width: f32) -> Workspace {
    let mut workspace = Workspace::with_cards(WorkspaceConfig::default(), cards).unwrap();
    workspace.resize_viewport(width);
    workspace
}

/// A strip left resting on a pane rests on it again, whole, whatever became
/// of the widths and of the panes before it.
#[test]
fn a_kept_place_follows_its_pane() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.5); 6], 1_000.0);
    let ids: Vec<_> = workspace.order().collect();
    workspace.focus(ids[3]).unwrap();
    workspace.tick(Duration::from_secs(2));
    assert_eq!(workspace.camera().offset(), 1_000.0);
    let place = workspace.resting_place();
    let cards = workspace.cards().to_vec();

    type Change = fn(&mut Vec<WorkspaceCard>);
    let changes: [(&str, Change); 4] = [
        ("unchanged", |_| {}),
        ("a pane opened before", |cards| {
            cards.insert(1, card(CardWidth::Fraction(0.5)));
        }),
        ("a pane closed before", |cards| {
            cards.remove(0);
        }),
        ("a pane opened between", |cards| {
            cards.insert(3, card(CardWidth::Fraction(0.5)));
        }),
    ];
    for (name, change) in changes {
        for width in [1_000.0, 700.0, 1_333.0] {
            let mut cards = cards.clone();
            change(&mut cards);
            let mut strip = returned(cards, width);
            assert!(strip.rest_at_place(place), "{name}, {width}");
            assert!(!strip.is_animating(), "{name}, {width}");
            assert!(strip.rests_in_view(ids[3]), "{name}, {width}");
            if name != "a pane opened between" {
                let start = strip.card_geometry(ids[2]).unwrap().start;
                assert!(
                    (strip.camera().offset() - start).abs() < 0.5,
                    "{name}, {width}"
                );
            }
        }
    }

    // The pane it rested on closed: the caller goes to the focused one.
    let mut strip = returned(
        cards.into_iter().filter(|card| card.id != ids[2]).collect(),
        1_000.0,
    );
    assert!(!strip.rest_at_place(place));
}

/// A strip scrolled to somewhere within a pane, away from the focused one,
/// stays there: exactly where nothing changed, and as far into the pane where
/// it has another width.
#[test]
fn a_kept_place_within_a_pane_stays_within_it() {
    let mut workspace = workspace_with_widths(&[CardWidth::Fraction(0.7); 5], 1_000.0);
    let ids: Vec<_> = workspace.order().collect();
    workspace.focus(ids[0]).unwrap();
    workspace.tick(Duration::from_secs(2));
    workspace.native_scroll(1_737.5, 1_000.0);
    let place = workspace.resting_place();
    assert_eq!(place.pane.unwrap().whole, None);

    let mut strip = returned(workspace.cards().to_vec(), 1_000.0);
    assert!(strip.rest_at_place(place));
    assert_eq!(strip.camera().offset(), 1_737.5);

    let mut strip = returned(workspace.cards().to_vec(), 2_000.0);
    assert!(strip.rest_at_place(place));
    let within = strip.card_geometry(ids[2]).unwrap();
    let fraction = (strip.camera().offset() - within.start) / within.width();
    assert!((fraction - 337.5 / 700.0).abs() < 0.001, "{fraction}");

    // All an earlier version saved is the offset.
    let saved: StripPlace = serde_json::from_str(r#"{"offset":1200.0}"#).unwrap();
    let mut strip = returned(workspace.cards().to_vec(), 1_000.0);
    assert!(strip.rest_at_place(saved));
    assert_eq!(strip.camera().offset(), 1_200.0);
}
