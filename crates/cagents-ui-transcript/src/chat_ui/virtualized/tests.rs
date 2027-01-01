use super::*;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

type Message = ();

#[derive(Default)]
struct Placeholders(HashMap<Id, Rectangle>);

impl Operation for Placeholders {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }
    fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn std::any::Any) {
        if let Some(policy) = state.downcast_mut::<PlaceholderPolicy>() {
            policy.visit = true;
        }
    }
    fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
        if let Some(id) = id {
            self.0.insert(id.clone(), bounds);
        }
    }
}

#[test]
fn code_lines_mount_only_the_viewport_and_find_uses_unmounted_source_ranges() {
    const COUNT: usize = 6_000;
    const IDENTITY: u64 = 70;
    const START: usize = 8;
    const ESTIMATE: f32 = 20.0;
    let line = "α\r\n";
    let text = line.repeat(COUNT);
    let ranges = LineRanges::new(&text);
    assert_eq!(ranges.len(), COUNT);
    assert_eq!(&text[ranges.range(0)], line);
    assert_eq!(ranges.row_at(text.len()), Some(COUNT - 1));
    let calls = Cell::new(0);
    let mut column = lines::<Message>(
        ranges.clone(),
        1,
        ESTIMATE,
        Some((IDENTITY, START)),
        |range| {
            calls.set(calls.get() + 1);
            let (width, height) = if range.start == 0 {
                (400.0, 35.0)
            } else {
                (20.0, ESTIMATE)
            };
            widget::Space::new().width(width).height(height).into()
        },
    );
    let mut tree = Tree::new(&column);
    assert_eq!(calls.get(), 0);
    tree.state.downcast_mut::<State>().observed = Some(Viewport {
        top: 0.0,
        height: 400.0,
        bottom: false,
    });
    let renderer = crate::tests::headless_renderer();
    let limits = layout::Limits::new(Size::ZERO, Size::new(f32::INFINITY, f32::INFINITY));
    let first = column.as_widget_mut().layout(&mut tree, &renderer, &limits);
    let initial_calls = calls.get();
    assert!(initial_calls > 0 && initial_calls < 60);
    let state = tree.state.downcast_ref::<State>();
    assert!(
        state.shapes.is_empty(),
        "the first layout must not build one descriptor per source line"
    );
    assert!(state.positions.is_empty());
    assert_eq!(state.heights.len(), initial_calls);
    let PrefixSums::Uniform {
        values,
        tree: corrections,
        ..
    } = &state.offsets
    else {
        panic!("every untouched line must use the common estimate");
    };
    assert_eq!(values.len(), 1, "only the tall line differs");
    assert!(
        corrections.len() < 16,
        "the height index stores sparse corrections"
    );
    let anchor = state.mounted[0].1;
    let bounds = Rectangle::new(Point::ORIGIN, first.size());
    let target_line = 4_800;
    let target_anchor = state
        .lines
        .as_ref()
        .unwrap()
        .key(ranges.range(target_line).start);
    let target = ranges.range(target_line).start + START;
    let (destination, priority) = logical_bounds(state, bounds, IDENTITY, target).unwrap();
    assert_eq!(priority, 1);
    assert_eq!(destination.y, ESTIMATE * target_line as f32 + 15.0);
    assert_eq!(calls.get(), initial_calls);
    assert!(logical_bounds(state, bounds, IDENTITY, START - 1).is_none());
    let state = tree.state.downcast_mut::<State>();
    let anchors = anchor_points(state, bounds, &HashSet::from([target_anchor]));
    assert!(
        anchors
            .iter()
            .any(|&(key, rectangle, mounted)| key == target_anchor
                && rectangle.y == destination.y
                && !mounted)
    );
    assert_eq!(calls.get(), initial_calls);

    tree.state.downcast_mut::<State>().observed = Some(Viewport {
        top: destination.y,
        height: 400.0,
        bottom: false,
    });
    let next = column.as_widget_mut().layout(&mut tree, &renderer, &limits);
    let state = tree.state.downcast_mut::<State>();
    assert!(state.realized.contains(&target_line));
    assert!(calls.get() - initial_calls < 100);
    assert_eq!(
        next.size(),
        first.size(),
        "eviction keeps horizontal extent"
    );
    let old = anchor_points(state, bounds, &HashSet::from([anchor]));
    assert!(
        old.iter().any(|&(key, rectangle, mounted)| key == anchor
            && rectangle.height == 35.0
            && !mounted)
    );
    let (end, _) = logical_bounds(state, bounds, IDENTITY, START + text.len()).unwrap();
    assert_eq!(end.y, next.size().height);
}

#[test]
fn only_explicit_navigation_reads_offscreen_alias_bounds() {
    struct Probe {
        wanted: Option<Id>,
        seen: Vec<(Id, Rectangle)>,
    }
    impl Operation for Probe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn std::any::Any) {
            if let Some(policy) = state.downcast_mut::<PlaceholderPolicy>() {
                policy.wanted = self.wanted.clone();
            }
        }
        fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
            if let Some(id) = id {
                self.seen.push((id.clone(), bounds));
            }
        }
    }
    let ids: Vec<_> = (0..1000).map(|_| Id::unique()).collect();
    let rows = ids
        .iter()
        .enumerate()
        .map(|(index, id)| {
            Row::new(index as u64 + 1, 0, 20.0, Some(id.clone()), || {
                widget::Space::new().height(20.0).into()
            })
        })
        .collect();
    let viewport = Rc::new(Cell::new(Some(Viewport {
        top: 0.0,
        height: 400.0,
        bottom: false,
    })));
    let mut column = column(rows, viewport);
    let renderer = crate::tests::headless_renderer();
    let mut tree = Tree::new(&column);
    let limits = layout::Limits::new(Size::ZERO, Size::new(600.0, f32::INFINITY));
    let node = column.as_widget_mut().layout(&mut tree, &renderer, &limits);
    let mut full = Placeholders::default();
    column
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut full);
    assert_eq!(full.0.len(), 1_000);
    let run = |column: &mut Element<'_, Message>, tree: &mut Tree, wanted: Option<Id>| {
        let mut probe = Probe {
            wanted,
            seen: Vec::new(),
        };
        column
            .as_widget_mut()
            .operate(tree, Layout::new(&node), &renderer, &mut probe);
        probe.seen
    };
    assert!(run(&mut column, &mut tree, None).is_empty());
    let result = run(&mut column, &mut tree, Some(ids[900].clone()));
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].0, ids[900]);
    assert_eq!(result[0].1.y, 18_000.0);
}

#[test]
fn a_table_row_is_as_tall_as_its_cells_whatever_it_was_estimated() {
    let renderer = crate::tests::headless_renderer();
    for (estimate, tallest) in [(500.0, 20.0), (5.0, 60.0)] {
        let cells = [20.0, tallest]
            .into_iter()
            .enumerate()
            .map(|(at, height)| {
                Row::new(at as u64 + 1, 1, 100.0, None, move || {
                    widget::Space::new().width(100.0).height(height).into()
                })
            })
            .collect();
        let mut element: Element<'static, Message> = row(cells, estimate, Default::default());
        let mut tree = Tree::new(&element);
        let limits = layout::Limits::new(Size::ZERO, Size::new(f32::INFINITY, f32::INFINITY));
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert_eq!(
            node.size(),
            Size::new(200.0, tallest),
            "estimated {estimate}"
        );
    }
    // Cells past the scroll viewport aren't measured yet: the estimate
    // stands in for them, so the row doesn't grow as they scroll in.
    let cells = (0..40)
        .map(|at| {
            Row::new(at + 1, 1, 100.0, None, || {
                widget::Space::new().width(100.0).height(20.0).into()
            })
        })
        .collect();
    let mut element: Element<'static, Message> = row(cells, 90.0, Default::default());
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(Size::ZERO, Size::new(f32::INFINITY, f32::INFINITY));
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert_eq!(node.size().height, 90.0);
}

#[test]
fn empty_virtual_windows_settle_and_reenter_after_native_scroll() {
    fn reader(axis: Axis, count: usize, reverse: bool, id: Id) -> Element<'static, Message> {
        let rows = (0..count)
            .map(|at| {
                let index = if reverse { count - at - 1 } else { at };
                Row::new(index as u64 + 1, 1, 20.0, None, move || {
                    widget::Space::new().width(20.0).height(20.0).into()
                })
            })
            .collect();
        let (body, direction): (Element<'static, Message>, _) = match axis {
            Axis::Vertical => (
                widget::column::with_children(vec![
                    column(rows, Default::default()),
                    widget::Space::new().height(100_000.0).into(),
                ])
                .into(),
                iced::widget::scrollable::Direction::Vertical(Default::default()),
            ),
            Axis::Horizontal => (
                widget::row::with_children(vec![
                    row(rows, 20.0, Default::default()),
                    widget::Space::new().width(100_000.0).into(),
                ])
                .into(),
                iced::widget::scrollable::Direction::Horizontal(Default::default()),
            ),
        };
        widget::scrollable(body)
            .id(id)
            .direction(direction)
            .anchor_bottom()
            .anchor_right()
            .width(600.0)
            .height(400.0)
            .into()
    }
    #[derive(Default)]
    struct Probe(Option<(std::ops::Range<usize>, usize, usize, Option<usize>)>);
    impl Operation for Probe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn custom(&mut self, _: Option<&Id>, _: Rectangle, value: &mut dyn std::any::Any) {
            if let Some(policy) = value.downcast_mut::<PlaceholderPolicy>() {
                policy.visit = false;
            }
            if let Some(state) = value.downcast_ref::<State>() {
                self.0 = Some((
                    state.realized.clone(),
                    state.mounted.len(),
                    state.positions.len(),
                    state
                        .positions
                        .get(&(state.positions.len() as u64))
                        .copied(),
                ));
            }
        }
    }
    let renderer = crate::tests::headless_renderer();
    for axis in [Axis::Vertical, Axis::Horizontal] {
        let id = Id::unique();
        let mut element = reader(axis, 300, false, id.clone());
        let mut tree = Tree::new(&element);
        let mut limits = layout::Limits::new(Size::ZERO, Size::new(600.0, 400.0));
        let mut node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let mut initial = UpdateViewport::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut initial);
        assert!(
            initial.changed,
            "the actual native end viewport first evicts the old mounted rows"
        );
        node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        for _ in 0..8 {
            let mut observation = UpdateViewport::default();
            element.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &mut observation,
            );
            assert!(
                !observation.changed,
                "an empty realized window does not request another layout"
            );
            let mut probe = Probe::default();
            element
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut probe);
            assert_eq!(probe.0, Some((300..300, 0, 300, Some(299))));
        }
        // Native reentry must still request and mount the newly visible rows.
        let mut home = operation::scrollable::scroll_to::<()>(
            id.clone(),
            operation::scrollable::AbsoluteOffset {
                x: Some(f32::MAX),
                y: Some(f32::MAX),
            },
        );
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut home);
        let mut reenter = UpdateViewport::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut reenter);
        assert!(
            reenter.changed,
            "native reentry realizes a different row window"
        );
        node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let mut probe = Probe::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut probe);
        assert!(
            probe
                .0
                .is_some_and(|(range, mounted, count, _)| range.start == 0
                    && mounted > 0
                    && count == 300)
        );
        // A new descriptor count/order and width must invalidate the old indices.
        element = reader(axis, 301, true, id);
        tree.diff(element.as_widget_mut());
        limits = layout::Limits::new(Size::ZERO, Size::new(500.0, 400.0));
        node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let mut probe = Probe::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut probe);
        assert!(probe.0.is_some_and(|(_, mounted, count, last)| mounted > 0
            && count == 301
            && last == Some(0)));
    }
}

/// A code block or table scrolls sideways inside the transcript, and stays
/// mounted for a while once it is out of view. Which of its rows it mounts
/// must not depend on where the layout is placed: a layout pass measures from
/// its own corner and the window from another, and if they disagree each frame
/// lays the window out again to no end.
#[test]
fn a_nested_scrollable_out_of_view_mounts_the_same_rows_wherever_it_is_placed() {
    let renderer = crate::tests::headless_renderer();
    let id = Id::unique();
    let rows = (0..300)
        .map(|index| {
            Row::new(index + 1, 1, 20.0, None, || {
                widget::Space::new().width(800.0).height(20.0).into()
            })
        })
        .collect();
    let mut element: Element<'static, Message> =
        widget::scrollable(widget::column::with_children(vec![
            widget::Space::new().height(1_000.0).into(),
            widget::scrollable(column(rows, Default::default()))
                .direction(iced::widget::scrollable::Direction::Horizontal(
                    Default::default(),
                ))
                .into(),
            widget::Space::new().height(5_000.0).into(),
        ]))
        .id(id.clone())
        .width(600.0)
        .height(400.0)
        .into();
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(Size::ZERO, Size::new(600.0, 400.0));
    let mut node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    // Out of view below, in view, and out of view above.
    for (offset, first, last) in [(0.0, 0, 31), (3_000.0, 69, 151), (7_100.0, 274, 300)] {
        let mut scroll = operation::scrollable::scroll_to::<()>(
            id.clone(),
            operation::scrollable::AbsoluteOffset {
                x: None,
                y: Some(offset),
            },
        );
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut scroll);
        for _ in 0..4 {
            element.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &mut UpdateViewport::default(),
            );
            node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
        }
        for origin in [Vector::ZERO, Vector::new(530.0, 90.0)] {
            let mut observation = UpdateViewport::default();
            element.as_widget_mut().operate(
                &mut tree,
                Layout::with_offset(origin, &node),
                &renderer,
                &mut observation,
            );
            assert!(
                !observation.changed,
                "at {offset}, placed at {origin:?}, it asks for other rows"
            );
        }
        let mut mounted = Mounted::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut mounted);
        assert_eq!(mounted.0, Some(first..last), "at {offset}");
    }
}

/// The rows a column has mounted.
#[derive(Default)]
struct Mounted(Option<std::ops::Range<usize>>);

impl Operation for Mounted {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }
    fn custom(&mut self, _: Option<&Id>, _: Rectangle, value: &mut dyn std::any::Any) {
        if let Some(state) = value.downcast_ref::<State>() {
            self.0 = Some(state.realized.clone());
        }
    }
}

/// A transcript builds its column again for every frame. Rebuilt with the
/// same rows, it corrects the offsets of the rows that changed; with
/// different rows, it indexes them again. Either way an offscreen row's
/// placeholder sits where the rows above it end.
#[test]
fn a_column_rebuilt_each_frame_keeps_offsets_exact() {
    let renderer = crate::tests::headless_renderer();
    let window = Rc::new(Cell::new(Some(Viewport {
        top: 0.0,
        height: 100.0,
        bottom: false,
    })));
    let build = |rows: &[(u64, f32)]| {
        column(
            rows.iter()
                .map(|&(key, height)| {
                    Row::<Message>::new(
                        key,
                        u64::from(height.to_bits()),
                        height,
                        Some(Id::from(format!("row-{key}"))),
                        move || widget::Space::new().height(height).into(),
                    )
                })
                .collect(),
            window.clone(),
        )
    };
    let limits = layout::Limits::new(Size::ZERO, Size::new(600.0, f32::INFINITY));
    let mut rows: Vec<(u64, f32)> = (1..=200)
        .map(|key| (key, 20.0 + (key % 3) as f32))
        .collect();
    let mut tree = Tree::new(build(&rows));
    let reindexes = || REINDEXES.with(Cell::get);
    let mut check = |rows: &[(u64, f32)]| {
        let mut element = build(rows);
        tree.diff(element.as_widget_mut());
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let mut placeholders = Placeholders::default();
        element.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut placeholders,
        );
        let mut top = 0.0;
        for &(key, height) in rows {
            let bounds = placeholders.0[&Id::from(format!("row-{key}"))];
            assert_eq!((bounds.y, bounds.height), (top, height), "row {key}");
            top += height;
        }
        assert_eq!(node.size().height, top);
    };
    check(&rows);
    let indexed = reindexes();
    check(&rows);
    // An offscreen row grows, then a mounted one, and the column only
    // corrects their offsets.
    rows[150].1 = 64.0;
    check(&rows);
    rows[1].1 = 48.0;
    check(&rows);
    assert_eq!(reindexes(), indexed, "the same rows keep their indexes");
    // Earlier history arrives above, and a row leaves.
    rows.insert(0, (999, 33.0));
    rows.remove(120);
    check(&rows);
    assert_eq!(reindexes(), indexed + 1, "new rows are indexed again");
}

/// A row measured while mounted, then changed while offscreen, keeps
/// its measured height adjusted by how its estimate changed, as a full
/// reindex would place it.
#[test]
fn a_measured_row_changed_offscreen_keeps_its_measured_height() {
    let renderer = crate::tests::headless_renderer();
    let window = Rc::new(Cell::new(Some(Viewport {
        top: 0.0,
        height: 100.0,
        bottom: false,
    })));
    // Row 3 is drawn 50 tall against an estimate of 20.
    let build = |revision: u64, estimate: f32| {
        column(
            (1..=200u64)
                .map(|key| {
                    let (revision, estimate, drawn) = match key {
                        3 => (revision, estimate, 50.0),
                        _ => (0, 20.0, 20.0),
                    };
                    Row::<Message>::new(
                        key,
                        revision,
                        estimate,
                        Some(Id::from(format!("row-{key}"))),
                        move || widget::Space::new().height(drawn).into(),
                    )
                })
                .collect(),
            window.clone(),
        )
    };
    let limits = layout::Limits::new(Size::ZERO, Size::new(600.0, f32::INFINITY));
    let mut tree = Tree::new(build(1, 20.0));
    let mut placed = |revision: u64, estimate: f32| {
        let mut element = build(revision, estimate);
        tree.diff(element.as_widget_mut());
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let mut placeholders = Placeholders::default();
        element.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut placeholders,
        );
        let bounds = |key: u64| placeholders.0[&Id::from(format!("row-{key}"))];
        (bounds(3).height, bounds(4).y, node.size().height)
    };
    assert_eq!(placed(1, 20.0), (50.0, 90.0, 199.0 * 20.0 + 50.0));
    window.set(Some(Viewport {
        top: 3_000.0,
        height: 100.0,
        bottom: false,
    }));
    assert_eq!(placed(1, 20.0), (50.0, 90.0, 199.0 * 20.0 + 50.0));
    let indexed = REINDEXES.with(Cell::get);
    assert_eq!(placed(2, 26.0), (56.0, 96.0, 199.0 * 20.0 + 56.0));
    assert_eq!(REINDEXES.with(Cell::get), indexed);
}

#[test]
fn measured_height_index_matches_flat_offsets_after_sparse_corrections() {
    let mut values: Vec<_> = (0..10000).map(|at| (at % 17) as f32).collect();
    let mut index = PrefixSums::new(values.clone());
    for at in (0..values.len()).step_by(97) {
        values[at] += 19.5;
        index.set(at, values[at]);
    }
    let mut offsets = vec![0.0];
    for height in values {
        offsets.push(offsets.last().unwrap() + height);
    }
    for (at, expected) in offsets.iter().enumerate() {
        assert_eq!(index.prefix(at), *expected);
    }
    for top in [0.0, 1000.0, 10000.0, index.total()] {
        assert_eq!(
            index.partition_point(|offset| offset < top),
            offsets.partition_point(|offset| *offset < top)
        );
        assert_eq!(
            index.partition_point(|offset| offset <= top),
            offsets.partition_point(|offset| *offset <= top)
        );
    }
}

#[test]
fn intrinsic_rows_keep_fill_height_activity_rails_finite_in_an_unbounded_parent() {
    fn activity() -> Element<'static, Message> {
        widget::row::with_children(vec![
            widget::container(widget::Space::new().height(Length::Fill))
                .width(1)
                .height(Length::Fill)
                .into(),
            widget::column::with_children(vec![
                widget::Space::new().height(25).width(100).into(),
                widget::Space::new().height(40).width(100).into(),
            ])
            .into(),
        ])
        .into()
    }
    let renderer = crate::tests::headless_renderer();
    let limits = layout::Limits::new(Size::ZERO, Size::new(600.0, f32::INFINITY));
    let mut ordinary: Element<'_, Message> = widget::column::with_children(vec![activity()])
        .width(Length::Fill)
        .height(Length::Shrink)
        .into();
    let mut tree = Tree::new(&ordinary);
    let expected = ordinary
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(expected.size().height.is_finite());
    let mut virtualized = column(
        vec![Row::new(1, 1, 65.0, None, activity)],
        Default::default(),
    );
    let mut tree = Tree::new(&virtualized);
    let actual = virtualized
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(
        actual.size().height.is_finite(),
        "intrinsic virtual rows must not expand activity rails to infinite height"
    );
    assert_eq!(
        actual.size(),
        expected.size(),
        "same finite native intrinsic layout"
    );
}

#[test]
fn logical_navigation_uses_only_descriptor_offsets_until_a_chunk_is_mounted() {
    let logical = |bytes| {
        Shape::of(&{
            let mut row = Row::<Message>::space(0, 0, 0.0);
            row.logical = Some(LogicalRange {
                identity: 42,
                bytes,
                chunk: true,
            });
            row
        })
    };
    let state = State {
        offsets: PrefixSums::new(vec![1000.0, 500.0]),
        shapes: vec![logical(0..100), logical(100..200)],
        ..Default::default()
    };
    let bounds = Rectangle::new(Point::new(10.0, 20.0), Size::new(720.0, 1500.0));
    let (first, stage) = logical_bounds(&state, bounds, 42, 50).unwrap();
    assert_eq!((first.y, stage), (520.0, 2));
    assert_eq!(logical_bounds(&state, bounds, 42, 100).unwrap().0.y, 1020.0);
    assert_eq!(logical_bounds(&state, bounds, 42, 200).unwrap().0.y, 1520.0);
    assert!(logical_bounds(&state, bounds, 42, 201).is_none());
    assert!(logical_bounds(&state, bounds, 43, 50).is_none());
    assert!(
        state.mounted.is_empty(),
        "no offscreen row was instantiated"
    );
}

#[test]
fn resizing_keeps_offscreen_indexes_and_invalidates_old_measurements() {
    let renderer = crate::tests::headless_renderer();
    let window = Rc::new(Cell::new(Some(Viewport {
        top: 0.0,
        height: 100.0,
        bottom: false,
    })));
    let offscreen_alias = Id::unique();
    let build = |identity| {
        let mut rows: Vec<_> = (0..1000).map(|key| Row::space(key, 0, 20.0)).collect();
        rows[0] = Row::new(0, 0, 20.0, None, || {
            widget::Space::new().height(80.0).into()
        });
        rows[800].aliases.push(offscreen_alias.clone());
        rows[800].logical = Some(LogicalRange {
            identity,
            bytes: 0..20,
            chunk: false,
        });
        column(rows, window.clone())
    };
    let render = |tree: &mut Tree, element: &mut Element<'_, Message>, width| {
        tree.diff(element.as_widget_mut());
        element.as_widget_mut().layout(
            tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(width, f32::INFINITY)),
        )
    };
    let mut element = build(42);
    let mut tree = Tree::new(&element);
    let first = render(&mut tree, &mut element, 600.0);
    let state = tree.state.downcast_ref::<State>();
    assert_eq!(first.size().height, 20_060.0);
    assert!(
        state.logical.get().is_none(),
        "layout does not index Find ranges"
    );
    let index_count = REINDEXES.with(Cell::get);
    assert_eq!(
        logical_bounds(state, first.bounds(), 42, 10).unwrap().0.y,
        16_070.0,
    );

    window.set(Some(Viewport {
        top: 8000.0,
        height: 100.0,
        bottom: false,
    }));
    let second = render(&mut tree, &mut element, 480.0);
    let state = tree.state.downcast_ref::<State>();
    assert_eq!(REINDEXES.with(Cell::get), index_count);
    assert!(
        state.logical.get().is_some(),
        "resizing preserves the Find index"
    );
    assert_eq!(state.aliases[&offscreen_alias], vec![800]);
    assert_eq!(second.size().height, 20_000.0);
    assert_eq!(
        logical_bounds(state, second.bounds(), 42, 10).unwrap().0.y,
        16_010.0,
    );

    let third = render(&mut tree, &mut build(43), 480.0);
    let state = tree.state.downcast_ref::<State>();
    assert_eq!(REINDEXES.with(Cell::get), index_count + 1);
    assert!(state.logical.get().is_none());
    assert!(logical_bounds(state, third.bounds(), 42, 10).is_none());
    assert!(logical_bounds(state, third.bounds(), 43, 10).is_some());
}

#[test]
fn evicted_reusable_rows_release_element_owners_and_can_mount_again() {
    struct Lease {
        _owner: Arc<()>,
    }
    impl Widget<Message, cosmic::Theme, cosmic::Renderer> for Lease {
        fn size(&self) -> Size<Length> {
            Size::new(Length::Fill, Length::Fixed(20.0))
        }
        fn layout(
            &mut self,
            _: &mut Tree,
            _: &cosmic::Renderer,
            limits: &layout::Limits,
        ) -> layout::Node {
            layout::Node::new(Size::new(limits.max().width, 20.0))
        }
        fn draw(
            &self,
            _: &Tree,
            _: &mut cosmic::Renderer,
            _: &cosmic::Theme,
            _: &renderer::Style,
            _: Layout<'_>,
            _: mouse::Cursor,
            _: &Rectangle,
        ) {
        }
    }
    let renderer = crate::tests::headless_renderer();
    let owners = Rc::new(std::cell::RefCell::new(Vec::new()));
    let window = Rc::new(Cell::new(Some(Viewport {
        top: 0.0,
        height: 600.0,
        bottom: false,
    })));
    let mut element = column(
        (0..10000)
            .map(|index| {
                let owners = owners.clone();
                Row::new(index, 0, 20.0, None, move || {
                    let owner = Arc::new(());
                    owners.borrow_mut().push(Arc::downgrade(&owner));
                    Element::new(Lease { _owner: owner })
                })
            })
            .collect(),
        window.clone(),
    );
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, f32::INFINITY));
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let first = owners.borrow().clone();
    assert!(first.iter().all(|owner| owner.upgrade().is_some()));
    window.set(Some(Viewport {
        top: 100000.0,
        height: 600.0,
        bottom: false,
    }));
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(
        first.iter().all(|owner| owner.upgrade().is_none()),
        "eviction must drop Element as well as Tree"
    );
    window.set(Some(Viewport {
        top: 0.0,
        height: 600.0,
        bottom: false,
    }));
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(
        owners
            .borrow()
            .iter()
            .filter(|owner| owner.upgrade().is_some())
            .count()
            <= 92
    );
}

#[test]
fn only_viewport_rows_are_instantiated_and_evicted_trees_are_released() {
    let renderer = crate::tests::headless_renderer();
    let built = Rc::new(Cell::new(0));
    let window = Rc::new(Cell::new(Some(Viewport {
        top: 40000.0,
        height: 600.0,
        bottom: false,
    })));
    let mut element = column(
        (0..10000)
            .map(|index| {
                let built = built.clone();
                Row::<Message>::new(index, 0, 20.0, None, move || {
                    built.set(built.get() + 1);
                    widget::Space::new().height(20).width(Length::Fill).into()
                })
            })
            .collect(),
        window.clone(),
    );
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, f32::INFINITY));
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert_eq!(node.size().height, 200000.0);
    assert!(
        built.get() <= 92,
        "only viewport + overscan rows may be built"
    );
    assert!(tree.children.len() <= 92);
    let before = built.get();
    window.set(Some(Viewport {
        top: 100000.0,
        height: 600.0,
        bottom: false,
    }));
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(built.get() - before <= 92);
    assert!(
        tree.children.len() <= 92,
        "old shaping/widget state is evicted"
    );
}

#[test]
fn stamped_shared_column_skips_rescans_when_unchanged_and_updates_incrementally() {
    let renderer = crate::tests::headless_renderer();
    let window = Rc::new(Cell::new(Some(Viewport {
        top: 0.0,
        height: 100.0,
        bottom: false,
    })));
    let limits = layout::Limits::new(Size::ZERO, Size::new(600.0, f32::INFINITY));
    let make_desc = |key: u64, height: f32| Descriptor {
        key,
        revision: u64::from(height.to_bits()),
        estimate: height,
        aliases: Rc::from([Id::from(format!("srow-{key}"))]),
        anchor: false,
        logical: None,
        descendants: LogicalRanges::default(),
        space: false,
    };
    let mut descriptors = Rc::new(
        (1..=200u64)
            .map(|key| make_desc(key, 20.0 + (key % 3) as f32))
            .collect::<Vec<_>>(),
    );
    let shape_1 = next_revision();
    let rev_1 = next_revision();
    let stamp_1 = DescriptorStamp {
        shape: shape_1,
        revision: rev_1,
        transition: None,
    };
    let build_col = |descs: &Rc<Vec<Descriptor>>, stamp: DescriptorStamp| {
        let shared = Rc::clone(descs);
        shared_column::<Message>(
            Rc::clone(descs),
            stamp,
            window.clone(),
            move |index, rev| {
                let height = shared[index].estimate;
                retained::kept(rev, move || widget::Space::new().height(height).into())
            },
        )
    };

    let mut col = build_col(&descriptors, stamp_1);
    let mut tree = Tree::new(&col);
    let reindexes_before = REINDEXES.with(Cell::get);
    let node = col.as_widget_mut().layout(&mut tree, &renderer, &limits);
    assert_eq!(REINDEXES.with(Cell::get), reindexes_before + 1);
    let expected_initial: f32 = descriptors.iter().map(|d| d.estimate).sum();
    assert_eq!(node.size().height, expected_initial);

    // Second frame with identical descriptors & stamp: zero row scans, zero reindexes, zero layout changes!
    let scans_before = ROW_SCANS.with(Cell::get);
    let reindexes_before = REINDEXES.with(Cell::get);
    let epoch_before = layout_change_epoch();
    let mut col2 = build_col(&descriptors, stamp_1);
    tree.diff(col2.as_widget_mut());
    let node2 = col2.as_widget_mut().layout(&mut tree, &renderer, &limits);
    assert_eq!(
        ROW_SCANS.with(Cell::get),
        scans_before,
        "unchanged stamp must skip prepare_rows completely"
    );
    assert_eq!(REINDEXES.with(Cell::get), reindexes_before);
    assert_eq!(
        layout_change_epoch(),
        epoch_before,
        "steady retained shared column must report zero layout changes"
    );
    assert_eq!(node2.size().height, expected_initial);

    // Incremental streaming update: only row 199 changes height/revision.
    Rc::make_mut(&mut descriptors)[199] = make_desc(200, 65.0);
    let rev_2 = next_revision();
    let stamp_2 = DescriptorStamp {
        shape: shape_1,
        revision: rev_2,
        transition: Some((rev_1, (199, 200))),
    };
    let scans_before = ROW_SCANS.with(Cell::get);
    let reindexes_before = REINDEXES.with(Cell::get);
    let mut col3 = build_col(&descriptors, stamp_2);
    tree.diff(col3.as_widget_mut());
    let node3 = col3.as_widget_mut().layout(&mut tree, &renderer, &limits);
    assert_eq!(
        REINDEXES.with(Cell::get),
        reindexes_before,
        "same shape must not reindex"
    );
    assert_eq!(
        ROW_SCANS.with(Cell::get) - scans_before,
        1,
        "incremental transition must inspect only the dirty slice"
    );
    let expected_after_stream: f32 = descriptors.iter().map(|d| d.estimate).sum();
    assert_eq!(node3.size().height, expected_after_stream);

    // Skipped-frame transition (previous != rev_2) must safely fall back to
    // scanning all rows without reindexing, catching an earlier row's edit too.
    Rc::make_mut(&mut descriptors)[50] = make_desc(51, 90.0);
    Rc::make_mut(&mut descriptors)[199] = make_desc(200, 75.0);
    let skipped_prev = next_revision();
    let rev_4 = next_revision();
    let stamp_4 = DescriptorStamp {
        shape: shape_1,
        revision: rev_4,
        transition: Some((skipped_prev, (199, 200))),
    };
    let reindexes_before = REINDEXES.with(Cell::get);
    let mut col4 = build_col(&descriptors, stamp_4);
    tree.diff(col4.as_widget_mut());
    let node4 = col4.as_widget_mut().layout(&mut tree, &renderer, &limits);
    assert_eq!(REINDEXES.with(Cell::get), reindexes_before);
    let expected_after_skip: f32 = descriptors.iter().map(|d| d.estimate).sum();
    assert_eq!(node4.size().height, expected_after_skip);

    // Structural change (prepend a new row with new shape): reindexes once
    // and updates all placeholder offsets accurately.
    Rc::make_mut(&mut descriptors).insert(0, make_desc(999, 44.0));
    let stamp_5 = DescriptorStamp {
        shape: next_revision(),
        revision: next_revision(),
        transition: None,
    };
    let reindexes_before = REINDEXES.with(Cell::get);
    let mut col5 = build_col(&descriptors, stamp_5);
    tree.diff(col5.as_widget_mut());
    let node5 = col5.as_widget_mut().layout(&mut tree, &renderer, &limits);
    assert_eq!(REINDEXES.with(Cell::get), reindexes_before + 1);
    let mut placeholders = Placeholders::default();
    col5.as_widget_mut()
        .operate(&mut tree, Layout::new(&node5), &renderer, &mut placeholders);
    let mut top = 0.0;
    for desc in descriptors.iter() {
        let bounds = placeholders.0[&Id::from(format!("srow-{}", desc.key))];
        assert_eq!((bounds.y, bounds.height), (top, desc.estimate));
        top += desc.estimate;
    }
    assert_eq!(node5.size().height, top);
}

#[test]
fn shared_column_evicts_trees_on_scroll_and_remounts_cleanly() {
    let renderer = crate::tests::headless_renderer();
    let built = Rc::new(Cell::new(0));
    let window = Rc::new(Cell::new(Some(Viewport {
        top: 0.0,
        height: 400.0,
        bottom: false,
    })));
    let descriptors = Rc::new(
        (0..500u64)
            .map(|key| Descriptor {
                key,
                revision: 1,
                estimate: 20.0,
                aliases: Rc::from([]),
                anchor: false,
                logical: None,
                descendants: LogicalRanges::default(),
                space: false,
            })
            .collect::<Vec<_>>(),
    );
    let stamp = DescriptorStamp {
        shape: next_revision(),
        revision: next_revision(),
        transition: None,
    };
    let make = || {
        let built = built.clone();
        shared_column::<Message>(
            Rc::clone(&descriptors),
            stamp,
            window.clone(),
            move |_, _| {
                built.set(built.get() + 1);
                widget::Space::new().height(20.0).width(Length::Fill).into()
            },
        )
    };
    let limits = layout::Limits::new(Size::ZERO, Size::new(600.0, f32::INFINITY));
    let mut col = make();
    let mut tree = Tree::new(&col);
    let node = col.as_widget_mut().layout(&mut tree, &renderer, &limits);
    assert_eq!(node.size().height, 10_000.0);
    assert!(built.get() < 70);
    assert!(tree.children.len() < 70);

    window.set(Some(Viewport {
        top: 8_000.0,
        height: 400.0,
        bottom: false,
    }));
    let before = built.get();
    let mut col2 = make();
    tree.diff(col2.as_widget_mut());
    col2.as_widget_mut().layout(&mut tree, &renderer, &limits);
    assert!(built.get() - before < 90);
    assert!(tree.children.len() < 90);
    assert!(
        tree.state
            .downcast_ref::<State>()
            .mounted_scratch
            .is_empty(),
        "scratch map must not retain evicted widget trees"
    );
}

#[test]
fn retained_shared_and_passive_columns_mount_scroll_evict_and_skip_unchanged_rows() {
    let renderer = crate::tests::headless_renderer();
    let window = Rc::new(Cell::new(Some(Viewport {
        top: 0.0,
        height: 400.0,
        bottom: false,
    })));
    let built = Rc::new(Cell::new(0usize));
    let descriptors = Rc::new(
        (0..300u64)
            .map(|i| Descriptor {
                key: i + 1,
                revision: 10 + i,
                estimate: 20.0,
                aliases: Rc::from([Id::from(format!("row-{i}"))]),
                anchor: false,
                logical: None,
                descendants: LogicalRanges::default(),
                space: false,
            })
            .collect::<Vec<_>>(),
    );
    let stamp = DescriptorStamp {
        shape: next_revision(),
        revision: next_revision(),
        transition: None,
    };
    let make_retained = || {
        observed_passive_shared_column::<Message>(
            Rc::clone(&descriptors),
            stamp,
            window.clone(),
            || {},
            None,
            |_| {},
        )
    };
    let make_layout = || {
        let built = Rc::clone(&built);
        observed_retained_shared_column::<Message>(
            Rc::clone(&descriptors),
            stamp,
            window.clone(),
            move |index, rev| {
                let built = Rc::clone(&built);
                BuiltRow::Retained {
                    fingerprint: rev,
                    build: Box::new(move || {
                        built.set(built.get() + 1);
                        widget::container(widget::Space::new().height(20.0).width(Length::Fill))
                            .id(Id::from(format!("mounted-{index}")))
                            .into()
                    }),
                }
            },
            || {},
            None,
            |_| {},
        )
    };

    let limits = layout::Limits::new(Size::ZERO, Size::new(600.0, f32::INFINITY));
    let mut passive = make_retained();
    let mut tree = Tree::new(&passive);
    let mut layout_col = make_layout();
    let node = layout_col
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert_eq!(node.size().height, 6_000.0);
    let initial_builds = built.get();
    assert!(initial_builds > 0 && initial_builds < 70);

    // Second layout with unchanged fingerprints builds 0 new rows.
    let mut layout_col2 = make_layout();
    let _ = layout_col2
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert_eq!(
        built.get(),
        initial_builds,
        "unchanged retained rows must not invoke turn builder again"
    );

    // Passive shell can traverse mounted rows via operate() and a11y_nodes().
    let mut placeholders = Placeholders::default();
    passive
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut placeholders);
    assert!(placeholders.0.contains_key(&Id::from("mounted-0")));
    assert!(!placeholders.0.contains_key(&Id::from("mounted-250")));

    // Scrolling down evicts early rows and mounts distant rows.
    window.set(Some(Viewport {
        top: 5_000.0,
        height: 400.0,
        bottom: false,
    }));
    let mut layout_col3 = make_layout();
    let node2 = layout_col3
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(built.get() > initial_builds);
    let mut placeholders2 = Placeholders::default();
    passive.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node2),
        &renderer,
        &mut placeholders2,
    );
    assert!(!placeholders2.0.contains_key(&Id::from("mounted-0")));
    assert!(placeholders2.0.contains_key(&Id::from("mounted-250")));
}

/// A row focused with Tab and scrolled out of view, though still mounted
/// near it, hears of a press elsewhere and gives up the keyboard, as a row
/// in view does. The press isn't its own, even where it lands on the place
/// the row would have past the edge of the list (#8794).
#[test]
fn a_press_elsewhere_takes_the_keyboard_from_a_row_out_of_view() {
    use iced::advanced::clipboard;
    use iced::runtime::{UserInterface, user_interface::Cache};

    const ROW: f32 = 40.0;
    #[derive(Clone, Debug, PartialEq)]
    struct Pressed(u64);
    fn list(shared: bool, scroll: Id, first: Id) -> Element<'static, Pressed> {
        let button = move |index: u64| -> Element<'static, Pressed> {
            let mut button = widget::button::custom(widget::Space::new().width(100.0).height(ROW))
                .padding(0)
                .on_press(Pressed(index));
            if index == 0 {
                button = button.id(first.clone());
            }
            button.into()
        };
        let rows: Element<'static, Pressed> = if shared {
            let descriptors = (0..20u64)
                .map(|index| Descriptor {
                    key: index + 1,
                    revision: index,
                    estimate: ROW,
                    aliases: Rc::from([]),
                    anchor: false,
                    logical: None,
                    descendants: LogicalRanges::default(),
                    space: false,
                })
                .collect();
            let stamp = DescriptorStamp {
                shape: next_revision(),
                revision: next_revision(),
                transition: None,
            };
            observed_retained_shared_column(
                Rc::new(descriptors),
                stamp,
                Default::default(),
                move |index, revision| {
                    let button = button.clone();
                    BuiltRow::Retained {
                        fingerprint: revision,
                        build: Box::new(move || button(index as u64)),
                    }
                },
                || {},
                None,
                |_| {},
            )
        } else {
            column(
                (0..20u64)
                    .map(|index| {
                        let button = button.clone();
                        Row::new(index + 1, 1, ROW, None, move || button(index))
                    })
                    .collect(),
                Default::default(),
            )
        };
        widget::scrollable(rows)
            .id(scroll)
            .width(200.0)
            .height(200.0)
            .into()
    }

    let button = mouse::Button::Left;
    let mut renderer = crate::tests::headless_renderer();
    for shared in [false, true] {
        let (scroll, first) = (Id::unique(), Id::new("first row"));
        let mut ui = UserInterface::build(
            list(shared, scroll.clone(), first.clone()),
            Size::new(200.0, 400.0),
            Cache::new(),
            &mut renderer,
        );
        let focused = |ui: &mut UserInterface<'_, Pressed, cosmic::Theme, cosmic::Renderer>,
                       renderer: &cosmic::Renderer| {
            let mut find = operation::focusable::find_focused();
            ui.operate(renderer, &mut operation::black_box(&mut find));
            matches!(find.finish(), operation::Outcome::Some(_))
        };
        ui.operate(&renderer, &mut operation::focusable::focus::<()>(first));
        // The first row's place is then above the list, where a header
        // would be; it stays mounted.
        ui.operate(
            &renderer,
            &mut operation::scrollable::scroll_to::<()>(
                scroll,
                operation::scrollable::AbsoluteOffset {
                    x: None,
                    y: Some(3.0 * ROW),
                },
            ),
        );
        assert!(focused(&mut ui, &renderer), "shared: {shared}");
        let mut messages = Vec::new();
        let _ = ui.update(
            &[
                Event::Mouse(mouse::Event::ButtonPressed(button)),
                Event::Mouse(mouse::Event::ButtonReleased(button)),
            ],
            mouse::Cursor::Available(Point::new(50.0, 300.0)),
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        assert!(!focused(&mut ui, &renderer), "shared: {shared}");
        assert_eq!(messages, [], "shared: {shared}");
    }
}

#[test]
fn hysteresis_retains_boundary_rows_on_small_scroll_and_evicts_past_band() {
    let renderer = crate::tests::headless_renderer();
    let limits = layout::Limits::new(Size::ZERO, Size::new(600.0, f32::INFINITY));
    let built = Rc::new(Cell::new(0usize));
    let window = Window::default();
    let descriptors: Rc<Vec<Descriptor>> = Rc::new(
        (0..100u64)
            .map(|index| Descriptor {
                key: index + 1,
                revision: 1,
                estimate: 100.0,
                aliases: Rc::from([]),
                anchor: false,
                logical: None,
                descendants: LogicalRanges::default(),
                space: false,
            })
            .collect(),
    );
    let stamp = DescriptorStamp {
        shape: next_revision(),
        revision: next_revision(),
        transition: None,
    };
    let make = || -> Element<'static, Message> {
        let built = Rc::clone(&built);
        observed_retained_shared_column(
            Rc::clone(&descriptors),
            stamp,
            window.clone(),
            move |_index, revision| {
                let built = Rc::clone(&built);
                BuiltRow::Retained {
                    fingerprint: revision,
                    build: Box::new(move || {
                        built.set(built.get() + 1);
                        widget::Space::new().width(100.0).height(100.0).into()
                    }),
                }
            },
            || {},
            None,
            |_| {},
        )
    };

    // Start at top=1000, height=400 -> required range covers [400, 2000] (rows 3..=20).
    window.set(Some(Viewport {
        top: 1_000.0,
        height: 400.0,
        bottom: false,
    }));
    let mut col = make();
    let mut tree = Tree::new(&col);
    let _ = col.as_widget_mut().layout(&mut tree, &renderer, &limits);
    let range_start = tree.state.downcast_ref::<State>().realized.clone();

    // Scroll up by 120px: mounts newly entering row(s) at the top.
    window.set(Some(Viewport {
        top: 880.0,
        height: 400.0,
        bottom: false,
    }));
    let mut col = make();
    let _ = col.as_widget_mut().layout(&mut tree, &renderer, &limits);
    let range_up = tree.state.downcast_ref::<State>().realized.clone();
    assert!(range_up.start < range_start.start);
    let builds_after_up = built.get();

    // Scroll back down by 120px: rows just mounted stay inside EVICT_HYSTERESIS,
    // so nothing is evicted and no row is rebuilt.
    window.set(Some(Viewport {
        top: 1_000.0,
        height: 400.0,
        bottom: false,
    }));
    let mut col = make();
    let _ = col.as_widget_mut().layout(&mut tree, &renderer, &limits);
    let range_back = tree.state.downcast_ref::<State>().realized.clone();
    assert_eq!(range_back, range_up);
    assert_eq!(built.get(), builds_after_up);

    // Scrolling far past OVERSCAN + EVICT_HYSTERESIS still evicts old rows cleanly.
    window.set(Some(Viewport {
        top: 5_000.0,
        height: 400.0,
        bottom: false,
    }));
    let mut col = make();
    let _ = col.as_widget_mut().layout(&mut tree, &renderer, &limits);
    let range_far = tree.state.downcast_ref::<State>().realized.clone();
    assert!(range_far.start > range_up.end);
}

#[test]
fn defer_mounting_preserves_estimated_extent_without_constructing_rows() {
    let renderer = crate::tests::headless_renderer();
    let limits = layout::Limits::new(Size::ZERO, Size::new(600.0, f32::INFINITY));
    let built = Rc::new(Cell::new(0usize));
    let descriptors: Rc<Vec<Descriptor>> = Rc::new(
        (0..20u64)
            .map(|index| Descriptor {
                key: index + 1,
                revision: 1,
                estimate: 100.0,
                aliases: Rc::from([]),
                anchor: false,
                logical: None,
                descendants: LogicalRanges::default(),
                space: false,
            })
            .collect(),
    );
    let stamp = DescriptorStamp {
        shape: next_revision(),
        revision: next_revision(),
        transition: None,
    };
    let make = || -> Element<'static, Message> {
        let built = Rc::clone(&built);
        observed_retained_shared_column(
            Rc::clone(&descriptors),
            stamp,
            Default::default(),
            move |_index, revision| {
                let built = Rc::clone(&built);
                BuiltRow::Retained {
                    fingerprint: revision,
                    build: Box::new(move || {
                        built.set(built.get() + 1);
                        widget::Space::new().width(100.0).height(100.0).into()
                    }),
                }
            },
            || {},
            None,
            |_| {},
        )
    };

    let mut col = make();
    let mut tree = Tree::new(&col);
    let deferred_node = {
        let _defer = defer_mounting();
        col.as_widget_mut().layout(&mut tree, &renderer, &limits)
    };
    assert_eq!(deferred_node.size().height, 2_000.0);
    assert_eq!(built.get(), 0, "deferred pass must not construct rows");
    assert!(tree.state.downcast_ref::<State>().observed.is_none());

    // Once the veil lifts, ordinary layout mounts rows normally.
    let mut col = make();
    let ready_node = col.as_widget_mut().layout(&mut tree, &renderer, &limits);
    assert_eq!(ready_node.size().height, 2_000.0);
    assert!(built.get() > 0);
}

#[test]
fn nested_vertical_column_inherits_parent_viewport_on_initial_mount() {
    let renderer = crate::tests::headless_renderer();
    let limits = layout::Limits::new(Size::ZERO, Size::new(600.0, f32::INFINITY));
    let outer_window = Window::default();
    // Outer viewport shows y=2000..2400; row 0 occupies y=0..2000 (entirely
    // above viewport, only its bottom 600px within OVERSCAN).
    outer_window.set(Some(Viewport {
        top: 2_000.0,
        height: 400.0,
        bottom: false,
    }));
    let inner_mounted = Rc::new(RefCell::new(Vec::<usize>::new()));
    let inner_mounted_ref = Rc::clone(&inner_mounted);
    let outer_rows: Vec<Row<'static, Message>> = vec![
        Row::new(1, 1, 2_000.0, None, move || {
            let inner_rows: Vec<Row<'static, Message>> = (0..20usize)
                .map(|block| {
                    let inner_mounted = Rc::clone(&inner_mounted_ref);
                    Row::new((block + 1) as u64, 1, 100.0, None, move || {
                        inner_mounted.borrow_mut().push(block);
                        widget::Space::new().width(100.0).height(100.0).into()
                    })
                })
                .collect();
            column(inner_rows, Default::default())
        }),
        Row::new(2, 1, 600.0, None, || {
            widget::Space::new().width(100.0).height(600.0).into()
        }),
    ];
    let mut outer = column(outer_rows, outer_window);
    let mut tree = Tree::new(&outer);
    let _ = outer.as_widget_mut().layout(&mut tree, &renderer, &limits);
    let built = inner_mounted.borrow();
    assert!(
        !built.contains(&0),
        "upper offscreen blocks of row 0 must not mount on initial layout, got: {built:?}"
    );
    assert!(
        built.contains(&19),
        "lower blocks within outer overscan must still mount, got: {built:?}"
    );
}

/// A reader that leaves rows as they are while the transcript stands still has
/// to know of the columns that move on their own.
#[test]
fn a_column_that_scrolls_on_its_own_inside_the_transcript_is_noticed() {
    use iced::widget::scrollable::Direction;
    let renderer = crate::tests::headless_renderer();
    let rows = |count: u64| {
        (0..count)
            .map(|index| {
                Row::new(index + 1, 1, 20.0, None, || {
                    widget::Space::new().width(20.0).height(20.0).into()
                })
            })
            .collect::<Vec<Row<'static, Message>>>()
    };
    let across = || Direction::Horizontal(Default::default());
    let down = || Direction::Vertical(Default::default());
    let cases: [(&str, Element<'static, Message>, bool); 5] = [
        ("none inside", column(rows(300), Default::default()), false),
        (
            "columns of code wider than the pane",
            widget::scrollable(row(rows(300), 20.0, Default::default()))
                .direction(across())
                .width(200.0)
                .into(),
            true,
        ),
        (
            "columns of code that fit",
            widget::scrollable(row(rows(3), 20.0, Default::default()))
                .direction(across())
                .width(200.0)
                .into(),
            false,
        ),
        (
            "rows in a box of their own",
            widget::scrollable(column(rows(300), Default::default()))
                .direction(down())
                .height(200.0)
                .into(),
            true,
        ),
        (
            "rows that only move sideways",
            widget::scrollable(
                widget::container(column(rows(300), Default::default())).width(800.0),
            )
            .direction(across())
            .width(200.0)
            .into(),
            false,
        ),
    ];
    for (case, inside, moves) in cases {
        let mut element: Element<'static, Message> =
            widget::scrollable(inside).width(600.0).height(400.0).into();
        let mut tree = Tree::new(&element);
        let limits = layout::Limits::new(Size::ZERO, Size::new(600.0, 400.0));
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let mut viewport = UpdateViewport::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut viewport);
        assert_eq!(viewport.moves_within, moves, "{case}");
        assert_eq!(
            viewport.outer.map(|(size, _)| size),
            Some(Size::new(600.0, 400.0)),
            "{case}"
        );
    }
}
