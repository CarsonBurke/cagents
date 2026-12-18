use super::*;
#[test]
fn huge_flow_layout_defers_shaping_and_requests_only_when_native_visible() {
    let renderer = crate::app::tests::headless_renderer();
    let spans: Arc<[Span<'static, markdown::Uri>]> =
        vec![Span::new("word ".repeat(210_000))].into();
    let cache = flow_layout::Cache::default();
    let flow = cache.entry(99, spans.clone());
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let mut element = flow_text(
        spans,
        iced::Pixels(16.0),
        iced::Font::DEFAULT,
        target,
        None,
        Logical::new(99, 0),
        flow,
    );
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(720.0, f32::INFINITY)),
    );
    assert_eq!(tree.state.downcast_ref::<State>().paragraph_builds.get(), 0);
    assert!(tree.children.is_empty());
    let mut messages = Vec::new();
    let event = Event::Window(iced::window::Event::RedrawRequested(
        iced::time::Instant::now(),
    ));
    let hidden = Rectangle::new(Point::new(1000.0, 0.0), Size::new(100.0, 400.0));
    element.as_widget_mut().update(
        &mut tree,
        &event,
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut messages),
        &hidden,
    );
    assert!(messages.is_empty());
    let visible = Rectangle::with_size(Size::new(720.0, 400.0));
    for _ in 0..2 {
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &visible,
        );
    }
    assert_eq!(
        messages.len(),
        1,
        "one pending request per source/font/width generation"
    );
    assert!(
        matches!(messages[0], Message::ChatUi(Action::FlowRequest(found, _)) if found == target)
    );
    assert_eq!(tree.state.downcast_ref::<State>().paragraph_builds.get(), 0);
}

/// A transcript row mounted below the viewport gets its long text shaped
/// before the reader scrolls to it, instead of first showing a
/// placeholder that the text replaces a few frames later (#7921).
#[test]
fn long_text_mounted_around_the_viewport_is_shaped_before_it_is_seen() {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use virtualized::{Row, Viewport, observed_column};

    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let cache = flow_layout::Cache::default();
    // 2,500 bytes lays out about 580 px tall at 720 px, so with a 400 px
    // viewport the first row is seen, the second is mounted in the
    // column's overscan and the third is not mounted.
    let spans: Arc<[Span<'static, markdown::Uri>]> = vec![Span::new("word ".repeat(500))].into();
    let entries = Rc::new(RefCell::new(Vec::new()));
    let window = Rc::new(Cell::new(Some(Viewport {
        top: 0.0,
        height: 400.0,
        bottom: false,
    })));
    let column = || {
        let rows = (0..3u64)
            .map(|identity| {
                let cache = cache.clone();
                let spans = spans.clone();
                let entries = entries.clone();
                Row::new(identity, 0, 580.0, None, move || {
                    let flow = cache.entry(identity, spans.clone());
                    entries.borrow_mut().push((identity, Rc::downgrade(&flow)));
                    flow_text(
                        spans.clone(),
                        iced::Pixels(16.0),
                        iced::Font::DEFAULT,
                        target,
                        None,
                        Logical::new(identity, 0),
                        flow,
                    )
                })
            })
            .collect();
        observed_column(
            rows,
            window.clone(),
            || {},
            Some(prepare_nearby),
            flow_layout::publish_nearby,
        )
    };
    let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, f32::INFINITY));
    let viewport = Rectangle::with_size(Size::new(720.0, 400.0));
    let mut element = column();
    let mut tree = Tree::new(&element);
    let redraw = |element: &mut Element<'_, Message>, tree: &mut Tree| {
        let node = element.as_widget_mut().layout(tree, &renderer, &limits);
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            tree,
            &Event::Window(iced::window::Event::RedrawRequested(
                iced::time::Instant::now(),
            )),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        messages
            .into_iter()
            .map(|message| match message {
                Message::ChatUi(Action::FlowRequest(found, request)) => {
                    assert_eq!(found, target);
                    entries
                        .borrow()
                        .iter()
                        .find(|(_, entry)| {
                            entry
                                .upgrade()
                                .is_some_and(|entry| entry.borrow().accepts(&request))
                        })
                        .map(|(identity, _)| *identity)
                        .expect("a mounted row's request")
                }
                _ => panic!("only layout requests"),
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        redraw(&mut element, &mut tree),
        vec![0, 1],
        "the seen row asks first, then the one mounted below it; the unmounted one never"
    );
    assert!(
        redraw(&mut element, &mut tree).is_empty(),
        "an outstanding request is not repeated"
    );

    // Scroll far away, which evicts the rows and releases their layouts,
    // then back: the row below the viewport is again shaped before it is
    // seen.
    window.set(Some(Viewport {
        top: 100_000.0,
        height: 400.0,
        bottom: false,
    }));
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    window.set(Some(Viewport {
        top: 0.0,
        height: 400.0,
        bottom: false,
    }));
    element = column();
    tree.diff(element.as_widget_mut());
    assert_eq!(redraw(&mut element, &mut tree), vec![0, 1]);
}

/// Long text below the fold of a message whose top is in view is shaped
/// before the reader reaches it too, while text farther down the same
/// message than the column's overscan waits (#7921).
#[test]
fn long_text_below_the_fold_of_a_tall_message_is_shaped_before_it_is_seen() {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use virtualized::{Row, Viewport, observed_column};

    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let cache = flow_layout::Cache::default();
    // Each paragraph lays out about 580 px tall at 720 px: the first is
    // seen in a 400 px viewport, the second starts within the 600 px
    // overscan below it and the third beyond it.
    let spans: Arc<[Span<'static, markdown::Uri>]> = vec![Span::new("word ".repeat(500))].into();
    let entries = Rc::new(RefCell::new(Vec::new()));
    let window = Rc::new(Cell::new(Some(Viewport {
        top: 0.0,
        height: 400.0,
        bottom: false,
    })));
    let message = {
        let cache = cache.clone();
        let spans = spans.clone();
        let entries = entries.clone();
        Row::new(0, 0, 1_750.0, None, move || {
            widget::column::with_children((0..3u64).map(|paragraph| {
                let flow = cache.entry(paragraph, spans.clone());
                entries.borrow_mut().push((paragraph, Rc::downgrade(&flow)));
                flow_text(
                    spans.clone(),
                    iced::Pixels(16.0),
                    iced::Font::DEFAULT,
                    target,
                    None,
                    Logical::new(paragraph, 0),
                    flow,
                )
            }))
            .into()
        })
    };
    let mut element = observed_column(
        vec![message],
        window,
        || {},
        Some(prepare_nearby),
        flow_layout::publish_nearby,
    );
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, f32::INFINITY));
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(
        node.size().height > 1_600.0,
        "one message taller than the overscan"
    );
    let mut messages = Vec::new();
    element.as_widget_mut().update(
        &mut tree,
        &Event::Window(iced::window::Event::RedrawRequested(
            iced::time::Instant::now(),
        )),
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut messages),
        &Rectangle::with_size(Size::new(720.0, 400.0)),
    );
    let requested: Vec<_> = messages
        .into_iter()
        .map(|message| match message {
            Message::ChatUi(Action::FlowRequest(_, request)) => entries
                .borrow()
                .iter()
                .find(|(_, entry)| {
                    entry
                        .upgrade()
                        .is_some_and(|entry| entry.borrow().accepts(&request))
                })
                .map(|(paragraph, _)| *paragraph)
                .expect("a mounted paragraph's request"),
            _ => panic!("only layout requests"),
        })
        .collect();
    assert_eq!(requested, vec![0, 1]);
}

/// Text not yet bound to a transcript asks for nothing from the nearby
/// pass, and stays free to ask once it is, rather than wait on a request
/// no one sends.
#[test]
fn unbound_text_is_not_left_waiting_on_a_nearby_request() {
    let cache = flow_layout::Cache::default();
    let flow = cache.entry(0, vec![Span::new("w".repeat(4096))].into());
    flow.borrow_mut()
        .configure(720.0, iced::Pixels(16.0), iced::Font::DEFAULT);
    assert!(flow.borrow_mut().request_nearby().is_none());
    flow.borrow_mut().bind_target(Target {
        card: CardId::new(),
        generation: 0,
    });
    assert!(flow.borrow_mut().request_nearby().is_some());
}

/// A paragraph streaming past the length laid out off the UI thread keeps
/// its last shaped text until its new layout arrives, instead of going
/// blank or saying it is loading for a few frames (#7921).
#[test]
fn text_that_grows_into_flow_layout_keeps_its_last_shape_until_ready() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, f32::INFINITY));
    let short: Arc<[Span<'static, markdown::Uri>]> = vec![Span::new("word ".repeat(300))].into();
    let mut element = logical_text(
        short.clone(),
        iced::Pixels(16.0),
        iced::Font::DEFAULT,
        target,
        None,
        Logical::new(3, 0),
    );
    let mut tree = Tree::new(&element);
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(tree.state.downcast_ref::<State>().paragraph.get().is_some());

    // As the transcript builds it: a block whose layout is pending has
    // no text at hand yet.
    let long: Arc<[Span<'static, markdown::Uri>]> = vec![Span::new("word ".repeat(600))].into();
    let cache = flow_layout::Cache::default();
    let flow = cache.entry(3, long.clone());
    element = flow_source(
        iced::Pixels(16.0),
        iced::Font::DEFAULT,
        target,
        None,
        Logical::new(3, 0),
        flow,
    );
    tree.diff(element.as_widget_mut());
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let state = tree.state.downcast_ref::<State>();
    assert!(state.flow.is_some() && state.flow_ready.is_none());
    assert!(state.paragraph.get().is_none());
    let Some(StandIn::Paragraph {
        paragraph, spans, ..
    }) = state.stand_in.as_ref()
    else {
        panic!("the text as last shaped stands in until its layout arrives");
    };
    assert!(
        Arc::ptr_eq(spans, &short),
        "with the spans its decorations are drawn from"
    );
    assert_eq!(
        node.size().height,
        paragraph.min_bounds().height,
        "in the room it is drawn in, not an estimate of the new layout"
    );

    // A narrower pane rewraps it rather than letting it overflow.
    let narrow = layout::Limits::new(Size::ZERO, Size::new(360.0, f32::INFINITY));
    let narrowed = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &narrow);
    let Some(StandIn::Paragraph { paragraph, .. }) =
        tree.state.downcast_ref::<State>().stand_in.as_ref()
    else {
        panic!("still standing in");
    };
    assert!(paragraph.min_bounds().width <= 360.0);
    assert!(narrowed.size().height > node.size().height);
    assert_eq!(narrowed.size().height, paragraph.min_bounds().height);
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);

    assert!(cache.complete_fixture());
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let state = tree.state.downcast_ref::<State>();
    assert!(state.flow_ready.is_some());
    assert!(state.stand_in.is_none(), "and goes once it has");

    // Another block this widget showed before never stands in.
    let mut element = logical_text(
        vec![Span::new("other ".repeat(300))].into(),
        iced::Pixels(16.0),
        iced::Font::DEFAULT,
        target,
        None,
        Logical::new(4, 0),
    );
    let mut tree = Tree::new(&element);
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let long: Arc<[Span<'static, markdown::Uri>]> = vec![Span::new("word ".repeat(600))].into();
    element = flow_text(
        long.clone(),
        iced::Pixels(16.0),
        iced::Font::DEFAULT,
        target,
        None,
        Logical::new(3, 0),
        cache.entry(3, long),
    );
    tree.diff(element.as_widget_mut());
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(tree.state.downcast_ref::<State>().stand_in.is_none());
}

/// Text too long to shape in a moment waits until it is seen, and a
/// worker that frees up shapes a seen row's text before a nearby one's.
#[test]
fn nearby_shaping_is_bounded_and_waits_behind_seen_text() {
    let cache = flow_layout::Cache::default();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let entry = |identity: u64, bytes: usize| {
        let flow = cache.entry(identity, vec![Span::new("w".repeat(bytes))].into());
        {
            let mut flow = flow.borrow_mut();
            flow.configure(720.0, iced::Pixels(16.0), iced::Font::DEFAULT);
            flow.bind_target(target);
        }
        flow
    };
    let huge = entry(0, 65 * 1024);
    assert!(huge.borrow_mut().request_nearby().is_none());
    assert!(huge.borrow_mut().request().is_some());

    let nearby = entry(1, 4096);
    let seen = entry(2, 4096);
    let (_, nearby_request) = nearby.borrow_mut().request_nearby().expect("nearby");
    let seen_request = seen.borrow_mut().request().expect("seen");
    // Both found the worker busy; neither epoch is the current one.
    nearby.borrow_mut().defer(&nearby_request, u64::MAX);
    seen.borrow_mut().defer(&seen_request, u64::MAX);
    let retried = flow_layout::deferred_requests(target);
    assert_eq!(retried.len(), 2);
    assert!(seen.borrow().accepts(&retried[0]));
    assert!(nearby.borrow().accepts(&retried[1]));
}

/// Long text in view whose layout is still being shaped stays blank for a
/// moment rather than flashing a label, and says it is loading only once
/// shaping takes noticeably long.
#[test]
fn long_text_says_it_is_loading_only_after_a_delay() {
    let renderer = crate::app::tests::headless_renderer();
    let spans: Arc<[Span<'static, markdown::Uri>]> = vec![Span::new("word ".repeat(1_000))].into();
    let cache = flow_layout::Cache::default();
    let flow = cache.entry(5, spans.clone());
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let mut element = flow_text(
        spans,
        iced::Pixels(16.0),
        iced::Font::DEFAULT,
        target,
        None,
        Logical::new(5, 0),
        flow.clone(),
    );
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, f32::INFINITY));
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let viewport = Rectangle::with_size(Size::new(720.0, 400.0));
    let seen = iced::time::Instant::now();
    let mut redraw = |at: iced::time::Instant| {
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Window(iced::window::Event::RedrawRequested(at)),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut shell,
            &viewport,
        );
        let request = shell.redraw_request();
        (
            tree.state.downcast_ref::<State>().flow_label(false),
            request,
            messages,
        )
    };
    let (label, due, messages) = redraw(seen);
    assert_eq!(label, None, "blank at first");
    assert_eq!(
        due,
        iced::window::RedrawRequest::At(seen + FLOW_PLACEHOLDER_DELAY),
        "with a frame due when the label would show"
    );
    let [Message::ChatUi(Action::FlowRequest(_, request))] = &messages[..] else {
        panic!("the seen text asks for its layout at once");
    };
    assert_eq!(redraw(seen + FLOW_PLACEHOLDER_DELAY).0, Some("Loading…"));
    assert_eq!(
        tree.state.downcast_ref::<State>().flow_label(true),
        Some("Text could not be displayed"),
        "a failure says so at once"
    );

    // Hand the outstanding request back so the fixture can complete it.
    flow.borrow_mut().defer(request, u64::MAX);
    assert!(cache.complete_fixture());
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let state = tree.state.downcast_ref::<State>();
    assert!(state.flow_ready.is_some());
    assert_eq!(state.flow_label(false), None);
}

#[test]
fn measured_shrink_keeps_mounted_flow_until_parent_refresh_and_offscreen_evicts() {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use virtualized::{Row, Viewport, column};

    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 1,
    };
    let cache = flow_layout::Cache::default();
    let owner = Rc::new(RefCell::new(std::rc::Weak::new()));
    let spans: Arc<[iced::widget::text::Span<'static, markdown::Uri>]> =
        vec![iced::widget::text::Span::new(
            "geometry source ".repeat(256),
        )]
        .into();
    let window = Rc::new(Cell::new(Some(Viewport {
        top: 9_600.0,
        height: 400.0,
        bottom: false,
    })));
    let reader = |height: f32| {
        let cache = cache.clone();
        let owner = owner.clone();
        let spans = spans.clone();
        column(
            vec![Row::new(
                7,
                u64::from(height.to_bits()),
                10_000.0,
                None,
                move || {
                    let flow = cache.entry(7, spans.clone());
                    *owner.borrow_mut() = Rc::downgrade(&flow);
                    widget::container(flow_source(
                        iced::Pixels(14.0),
                        iced::Font::default(),
                        target,
                        None,
                        Logical::new(7, 0),
                        flow,
                    ))
                    .height(height)
                    .into()
                },
            )],
            window.clone(),
        )
    };
    let limits = layout::Limits::new(Size::ZERO, Size::new(600.0, f32::INFINITY));
    let mut element = reader(10_000.0);
    let mut tree = Tree::new(&element);
    let initial = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert_eq!(initial.size().height, 10_000.0);
    let original = owner.borrow().clone();
    assert!(
        original.upgrade().is_some(),
        "the actual mounted Flow owns its geometry"
    );

    // Model an asynchronous measurement replacing a larger estimate while
    // the parent still observes its old end window. The real native tree
    // and weak Flow cache must keep the same owner through this layout.
    element = reader(1_000.0);
    tree.diff(element.as_widget_mut());
    let shrunk = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert_eq!(shrunk.size().height, 1_000.0);
    assert!(
        original.upgrade().is_some(),
        "own measurement must not evict ready Flow before its parent refreshes"
    );
    assert_eq!(tree.children.len(), 1);

    window.set(Some(Viewport {
        top: 600.0,
        height: 400.0,
        bottom: false,
    }));
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(
        original.upgrade().is_some(),
        "the refreshed intersecting viewport reuses its existing owner"
    );

    // A later authoritative viewport really is past this whole column.
    // It must release both the native tree and the row's element, rather
    // than clamp every local viewport into its own content and pin it.
    window.set(Some(Viewport {
        top: 10_000.0,
        height: 400.0,
        bottom: false,
    }));
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(tree.children.is_empty());
    assert!(
        original.upgrade().is_none(),
        "genuinely offscreen Flow must retire"
    );

    window.set(Some(Viewport {
        top: 0.0,
        height: 400.0,
        bottom: false,
    }));
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(
        owner.borrow().upgrade().is_some(),
        "normal reentry rebuilds the evicted owner"
    );
    assert!(original.upgrade().is_none());
}

/// Leaving the viewport resets the 250 ms placeholder grace period, both
/// when a tall row leaves the widget off-screen (`update` sees `!in_view`)
/// and when an entire row scrolls into `observed_column` overscan (where
/// `update` is skipped until the row scrolls back into view) (#7960).
#[test]
fn placeholder_grace_period_restarts_after_leaving_and_returning_to_view() {
    use std::cell::Cell;
    use std::rc::Rc;
    use virtualized::{Row, Viewport, observed_column};

    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let cache = flow_layout::Cache::default();
    let spans: Arc<[Span<'static, markdown::Uri>]> = vec![Span::new("word ".repeat(1_000))].into();
    let flow = cache.entry(11, spans.clone());
    let mut element = flow_text(
        spans.clone(),
        iced::Pixels(16.0),
        iced::Font::DEFAULT,
        target,
        None,
        Logical::new(11, 0),
        flow,
    );
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, f32::INFINITY));
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let visible = Rectangle::with_size(Size::new(720.0, 400.0));
    let hidden = Rectangle::new(Point::new(0.0, 5_000.0), Size::new(720.0, 400.0));
    let t0 = iced::time::Instant::now();
    let mut tick = |at: iced::time::Instant, viewport: Rectangle| {
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Window(iced::window::Event::RedrawRequested(at)),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut shell,
            &viewport,
        );
        (
            tree.state.downcast_ref::<State>().flow_label(false),
            shell.redraw_request(),
        )
    };
    assert_eq!(tick(t0, visible).0, None, "blank on first sight");
    // Leaves view before 250 ms elapses.
    assert_eq!(
        tick(t0 + std::time::Duration::from_millis(100), hidden).0,
        None
    );
    // Returns after the original 250 ms deadline would have passed: must
    // get a fresh 250 ms grace period rather than showing "Loading…" at once.
    let returned = t0 + std::time::Duration::from_millis(300);
    let (label, due) = tick(returned, visible);
    assert_eq!(label, None, "fresh grace period after returning to view");
    assert_eq!(
        due,
        iced::window::RedrawRequest::At(returned + FLOW_PLACEHOLDER_DELAY)
    );
    assert_eq!(
        tick(returned + FLOW_PLACEHOLDER_DELAY, visible).0,
        Some("Loading…")
    );

    // Now verify the `observed_column` path where an entire row leaves the
    // viewport while remaining mounted in the 600 px overscan (so the
    // column skips calling `Selectable::update` during off-screen frames).
    let col_target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let col_cache = flow_layout::Cache::default();
    let window = Rc::new(Cell::new(Some(Viewport {
        top: 0.0,
        height: 200.0,
        bottom: false,
    })));
    let rows = vec![
        Row::new(0, 0, 200.0, None, {
            let col_cache = col_cache.clone();
            let spans = spans.clone();
            move || {
                flow_text(
                    spans.clone(),
                    iced::Pixels(16.0),
                    iced::Font::DEFAULT,
                    col_target,
                    None,
                    Logical::new(20, 0),
                    col_cache.entry(20, spans.clone()),
                )
            }
        }),
        Row::new(1, 0, 400.0, None, move || {
            widget::Space::new().height(400.0).into()
        }),
    ];
    let mut column = observed_column(
        rows,
        window.clone(),
        move || flow_layout::begin_redraw(col_target),
        Some(prepare_nearby),
        flow_layout::publish_nearby,
    );
    let mut col_tree = Tree::new(&column);
    let col_node = column
        .as_widget_mut()
        .layout(&mut col_tree, &renderer, &limits);
    let row0_height = col_node.children()[0].size().height;
    let col_redraw = |column: &mut Element<'_, Message>,
                      tree: &mut Tree,
                      at: iced::time::Instant,
                      viewport: Rectangle| {
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        column.as_widget_mut().update(
            tree,
            &Event::Window(iced::window::Event::RedrawRequested(at)),
            Layout::new(&col_node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut shell,
            &viewport,
        );
        (
            tree.children[0]
                .state
                .downcast_ref::<State>()
                .flow_label(false),
            shell.redraw_request(),
        )
    };
    let vp_top = Rectangle::with_size(Size::new(720.0, 200.0));
    let vp_below = Rectangle::new(Point::new(0.0, row0_height + 50.0), Size::new(720.0, 200.0));
    // Frame 1: row 0 is visible.
    assert_eq!(col_redraw(&mut column, &mut col_tree, t0, vp_top).0, None);
    // Frame 2: scrolled below row 0 (row 0 stays mounted in overscan, not updated).
    let _ = col_redraw(
        &mut column,
        &mut col_tree,
        t0 + std::time::Duration::from_millis(100),
        vp_below,
    );
    // Frame 3: scrolled back after 300 ms — must restart grace window!
    let (label, due) = col_redraw(&mut column, &mut col_tree, returned, vp_top);
    assert_eq!(
        label, None,
        "returning from overscan must restart the 250 ms grace period"
    );
    assert_eq!(
        due,
        iced::window::RedrawRequest::At(returned + FLOW_PLACEHOLDER_DELAY)
    );
    // Frame 4: stays continuously in view until the new deadline.
    assert_eq!(
        col_redraw(
            &mut column,
            &mut col_tree,
            returned + FLOW_PLACEHOLDER_DELAY,
            vp_top
        )
        .0,
        Some("Loading…")
    );
}

/// Streamed markdown that modifies earlier bytes/styles (such as closing
/// `**bold**`, which fails `append_proven` and replaces the Flow entry)
/// keeps the previous Flow layout as a stand-in instead of flashing blank
/// (#7960).
#[test]
fn streamed_markdown_non_prefix_edit_keeps_previous_flow_stand_in() {
    use iced::advanced::renderer::{Headless, Renderer};

    fn paragraph(content: &markdown::Content) -> markdown::Text {
        let markdown::Item::Paragraph(text) = &content.items()[0] else {
            panic!("paragraph fixture");
        };
        text.clone()
    }

    let mut renderer = crate::app::tests::headless_renderer();
    let theme = cosmic::Theme::light();
    let style = design::markdown_settings(&theme, design::TEXT_TRANSCRIPT).style;
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let cache = flow_layout::Cache::default();
    let limits = layout::Limits::new(Size::ZERO, Size::new(500.0, f32::INFINITY));

    // 1. Streamed paragraph > 2,048 bytes with an unclosed `**bold`.
    let mut content = markdown::Content::parse(&format!("{} **bold tail", "word ".repeat(500)));
    let flow1 = cache.markdown_entry(42, paragraph(&content), style);
    let mut element = flow_source(
        iced::Pixels(16.0),
        iced::Font::DEFAULT,
        target,
        None,
        Logical::new(42, 0),
        flow1.clone(),
    );
    let mut tree = Tree::new(&element);
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(cache.complete_fixture());
    let before_node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let ready1 = tree
        .state
        .downcast_ref::<State>()
        .flow_ready
        .clone()
        .expect("first Flow layout ready");

    // 2. Closing `**` re-renders earlier spans (not a prefix append):
    //    cache creates a replacement Entry (`!Rc::ptr_eq`).
    content.push_str("**");
    let flow2 = cache.markdown_entry(42, paragraph(&content), style);
    assert!(
        !std::rc::Rc::ptr_eq(&flow1, &flow2),
        "closing bold must replace the Flow entry"
    );
    element = flow_source(
        iced::Pixels(16.0),
        iced::Font::DEFAULT,
        target,
        None,
        Logical::new(42, 0),
        flow2.clone(),
    );
    tree.diff(element.as_widget_mut());
    let edit_node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let state = tree.state.downcast_ref::<State>();
    assert!(state.flow_ready.is_none());
    let Some(StandIn::Flow(stand_in)) = state.stand_in.as_ref() else {
        panic!("previous Flow layout must stand in across non-prefix markdown edit");
    };
    assert!(Arc::ptr_eq(stand_in, &ready1));
    assert_eq!(edit_node.size().height, before_node.size().height);

    // Drawing while pending paints actual text pixels (never blank).
    let viewport = Rectangle::with_size(Size::new(500.0, 120.0));
    renderer.reset(viewport);
    element.as_widget().draw(
        &tree,
        &mut renderer,
        &theme,
        &renderer::Style {
            text_color: iced::Color::BLACK,
            ..renderer::Style::default()
        },
        Layout::new(&edit_node),
        mouse::Cursor::Unavailable,
        &viewport,
    );
    let pixels = renderer.screenshot(Size::new(500, 120), 1.0, iced::Color::WHITE);
    assert!(
        pixels.chunks_exact(4).any(|px| px[0] < 128),
        "Flow stand-in must draw glyphs rather than flashing blank"
    );

    // 3. A second non-prefix rewrite before completion keeps the same stand-in.
    content.push_str(" and *italic*");
    let flow3 = cache.markdown_entry(42, paragraph(&content), style);
    element = flow_source(
        iced::Pixels(16.0),
        iced::Font::DEFAULT,
        target,
        None,
        Logical::new(42, 0),
        flow3,
    );
    tree.diff(element.as_widget_mut());
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(matches!(
        tree.state.downcast_ref::<State>().stand_in.as_ref(),
        Some(StandIn::Flow(kept)) if Arc::ptr_eq(kept, &ready1)
    ));

    // 4. Once the new Flow layout arrives, the stand-in clears.
    assert!(cache.complete_fixture());
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let state = tree.state.downcast_ref::<State>();
    assert!(state.flow_ready.is_some());
    assert!(state.stand_in.is_none());

    // 5. Replacing with a different logical block must NOT reuse the stand-in.
    let other_flow = cache.markdown_entry(99, paragraph(&content), style);
    element = flow_source(
        iced::Pixels(16.0),
        iced::Font::DEFAULT,
        target,
        None,
        Logical::new(99, 0),
        other_flow,
    );
    tree.diff(element.as_widget_mut());
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(tree.state.downcast_ref::<State>().stand_in.is_none());
}

/// Resizing a ready Flow block keeps its previous Flow layout as a visual
/// stand-in (clipped cleanly to the new narrower column) until the
/// re-wrapped Flow layout arrives (#7960).
#[test]
fn flow_resize_keeps_previous_layout_stand_in_and_clips_to_new_width() {
    use iced::advanced::renderer::{Headless, Renderer};

    let mut renderer = crate::app::tests::headless_renderer();
    let theme = cosmic::Theme::light();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let spans: Arc<[Span<'static, markdown::Uri>]> =
        vec![Span::new("resize stand-in prose ".repeat(200))].into();
    let cache = flow_layout::Cache::default();
    let flow = cache.entry(55, spans.clone());
    let mut element = flow_source(
        iced::Pixels(16.0),
        iced::Font::DEFAULT,
        target,
        None,
        Logical::new(55, 0),
        flow,
    );
    let mut tree = Tree::new(&element);
    let wide = layout::Limits::new(Size::ZERO, Size::new(720.0, f32::INFINITY));
    element.as_widget_mut().layout(&mut tree, &renderer, &wide);
    assert!(cache.complete_fixture());
    let wide_node = element.as_widget_mut().layout(&mut tree, &renderer, &wide);
    let ready_wide = tree
        .state
        .downcast_ref::<State>()
        .flow_ready
        .clone()
        .expect("wide layout ready");

    // Narrow the pane to 320 px: Entry::configure clears `flow.ready`,
    // and the widget keeps `ready_wide` as a stand-in instead of blanking.
    let narrow = layout::Limits::new(Size::ZERO, Size::new(320.0, f32::INFINITY));
    let narrow_node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &narrow);
    assert!(narrow_node.size().width <= 320.0);
    let state = tree.state.downcast_ref::<State>();
    assert!(state.flow_ready.is_none());
    let Some(StandIn::Flow(stand_in)) = state.stand_in.as_ref() else {
        panic!("resize must keep previous Flow layout as stand-in");
    };
    assert!(Arc::ptr_eq(stand_in, &ready_wide));

    // Draw inside a 720 px viewport: ink must appear inside x < 320 and
    // must be clipped outside x >= 324 so it never bleeds over controls.
    let viewport = Rectangle::with_size(Size::new(720.0, 120.0));
    renderer.reset(viewport);
    element.as_widget().draw(
        &tree,
        &mut renderer,
        &theme,
        &renderer::Style {
            text_color: iced::Color::BLACK,
            ..renderer::Style::default()
        },
        Layout::new(&narrow_node),
        mouse::Cursor::Unavailable,
        &viewport,
    );
    let pixels = renderer.screenshot(Size::new(720, 120), 1.0, iced::Color::WHITE);
    let mut ink_inside = false;
    let mut ink_overflow = false;
    for y in 0..120usize {
        for x in 0..720usize {
            let dark = pixels[(y * 720 + x) * 4] < 128;
            if dark {
                if x < 320 {
                    ink_inside = true;
                } else if x >= 324 {
                    ink_overflow = true;
                }
            }
        }
    }
    assert!(
        ink_inside,
        "stand-in must paint text inside the narrowed column"
    );
    assert!(
        !ink_overflow,
        "narrowed Flow stand-in must not paint past its column bounds"
    );

    // Further narrowing while still pending keeps the same stand-in.
    let narrower = layout::Limits::new(Size::ZERO, Size::new(260.0, f32::INFINITY));
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &narrower);
    assert!(matches!(
        tree.state.downcast_ref::<State>().stand_in.as_ref(),
        Some(StandIn::Flow(kept)) if Arc::ptr_eq(kept, &ready_wide)
    ));

    // Completing the re-wrapped Flow layout replaces the stand-in.
    assert!(cache.complete_fixture());
    let final_node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &narrower);
    let state = tree.state.downcast_ref::<State>();
    assert!(state.flow_ready.is_some());
    assert!(state.stand_in.is_none());
    assert!(final_node.size().height > wide_node.size().height);
}

/// UI trace counters distinguish blank grace frames, "Loading…" frames,
/// stand-in frames, failed frames, and completed wait latency (#7960).
#[test]
fn ui_trace_splits_blank_loading_stand_in_failed_and_wait_latency() {
    use crate::ui_trace::{Phase, capture_labels};
    use iced::advanced::renderer::Renderer;

    let mut renderer = crate::app::tests::headless_renderer();
    let theme = cosmic::Theme::light();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let spans: Arc<[Span<'static, markdown::Uri>]> =
        vec![Span::new("trace split prose ".repeat(200))].into();
    let cache = flow_layout::Cache::default();
    let flow = cache.entry(66, spans.clone());
    let mut element = flow_source(
        iced::Pixels(16.0),
        iced::Font::DEFAULT,
        target,
        None,
        Logical::new(66, 0),
        flow.clone(),
    );
    let mut tree = Tree::new(&element);
    let wide = layout::Limits::new(Size::ZERO, Size::new(500.0, f32::INFINITY));
    let node = element.as_widget_mut().layout(&mut tree, &renderer, &wide);
    let viewport = Rectangle::with_size(Size::new(500.0, 200.0));
    let t0 = iced::time::Instant::now();

    let count =
        |labels: &HashMap<(Phase, Box<str>), (u64, std::time::Duration, std::time::Duration)>,
         name: &str| {
            labels
                .get(&(Phase::Draw, Box::from(name)))
                .map_or(0, |(n, _, _)| *n)
        };

    // 1. Blank grace frame (< 250 ms).
    let mut messages = Vec::new();
    element.as_widget_mut().update(
        &mut tree,
        &Event::Window(iced::window::Event::RedrawRequested(t0)),
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut messages),
        &viewport,
    );
    let blank_labels = capture_labels(|| {
        renderer.reset(viewport);
        element.as_widget().draw(
            &tree,
            &mut renderer,
            &theme,
            &renderer::Style::default(),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &viewport,
        );
    });
    assert_eq!(count(&blank_labels, "long text blank"), 1);
    assert_eq!(count(&blank_labels, "long text loading"), 0);
    assert_eq!(count(&blank_labels, "long text stand-in"), 0);

    // 2. "Loading…" placeholder frame (>= 250 ms).
    element.as_widget_mut().update(
        &mut tree,
        &Event::Window(iced::window::Event::RedrawRequested(
            t0 + FLOW_PLACEHOLDER_DELAY,
        )),
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut Vec::new()),
        &viewport,
    );
    let loading_labels = capture_labels(|| {
        renderer.reset(viewport);
        element.as_widget().draw(
            &tree,
            &mut renderer,
            &theme,
            &renderer::Style::default(),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &viewport,
        );
    });
    assert_eq!(count(&loading_labels, "long text loading"), 1);
    assert_eq!(count(&loading_labels, "long text blank"), 0);
    assert_eq!(count(&loading_labels, "long text stand-in"), 0);

    // 3. Completing layout while waiting records "long text wait".
    let [Message::ChatUi(Action::FlowRequest(_, request))] = &messages[..] else {
        panic!("expected pending FlowRequest");
    };
    flow.borrow_mut().defer(request, u64::MAX);
    assert!(cache.complete_fixture());
    let wait_labels = capture_labels(|| {
        element.as_widget_mut().layout(&mut tree, &renderer, &wide);
    });
    assert_eq!(count(&wait_labels, "long text wait"), 1);

    // 4. Resizing triggers a Flow stand-in and counts "long text stand-in".
    let narrow = layout::Limits::new(Size::ZERO, Size::new(300.0, f32::INFINITY));
    let narrow_node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &narrow);
    let stand_in_labels = capture_labels(|| {
        renderer.reset(viewport);
        element.as_widget().draw(
            &tree,
            &mut renderer,
            &theme,
            &renderer::Style::default(),
            Layout::new(&narrow_node),
            mouse::Cursor::Unavailable,
            &viewport,
        );
    });
    assert_eq!(count(&stand_in_labels, "long text stand-in"), 1);
    assert_eq!(count(&stand_in_labels, "long text blank"), 0);
    assert_eq!(count(&stand_in_labels, "long text loading"), 0);

    // 5. Failing the Flow entry drops the stand-in and counts "long text failed".
    let req = flow.borrow_mut().request().expect("narrow request");
    assert!(flow.borrow_mut().complete(&req, None));
    let failed_node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &narrow);
    let failed_labels = capture_labels(|| {
        renderer.reset(viewport);
        element.as_widget().draw(
            &tree,
            &mut renderer,
            &theme,
            &renderer::Style::default(),
            Layout::new(&failed_node),
            mouse::Cursor::Unavailable,
            &viewport,
        );
    });
    assert_eq!(count(&failed_labels, "long text failed"), 1);
    assert_eq!(count(&failed_labels, "long text loading"), 0);
}

/// Nearby look-ahead requests are published in the direction of scroll
/// travel, closest to the viewport first (#7960).
#[test]
fn nearby_requests_follow_scroll_direction_closest_to_viewport_first() {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use virtualized::{Row, Viewport, observed_column};

    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let spans: Arc<[Span<'static, markdown::Uri>]> = vec![Span::new("dir ".repeat(600))].into();
    let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, f32::INFINITY));

    let run_direction = |scroll_steps: &[f32]| -> Vec<u64> {
        let cache = flow_layout::Cache::default();
        let entries = Rc::new(RefCell::new(Vec::new()));
        let window = Rc::new(Cell::new(Some(Viewport {
            top: 400.0,
            height: 200.0,
            bottom: false,
        })));
        // 5 rows of ~200 px each:
        //   row 0: y = 0..200 (above far)
        //   row 1: y = 200..400 (above near)
        //   row 2: y = 400..600 (visible)
        //   row 3: y = 600..800 (below near)
        //   row 4: y = 800..1000 (below far)
        let rows: Vec<_> = (0..5u64)
            .map(|identity| {
                let cache = cache.clone();
                let spans = spans.clone();
                let entries = entries.clone();
                Row::new(identity, 0, 200.0, None, move || {
                    let flow = cache.entry(identity, spans.clone());
                    entries.borrow_mut().push((identity, Rc::downgrade(&flow)));
                    widget::container(flow_text(
                        spans.clone(),
                        iced::Pixels(16.0),
                        iced::Font::DEFAULT,
                        target,
                        None,
                        Logical::new(identity, 0),
                        flow,
                    ))
                    .height(200.0)
                    .into()
                })
            })
            .collect();
        let mut element = observed_column(
            rows,
            window,
            move || flow_layout::begin_redraw(target),
            Some(prepare_nearby),
            flow_layout::publish_nearby,
        );
        let mut tree = Tree::new(&element);
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        // Prime scroll direction on target before the redraw.
        for &y in scroll_steps {
            flow_layout::note_scroll(target, y);
        }
        let viewport = Rectangle::new(Point::new(0.0, 400.0), Size::new(720.0, 200.0));
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &Event::Window(iced::window::Event::RedrawRequested(
                iced::time::Instant::now(),
            )),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        messages
            .into_iter()
            .map(|message| match message {
                Message::ChatUi(Action::FlowRequest(_, request)) => entries
                    .borrow()
                    .iter()
                    .find(|(_, entry)| {
                        entry
                            .upgrade()
                            .is_some_and(|entry| entry.borrow().accepts(&request))
                    })
                    .map(|(id, _)| *id)
                    .expect("matching entry"),
                _ => panic!("only FlowRequest expected"),
            })
            .collect()
    };

    // Scrolling down: visible row 2 first, then below (3, 4), then above closest-first (1, 0).
    assert_eq!(run_direction(&[200.0, 400.0]), vec![2, 3, 4, 1, 0]);
    // Scrolling up: visible row 2 first, then above closest-first (1, 0), then below (3, 4).
    assert_eq!(run_direction(&[600.0, 400.0]), vec![2, 1, 0, 3, 4]);
}

/// A multi-pass anchored relayout (as on window resize) that briefly evicts
/// a row on pass 1 and re-mounts it on pass 2 recovers its previous Flow
/// layout as a stand-in, while genuinely evicted rows are still released
/// when the relayout scope exits (#7960).
#[test]
fn relayout_scope_recovers_flow_stand_in_and_releases_genuinely_evicted_rows() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let spans: Arc<[Span<'static, markdown::Uri>]> =
        vec![Span::new("relayout stand-in ".repeat(200))].into();
    let cache = flow_layout::Cache::default();
    let wide = layout::Limits::new(Size::ZERO, Size::new(720.0, f32::INFINITY));
    let narrow = layout::Limits::new(Size::ZERO, Size::new(360.0, f32::INFINITY));

    let build = |id: u64| {
        let flow = cache.entry(id, spans.clone());
        let mut el = flow_source(
            iced::Pixels(16.0),
            iced::Font::DEFAULT,
            target,
            None,
            Logical::new(id, 0),
            flow,
        );
        let mut tree = Tree::new(&el);
        el.as_widget_mut().layout(&mut tree, &renderer, &wide);
        (el, tree)
    };
    let (mut kept_el, mut kept_tree) = build(70);
    let (mut gone_el, mut gone_tree) = build(71);
    assert!(cache.complete_fixture());
    kept_el
        .as_widget_mut()
        .layout(&mut kept_tree, &renderer, &wide);
    gone_el
        .as_widget_mut()
        .layout(&mut gone_tree, &renderer, &wide);
    let kept_ready = kept_tree
        .state
        .downcast_ref::<State>()
        .flow_ready
        .clone()
        .unwrap();
    let gone_weak = Arc::downgrade(
        gone_tree
            .state
            .downcast_ref::<State>()
            .flow_ready
            .as_ref()
            .unwrap(),
    );

    let remounted_tree = {
        let _scope = flow_layout::hold_relayout_stand_ins();
        // Pass 1 briefly evicts both rows (dropping their Trees and Entries).
        drop((kept_el, kept_tree, gone_el, gone_tree));
        // Pass 2 re-mounts row 70 at the narrower width, but not row 71.
        let mut remounted = flow_source(
            iced::Pixels(16.0),
            iced::Font::DEFAULT,
            target,
            None,
            Logical::new(70, 0),
            cache.entry(70, spans.clone()),
        );
        let mut tree = Tree::new(&remounted);
        remounted
            .as_widget_mut()
            .layout(&mut tree, &renderer, &narrow);
        assert!(matches!(
            tree.state.downcast_ref::<State>().stand_in.as_ref(),
            Some(StandIn::Flow(recovered)) if Arc::ptr_eq(recovered, &kept_ready)
        ));
        tree
    };
    // Scope exit releases genuinely evicted row 71's Flow geometry.
    assert!(
        gone_weak.upgrade().is_none(),
        "genuinely evicted row must not retain geometry past relayout scope"
    );
    drop(remounted_tree);
}

/// `Runtime::observe_page_cards_shared` (PR #8020's shared-descriptor
/// transcript column) invokes `flow_layout::begin_redraw`, so overscan
/// grace-period reset and frame tracking stay active on the main transcript
/// path (#7960).
#[test]
fn observe_page_cards_shared_drives_begin_redraw_and_restarts_grace_period() {
    use std::cell::Cell;
    use std::rc::Rc;

    let config = tempfile::tempdir().unwrap();
    let account = crate::account::Account::managed(
        Provider::Claude,
        uuid::Uuid::new_v4(),
        config.path().into(),
    );
    let session = chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        config.path().into(),
        &account,
    )
    .unwrap();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let runtime = Runtime::new(target, session, Connection::Draft, true, Default::default());

    let renderer = crate::app::tests::headless_renderer();
    let cache = flow_layout::Cache::default();
    let spans: Arc<[Span<'static, markdown::Uri>]> =
        vec![Span::new("shared column prose ".repeat(400))].into();
    let descriptors = Rc::new(vec![
        virtualized::Descriptor {
            key: 0,
            revision: 0,
            estimate: 200.0,
            aliases: Rc::from([]),
            anchor: false,
            logical: None,
            descendants: virtualized::LogicalRanges::default(),
            space: false,
        },
        virtualized::Descriptor {
            key: 1,
            revision: 0,
            estimate: 400.0,
            aliases: Rc::from([]),
            anchor: false,
            logical: None,
            descendants: virtualized::LogicalRanges::default(),
            space: true,
        },
    ]);
    let window = Rc::new(Cell::new(Some(virtualized::Viewport {
        top: 0.0,
        height: 200.0,
        bottom: false,
    })));
    let mut column = runtime.observe_page_cards_shared(
        descriptors,
        virtualized::DescriptorStamp::fresh(),
        window,
        move |index, _| match index {
            0 => flow_text(
                spans.clone(),
                iced::Pixels(16.0),
                iced::Font::DEFAULT,
                target,
                None,
                Logical::new(80, 0),
                cache.entry(80, spans.clone()),
            ),
            _ => widget::Space::new().height(400.0).into(),
        },
    );
    let mut tree = Tree::new(&column);
    let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, f32::INFINITY));
    let node = column.as_widget_mut().layout(&mut tree, &renderer, &limits);
    let row0_height = node.children()[0].size().height;
    let vp_top = Rectangle::with_size(Size::new(720.0, 200.0));
    let vp_below = Rectangle::new(Point::new(0.0, row0_height + 50.0), Size::new(720.0, 200.0));

    let mut redraw = |at: iced::time::Instant, viewport: Rectangle| {
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        column.as_widget_mut().update(
            &mut tree,
            &Event::Window(iced::window::Event::RedrawRequested(at)),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut shell,
            &viewport,
        );
        (
            tree.children[0]
                .state
                .downcast_ref::<State>()
                .flow_label(false),
            shell.redraw_request(),
        )
    };

    let t0 = iced::time::Instant::now();
    assert_eq!(flow_layout::current_redraw_frame(target), None);
    assert_eq!(redraw(t0, vp_top).0, None);
    assert_eq!(flow_layout::current_redraw_frame(target), Some(1));
    assert_eq!(flow_layout::active_redraw_frame(target), None);

    // Row 0 leaves the viewport (stays mounted in overscan).
    let _ = redraw(t0 + std::time::Duration::from_millis(100), vp_below);
    assert_eq!(flow_layout::current_redraw_frame(target), Some(2));

    // Row 0 returns after the original 250 ms deadline: must get a fresh
    // 250 ms grace period rather than flashing "Loading…" immediately.
    let returned = t0 + std::time::Duration::from_millis(300);
    let (label, due) = redraw(returned, vp_top);
    assert_eq!(flow_layout::current_redraw_frame(target), Some(3));
    assert_eq!(label, None);
    assert_eq!(
        due,
        iced::window::RedrawRequest::At(returned + FLOW_PLACEHOLDER_DELAY)
    );
    assert_eq!(
        redraw(returned + FLOW_PLACEHOLDER_DELAY, vp_top).0,
        Some("Loading…")
    );
}

/// Click, drag, hover, `mouse_interaction`, and keyboard copy/select-all
/// behave safely while `StandIn::Flow` is active — both during resize
/// (preserving an existing selection for copy) and across a non-prefix
/// markdown rewrite (clearing stale selection/text) (#7960).
#[test]
fn pointer_and_copy_interactions_are_safe_while_flow_stand_in_is_active() {
    struct RecordingClipboard(Option<String>);
    impl Clipboard for RecordingClipboard {
        fn read_text(
            &self,
            _kind: iced::advanced::clipboard::Kind,
            callback: Box<dyn FnOnce(Option<String>) + Send + 'static>,
        ) {
            callback(self.0.clone());
        }
        fn write(&mut self, _kind: iced::advanced::clipboard::Kind, contents: String) {
            self.0 = Some(contents);
        }
    }

    fn paragraph(content: &markdown::Content) -> markdown::Text {
        let markdown::Item::Paragraph(text) = &content.items()[0] else {
            panic!("paragraph fixture");
        };
        text.clone()
    }

    let renderer = crate::app::tests::headless_renderer();
    let theme = cosmic::Theme::light();
    let style = design::markdown_settings(&theme, design::TEXT_TRANSCRIPT).style;
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let cache = flow_layout::Cache::default();
    let wide = layout::Limits::new(Size::ZERO, Size::new(600.0, f32::INFINITY));
    let narrow = layout::Limits::new(Size::ZERO, Size::new(320.0, f32::INFINITY));
    let viewport = Rectangle::with_size(Size::new(600.0, 200.0));

    // 1. Ready Flow block with a markdown link and an unclosed `**bold`.
    let mut content = markdown::Content::parse(&format!(
        "[linked](https://example.test) {} **bold tail",
        "word ".repeat(500)
    ));
    let flow1 = cache.markdown_entry(88, paragraph(&content), style);
    let mut element = flow_source(
        iced::Pixels(16.0),
        iced::Font::DEFAULT,
        target,
        None,
        Logical::new(88, 0),
        flow1,
    );
    let mut tree = Tree::new(&element);
    element.as_widget_mut().layout(&mut tree, &renderer, &wide);
    assert!(cache.complete_fixture());
    element.as_widget_mut().layout(&mut tree, &renderer, &wide);

    // Select "linked word " and claim keyboard focus before resizing.
    {
        let state = tree.state.downcast_mut::<State>();
        state.focused = true;
        state.anchor = 0;
        state.end = 12;
        keyboard_owner::claim(state.identity);
    }

    // Resize into StandIn::Flow: existing selection stays valid and copies cleanly.
    let narrow_node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &narrow);
    assert!(matches!(
        tree.state.downcast_ref::<State>().stand_in,
        Some(StandIn::Flow(_))
    ));
    let mut clipboard = RecordingClipboard(None);
    let copy_event = Event::Keyboard(keyboard::Event::KeyPressed {
        key: keyboard::Key::Character("c".into()),
        modified_key: keyboard::Key::Character("c".into()),
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyC),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::COMMAND,
        text: None,
        repeat: false,
    });
    let mut messages = Vec::new();
    element.as_widget_mut().update(
        &mut tree,
        &copy_event,
        Layout::new(&narrow_node),
        mouse::Cursor::Available(Point::new(10.0, 8.0)),
        &renderer,
        &mut clipboard,
        &mut Shell::new(&mut messages),
        &viewport,
    );
    assert_eq!(clipboard.0.as_deref(), Some("linked word "));

    // Hover, mouse_interaction, click, drag, and release during resize stand-in:
    // no panic and no stale link activation.
    let hover_cursor = mouse::Cursor::Available(Point::new(10.0, 8.0));
    let interaction = element.as_widget().mouse_interaction(
        &tree,
        Layout::new(&narrow_node),
        hover_cursor,
        &viewport,
        &renderer,
    );
    assert_eq!(interaction, mouse::Interaction::Text);
    for (event, cursor) in [
        (
            Event::Mouse(mouse::Event::CursorMoved {
                position: Point::new(10.0, 8.0),
            }),
            hover_cursor,
        ),
        (
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            hover_cursor,
        ),
        (
            Event::Mouse(mouse::Event::CursorMoved {
                position: Point::new(80.0, 12.0),
            }),
            mouse::Cursor::Available(Point::new(80.0, 12.0)),
        ),
        (
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            mouse::Cursor::Available(Point::new(80.0, 12.0)),
        ),
    ] {
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&narrow_node),
            cursor,
            &renderer,
            &mut clipboard,
            &mut Shell::new(&mut messages),
            &viewport,
        );
    }
    assert!(
        messages.is_empty(),
        "click during StandIn::Flow must not fire stale link actions"
    );

    // 2. Non-prefix markdown rewrite (`**bold**` closes): selection clears
    //    and copy/hover/drag remain safe while StandIn::Flow is active.
    assert!(cache.complete_fixture());
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &narrow);
    {
        let state = tree.state.downcast_mut::<State>();
        state.focused = true;
        state.anchor = 0;
        state.end = 12;
        keyboard_owner::claim(state.identity);
    }
    content.push_str("**");
    let flow2 = cache.markdown_entry(88, paragraph(&content), style);
    element = flow_source(
        iced::Pixels(16.0),
        iced::Font::DEFAULT,
        target,
        None,
        Logical::new(88, 0),
        flow2,
    );
    tree.diff(element.as_widget_mut());
    let rewrite_node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &narrow);
    let state = tree.state.downcast_ref::<State>();
    assert!(matches!(state.stand_in, Some(StandIn::Flow(_))));
    assert_eq!((state.anchor, state.end), (0, 0));
    assert!(state.plain.is_empty());

    clipboard.0 = None;
    element.as_widget_mut().update(
        &mut tree,
        &copy_event,
        Layout::new(&rewrite_node),
        hover_cursor,
        &renderer,
        &mut clipboard,
        &mut Shell::new(&mut messages),
        &viewport,
    );
    assert_eq!(
        clipboard.0, None,
        "copy across non-prefix rewrite stand-in must not copy stale text"
    );
    assert_eq!(
        element.as_widget().mouse_interaction(
            &tree,
            Layout::new(&rewrite_node),
            hover_cursor,
            &viewport,
            &renderer,
        ),
        mouse::Interaction::Text
    );
}
