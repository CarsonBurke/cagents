use super::*;
use crate::app::chat_ui::test_support::operated;

/// A [`transcript_observed`] call that follows the end, with no anchors, and
/// nothing observed, remembered, pending, preparing, found or unloaded
/// unless a field says otherwise.
struct Observed<'a> {
    target: Target,
    subagent: Option<&'a str>,
    follow_end: bool,
    items: Vec<(Id, &'a str)>,
    observations: Observations,
    memory: Memory,
    pending: bool,
    preparing: HashSet<&'a str>,
    find: Option<find_navigation::Intent>,
    history: History<'a>,
}

impl<'a> Observed<'a> {
    fn new(target: Target) -> Self {
        Self {
            target,
            subagent: None,
            follow_end: true,
            items: vec![],
            observations: Observations::default(),
            memory: Memory::default(),
            pending: false,
            preparing: HashSet::new(),
            find: None,
            history: History::default(),
        }
    }

    fn view(self, content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
        transcript_observed(
            content,
            self.target,
            self.subagent,
            vec![],
            self.follow_end,
            self.items,
            self.observations,
            self.memory,
            self.pending,
            self.preparing,
            self.find,
            self.history,
        )
    }
}

const BOTH: Pages = Pages {
    earlier: true,
    later: true,
};

#[test]
fn a_pane_inspector_keeps_modifier_releases_without_scrolling_covered_history() {
    struct Position {
        id: Id,
        top: Option<f32>,
        bottom: Option<f32>,
    }
    impl Operation for Position {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn scrollable(
            &mut self,
            id: Option<&Id>,
            _: Rectangle,
            _: Rectangle,
            translation: Vector,
            state: &mut dyn operation::Scrollable,
        ) {
            if id != Some(&self.id) {
                return;
            }
            self.top = Some(translation.y);
            if let Some(bottom) = self.bottom.take() {
                state.scroll_to(iced::widget::scrollable::AbsoluteOffset {
                    x: None,
                    y: Some(bottom),
                });
            }
        }
    }
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let position = || Position {
        id: card_control_id(target.card, "chat-transcript"),
        top: None,
        bottom: None,
    };
    let memory = Memory::default();
    let bounds = Rectangle::with_size(Size::new(720.0, 400.0));
    let limits = layout::Limits::new(Size::ZERO, bounds.size());
    let make = |covered: bool| {
        crate::interaction::exclusive_layer(
            Observed {
                items: vec![(item_id("body"), "body")],
                memory: memory.clone(),
                ..Observed::new(target)
            }
            .view(item(
                "body",
                widget::Space::new().height(2_000).width(Length::Fill),
            )),
            covered.then(|| {
                widget::container(widget::Space::new())
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .into()
            }),
        )
    };
    let send =
        |element: &mut Element<'_, Message>, tree: &mut Tree, node: &layout::Node, event: Event| {
            element.as_widget_mut().update(
                tree,
                &event,
                Layout::new(node),
                mouse::Cursor::Available(iced::Point::new(50.0, 50.0)),
                &renderer,
                &mut iced::advanced::clipboard::Null,
                &mut Shell::new(&mut vec![]),
                &bounds,
            );
        };
    let read = |element: &mut Element<'_, Message>, tree: &mut Tree, node: &layout::Node| {
        let position = operated(element, tree, node, &renderer, position());
        position.top.expect("native transcript scroll position")
    };
    let modifiers = |value| Event::Keyboard(keyboard::Event::ModifiersChanged(value));
    let wheel = || {
        Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Lines { x: 0.0, y: -1.0 },
        })
    };
    let mut exposed = make(false);
    let mut tree = Tree::new(&exposed);
    let node = exposed
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    exposed.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut Position {
            bottom: Some(500.0),
            ..position()
        },
    );
    send(
        &mut exposed,
        &mut tree,
        &node,
        Event::Window(iced::window::Event::RedrawRequested(
            iced::time::Instant::now(),
        )),
    );
    send(
        &mut exposed,
        &mut tree,
        &node,
        modifiers(keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT),
    );
    let before = read(&mut exposed, &mut tree, &node);
    assert!(before > 500.0);
    let mut covered = make(true);
    tree.diff(covered.as_widget_mut());
    let node = covered
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    send(
        &mut covered,
        &mut tree,
        &node,
        modifiers(keyboard::Modifiers::empty()),
    );
    send(&mut covered, &mut tree, &node, wheel());
    let mut exposed = make(false);
    tree.diff(exposed.as_widget_mut());
    let node = exposed
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert_eq!(read(&mut exposed, &mut tree, &node), before);
    let now = iced::time::Instant::now();
    send(&mut exposed, &mut tree, &node, wheel());
    send(
        &mut exposed,
        &mut tree,
        &node,
        Event::Window(iced::window::Event::RedrawRequested(now)),
    );
    send(
        &mut exposed,
        &mut tree,
        &node,
        Event::Window(iced::window::Event::RedrawRequested(
            now + std::time::Duration::from_millis(200),
        )),
    );
    assert!(
        read(&mut exposed, &mut tree, &node) > before,
        "released Shift must not redirect vertical wheel input to the horizontal axis"
    );
}

#[test]
fn input_capture_and_anchor_preserve_accessible_children() {
    let captured = Rc::new(Cell::new(false));
    let child = Element::new(InputCapture {
        content: Element::new(crate::ui_controls::accessibility_probe::Probe),
        captured,
    });
    let element = tool_output(child);
    let tree = Tree::new(&element);
    let node = layout::Node::new(Size::new(80.0, 40.0));
    let nodes = element.as_widget().a11y_nodes(
        Layout::new(&node).with_virtual_offset(Vector::new(0.0, 37.0)),
        &tree,
        mouse::Cursor::Unavailable,
    );
    assert_eq!(nodes.root().len(), 1);
    assert_eq!(nodes.root()[0].node().label(), Some("Retained child"));
}

// The draw counter observes actual widget traversal. It does not supply
// viewport answers or keep any virtual row/tree alive.
struct PresentationProbe {
    label: &'static str,
    height: f32,
    draws: Rc<std::cell::RefCell<Vec<&'static str>>>,
    clicks: Rc<Cell<usize>>,
}
impl Widget<Message, cosmic::Theme, cosmic::Renderer> for PresentationProbe {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<iced_accessibility::Id>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(iced_accessibility::Id::unique())
    }
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fixed(self.height))
    }
    fn layout(
        &mut self,
        _: &mut Tree,
        _: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::Node::new(Size::new(limits.max().width, self.height))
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
        self.draws.borrow_mut().push(self.label);
    }
    fn update(
        &mut self,
        _: &mut Tree,
        event: &Event,
        _: Layout<'_>,
        _: mouse::Cursor,
        _: &cosmic::Renderer,
        _: &mut dyn Clipboard,
        _: &mut Shell<'_, Message>,
        _: &Rectangle,
    ) {
        if matches!(event, Event::Mouse(mouse::Event::ButtonPressed(_))) {
            self.clicks.set(self.clicks.get() + 1);
        }
    }
    fn mouse_interaction(
        &self,
        _: &Tree,
        _: Layout<'_>,
        _: mouse::Cursor,
        _: &Rectangle,
        _: &cosmic::Renderer,
    ) -> mouse::Interaction {
        mouse::Interaction::Pointer
    }
    fn a11y_nodes(
        &self,
        _: Layout<'_>,
        tree: &Tree,
        _: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        let mut node =
            iced_accessibility::accesskit::Node::new(iced_accessibility::accesskit::Role::Button);
        node.set_label(self.label);
        iced_accessibility::A11yTree::leaf(
            node,
            tree.state.downcast_ref::<iced_accessibility::Id>().clone(),
        )
    }
}

fn presentation_probe(
    label: &'static str,
    height: f32,
    draws: &Rc<std::cell::RefCell<Vec<&'static str>>>,
    clicks: &Rc<Cell<usize>>,
) -> Element<'static, Message> {
    Element::new(PresentationProbe {
        label,
        height,
        draws: draws.clone(),
        clicks: clicks.clone(),
    })
}

#[test]
fn a_reader_at_the_end_follows_growth_whose_estimate_is_corrected_by_measurement() {
    // Rows are estimated taller than they measure, so each growth changes
    // the content height again within the same layout.
    fn transcript(rows: u64) -> Element<'static, Message> {
        let draws = Rc::new(std::cell::RefCell::new(Vec::new()));
        let clicks = Rc::new(Cell::new(0));
        let column = virtualized::column(
            (0..rows)
                .map(|key| {
                    let draws = draws.clone();
                    let clicks = clicks.clone();
                    virtualized::Row::new(key, 0, 100.0, None, move || {
                        presentation_probe("line", 60.0, &draws, &clicks)
                    })
                })
                .collect(),
            Default::default(),
        );
        Observed::new(Target {
            card: CardId::new(),
            generation: 0,
        })
        .view(column)
    }
    let renderer = crate::app::tests::headless_renderer();
    let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, 400.0));
    let mut element = transcript(40);
    let mut tree = Tree::new(&element);
    let end_distance = |element: &mut Element<'static, Message>, tree: &mut Tree| {
        let node = element.as_widget_mut().layout(tree, &renderer, &limits);
        let top = operated(element, tree, &node, &renderer, ReadTop::default());
        let travel = node.children()[0].size().height - node.size().height;
        travel - top.0.expect("a transcript scrollable")
    };
    assert!(end_distance(&mut element, &mut tree).abs() <= 0.5);
    for rows in [80, 120, 200] {
        let mut grown = transcript(rows);
        tree.diff(&mut grown);
        assert!(
            end_distance(&mut grown, &mut tree).abs() <= 0.5,
            "growing to {rows} rows left the reader above the end"
        );
        element = grown;
    }
    drop(element);
}

#[test]
fn following_a_long_answer_remembers_only_the_rows_near_the_reader() {
    // Each layout measures where the reader is by every row it remembers,
    // so a reader who followed a long answer to its end must not remember
    // every block the answer ever mounted (#7231).
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let memory = Memory::default();
    let transcript = |rows: u64| -> Element<'static, Message> {
        let draws = Rc::new(std::cell::RefCell::new(Vec::new()));
        let clicks = Rc::new(Cell::new(0));
        let column = virtualized::column(
            (0..rows)
                .map(|key| {
                    let draws = draws.clone();
                    let clicks = clicks.clone();
                    let mut row = virtualized::Row::new(key, 0, 100.0, None, move || {
                        presentation_probe("block", 60.0, &draws, &clicks)
                    });
                    row.anchor = true;
                    row
                })
                .collect(),
            Default::default(),
        );
        Observed {
            memory: memory.clone(),
            ..Observed::new(target)
        }
        .view(column)
    };
    let renderer = crate::app::tests::headless_renderer();
    let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, 400.0));
    let mut element = transcript(20);
    let mut tree = Tree::new(&element);
    let mut remembered = Vec::new();
    for rows in (20..=400).step_by(20) {
        let mut grown = transcript(rows);
        tree.diff(&mut grown);
        let node = grown.as_widget_mut().layout(&mut tree, &renderer, &limits);
        let top = operated(&mut grown, &mut tree, &node, &renderer, ReadTop::default());
        let travel = node.children()[0].size().height - node.size().height;
        assert!(
            (travel - top.0.expect("a transcript scrollable")).abs() <= 0.5,
            "growing to {rows} rows left the reader above the end"
        );
        remembered.push(memory.retained_rows());
        element = grown;
    }
    let most = remembered.iter().copied().max().unwrap();
    assert!(
        most < 80,
        "a reader of 400 blocks remembers {most} of them: {remembered:?}"
    );
    drop(element);
}

#[test]
fn cold_reader_draw_waits_for_more_than_four_actual_virtual_viewport_passes() {
    fn nested(
        depth: u64,
        draws: Rc<std::cell::RefCell<Vec<&'static str>>>,
        clicks: Rc<Cell<usize>>,
    ) -> Element<'static, Message> {
        if depth == 0 {
            return presentation_probe("restored beginning", 400.0, &draws, &clicks);
        }
        let nested_draws = draws.clone();
        let nested_clicks = clicks.clone();
        let mut first = virtualized::Row::new(depth * 2, 0, 12_000.0, None, move || {
            nested(depth - 1, nested_draws.clone(), nested_clicks.clone())
        });
        first.anchor = true;
        virtualized::column(
            vec![
                first,
                virtualized::Row::new(depth * 2 + 1, 0, 6_000.0, None, move || {
                    presentation_probe("provisional end", 6_000.0, &draws, &clicks)
                }),
            ],
            Default::default(),
        )
    }
    let mut renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let memory = Memory::default();
    memory.request_edge(None, Edge::Start);
    let draws = Rc::new(std::cell::RefCell::new(Vec::new()));
    let clicks = Rc::new(Cell::new(0));
    let mut element = Observed {
        memory,
        ..Observed::new(target)
    }
    .view(nested(10, draws.clone(), clicks.clone()));
    let mut tree = Tree::new(&element);
    let viewport = Rectangle::with_size(Size::new(720.0, 400.0));
    let limits = layout::Limits::new(Size::ZERO, viewport.size());
    let mut node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(tree.state.downcast_ref::<ReaderState>().revealing);
    assert!(
        tree.state.downcast_ref::<ReaderState>().needs_layout,
        "real nested windows exceed the unchanged four-pass layout bound"
    );
    for _ in 0..8 {
        element.as_widget().draw(
            &tree,
            &mut renderer,
            &cosmic::Theme::dark(),
            &renderer::Style::default(),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &viewport,
        );
        assert!(
            draws.borrow().is_empty(),
            "provisional windows must not paint"
        );
        assert!(
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable)
                .root()
                .is_empty()
        );
        assert_eq!(
            element.as_widget().mouse_interaction(
                &tree,
                Layout::new(&node),
                mouse::Cursor::Available(iced::Point::new(50.0, 50.0)),
                &viewport,
                &renderer
            ),
            mouse::Interaction::None
        );
        assert!(
            element
                .as_widget_mut()
                .overlay(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &viewport,
                    Vector::ZERO
                )
                .is_none()
        );
        let mut messages = vec![];
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Layout::new(&node),
            mouse::Cursor::Available(iced::Point::new(50.0, 50.0)),
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut shell,
            &viewport,
        );
        assert_eq!(clicks.get(), 0, "unpainted text is not clickable");
        element.as_widget_mut().update(
            &mut tree,
            &Event::Window(iced::window::Event::RedrawRequested(
                iced::time::Instant::now(),
            )),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut shell,
            &viewport,
        );
        assert!(
            shell.is_layout_invalid(),
            "cap exhaustion must make native progress"
        );
        assert_eq!(
            shell.redraw_request(),
            iced::window::RedrawRequest::NextFrame
        );
        node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        if !tree.state.downcast_ref::<ReaderState>().revealing {
            break;
        }
    }
    assert!(
        !tree.state.downcast_ref::<ReaderState>().revealing,
        "actual nested windows must eventually converge"
    );
    assert!(!tree.state.downcast_ref::<ReaderState>().needs_layout);
    let top = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        ReadTop::default(),
    );
    assert_eq!(top.0, Some(0.0));
    element.as_widget().draw(
        &tree,
        &mut renderer,
        &cosmic::Theme::dark(),
        &renderer::Style::default(),
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &viewport,
    );
    assert_eq!(&*draws.borrow(), &["restored beginning"]);
    assert_eq!(
        element.as_widget().mouse_interaction(
            &tree,
            Layout::new(&node),
            mouse::Cursor::Available(iced::Point::new(50.0, 50.0)),
            &viewport,
            &renderer
        ),
        mouse::Interaction::Pointer
    );
    element.as_widget_mut().update(
        &mut tree,
        &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        Layout::new(&node),
        mouse::Cursor::Available(iced::Point::new(50.0, 50.0)),
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut vec![]),
        &viewport,
    );
    assert!(
        clicks.get() > 0,
        "coherent content becomes interactive again"
    );
    let held = |tree: &Tree| {
        tree.state
            .downcast_ref::<ReaderState>()
            .memory
            .0
            .borrow()
            .held
    };
    assert!(held(&tree), "a press over the transcript holds it");
    element.as_widget_mut().update(
        &mut tree,
        &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut vec![]),
        &viewport,
    );
    assert!(!held(&tree), "a release anywhere lets it go");
    assert!(
        !element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable)
            .root()
            .is_empty()
    );
}

#[test]
fn cold_pending_reader_is_unpainted_without_spinning_but_find_and_empty_settle() {
    let mut renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let memory = Memory::default();
    let draws = Rc::new(std::cell::RefCell::new(Vec::new()));
    let clicks = Rc::new(Cell::new(0));
    let navigation = find_navigation::State::default();
    let guard = navigation.guard();
    let make = |pending, height| {
        Observed {
            items: vec![(item_id("body"), "body")],
            memory: memory.clone(),
            pending,
            find: Some(guard.clone()),
            ..Observed::new(target)
        }
        .view(item(
            "body",
            presentation_probe("body", height, &draws, &clicks),
        ))
    };
    let viewport = Rectangle::with_size(Size::new(720.0, 400.0));
    let limits = layout::Limits::new(Size::ZERO, viewport.size());
    {
        let mut ready = make(false, 2_000.0);
        let mut tree = Tree::new(&ready);
        let node = ready.as_widget_mut().layout(&mut tree, &renderer, &limits);
        operated(&mut ready, &mut tree, &node, &renderer, SetBottom(500.0));
    }
    let mut pending = make(true, 2_000.0);
    let mut tree = Tree::new(&pending);
    let node = pending
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(tree.state.downcast_ref::<ReaderState>().revealing);
    pending.as_widget().draw(
        &tree,
        &mut renderer,
        &cosmic::Theme::dark(),
        &renderer::Style::default(),
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &viewport,
    );
    assert!(draws.borrow().is_empty());
    // It asks for one more frame, to say it is loading, and then for none.
    let mut messages = vec![];
    let opened = iced::time::Instant::now();
    let due = opened + LOADING_LABEL_DELAY;
    for (now, next) in [
        (opened, iced::window::RedrawRequest::At(due)),
        (due, iced::window::RedrawRequest::Wait),
        (opened, iced::window::RedrawRequest::At(due)),
    ] {
        let mut shell = Shell::new(&mut messages);
        pending.as_widget_mut().update(
            &mut tree,
            &Event::Window(iced::window::Event::RedrawRequested(now)),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut shell,
            &viewport,
        );
        assert!(
            !shell.is_layout_invalid(),
            "source-pending alone cannot spin native layouts"
        );
        assert_eq!(shell.redraw_request(), next);
    }
    operated(
        &mut pending,
        &mut tree,
        &node,
        &renderer,
        ApplyFind {
            target,
            scope: TranscriptScope::default(),
            scroll: card_control_id(target.card, "chat-transcript"),
            location: LogicalLocation {
                offset: 800.0,
                exact: true,
                stage: 3,
                in_view: false,
                shape_pending: None,
                horizontal: vec![],
            },
            intent: guard.clone(),
            document: Some(navigation.document_epoch()),
        },
    );
    assert!(guard.current());
    assert!(
        !tree.state.downcast_ref::<ReaderState>().restore,
        "Find operations remain active while presentation is hidden"
    );
    // Find can accept a native correction before source readiness. Its
    // next layout must not turn that correction into presentation readiness.
    let mut still_pending = make(true, 2_000.0);
    tree.diff(still_pending.as_widget_mut());
    let pending_node = still_pending
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(tree.state.downcast_ref::<ReaderState>().revealing);
    still_pending.as_widget().draw(
        &tree,
        &mut renderer,
        &cosmic::Theme::dark(),
        &renderer::Style::default(),
        Layout::new(&pending_node),
        mouse::Cursor::Unavailable,
        &viewport,
    );
    assert!(draws.borrow().is_empty());
    assert!(
        still_pending
            .as_widget()
            .a11y_nodes(
                Layout::new(&pending_node),
                &tree,
                mouse::Cursor::Unavailable
            )
            .root()
            .is_empty()
    );
    let mut shell = Shell::new(&mut messages);
    still_pending.as_widget_mut().update(
        &mut tree,
        &Event::Window(iced::window::Event::RedrawRequested(
            iced::time::Instant::now(),
        )),
        Layout::new(&pending_node),
        mouse::Cursor::Unavailable,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut shell,
        &viewport,
    );
    assert!(!shell.is_layout_invalid());
    assert_ne!(
        shell.redraw_request(),
        iced::window::RedrawRequest::NextFrame
    );
    let mut ready = make(false, 2_000.0);
    tree.diff(ready.as_widget_mut());
    let node = ready.as_widget_mut().layout(&mut tree, &renderer, &limits);
    assert!(!tree.state.downcast_ref::<ReaderState>().revealing);
    let top = operated(&mut ready, &mut tree, &node, &renderer, ReadTop::default());
    assert_eq!(top.0, Some(800.0));
    ready.as_widget().draw(
        &tree,
        &mut renderer,
        &cosmic::Theme::dark(),
        &renderer::Style::default(),
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &viewport,
    );
    assert_eq!(&*draws.borrow(), &["body"]);
    // A pending explicit edge in an already visible context must not blank it.
    memory.request_edge(None, Edge::Latest);
    let mut visible_pending = make(true, 2_000.0);
    tree.diff(visible_pending.as_widget_mut());
    visible_pending
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(!tree.state.downcast_ref::<ReaderState>().revealing);
    // A new, genuinely empty reader has no geometry to wait for.
    let mut empty = Observed {
        memory: memory.clone(),
        ..Observed::new(target)
    }
    .view(widget::column::with_children(
        Vec::<Element<'_, Message>>::new(),
    ));
    let mut empty_tree = Tree::new(&empty);
    empty
        .as_widget_mut()
        .layout(&mut empty_tree, &renderer, &limits);
    assert!(!empty_tree.state.downcast_ref::<ReaderState>().revealing);
    assert!(!empty_tree.state.downcast_ref::<ReaderState>().needs_layout);
    assert_eq!(memory.edge(None), None);
    assert!(memory.0.borrow().contexts[0].rows.is_empty());
}

#[test]
fn wheel_during_cold_reveal_moves_from_saved_reader_not_provisional_end() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let viewport = Rectangle::with_size(Size::new(720.0, 400.0));
    let limits = layout::Limits::new(Size::ZERO, viewport.size());
    let lines = mouse::ScrollDelta::Lines { x: 0.0, y: -1.0 };
    let pixels = mouse::ScrollDelta::Pixels { x: 0.0, y: -0.25 };
    for (pending, saved_top, delta, expected) in [
        (false, 1_100.0, lines, 1_160.0),
        (true, 1_100.0, lines, 1_160.0),
        (false, 1_100.0, pixels, 1_100.25),
        (true, 1_100.0, pixels, 1_100.25),
        (true, 1_100.25, pixels, 1_100.5),
    ] {
        let memory = Memory::default();
        let make = |pending| {
            Observed {
                items: vec![(item_id("body"), "body")],
                memory: memory.clone(),
                pending,
                ..Observed::new(target)
            }
            .view(item(
                "body",
                widget::Space::new().height(2_000).width(Length::Fill),
            ))
        };
        {
            let mut initial = make(false);
            let mut tree = Tree::new(&initial);
            let node = initial
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            operated(
                &mut initial,
                &mut tree,
                &node,
                &renderer,
                SetBottom(1_600.0 - saved_top),
            );
        }
        let mut reader = make(pending);
        let mut tree = Tree::new(&reader);
        let node = reader.as_widget_mut().layout(&mut tree, &renderer, &limits);
        let before = operated(&mut reader, &mut tree, &node, &renderer, ReadTop::default());
        assert_eq!(
            before.0,
            Some(if pending { 1_600.0 } else { saved_top.round() }),
            "cold native default is deliberately different from the saved middle"
        );
        let now = iced::time::Instant::now();
        reader.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::WheelScrolled { delta }),
            Layout::new(&node),
            mouse::Cursor::Available(iced::Point::new(50.0, 50.0)),
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut Shell::new(&mut vec![]),
            &viewport,
        );
        // Pump RedrawRequested frames even while `pending` is still true: a
        // cold-reveal wheel cancels any provisional wheel animation so later
        // redraws before hydration cannot overwrite saved restoration state.
        if matches!(delta, mouse::ScrollDelta::Lines { .. }) {
            if pending {
                let read = operated(
                    &mut reader,
                    &mut tree,
                    &node,
                    &renderer,
                    ReadAnchorTop::default(),
                );
                assert!(
                    !read.2,
                    "provisional cold-reveal wheel must not leave a wheel animation running"
                );
            }
            for at in [
                now,
                now + std::time::Duration::from_millis(40),
                now + std::time::Duration::from_millis(200),
            ] {
                reader.as_widget_mut().update(
                    &mut tree,
                    &Event::Window(iced::window::Event::RedrawRequested(at)),
                    Layout::new(&node),
                    mouse::Cursor::Available(iced::Point::new(50.0, 50.0)),
                    &renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut Shell::new(&mut vec![]),
                    &viewport,
                );
            }
        }
        let mut ready = make(false);
        tree.diff(ready.as_widget_mut());
        let node = ready.as_widget_mut().layout(&mut tree, &renderer, &limits);
        let logical = operated(
            &mut ready,
            &mut tree,
            &node,
            &renderer,
            ReadAnchorTop::default(),
        );
        let painted = operated(&mut ready, &mut tree, &node, &renderer, ReadTop::default());
        assert_eq!(
            logical.0,
            Some(expected),
            "{delta:?} from {saved_top}, pending: {pending}"
        );
        assert_eq!(painted.0, Some(expected.round()));
    }
    // Also verify a shorter provisional placeholder height with RedrawRequested
    // frames pumped before hydration completes: without cancelling the
    // provisional wheel animation, later RedrawRequested frames would advance
    // the 1000px provisional scrollable to top=540 and overwrite saved top=1040.
    let memory = Memory::default();
    let make_height = |pending, height: f32| {
        Observed {
            items: vec![(item_id("body"), "body")],
            memory: memory.clone(),
            pending,
            ..Observed::new(target)
        }
        .view(item(
            "body",
            widget::Space::new().height(height).width(Length::Fill),
        ))
    };
    {
        let mut initial = make_height(false, 2_000.0);
        let mut tree = Tree::new(&initial);
        let node = initial
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        operated(&mut initial, &mut tree, &node, &renderer, SetBottom(500.0));
    }
    let mut reader = make_height(true, 1_000.0);
    let mut tree = Tree::new(&reader);
    let node = reader.as_widget_mut().layout(&mut tree, &renderer, &limits);
    let now = iced::time::Instant::now() + std::time::Duration::from_secs(1);
    for event in [
        Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Lines { x: 0.0, y: 1.0 },
        }),
        Event::Window(iced::window::Event::RedrawRequested(now)),
        Event::Window(iced::window::Event::RedrawRequested(
            now + std::time::Duration::from_millis(40),
        )),
        Event::Window(iced::window::Event::RedrawRequested(
            now + std::time::Duration::from_millis(200),
        )),
    ] {
        reader.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(iced::Point::new(50.0, 50.0)),
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut Shell::new(&mut vec![]),
            &viewport,
        );
    }
    let mut ready = make_height(false, 2_000.0);
    tree.diff(ready.as_widget_mut());
    let node = ready.as_widget_mut().layout(&mut tree, &renderer, &limits);
    let logical = operated(
        &mut ready,
        &mut tree,
        &node,
        &renderer,
        ReadAnchorTop::default(),
    );
    assert_eq!(logical.0, Some(1_040.0));
}

#[test]
fn cold_reader_wheel_reports_saved_geometry_and_dispatches_real_history_edges() {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Next {
        Remount,
        OtherParts,
        ColdChild,
        Find,
    }

    let renderer = crate::app::tests::headless_renderer();
    let viewport = Rectangle::with_size(Size::new(720.0, 400.0));
    let limits = layout::Limits::new(Size::ZERO, viewport.size());
    let answer = "answer segment\n".repeat(crate::chat::TRANSCRIPT_PART_BYTES / 3);
    let source = crate::chat::TextCopySource {
        cache: uuid::Uuid::new_v4(),
        scope: crate::chat::TextCopyScope::Conversation,
        token: 1,
        revision: 1,
        bytes: answer.len() as u64,
    };
    let answer_window = |snapshot: &mut crate::chat::Snapshot, range| {
        snapshot.items = logical_prose::parts("answer", &answer, range);
        snapshot.text_copy_sources.conversation = vec![Some(source.clone()); snapshot.items.len()];
    };
    // The third case's conflicting axes require the modifier cached while
    // source-pending; using the old unshifted y would miss Earlier.
    for (bottom, shifted, next) in [
        (false, false, Next::Remount),
        (true, false, Next::Remount),
        (false, true, Next::Remount),
        (false, false, Next::OtherParts),
        (false, false, Next::ColdChild),
        (false, false, Next::Find),
    ] {
        if shifted && cfg!(target_os = "macos") {
            continue;
        }
        let (mut live, handle) = view::prepared_runtime_for_test(&[]);
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let mut target = live.target;
        target.card = app.workspace.focused().unwrap();
        live.target = target;
        app.card_state_mut(target.card).unwrap().kind = CardKind::Chat(live.session.clone());
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.has_earlier = true;
        snapshot.has_later = true;
        if next == Next::OtherParts {
            answer_window(&mut snapshot, 1..3);
        }
        if next == Next::ColdChild {
            snapshot.subagents.push(crate::chat::Subagent {
                id: "cold-child".into(),
                kind: "review".into(),
                description: "An unloaded child".into(),
                model: None,
                status: crate::chat::ToolStatus::Succeeded,
                waiting: false,
                detail: String::new(),
                background: true,
                items: Vec::new(),
            });
        }
        handle.replace_snapshot_for_test(snapshot);
        live.refresh();
        let original_layout = live.history_layout();
        let memory = live.scroll_memory.clone();
        let observations = live.observed_scroll.clone();
        app.cards
            .insert(target.card, CardRuntime::Chat(Box::new(live)));
        let make = |pending, height, window_layout| {
            Observed {
                items: vec![(item_id("body"), "body")],
                observations: observations.clone(),
                memory: memory.clone(),
                pending,
                history: History {
                    pages: BOTH,
                    window_layout: Some(window_layout),
                    ..History::default()
                },
                ..Observed::new(target)
            }
            .view(item(
                "body",
                widget::Space::new().height(height).width(Length::Fill),
            ))
        };
        {
            let mut ready = make(false, 2_000.0, original_layout);
            let mut tree = Tree::new(&ready);
            let node = ready.as_widget_mut().layout(&mut tree, &renderer, &limits);
            operated(
                &mut ready,
                &mut tree,
                &node,
                &renderer,
                SetBottom(if bottom { 0.0 } else { 1_600.0 }),
            );
        }
        // A fitting cold placeholder cannot be mistaken for authoritative
        // fitting history: outward paging uses retained 2000/400 geometry.
        let mut pending = make(true, 20.0, original_layout);
        let mut tree = Tree::new(&pending);
        let node = pending
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let mut messages = vec![];
        if shifted {
            pending.as_widget_mut().update(
                &mut tree,
                &Event::Keyboard(iced::keyboard::Event::ModifiersChanged(
                    iced::keyboard::Modifiers::SHIFT,
                )),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            assert!(memory.0.borrow().modifiers.shift());
        }
        pending.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Lines {
                    x: if shifted { 1.0 } else { 0.0 },
                    y: if bottom || shifted { -1.0 } else { 1.0 },
                },
            }),
            Layout::new(&node),
            mouse::Cursor::Available(iced::Point::new(50.0, 50.0)),
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        let reports: Vec<_> = messages
            .into_iter()
            .filter(|message| {
                matches!(message,
                    Message::ChatUi(Action::Scrolled(actual, None, _, Some(_))) if *actual == target
                )
            })
            .collect();
        assert_eq!(
            reports.len(),
            1,
            "outward wheel must publish real reader intent"
        );
        let Message::ChatUi(Action::Scrolled(_, _, scroll, _)) = &reports[0] else {
            unreachable!()
        };
        assert_eq!(scroll.content(), 2_000.0);
        assert_eq!(scroll.window_height(), 400.0);
        assert_eq!(scroll.offset_from_top(), if bottom { 1_600.0 } else { 0.0 });
        assert_eq!(observations.borrow()[&None], *scroll);
        drop(pending);
        drop(app.update(reports.into_iter().next().unwrap()));
        assert!(app.chat_runtime_mut(target).unwrap().commands.is_idle());

        match next {
            Next::ColdChild => {
                drop(app.update(Message::ChatUi(Action::SelectSubagent(
                    target,
                    Some("cold-child".into()),
                ))));
                let mut child = Observed {
                    subagent: Some("cold-child"),
                    pending: true,
                    memory: memory.clone(),
                    ..Observed::new(target)
                }
                .view(widget::Space::new());
                let mut child_tree = Tree::new(&child);
                let _ = child
                    .as_widget_mut()
                    .layout(&mut child_tree, &renderer, &limits);
                {
                    let anchor = memory.0.borrow();
                    let active = anchor.active.expect("Main was the last settled source");
                    assert!(anchor.contexts[active].subagent.is_none());
                }
                drop(app.update(Message::ChatUi(Action::SelectSubagent(target, None))));
            }
            Next::Find => {
                app.chat_runtime_mut(target).unwrap().find = Some("needle".into());
                let find = app.begin_find_navigation(target, "answer".into(), "answer".into());
                let runtime = app.chat_runtime_mut(target).unwrap();
                assert!(runtime.find_navigation.pending());
                drop(find);
            }
            Next::Remount | Next::OtherParts => {}
        }
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.release_transcript_caches();
        if next == Next::OtherParts {
            assert_eq!(runtime.snapshot.items.len(), 1);
            assert_eq!(runtime.snapshot.items[0].id, "answer");
            let mut snapshot = (*handle.snapshot()).clone();
            snapshot.generation += 1;
            answer_window(&mut snapshot, 2..4);
            handle.replace_snapshot_for_test(snapshot);
            runtime.refresh();
            assert_eq!(runtime.snapshot.items.len(), 1);
            assert_eq!(runtime.snapshot.items[0].id, "answer");
        }
        let current_layout = runtime.history_layout();
        assert_ne!(original_layout, current_layout);
        assert_eq!(original_layout.extent, current_layout.extent);
        assert_eq!(
            original_layout.same_window(current_layout),
            next != Next::OtherParts
        );

        let mut settled = make(false, 2_000.0, current_layout);
        tree.diff(settled.as_widget_mut());
        let node = settled
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let mut messages = Vec::new();
        settled.as_widget_mut().update(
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
        for message in messages {
            drop(app.update(message));
        }
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert_eq!(
            runtime
                .commands
                .in_flight()
                .and_then(|pending| pending.page),
            (next == Next::Remount).then_some(if bottom {
                view::Page::Newer
            } else {
                view::Page::Earlier
            }),
            "actual App consumes the emitted wheel intent and starts the matching provider page"
        );
        if next == Next::Find {
            assert!(runtime.find_navigation.pending());
        }
    }
}

fn history_reader(
    target: Target,
    observations: Observations,
    memory: Memory,
    entries: Vec<(u64, &'static str, f32)>,
    follow_end: bool,
    window_layout: Option<view::HistoryLayout>,
) -> Element<'static, Message> {
    let ids = entries
        .iter()
        .map(|(_, id, _)| (item_id(id), *id))
        .collect();
    let rows = entries
        .into_iter()
        .map(|(key, id, height)| {
            let mut row = virtualized::Row::new(
                key,
                u64::from(height.to_bits()),
                height,
                Some(item_id(id)),
                move || item(id, widget::Space::new().width(Length::Fill).height(height)),
            );
            row.anchor = true;
            row
        })
        .collect();
    Observed {
        follow_end,
        items: ids,
        observations,
        memory,
        history: History {
            pages: BOTH,
            window_layout,
            ..History::default()
        },
        ..Observed::new(target)
    }
    .view(virtualized::column(rows, Default::default()))
}

#[test]
fn native_paging_shrinks_to_loaded_content_and_wheels_choose_each_edge() {
    let renderer = crate::app::tests::headless_renderer();
    let viewport = Rectangle::with_size(Size::new(720.0, 400.0));
    let limits = layout::Limits::new(Size::ZERO, viewport.size());
    for (height, top, wheel, expected) in [
        (200.0, 0.0, 1.0, view::Page::Earlier),
        (200.0, 0.0, -1.0, view::Page::Newer),
        (2000.0, 20.0, 1.0, view::Page::Earlier),
        (2000.0, 1580.0, -1.0, view::Page::Newer),
    ] {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let (_, target, handle) = super::super::tests::history_fixture(&mut app);
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.generation += 1;
        snapshot.has_later = true;
        handle.publish_snapshot_for_test(snapshot);
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.refresh();
        let window_layout = runtime.history_layout();
        let observations = runtime.observed_scroll.clone();
        let memory = runtime.scroll_memory.clone();
        let make = |height| {
            history_reader(
                target,
                observations.clone(),
                memory.clone(),
                vec![(1, "loaded", height)],
                false,
                Some(window_layout),
            )
        };
        let mut element = make(2000.0);
        let mut tree = Tree::new(&element);
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        // A byte-bounded older window may contain mostly collapsed tools.
        // Its actual rendered extent must replace the tall previous page.
        element = make(height);
        tree.diff(element.as_widget_mut());
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert_eq!(node.children()[0].size().height, height);
        operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            SetBottom((height - viewport.height).max(0.0) - top),
        );
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        // SetBottom positions this fixture; only the following real wheel
        // is the reader gesture under test.
        memory.0.borrow_mut().pending_input = None;
        let mut messages = vec![];
        let update = |event: Event, element: &mut Element<'_, Message>, tree: &mut Tree| {
            let mut messages = vec![];
            element.as_widget_mut().update(
                tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Available(iced::Point::new(50.0, 350.0)),
                &renderer,
                &mut iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            messages
        };
        messages.extend(update(
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            &mut element,
            &mut tree,
        ));
        assert!(messages.is_empty(), "fitting geometry must not auto-page");
        assert_eq!(observations.borrow()[&None].content(), height);
        for _ in 0..2 {
            messages.extend(update(
                Event::Mouse(mouse::Event::WheelScrolled {
                    delta: mouse::ScrollDelta::Pixels { x: 0.0, y: wheel },
                }),
                &mut element,
                &mut tree,
            ));
            assert!(
                matches!(messages.as_slice(), [Message::ChatUi(Action::Scrolled(_, None, scroll, Some(page)))]
                if *page == expected && scroll.content() == height)
            );
            if height > viewport.height {
                let Message::ChatUi(Action::Scrolled(_, _, scroll, _)) = &messages[0] else {
                    unreachable!()
                };
                assert!(
                    scroll.offset_from_top() > 0.0
                        && scroll.offset_from_top() < height - viewport.height,
                    "prefetch must start before the physical edge"
                );
            }
            drop(app.update(messages.pop().unwrap()));
            let runtime = app.chat_runtime_mut(target).unwrap();
            let pending = runtime
                .commands
                .in_flight()
                .expect("native wheel starts a page");
            assert_eq!(pending.page, Some(expected));
            let request = pending.id;
            let mut snapshot = (*handle.snapshot()).clone();
            snapshot.generation += 1;
            handle.publish_snapshot_for_test(snapshot);
            drop(app.update(Message::ChatUi(Action::CommandFinished(
                target,
                request,
                Ok(()),
            ))));
            assert!(
                app.chat_runtime_mut(target).unwrap().commands.is_idle(),
                "arrival of an equal-height page must wait for the next gesture"
            );
        }
    }
}

#[test]
fn native_newer_page_keeps_the_surviving_exchange_at_its_screen_position() {
    let renderer = crate::app::tests::headless_renderer();
    let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, 400.0));
    for (fitting, latest) in [(false, false), (false, true), (true, false), (true, true)] {
        let memory = Memory::default();
        let observations = Observations::default();
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let entries = if fitting {
            vec![(2, "boundary", 200.0)]
        } else {
            vec![(1, "older", 800.0), (2, "boundary", 500.0)]
        };
        let make = |entries, follow_end| {
            history_reader(
                target,
                observations.clone(),
                memory.clone(),
                entries,
                follow_end,
                None,
            )
        };
        let mut element = make(entries, false);
        let mut tree = Tree::new(&element);
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        operated(&mut element, &mut tree, &node, &renderer, SetBottom(0.0));
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let screen_y = || {
            let anchor = memory.0.borrow();
            let context = &anchor.contexts[0];
            context
                .rows
                .iter()
                .find(|row| row.id == "boundary")
                .unwrap()
                .bounds
                .y
                - context.top.unwrap()
        };
        let before = screen_y();
        element = make(
            vec![
                (2, "boundary", if fitting { 200.0 } else { 500.0 }),
                (3, "newer", 1200.0),
            ],
            latest,
        );
        tree.diff(element.as_widget_mut());
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let top = operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            ReadTop::default(),
        );
        assert_eq!(top.0, Some(if fitting { 0.0 } else { 100.0 }));
        assert_eq!(
            screen_y(),
            before,
            "newer history must not follow the new end"
        );
    }
}

#[test]
fn fitting_native_wheel_defers_its_direction_and_can_reverse_before_command_ack() {
    let renderer = crate::app::tests::headless_renderer();
    let viewport = Rectangle::with_size(Size::new(720.0, 400.0));
    let limits = layout::Limits::new(Size::ZERO, viewport.size());
    for first in [view::Page::Earlier, view::Page::Newer] {
        for reverse in [false, true] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let (_, target, handle) = super::super::tests::history_fixture(&mut app);
            let mut snapshot = (*handle.snapshot()).clone();
            snapshot.generation += 1;
            snapshot.has_later = true;
            handle.publish_snapshot_for_test(snapshot);
            let runtime = app.chat_runtime_mut(target).unwrap();
            runtime.refresh();
            let mut element = history_reader(
                target,
                runtime.observed_scroll.clone(),
                runtime.scroll_memory.clone(),
                vec![(1, "collapsed", 200.0)],
                false,
                Some(runtime.history_layout()),
            );
            let mut tree = Tree::new(&element);
            let node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            drop(app.chat_send(
                target,
                Command::SetPermissionMode {
                    mode: "manual".into(),
                },
                false,
            ));
            let request = app
                .chat_runtime_mut(target)
                .unwrap()
                .commands
                .in_flight()
                .unwrap()
                .id;
            let opposite = if first == view::Page::Earlier {
                view::Page::Newer
            } else {
                view::Page::Earlier
            };
            let directions = if reverse {
                vec![first, opposite]
            } else {
                vec![first]
            };
            for direction in directions {
                let mut messages = vec![];
                element.as_widget_mut().update(
                    &mut tree,
                    &Event::Mouse(mouse::Event::WheelScrolled {
                        delta: mouse::ScrollDelta::Lines {
                            x: 0.0,
                            y: if direction == view::Page::Earlier {
                                1.0
                            } else {
                                -1.0
                            },
                        },
                    }),
                    Layout::new(&node),
                    mouse::Cursor::Available(iced::Point::new(50.0, 350.0)),
                    &renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &viewport,
                );
                assert_eq!(messages.len(), 1);
                drop(app.update(messages.pop().unwrap()));
                assert_eq!(
                    app.chat_runtime_mut(target).unwrap().deferred_page,
                    Some(if direction == view::Page::Earlier {
                        HistoryNavigation::EarlierEdge
                    } else {
                        HistoryNavigation::NewerEdge
                    })
                );
            }
            drop(app.update(Message::ChatUi(Action::CommandFinished(
                target,
                request,
                Ok(()),
            ))));
            assert_eq!(
                app.chat_runtime_mut(target)
                    .unwrap()
                    .commands
                    .in_flight()
                    .unwrap()
                    .page,
                Some(if reverse { opposite } else { first })
            );
        }
    }
}

fn geometry(height: f32) -> Geometry {
    Geometry {
        viewport: Size::new(400.0, 400.0),
        content: Size::new(400.0, height),
    }
}
fn rows<'a>(entries: &[(&'a str, f32, f32)]) -> Vec<(&'a str, Rectangle)> {
    entries
        .iter()
        .map(|(id, y, height)| {
            (
                *id,
                Rectangle {
                    x: 0.0,
                    y: *y,
                    width: 400.0,
                    height: *height,
                },
            )
        })
        .collect()
}
fn reading() -> Anchor {
    let mut anchor = Anchor::default();
    assert_eq!(
        anchor.layout(
            None,
            &rows(&[
                ("a", 0.0, 500.0),
                ("b", 500.0, 500.0),
                ("c", 1000.0, 1000.0)
            ]),
            geometry(2000.0),
            None
        ),
        Some(0.0)
    );
    anchor
}

#[test]
fn dropping_and_recreating_native_trees_preserves_only_the_reader_anchor_memory() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let memory = Memory::default();
    let observations = Observations::default();
    let make = || {
        Observed {
            items: ["first", "middle", "last"]
                .into_iter()
                .map(|id| (item_id(id), id))
                .collect(),
            observations: observations.clone(),
            memory: memory.clone(),
            ..Observed::new(target)
        }
        .view(widget::column::with_children(
            ["first", "middle", "last"]
                .into_iter()
                .map(|id| item(id, widget::Space::new().height(500).width(Length::Fill)))
                .collect::<Vec<_>>(),
        ))
    };
    let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, 400.0));
    {
        let mut element = make();
        let mut tree = Tree::new(&element);
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        operated(&mut element, &mut tree, &node, &renderer, SetBottom(500.0));
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
    }
    assert!(
        memory.retained_rows() > 0,
        "only stable row IDs and geometry survive tree drop"
    );
    let mut recreated = make();
    let mut tree = Tree::new(&recreated);
    let node = recreated
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let actual = operated(
        &mut recreated,
        &mut tree,
        &node,
        &renderer,
        ReadTop::default(),
    );
    assert_eq!(
        actual.0,
        Some(600.0),
        "revealing a hidden transcript does not jump to its end"
    );
}

#[test]
fn cold_reader_restore_ignores_empty_and_same_item_placeholder_layouts() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let memory = Memory::default();
    let observations = Observations::default();
    let make = |pending, height| {
        let ids = if height == 0 {
            vec![]
        } else {
            vec!["first", "middle", "last"]
        };
        Observed {
            items: ids.iter().map(|id| (item_id(id), *id)).collect(),
            observations: observations.clone(),
            memory: memory.clone(),
            pending,
            ..Observed::new(target)
        }
        .view(widget::column::with_children(
            ids.iter()
                .map(|id| item(id, widget::Space::new().height(height).width(Length::Fill)))
                .collect::<Vec<_>>(),
        ))
    };
    let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, 400.0));
    {
        let mut element = make(false, 500);
        let mut tree = Tree::new(&element);
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        operated(&mut element, &mut tree, &node, &renderer, SetBottom(500.0));
        // Deliberately drop before another layout: operations must commit
        // actual native geometry when it changes, just as wheel input does.
    }
    assert_eq!(memory.0.borrow().contexts[0].top, Some(600.0));
    let mut pending = make(true, 0);
    let mut tree = Tree::new(&pending);
    for height in [0, 20, 20] {
        pending = make(true, height);
        tree.diff(pending.as_widget_mut());
        let node = pending
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        pending.as_widget_mut().update(
            &mut tree,
            &Event::Window(iced::window::Event::RedrawRequested(
                iced::time::Instant::now(),
            )),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut Shell::new(&mut vec![]),
            &Rectangle::with_size(Size::new(720.0, 400.0)),
        );
        assert_eq!(memory.0.borrow().contexts[0].top, Some(600.0));
        assert_eq!(
            memory.0.borrow().contexts[0]
                .geometry
                .unwrap()
                .content
                .height,
            1500.0
        );
        assert!(tree.state.downcast_ref::<ReaderState>().restore);
        assert!(
            observations.borrow().is_empty(),
            "temporary geometry cannot replace runtime observations"
        );
    }
    let mut ready = make(false, 500);
    tree.diff(ready.as_widget_mut());
    let node = ready.as_widget_mut().layout(&mut tree, &renderer, &limits);
    let actual = operated(&mut ready, &mut tree, &node, &renderer, ReadTop::default());
    assert_eq!(actual.0, Some(600.0));
    // An authoritative empty replacement is different from hydration wait.
    let mut empty = make(false, 0);
    tree.diff(empty.as_widget_mut());
    empty.as_widget_mut().layout(&mut tree, &renderer, &limits);
    assert_eq!(memory.0.borrow().contexts[0].top, Some(0.0));
    assert!(memory.0.borrow().contexts[0].rows.is_empty());
    let mut replacement = make(false, 500);
    tree.diff(replacement.as_widget_mut());
    let node = replacement
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let actual = operated(
        &mut replacement,
        &mut tree,
        &node,
        &renderer,
        ReadTop::default(),
    );
    assert_eq!(
        actual.0,
        Some(1100.0),
        "a genuinely empty transcript resets end-follow"
    );
}

#[test]
fn actual_native_wheel_survives_tree_drop_before_the_next_layout() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let memory = Memory::default();
    let observations = Observations::default();
    let make = || {
        Observed {
            items: vec![(item_id("body"), "body")],
            observations: observations.clone(),
            memory: memory.clone(),
            ..Observed::new(target)
        }
        .view(item(
            "body",
            widget::Space::new().height(2000).width(Length::Fill),
        ))
    };
    let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, 400.0));
    let viewport = Rectangle::with_size(limits.max());
    let expected = {
        let mut element = make();
        let mut tree = Tree::new(&element);
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let mut wheel = |delta| {
            let now = iced::time::Instant::now();
            element.as_widget_mut().update(
                &mut tree,
                &Event::Mouse(mouse::Event::WheelScrolled { delta }),
                Layout::new(&node),
                mouse::Cursor::Available(iced::Point::new(100.0, 100.0)),
                &renderer,
                &mut iced::advanced::clipboard::Null,
                &mut Shell::new(&mut vec![]),
                &viewport,
            );
            if matches!(delta, mouse::ScrollDelta::Lines { .. }) {
                for at in [now, now + std::time::Duration::from_millis(200)] {
                    element.as_widget_mut().update(
                        &mut tree,
                        &Event::Window(iced::window::Event::RedrawRequested(at)),
                        Layout::new(&node),
                        mouse::Cursor::Available(iced::Point::new(100.0, 100.0)),
                        &renderer,
                        &mut iced::advanced::clipboard::Null,
                        &mut Shell::new(&mut vec![]),
                        &viewport,
                    );
                }
            }
            observations.borrow()[&None].offset_from_top()
        };
        let whole = wheel(mouse::ScrollDelta::Lines { x: 0.0, y: 5.0 });
        assert!(whole < 1600.0 && whole > 0.0 && whole == whole.round());
        wheel(mouse::ScrollDelta::Pixels { x: 0.0, y: 0.25 });
        whole - 0.25
    };
    let mut restored = make();
    let mut tree = Tree::new(&restored);
    let node = restored
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let logical = operated(
        &mut restored,
        &mut tree,
        &node,
        &renderer,
        ReadAnchorTop::default(),
    );
    let painted = operated(
        &mut restored,
        &mut tree,
        &node,
        &renderer,
        ReadTop::default(),
    );
    assert_eq!(logical.0, Some(expected));
    assert_eq!(painted.0, Some(expected.round()));
    assert_eq!(observations.borrow()[&None].offset_from_top(), expected);
}

/// A pane keeps each context's tree across a switch (#7496), so the tree
/// shown after one is that context's own, scrolled where it was left. Neither
/// the switch nor the way back may save one context's position as the
/// other's.
#[test]
fn contexts_shown_again_with_their_kept_trees_keep_their_own_positions() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 3,
    };
    let memory = Memory::default();
    let make = |context: Option<&'static str>| {
        crate::context_tree::keep(
            context,
            Observed {
                subagent: context,
                items: ["first", "middle", "last"]
                    .into_iter()
                    .map(|id| (item_id(id), id))
                    .collect(),
                memory: memory.clone(),
                ..Observed::new(target)
            }
            .view(widget::column::with_children(
                ["first", "middle", "last"]
                    .into_iter()
                    .map(|id| item(id, widget::Space::new().height(500).width(Length::Fill)))
                    .collect::<Vec<_>>(),
            )),
        )
    };
    let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, 400.0));
    let mut element = make(None);
    let mut tree = Tree::new(&element);
    for (context, bottom) in [(None, 500.0), (Some("child"), 300.0)] {
        element = make(context);
        tree.diff(element.as_widget_mut());
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        operated(&mut element, &mut tree, &node, &renderer, SetBottom(bottom));
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
    }
    let saved = |context: Option<&str>| {
        memory
            .0
            .borrow()
            .contexts
            .iter()
            .find(|c| c.subagent.as_deref() == context)
            .unwrap()
            .top
    };
    for context in [None, Some("child"), None, Some("child"), None] {
        element = make(context);
        tree.diff(element.as_widget_mut());
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let shown = operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            ReadTop::default(),
        );
        let expected = if context.is_none() { 600.0 } else { 800.0 };
        assert_eq!(
            shown.0,
            Some(expected),
            "{context:?} is shown where it was left"
        );
        assert_eq!(saved(None), Some(600.0), "after showing {context:?}");
        assert_eq!(
            saved(Some("child")),
            Some(800.0),
            "after showing {context:?}"
        );
    }
}

#[test]
fn pending_child_switch_and_current_find_preserve_their_own_native_reader_context() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 3,
    };
    let memory = Memory::default();
    let navigation = find_navigation::State::default();
    let make = |context: Option<&'static str>, pending, height| {
        Observed {
            subagent: context,
            items: ["first", "middle", "last"]
                .into_iter()
                .map(|id| (item_id(id), id))
                .collect(),
            memory: memory.clone(),
            pending,
            find: Some(navigation.guard()),
            ..Observed::new(target)
        }
        .view(widget::column::with_children(
            ["first", "middle", "last"]
                .into_iter()
                .map(|id| item(id, widget::Space::new().height(height).width(Length::Fill)))
                .collect::<Vec<_>>(),
        ))
    };
    let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, 400.0));
    let mut element = make(None, false, 500);
    let mut tree = Tree::new(&element);
    for (context, bottom) in [(None, 500.0), (Some("child"), 300.0)] {
        element = make(context, false, 500);
        tree.diff(element.as_widget_mut());
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        operated(&mut element, &mut tree, &node, &renderer, SetBottom(bottom));
    }
    assert!(
        !memory.restoration_pending(None, false, |id| id == "last"),
        "an unrelated cold tail cannot block the saved window"
    );
    assert!(memory.restoration_pending(None, false, |id| id == "middle"));
    // This is a context switch within a retained native Tree, not merely
    // restoration after creating a fresh Tree.
    element = make(None, true, 20);
    tree.diff(element.as_widget_mut());
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert_eq!(
        memory
            .0
            .borrow()
            .contexts
            .iter()
            .find(|c| c.subagent.is_none())
            .unwrap()
            .top,
        Some(600.0)
    );
    assert_eq!(
        memory
            .0
            .borrow()
            .contexts
            .iter()
            .find(|c| c.subagent.as_deref() == Some("child"))
            .unwrap()
            .top,
        Some(800.0)
    );
    element = make(None, false, 500);
    tree.diff(element.as_widget_mut());
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let actual = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        ReadTop::default(),
    );
    assert_eq!(actual.0, Some(600.0));
    drop(tree);
    memory.request_edge(None, Edge::End);
    let mut pending = make(None, true, 500);
    let mut tree = Tree::new(&pending);
    let node = pending
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let stale = navigation.document_epoch();
    navigation.changed_document();
    let apply = |document| ApplyFind {
        target,
        scope: TranscriptScope::default(),
        scroll: card_control_id(target.card, "chat-transcript"),
        location: LogicalLocation {
            offset: 200.0,
            exact: true,
            stage: 0,
            in_view: false,
            shape_pending: None,
            horizontal: vec![],
        },
        intent: navigation.guard(),
        document: Some(document),
    };
    pending
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut apply(stale));
    assert!(
        tree.state.downcast_ref::<ReaderState>().restore,
        "stale Find cannot replace the pending saved reader"
    );
    assert_eq!(memory.edge(None), Some(Edge::End));
    pending.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut apply(navigation.document_epoch()),
    );
    assert!(
        !tree.state.downcast_ref::<ReaderState>().restore,
        "an accepted current Find owns the new native position"
    );
    assert_eq!(
        memory.edge(None),
        None,
        "only a current accepted Find supersedes the pending edge"
    );
    let mut ready = make(None, false, 500);
    tree.diff(ready.as_widget_mut());
    let node = ready.as_widget_mut().layout(&mut tree, &renderer, &limits);
    let actual = operated(&mut ready, &mut tree, &node, &renderer, ReadTop::default());
    assert_eq!(
        actual.0,
        Some(900.0),
        "cold completion must not undo the accepted Find correction"
    );
}

#[test]
fn superseded_latest_refresh_keeps_native_find_and_overlap_without_waiting_for_unrelated_cold_rows()
{
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 3,
    };
    let navigation = find_navigation::State::default();
    let memory = Memory::default();
    let make = |context, ids: Vec<&'static str>, height, preparing| {
        Observed {
            subagent: context,
            items: ids.iter().map(|id| (item_id(id), *id)).collect(),
            memory: memory.clone(),
            preparing,
            find: Some(navigation.guard()),
            ..Observed::new(target)
        }
        .view(widget::column::with_children(
            ids.iter()
                .map(|id| item(id, widget::Space::new().height(height).width(Length::Fill)))
                .collect::<Vec<_>>(),
        ))
    };
    let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, 400.0));
    let old = vec!["first", "middle", "last"];
    let mut element = make(None, old.clone(), 500, HashSet::new());
    let mut tree = Tree::new(&element);
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    operated(&mut element, &mut tree, &node, &renderer, SetBottom(500.0));
    memory.preserve_refresh(42, 10);
    let document = navigation.document_epoch();
    navigation.changed_document();
    let apply = |document| ApplyFind {
        target,
        scope: TranscriptScope::default(),
        scroll: card_control_id(target.card, "chat-transcript"),
        location: LogicalLocation {
            offset: 200.0,
            exact: true,
            stage: 0,
            in_view: false,
            shape_pending: None,
            horizontal: vec![],
        },
        intent: navigation.guard(),
        document: Some(document),
    };
    element.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut apply(document),
    );
    let actual = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        ReadTop::default(),
    );
    assert_eq!(actual.0, Some(600.0), "stale Find cannot change reader");
    element.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut apply(navigation.document_epoch()),
    );
    let actual = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        ReadTop::default(),
    );
    assert_eq!(actual.0, Some(900.0), "current accepted native Find wins");
    memory.latest_source(Some(9), 11, false, false);
    assert!(
        !memory.preserve_arrived(None),
        "wrong refresh epoch cannot authorize replacement fallback"
    );
    memory.cancel_preserve(41);
    memory.latest_source(Some(10), 11, true, false);
    assert!(
        memory.preserve_arrived(None),
        "intermediate replacement also preserves reader"
    );
    memory.latest_source(None, 12, false, false);
    assert!(memory.preserve_arrived(None));
    assert!(!memory.preserve_arrived(Some("child")));
    element = make(Some("child"), old.clone(), 500, HashSet::new());
    tree.diff(element.as_widget_mut());
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    operated(&mut element, &mut tree, &node, &renderer, SetBottom(300.0));
    let replacement = vec![
        "replacement-first",
        "replacement-middle",
        "replacement-last",
    ];
    element = make(
        None,
        replacement.clone(),
        20,
        replacement.iter().copied().collect(),
    );
    tree.diff(element.as_widget_mut());
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(memory.preserve_arrived(None));
    assert_eq!(
        memory
            .0
            .borrow()
            .contexts
            .iter()
            .find(|context| context.subagent.is_none())
            .unwrap()
            .top,
        Some(900.0),
        "cold replacement cannot overwrite the accepted Find geometry"
    );
    element = make(None, replacement, 500, HashSet::from(["replacement-first"]));
    tree.diff(element.as_widget_mut());
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let actual = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        ReadTop::default(),
    );
    assert_eq!(
        actual.0,
        Some(900.0),
        "unrelated cold first row cannot block Ready replacement viewport"
    );
    assert!(
        !memory.preserve_arrived(None),
        "one arrived replacement consumes the bounded marker"
    );
    // With overlapping IDs, row anchoring takes precedence over numeric fallback.
    memory.clear();
    element = make(None, old.clone(), 500, HashSet::new());
    tree.diff(element.as_widget_mut());
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    operated(&mut element, &mut tree, &node, &renderer, SetBottom(500.0));
    memory.preserve_refresh(43, 11);
    memory.latest_source(Some(11), 12, false, false);
    element = make(
        None,
        vec!["prefix", "first", "middle", "last"],
        500,
        HashSet::new(),
    );
    tree.diff(element.as_widget_mut());
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let actual = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        ReadTop::default(),
    );
    assert_eq!(
        actual.0,
        Some(1100.0),
        "surviving row moves by prepend delta, not saved numeric top"
    );
    memory.preserve_refresh(44, 12);
    memory.cancel_preserve(44);
    memory.latest_source(Some(12), 13, false, false);
    assert!(
        !memory.preserve_arrived(None),
        "failed exact refresh cannot authorize later unrelated source"
    );
}

#[test]
fn cold_fitting_native_home_end_and_wheel_keep_explicit_context_intent() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 9,
    };
    let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, 400.0));
    for context in [None, Some("child")] {
        for (edge, wheel_cancels) in [(Edge::Start, false), (Edge::End, false), (Edge::End, true)] {
            let memory = Memory::default();
            let make = |pending, height| {
                Observed {
                    subagent: context,
                    items: ["first", "middle", "last"]
                        .into_iter()
                        .map(|id| (item_id(id), id))
                        .collect(),
                    memory: memory.clone(),
                    pending,
                    ..Observed::new(target)
                }
                .view(widget::column::with_children(
                    ["first", "middle", "last"]
                        .into_iter()
                        .map(|id| item(id, widget::Space::new().height(height).width(Length::Fill)))
                        .collect::<Vec<_>>(),
                ))
            };
            {
                let mut element = make(false, 500);
                let mut tree = Tree::new(&element);
                let node = element
                    .as_widget_mut()
                    .layout(&mut tree, &renderer, &limits);
                operated(&mut element, &mut tree, &node, &renderer, SetBottom(500.0));
            }
            memory.request_edge(context, edge);
            let mut pending = make(true, 20);
            let mut tree = Tree::new(&pending);
            let node = pending
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            let mut snap = operation::scrollable::snap_to::<()>(
                card_control_id(target.card, "chat-transcript"),
                iced::widget::scrollable::RelativeOffset {
                    x: None,
                    y: Some(if edge == Edge::Start { 1.0 } else { 0.0 }),
                },
            );
            let before = operated(
                &mut pending,
                &mut tree,
                &node,
                &renderer,
                ReadTop::default(),
            );
            pending
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut snap);
            let after = operated(
                &mut pending,
                &mut tree,
                &node,
                &renderer,
                ReadTop::default(),
            );
            assert_eq!(
                (before.0, after.0),
                (Some(0.0), Some(0.0)),
                "fitting native operation has no translation change"
            );
            assert_eq!(memory.edge(context), Some(edge));
            assert!(tree.state.downcast_ref::<ReaderState>().revealing);
            if wheel_cancels {
                pending.as_widget_mut().update(
                    &mut tree,
                    &Event::Mouse(mouse::Event::WheelScrolled {
                        delta: mouse::ScrollDelta::Lines { x: 0.0, y: 1.0 },
                    }),
                    Layout::new(&node),
                    mouse::Cursor::Available(iced::Point::new(50.0, 50.0)),
                    &renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut Shell::new(&mut vec![]),
                    &Rectangle::with_size(Size::new(720.0, 400.0)),
                );
                assert_eq!(
                    memory.edge(context),
                    None,
                    "a later deliberate native wheel supersedes the pending edge"
                );
            }
            if !wheel_cancels {
                let mut fitting_ready = make(false, 20);
                tree.diff(fitting_ready.as_widget_mut());
                fitting_ready
                    .as_widget_mut()
                    .layout(&mut tree, &renderer, &limits);
                assert_eq!(
                    memory.edge(context),
                    Some(edge),
                    "authoritative fitting child/parent Ready keeps either explicit edge through later growth"
                );
            }
            let mut ready = make(false, 500);
            tree.diff(ready.as_widget_mut());
            let node = ready.as_widget_mut().layout(&mut tree, &renderer, &limits);
            let actual = operated(&mut ready, &mut tree, &node, &renderer, ReadTop::default());
            assert_eq!(
                actual.0,
                Some(if wheel_cancels {
                    600.0
                } else if edge == Edge::Start {
                    0.0
                } else {
                    1100.0
                })
            );
            assert_eq!(memory.edge(context), None);
            memory.request_edge(context, Edge::End);
            let mut empty = Observed {
                subagent: context,
                memory: memory.clone(),
                ..Observed::new(target)
            }
            .view(widget::Space::new().height(0).width(Length::Fill));
            tree.diff(empty.as_widget_mut());
            empty.as_widget_mut().layout(&mut tree, &renderer, &limits);
            assert_eq!(
                memory.edge(context),
                None,
                "an authoritative truly empty transcript consumes the pending edge"
            );
            memory.request_edge(Some("child"), Edge::Start);
            memory.request_edge(None, Edge::End);
            assert_eq!(memory.edge(Some("child")), Some(Edge::Start));
            memory.clear();
            assert_eq!(memory.edge(Some("child")), None);
            assert_eq!(memory.edge(context), None);
        }
    }
}

#[test]
fn queued_edge_operation_refuses_new_generation_and_source_document() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 2,
    };
    let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, 400.0));
    for changed_generation in [false, true] {
        let navigation = find_navigation::State::default();
        let mut queued = ApplyEdge {
            target,
            scope: TranscriptScope::default(),
            edge: Edge::Start,
            intent: navigation.guard(),
            document: navigation.document_epoch(),
        };
        let current = if changed_generation {
            Target {
                generation: target.generation + 1,
                ..target
            }
        } else {
            navigation.changed_document();
            target
        };
        let mut element = Observed {
            items: vec![(item_id("body"), "body")],
            ..Observed::new(current)
        }
        .view(item(
            "body",
            widget::Space::new().height(2000).width(Length::Fill),
        ));
        let mut tree = Tree::new(&element);
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        operated(&mut element, &mut tree, &node, &renderer, SetBottom(500.0));
        let before = operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            ReadTop::default(),
        );
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut queued);
        let after = operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            ReadTop::default(),
        );
        assert_eq!(before.0, Some(1100.0));
        assert_eq!(
            after.0, before.0,
            "a held typed edge task cannot scroll a newer target or source document"
        );
    }
}

fn native_logical_location(
    element: &mut Element<'_, Message>,
    tree: &mut Tree,
    node: &layout::Node,
    renderer: &cosmic::Renderer,
    target: Target,
    identity: u64,
    byte: usize,
) -> Option<LogicalLocation> {
    let result = Arc::new(Mutex::new(None));
    let sink = result.clone();
    let mut locate = operation::map(
        LocateLogical {
            target,
            scroll: card_control_id(target.card, "chat-transcript"),
            item: item_id("opaque-item"),
            identity,
            byte,
            content: None,
            viewport: None,
            sight: 0.0..0.0,
            found: None,
            frames: Vec::new(),
            pending: None,
            horizontal: Vec::new(),
            shape_pending: None,
            scope: TranscriptScope::default(),
        },
        move |location| {
            *sink.lock().unwrap() = location;
        },
    );
    element
        .as_widget_mut()
        .operate(tree, Layout::new(node), renderer, &mut locate);
    let _ = locate.finish();
    result.lock().unwrap().clone()
}

#[test]
fn find_geometry_and_corrections_stay_in_the_exact_mounted_transcript() {
    #[derive(Default)]
    struct Offsets(HashMap<Id, Vector>);
    impl Operation for Offsets {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn scrollable(
            &mut self,
            id: Option<&Id>,
            _: Rectangle,
            _: Rectangle,
            translation: Vector,
            _: &mut dyn operation::Scrollable,
        ) {
            if let Some(id) = id {
                self.0.insert(id.clone(), translation);
            }
        }
    }
    let renderer = crate::app::tests::headless_renderer();
    let wanted = Target {
        card: CardId::new(),
        generation: 1,
    };
    let neighbor = Target {
        card: CardId::new(),
        generation: 1,
    };
    let identity = selection::logical_identity("opaque-item", &[0, 0]);
    let byte = "wanted line\n".len() * 1500;
    let wanted_state = find_navigation::State::default();
    let neighbor_state = find_navigation::State::default();
    let neighbor_guard = neighbor_state.guard();
    let horizontal_id = block_id(neighbor, None, identity);
    let wanted_body = prose::code_text(
        Arc::from("wanted line\n".repeat(5000)),
        None,
        iced::Pixels(14.0),
        iced::Font::MONOSPACE,
        wanted,
        None,
        Some(selectable_prose::Logical::new(identity, 0)),
        None,
        None,
    );
    let owned_horizontal_id = block_id(wanted, None, identity);
    let wanted_body: Element<'_, Message> = widget::scrollable(widget::row::with_children(vec![
        widget::Space::new().width(1500).into(),
        wanted_body,
    ]))
    .direction(iced::widget::scrollable::Direction::Horizontal(
        design::scrollbar(),
    ))
    .id(owned_horizontal_id.clone())
    .width(Length::Fill)
    .into();
    let neighbor_body = widget::scrollable(widget::row::with_children(vec![
        widget::Space::new().width(3000).into(),
        selectable_prose::logical_text(
            vec![iced::widget::text::Span::new("neighbor glyph".to_owned())].into(),
            iced::Pixels(14.0),
            iced::Font::MONOSPACE,
            neighbor,
            None,
            selectable_prose::Logical::new(identity, byte),
        ),
    ]))
    .direction(iced::widget::scrollable::Direction::Horizontal(
        design::scrollbar(),
    ))
    .id(horizontal_id.clone());
    let pane = |body, target, guard| {
        widget::container(
            Observed {
                find: Some(guard),
                ..Observed::new(target)
            }
            .view(item("opaque-item", body)),
        )
        .width(400)
        .height(400)
        .into()
    };
    let mut element: Element<'_, Message> = widget::row::with_children(vec![
        pane(wanted_body, wanted, wanted_state.guard()),
        pane(neighbor_body.into(), neighbor, neighbor_guard.clone()),
    ])
    .into();
    let limits = layout::Limits::new(Size::ZERO, Size::new(800.0, 400.0));
    let mut tree = Tree::new(&element);
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let location = native_logical_location(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        wanted,
        identity,
        byte,
    )
    .expect("wanted actual transcript geometry");
    assert!(
        !location.exact && location.stage == 1,
        "an unrelated mounted exact glyph cannot replace the wanted virtual descriptor"
    );
    assert!(
        location
            .horizontal
            .iter()
            .all(|(id, _)| *id != horizontal_id),
        "neighbor reader IDs never enter the wanted result"
    );
    let before = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        Offsets::default(),
    );
    let mut defense = location.clone();
    defense.horizontal.push((horizontal_id.clone(), 1500.0));
    let mut apply = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        ApplyFind {
            target: wanted,
            scope: TranscriptScope::default(),
            scroll: card_control_id(wanted.card, "chat-transcript"),
            location: defense,
            intent: wanted_state.guard(),
            document: Some(wanted_state.document_epoch()),
        },
    );
    let after = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        Offsets::default(),
    );
    assert_ne!(
        before.0[&card_control_id(wanted.card, "chat-transcript")].y,
        after.0[&card_control_id(wanted.card, "chat-transcript")].y,
        "positive control changes the wanted native reader"
    );
    assert_eq!(
        before.0[&horizontal_id], after.0[&horizontal_id],
        "even a captured foreign reader ID cannot scroll a neighboring card"
    );
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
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
        &Rectangle::with_size(Size::new(800.0, 400.0)),
    );
    assert!(
        neighbor_guard.current(),
        "neighboring Find intent is unchanged"
    );
    assert!(
        !messages.iter().any(|message| matches!(message,
        Message::ChatUi(Action::Scrolled(target, _, _, Some(_))) if *target == neighbor)),
        "a correction cannot mark neighboring navigation as user input"
    );
    let mut own_marker = FindCorrection {
        target: Some(wanted),
        corrected: false,
    };
    let mut foreign_marker = FindCorrection {
        target: Some(neighbor),
        corrected: false,
    };
    <ApplyFind as Operation<()>>::custom(&mut apply, None, Rectangle::default(), &mut own_marker);
    <ApplyFind as Operation<()>>::custom(
        &mut apply,
        None,
        Rectangle::default(),
        &mut foreign_marker,
    );
    assert!(
        own_marker.corrected && !foreign_marker.corrected,
        "the pre-transcript correction marker is bound to its exact Target"
    );
    let stale_target = Target {
        generation: wanted.generation + 1,
        ..wanted
    };
    assert!(
        native_logical_location(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            stale_target,
            identity,
            byte
        )
        .is_none(),
        "a stale-generation tree supplies no coarse, virtual or exact Find geometry"
    );
    let mut stale = ApplyFind {
        target: stale_target,
        scope: TranscriptScope::default(),
        scroll: card_control_id(wanted.card, "chat-transcript"),
        location: LogicalLocation {
            offset: 0.0,
            ..location
        },
        intent: wanted_state.guard(),
        document: Some(wanted_state.document_epoch()),
    };
    let before = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        Offsets::default(),
    );
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut stale);
    let after = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        Offsets::default(),
    );
    assert_eq!(
        before.0, after.0,
        "a stale-generation operation cannot mutate native readers"
    );
    let mut marker = FindCorrection {
        target: Some(wanted),
        corrected: false,
    };
    <ApplyFind as Operation<()>>::custom(&mut stale, None, Rectangle::default(), &mut marker);
    assert!(
        !marker.corrected,
        "a stale-generation operation cannot mark a correction"
    );
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    use iced::futures::StreamExt;
    let mut task = iced::runtime::task::into_stream(find_anchor(
        stale_target,
        [item_id("opaque-item"), item_id("opaque-item")],
        wanted_state.guard(),
    ))
    .unwrap();
    let effect = executor.block_on(async {
        tokio::time::timeout(Duration::from_secs(1), task.next())
            .await
            .unwrap()
            .unwrap()
    });
    let iced::runtime::Action::Widget(mut coarse) = effect else {
        panic!("native anchor operation");
    };
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, coarse.as_mut());
    assert!(
        matches!(coarse.finish(), operation::Outcome::None),
        "a stale-generation coarse anchor cannot queue a scroll correction"
    );
    executor.shutdown_background();
    for (offset, horizontal) in [
        (f32::INFINITY, None),
        (f32::NEG_INFINITY, None),
        (f32::NAN, None),
        (0.0, Some(f32::INFINITY)),
        (0.0, Some(f32::NEG_INFINITY)),
        (0.0, Some(f32::NAN)),
    ] {
        let mut invalid = operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            ApplyFind {
                target: wanted,
                scope: TranscriptScope::default(),
                scroll: card_control_id(wanted.card, "chat-transcript"),
                location: LogicalLocation {
                    offset,
                    exact: false,
                    stage: 0,
                    in_view: false,
                    shape_pending: None,
                    horizontal: horizontal
                        .map(|x| vec![(owned_horizontal_id.clone(), x)])
                        .unwrap_or_default(),
                },
                intent: wanted_state.guard(),
                document: Some(wanted_state.document_epoch()),
            },
        );
        let rejected = operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            Offsets::default(),
        );
        assert_eq!(
            after.0, rejected.0,
            "nonfinite Find offsets cannot mutate a native reader"
        );
        let mut marker = FindCorrection {
            target: Some(wanted),
            corrected: false,
        };
        <ApplyFind as Operation<()>>::custom(&mut invalid, None, Rectangle::default(), &mut marker);
        assert!(!marker.corrected);
    }
}

#[test]
fn appended_flow_prefix_is_not_exact_find_geometry_before_redraw_requests_current_source() {
    fn paragraph(content: &markdown::Content) -> markdown::Text {
        let markdown::Item::Paragraph(text) = &content.items()[0] else {
            panic!("paragraph");
        };
        text.clone()
    }
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 1,
    };
    let identity = selection::logical_identity("opaque-item", &[0, 0]);
    let style = design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT).style;
    let mut content = markdown::Content::parse(&"prefix needle words ".repeat(300));
    let cache = flow_layout::Cache::default();
    let entry = cache.markdown_entry(identity, paragraph(&content), style);
    let make = |entry| {
        transcript(
            item(
                "opaque-item",
                selectable_prose::flow_source(
                    iced::Pixels(14.0),
                    iced::Font::default(),
                    target,
                    None,
                    selectable_prose::Logical::new(identity, 0),
                    entry,
                ),
            ),
            target,
            None,
            vec![],
            true,
            vec![],
        )
    };
    let limits = layout::Limits::new(Size::ZERO, Size::new(400.0, 400.0));
    let mut element = make(entry.clone());
    let mut tree = Tree::new(&element);
    let _ = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(
        cache.complete_fixture(),
        "initial real geometry fixture completed"
    );
    element = make(entry.clone());
    tree.diff(element.as_widget_mut());
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let ready = native_logical_location(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        target,
        identity,
        7,
    )
    .expect("actual transcript geometry");
    assert!(ready.exact && ready.shape_pending.is_none());
    content.push_str(" appended words reflow the current source");
    let current = cache.markdown_entry(identity, paragraph(&content), style);
    assert!(Rc::ptr_eq(&entry, &current));
    element = make(current.clone());
    tree.diff(element.as_widget_mut());
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    // No Redraw/update has requested the new revision. The old prefix glyph
    // is genuinely mounted, but it cannot finish the current Find intent.
    let pending = native_logical_location(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        target,
        identity,
        7,
    )
    .expect("actual transcript geometry");
    assert_eq!(
        pending.stage, 3,
        "old prefix glyph remains available for display"
    );
    assert!(
        pending.shape_pending.is_some() && !pending.exact,
        "pre-redraw old prefix geometry cannot certify the current source"
    );
    assert!(
        cache.complete_fixture(),
        "the current revision still needs a real request"
    );
    element = make(current);
    tree.diff(element.as_widget_mut());
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let exact = native_logical_location(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        target,
        identity,
        7,
    )
    .expect("actual transcript geometry");
    assert!(exact.exact && exact.shape_pending.is_none());
}

#[test]
fn queued_find_operations_check_live_intent_and_document_before_native_scroll() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 1,
    };
    let state = find_navigation::State::default();
    let guard = state.guard();
    let epoch = state.document_epoch();
    let location = LogicalLocation {
        offset: 600.0,
        exact: true,
        stage: 3,
        in_view: false,
        shape_pending: None,
        horizontal: Vec::new(),
    };
    let mut element = transcript(
        widget::Space::new().height(5000).width(Length::Fill),
        target,
        None,
        vec![],
        true,
        vec![],
    );
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(Size::ZERO, Size::new(400.0, 400.0));
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        ApplyFind {
            target,
            scope: TranscriptScope::default(),
            scroll: card_control_id(target.card, "chat-transcript"),
            location: location.clone(),
            intent: guard.clone(),
            document: Some(epoch),
        },
    );
    let before = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        ReadTop::default(),
    );
    assert!(
        before.0.is_some_and(|top| top > 0.0),
        "positive control actually changed native scroll"
    );
    state.changed_document();
    operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        ApplyFind {
            target,
            scope: TranscriptScope::default(),
            scroll: card_control_id(target.card, "chat-transcript"),
            location: LogicalLocation {
                offset: 0.0,
                ..location.clone()
            },
            intent: guard.clone(),
            document: Some(epoch),
        },
    );
    let after = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        ReadTop::default(),
    );
    assert_eq!(
        before.0, after.0,
        "document changed after task creation rejects actual mutation"
    );
    guard.cancel();
    operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        ApplyFind {
            target,
            scope: TranscriptScope::default(),
            scroll: card_control_id(target.card, "chat-transcript"),
            location: LogicalLocation {
                offset: 0.0,
                ..location
            },
            intent: guard,
            document: None,
        },
    );
    let after = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        ReadTop::default(),
    );
    assert_eq!(
        before.0, after.0,
        "even a coarse queued operation cannot override newer input"
    );
}

#[test]
fn find_corrections_preserve_their_intent_but_native_nested_wheels_cancel_it() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 1,
    };
    let limits = layout::Limits::new(Size::ZERO, Size::new(400.0, 400.0));
    let viewport = Rectangle::with_size(Size::new(400.0, 400.0));
    for nested in [false, true] {
        let state = find_navigation::State::default();
        let guard = state.guard();
        let content: Element<'_, Message> = if nested {
            widget::scrollable(widget::Space::new().height(10_000).width(400))
                .height(200)
                .into()
        } else {
            widget::Space::new().height(10_000).width(400).into()
        };
        let mut element = Observed {
            find: Some(guard.clone()),
            ..Observed::new(target)
        }
        .view(content);
        let mut tree = Tree::new(&element);
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            ApplyFind {
                target,
                scope: TranscriptScope::default(),
                scroll: card_control_id(target.card, "chat-transcript"),
                location: LogicalLocation {
                    offset: 600.0,
                    exact: true,
                    stage: 3,
                    in_view: false,
                    shape_pending: None,
                    horizontal: Vec::new(),
                },
                intent: guard.clone(),
                document: Some(state.document_epoch()),
            },
        );
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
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
        assert!(guard.current());
        assert!(
            !messages.iter().any(|message| matches!(
                message,
                Message::ChatUi(Action::Scrolled(_, _, _, Some(_)))
            )),
            "Find's own correction must not claim user input"
        );
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Lines { x: 0.0, y: -1.0 },
            }),
            Layout::new(&node),
            mouse::Cursor::Available(iced::Point::new(50.0, 50.0)),
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        assert!(
            !guard.current(),
            "a wheel cancels before either outer or nested reader consumes it"
        );
    }
}

#[test]
fn logical_find_realizes_a_distant_chunk_and_centers_its_mounted_glyph() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let identity = 9876;
    let line = "measured source line αβ\n";
    let source: Arc<str> = line.repeat(5000).into();
    let byte = line.len() * 1500;
    let text = prose::code_text(
        source,
        None,
        design::TEXT_BODY.into(),
        iced::Font::MONOSPACE,
        target,
        None,
        Some(selectable_prose::Logical::new(identity, 0)),
        None,
        None,
    );
    let mut cases = vec![(text, identity, byte)];
    let list = format!(
        "{}{}",
        "prefix\n\n".repeat(4),
        (0..10000)
            .map(|index| format!("- bullet {index} target\n"))
            .collect::<String>()
    );
    let table = format!(
        "{}| First | Second |\n| --- | --- |\n{}",
        "prefix\n\n".repeat(4),
        (0..10000)
            .map(|index| format!("| row {index} | target {index} |\n"))
            .collect::<String>()
    );
    for (source, path) in [
        (list, vec![0, 4, 9999, 0]),
        (table, vec![0, 4, 10000, 1, 0]),
    ] {
        let cached = CachedItem::new(
            &ItemContent::Text {
                text: source,
                thinking: false,
                phase: chat::Phase::Final,
            },
            crate::settings::SyntaxTheme::Auto,
        );
        let identity = selection::logical_identity(&format!("unbound-{}", cached.revision), &path);
        cases.push((
            prose::view(
                &cached,
                design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT),
                target,
                None,
            ),
            identity,
            0,
        ));
    }
    for (text, identity, byte) in cases {
        let before = virtualized::constructed_rows();
        let mut element = transcript(
            widget::column::with_children(vec![
                widget::Space::new().height(10000).into(),
                item("answer", text),
                widget::Space::new().height(10000).into(),
            ]),
            target,
            None,
            vec![],
            true,
            vec![],
        );
        let mut tree = Tree::new(&element);
        let viewport = Rectangle::with_size(Size::new(720.0, 400.0));
        let limits = layout::Limits::new(Size::ZERO, viewport.size());
        let mut node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            SetBottom(f32::MAX),
        );
        node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let mut exact = false;
        for _ in 0..6 {
            let found = Arc::new(std::sync::Mutex::new(None));
            let sink = found.clone();
            let mut locate = operation::map(
                LocateLogical {
                    target,
                    scroll: card_control_id(target.card, "chat-transcript"),
                    item: item_id("answer"),
                    identity,
                    byte,
                    content: None,
                    viewport: None,
                    sight: 0.0..0.0,
                    found: None,
                    frames: Vec::new(),
                    pending: None,
                    horizontal: Vec::new(),
                    shape_pending: None,
                    scope: TranscriptScope::default(),
                },
                move |location| {
                    *sink.lock().unwrap() = location;
                },
            );
            element
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut locate);
            let _ = locate.finish();
            let location = found
                .lock()
                .unwrap()
                .take()
                .expect("offscreen descriptors remain navigable");
            exact = location.exact;
            operated(
                &mut element,
                &mut tree,
                &node,
                &renderer,
                SetBottom(location.offset),
            );
            node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            if exact {
                break;
            }
        }
        assert!(
            exact,
            "estimate navigation converges to actual mounted glyph geometry"
        );
        struct Visible {
            scroll: Id,
            identity: u64,
            byte: usize,
            translation: Vector,
            pending: Option<Vector>,
            viewport: Option<Rectangle>,
            glyph: Option<Rectangle>,
        }
        impl Operation for Visible {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                let before = self.translation;
                if let Some(translation) = self.pending.take() {
                    self.translation += translation;
                }
                visit(self);
                self.translation = before;
            }
            fn scrollable(
                &mut self,
                id: Option<&Id>,
                viewport: Rectangle,
                _: Rectangle,
                translation: Vector,
                _: &mut dyn operation::Scrollable,
            ) {
                if id == Some(&self.scroll) {
                    self.viewport = Some(viewport);
                }
                self.pending = Some(translation);
            }
            fn custom(&mut self, _: Option<&Id>, bounds: Rectangle, state: &mut dyn std::any::Any) {
                if let Some(prose) = state.downcast_ref::<selectable_prose::State>()
                    && let Some(local) = prose.logical_byte_bounds(self.identity, self.byte)
                {
                    self.glyph = Some(Rectangle {
                        x: bounds.x + local.x - self.translation.x,
                        y: bounds.y + local.y - self.translation.y,
                        ..local
                    });
                }
            }
        }
        let visible = operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            Visible {
                scroll: card_control_id(target.card, "chat-transcript"),
                identity,
                byte,
                translation: Vector::ZERO,
                pending: None,
                viewport: None,
                glyph: None,
            },
        );
        let glyph = visible.glyph.expect("the requested chunk is mounted");
        let viewport = visible.viewport.unwrap();
        assert!(glyph.y >= viewport.y && glyph.y + glyph.height <= viewport.y + viewport.height);
        assert!(
            (glyph.y + glyph.height / 2.0 - viewport.y - viewport.height / 2.0).abs()
                <= glyph.height + 1.0,
            "mounted match glyph is centered: {glyph:?}, {viewport:?}"
        );
        assert!(
            virtualized::constructed_rows() - before < 1500,
            "staged navigation must not instantiate ten thousand hidden rows"
        );
    }
}

#[test]
fn native_geometry_updates_the_reader_without_echoing_a_model_message() {
    let renderer = crate::app::tests::headless_renderer();
    let observations: Observations = Default::default();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let make = |height| {
        Observed {
            observations: observations.clone(),
            ..Observed::new(target)
        }
        .view(widget::Space::new().height(height).width(Length::Fill))
    };
    let bounds = Rectangle::with_size(Size::new(400.0, 400.0));
    let limits = layout::Limits::new(Size::ZERO, bounds.size());
    let mut element = make(100.0);
    let mut tree = Tree::new(&element);
    let mut messages = Vec::new();
    for height in [100.0, 2000.0, 4000.0] {
        element = make(height);
        tree.diff(element.as_widget_mut());
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &bounds,
        );
        assert!(
            messages.is_empty(),
            "streamed geometry does not enqueue another model/view cycle"
        );
        let scroll = observations.borrow()[&None];
        assert_eq!(scroll.content(), height);
        assert!(
            scroll.at_bottom(),
            "the direct observation keeps authoritative native geometry"
        );
    }
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let now = iced::time::Instant::now();
    for event in [
        Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Lines { x: 0.0, y: 1.0 },
        }),
        Event::Window(iced::window::Event::RedrawRequested(now)),
        Event::Window(iced::window::Event::RedrawRequested(
            now + std::time::Duration::from_millis(40),
        )),
        Event::Window(iced::window::Event::RedrawRequested(
            now + std::time::Duration::from_millis(200),
        )),
    ] {
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(iced::Point::new(50.0, 50.0)),
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &bounds,
        );
    }
    // Leaving the end is told once across the whole smooth wheel glide, so the
    // window there can stop following the newest items without per-frame
    // model/view rebuilds.
    assert!(
        matches!(
            messages.as_slice(),
            [Message::ChatUi(Action::Scrolled(
                _,
                None,
                _,
                Some(view::Page::Earlier)
            ))]
        ),
        "leaving the end is reported once"
    );
    messages.clear();
    assert!(
        !observations.borrow()[&None].at_bottom(),
        "the real wheel moved away from the end"
    );
    let now = now + std::time::Duration::from_secs(1);
    for event in [
        Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Lines { x: 0.0, y: -1.0 },
        }),
        Event::Window(iced::window::Event::RedrawRequested(now)),
        Event::Window(iced::window::Event::RedrawRequested(
            now + std::time::Duration::from_millis(200),
        )),
    ] {
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(iced::Point::new(50.0, 50.0)),
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &bounds,
        );
    }
    assert!(
        messages.iter().any(|message| matches!(
            message,
            Message::ChatUi(Action::Scrolled(_, None, _, Some(_)))
        )),
        "wheel navigation toward the history edge still drives paging"
    );
}

#[test]
fn wheeling_out_of_failed_unfetched_history_reports_the_retry_visibility_change() {
    let renderer = crate::app::tests::headless_renderer();
    let observations: Observations = Default::default();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let history = crate::chat::HistoryExtent {
        unfetched: Some(60),
        ..Default::default()
    };
    let mut element = Observed {
        observations: observations.clone(),
        history: History {
            unloaded: view::Unloaded {
                before: 600.0,
                after: 0.0,
            },
            earlier_failure: Some(history),
            ..History::default()
        },
        ..Observed::new(target)
    }
    .view(widget::Space::new().height(1_400.0).width(Length::Fill));
    let bounds = Rectangle::with_size(Size::new(400.0, 400.0));
    let limits = layout::Limits::new(Size::ZERO, bounds.size());
    let mut tree = Tree::new(&element);
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    operated(&mut element, &mut tree, &node, &renderer, SetBottom(650.0));
    let mut report = |event, messages: &mut Vec<Message>| {
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(iced::Point::new(50.0, 50.0)),
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut Shell::new(messages),
            &bounds,
        );
    };
    report(
        Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        &mut Vec::new(),
    );
    assert_eq!(
        observations.borrow()[&None].unfetched_target(history),
        Some(view::Sought::Unfetched)
    );
    let mut messages = Vec::new();
    report(
        Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Pixels { x: 0.0, y: -100.0 },
        }),
        &mut messages,
    );
    assert!(matches!(
        messages.as_slice(),
        [Message::ChatUi(Action::HistoryViewportChanged(found))] if *found == target
    ));
    assert_eq!(observations.borrow()[&None].unfetched_target(history), None);
}

#[test]
fn a_replaced_history_window_wakes_deferred_navigation_once_without_a_scroll() {
    use iced::runtime::{UserInterface, user_interface::Cache};

    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let observations = Observations::default();
    let memory = Memory::default();
    let mut renderer = crate::app::tests::headless_renderer();
    let mut cache = Cache::new();
    for (presentation, awaiting_navigation, wakes) in
        [(1, false, false), (2, true, true), (2, true, false)]
    {
        let window_layout = view::HistoryLayout {
            presentation,
            extent: crate::chat::HistoryExtent {
                before: 200,
                ..Default::default()
            },
            pages: Pages::default(),
            boundaries: 0,
        };
        let view = Observed {
            observations: observations.clone(),
            memory: memory.clone(),
            history: History {
                window_layout: Some(window_layout),
                awaiting_navigation,
                ..History::default()
            },
            ..Observed::new(target)
        }
        .view(widget::Space::new().height(1_400.0).width(Length::Fill));
        let mut ui = UserInterface::build(view, Size::new(400.0, 400.0), cache, &mut renderer);
        let mut messages = Vec::new();
        let _ = ui.update(
            &[Event::Window(iced::window::Event::RedrawRequested(
                iced::time::Instant::now(),
            ))],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut iced::advanced::clipboard::Null,
            &mut messages,
        );
        assert_eq!(
            observations.borrow()[&None].history_layout(),
            Some(window_layout)
        );
        if wakes {
            assert!(matches!(
                messages.as_slice(),
                [Message::ChatUi(Action::HistoryViewportChanged(found))] if *found == target
            ));
        } else {
            assert!(messages.is_empty());
        }
        cache = ui.into_cache();
    }
}

#[test]
fn native_layout_reports_fitting_content_and_anchors_real_column_children() {
    use iced::advanced::renderer::Headless;
    let renderer = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(cosmic::Renderer::new(
            iced::Font::default(),
            iced::Pixels(14.0),
            Some("tiny-skia"),
        ))
        .unwrap();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let element = |entries: Vec<(&'static str, f32)>| {
        let anchors = entries
            .iter()
            .enumerate()
            .map(|(index, (id, _))| (index, *id))
            .collect();
        let children: Vec<Element<'static, Message>> = entries
            .into_iter()
            .map(|(_, height)| {
                widget::Space::new()
                    .width(Length::Fill)
                    .height(height)
                    .into()
            })
            .collect();
        transcript(
            widget::column::with_children(children).width(Length::Fill),
            target,
            None,
            anchors,
            true,
            Vec::new(),
        )
    };
    let bounds = Rectangle::new(iced::Point::ORIGIN, Size::new(400.0, 400.0));
    let limits = layout::Limits::new(Size::ZERO, bounds.size());
    let mut fitting = element(vec![("short", 100.0)]);
    let mut tree = Tree::new(fitting.as_widget());
    let node = fitting
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let mut messages = Vec::new();
    let event = Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
    fitting.as_widget_mut().update(
        &mut tree,
        &event,
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut messages),
        &bounds,
    );
    assert!(
        matches!(messages.as_slice(), [Message::ChatUi(Action::Scrolled(actual, None, scroll, None))]
        if *actual == target && *scroll == Scroll::new(0.0, 100.0, 400.0))
    );

    messages.clear();
    fitting.as_widget_mut().update(
        &mut tree,
        &event,
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut messages),
        &bounds,
    );
    assert!(
        messages.is_empty(),
        "unchanged geometry must not trigger automatic paging loops"
    );
    fitting.as_widget_mut().update(
        &mut tree,
        &Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Lines { x: 0.0, y: 1.0 },
        }),
        Layout::new(&node),
        mouse::Cursor::Available(iced::Point::new(50.0, 50.0)),
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut messages),
        &bounds,
    );
    assert!(
        matches!(
            messages.as_slice(),
            [Message::ChatUi(Action::Scrolled(_, None, _, Some(_)))]
        ),
        "a wheel gesture at a pinned edge must permit retry"
    );

    let mut initial = element(vec![("a", 500.0), ("b", 500.0), ("c", 1000.0)]);
    let mut tree = Tree::new(initial.as_widget());
    let node = initial
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    operated(&mut initial, &mut tree, &node, &renderer, SetBottom(1000.0));
    initial.as_widget_mut().update(
        &mut tree,
        &event,
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut messages),
        &bounds,
    );
    messages.clear();
    let mut updated = element(vec![
        ("older", 300.0),
        ("a", 500.0),
        ("b", 500.0),
        ("c", 1200.0),
    ]);
    tree.diff(updated.as_widget_mut());
    let node = updated
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let measured = operated(
        &mut updated,
        &mut tree,
        &node,
        &renderer,
        ReadTop::default(),
    );
    assert_eq!(measured.0, Some(900.0));
    messages.clear();
    updated.as_widget_mut().update(
        &mut tree,
        &event,
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut messages),
        &bounds,
    );
    assert!(
        matches!(messages.as_slice(), [Message::ChatUi(Action::Scrolled(_, None, scroll, None))]
        if *scroll == Scroll::new(900.0, 2500.0, 400.0))
    );

    // Equal-height replacement changes the offset through layout, not
    // through a gesture. Treating it as input bounces older pages to live.
    let mut replaced = element(vec![("d", 500.0), ("e", 500.0), ("f", 1500.0)]);
    tree.diff(replaced.as_widget_mut());
    let node = replaced
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    messages.clear();
    replaced.as_widget_mut().update(
        &mut tree,
        &event,
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut messages),
        &bounds,
    );
    assert!(
        matches!(messages.as_slice(), [Message::ChatUi(Action::Scrolled(_, None, scroll, None))]
        if *scroll == Scroll::new(2100.0, 2500.0, 400.0))
    );
    operated(
        &mut replaced,
        &mut tree,
        &node,
        &renderer,
        operation::scrollable::snap_to::<()>(
            card_control_id(target.card, "chat-transcript"),
            iced::widget::scrollable::RelativeOffset {
                x: None,
                y: Some(1.0),
            },
        ),
    );
    messages.clear();
    replaced.as_widget_mut().update(
        &mut tree,
        &event,
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut messages),
        &bounds,
    );
    assert!(
        matches!(messages.as_slice(), [Message::ChatUi(Action::Scrolled(_, None, scroll, Some(_)))]
        if *scroll == Scroll::new(0.0, 2500.0, 400.0)),
        "Home's external operation is input"
    );
    messages.clear();
    replaced.as_widget_mut().update(
        &mut tree,
        &event,
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut messages),
        &bounds,
    );
    assert!(messages.is_empty(), "input signal must be consumed once");
    replaced.as_widget_mut().update(
        &mut tree,
        &Event::Keyboard(iced::keyboard::Event::ModifiersChanged(
            iced::keyboard::Modifiers::SHIFT,
        )),
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut messages),
        &bounds,
    );
    // On macOS the window system has already converted Shift-wheel to X.
    #[cfg(target_os = "linux")]
    let delta = mouse::ScrollDelta::Lines { x: 0.0, y: 1.0 };
    #[cfg(target_os = "macos")]
    let delta = mouse::ScrollDelta::Lines { x: 1.0, y: 0.0 };
    replaced.as_widget_mut().update(
        &mut tree,
        &Event::Mouse(mouse::Event::WheelScrolled { delta }),
        Layout::new(&node),
        mouse::Cursor::Available(iced::Point::new(50.0, 50.0)),
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut messages),
        &bounds,
    );
    assert!(
        messages.is_empty(),
        "Shift-wheel remaps to horizontal input and must not page"
    );
}

#[test]
fn nested_output_consumes_wheel_without_paging_transcript() {
    use iced::advanced::renderer::Headless;
    let renderer = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(cosmic::Renderer::new(
            iced::Font::default(),
            iced::Pixels(14.0),
            Some("tiny-skia"),
        ))
        .unwrap();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let nested = tool_output(
        widget::scrollable(widget::Space::new().height(1000.0))
            .height(200.0)
            .width(Length::Fill)
            .anchor_bottom(),
    );
    let mut element = transcript(
        widget::column::with_children(vec![nested, widget::Space::new().height(1400.0).into()])
            .width(Length::Fill),
        target,
        None,
        vec![],
        true,
        Vec::new(),
    );
    let mut tree = Tree::new(element.as_widget());
    let bounds = Rectangle::new(iced::Point::ORIGIN, Size::new(400.0, 400.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, bounds.size()),
    );
    operated(&mut element, &mut tree, &node, &renderer, SetBottom(1200.0));
    let mut messages = Vec::new();
    let mut clipboard = iced::advanced::clipboard::Null;
    // Consume the deliberate outer navigation before wheeling its child.
    element.as_widget_mut().update(
        &mut tree,
        &Event::Mouse(mouse::Event::CursorMoved {
            position: iced::Point::new(50.0, 50.0),
        }),
        Layout::new(&node),
        mouse::Cursor::Available(iced::Point::new(50.0, 50.0)),
        &renderer,
        &mut clipboard,
        &mut Shell::new(&mut messages),
        &bounds,
    );
    messages.clear();
    element.as_widget_mut().update(
        &mut tree,
        &Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Lines { x: 0.0, y: 1.0 },
        }),
        Layout::new(&node),
        mouse::Cursor::Available(iced::Point::new(50.0, 50.0)),
        &renderer,
        &mut clipboard,
        &mut Shell::new(&mut messages),
        &bounds,
    );
    assert!(
        messages.is_empty(),
        "output scroll must not become outer pagination: {messages:?}"
    );
    let measured = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        ReadTop::default(),
    );
    assert_eq!(measured.0, Some(0.0));
    // The same upward gesture over plain transcript is a retry at its edge.
    element.as_widget_mut().update(
        &mut tree,
        &Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Lines { x: 0.0, y: 1.0 },
        }),
        Layout::new(&node),
        mouse::Cursor::Available(iced::Point::new(50.0, 300.0)),
        &renderer,
        &mut clipboard,
        &mut Shell::new(&mut messages),
        &bounds,
    );
    assert!(matches!(
        messages.as_slice(),
        [Message::ChatUi(Action::Scrolled(_, None, _, Some(_)))]
    ));
}

#[test]
fn wheel_navigation_respects_direction_and_nested_capture() {
    let top = Scroll::new(10.0, 1000.0, 400.0);
    assert!(navigation_input(Some(20.0), 10.0, top, Some(1.0), false, BOTH).is_some());
    assert!(navigation_input(Some(0.0), 10.0, top, Some(-1.0), false, BOTH).is_none());
    assert!(navigation_input(Some(10.0), 10.0, top, Some(1.0), true, BOTH).is_none());
    let bottom = Scroll::new(590.0, 1000.0, 400.0);
    assert!(navigation_input(Some(580.0), 590.0, bottom, Some(-1.0), false, BOTH).is_some());
    assert!(navigation_input(Some(600.0), 590.0, bottom, Some(1.0), false, BOTH).is_none());
    assert!(navigation_input(Some(590.0), 590.0, bottom, Some(-1.0), true, BOTH).is_none());
    assert!(navigation_input(Some(100.0), 200.0, bottom, None, false, BOTH).is_some());
    assert!(navigation_input(Some(10.0), 10.0, top, Some(0.0), false, BOTH).is_none());
}

/// The wheel notch that takes the reader off the transcript's newest end
/// is reported, even with no page to fetch, so the window there can stop
/// following a turn's new items out from under them. Notches further up
/// are only reading.
#[test]
fn the_notch_leaving_the_newest_end_is_reported() {
    let none = Pages {
        earlier: false,
        later: false,
    };
    let geometry = Scroll::new(0.0, 10_000.0, 800.0);
    let end = 9_200.0;
    let left = end - 400.0;
    assert!(geometry.at(end).at_bottom() && !geometry.at(left).at_bottom());
    assert_eq!(
        navigation_input(Some(end), left, geometry.at(left), Some(1.0), false, none),
        Some(view::Page::Earlier)
    );
    let further = left - 400.0;
    assert_eq!(
        navigation_input(
            Some(left),
            further,
            geometry.at(further),
            Some(1.0),
            false,
            none
        ),
        None
    );
}

fn kept(older_end: f32, newer_start: f32) -> Option<view::Kept> {
    Some(view::Kept {
        older_end,
        newer_start,
    })
}

/// The half a slide keeps is where its rows were drawn, not half the
/// height: a reader whose viewport reaches past it would lose rows they
/// see, so the page waits. Before the rows are drawn, only the edge asks
/// (#3102).
#[test]
fn prefetch_waits_until_the_viewport_is_inside_the_half_a_slide_keeps() {
    // A short older half: it ends 900 px down a 10000 px window.
    let short_half = |top: f32| Scroll::new(top, 10_000.0, 800.0).with_kept(kept(900.0, 850.0));
    assert!(short_half(50.0).prefetch_earlier());
    assert!(!short_half(600.0).prefetch_earlier());
    // A tall older half keeps more of the window, so the page goes sooner.
    let tall_half = |top: f32| Scroll::new(top, 10_000.0, 800.0).with_kept(kept(8_400.0, 8_000.0));
    assert!(tall_half(1_500.0).prefetch_earlier());
    let middle = tall_half(4_600.0);
    assert!(!middle.within_prefetch_reach());
    assert!(!middle.prefetch_earlier());
    assert!(!middle.prefetch_later());
    assert!(tall_half(1_600.0).within_prefetch_reach());
    assert!(tall_half(7_600.0).within_prefetch_reach());
    assert!(!tall_half(7_700.0).prefetch_later());
    assert!(tall_half(8_000.0).prefetch_later());
    let unmeasured = Scroll::new(1_500.0, 10_000.0, 800.0);
    assert!(!unmeasured.prefetch_earlier());
    assert!(Scroll::new(0.0, 10_000.0, 800.0).prefetch_earlier());

    let with_unloaded = |top| {
        Scroll::new(top, 18_000.0, 800.0)
            .with_unloaded(view::Unloaded {
                before: 4_000.0,
                after: 4_000.0,
            })
            .with_kept(kept(6_000.0, 12_000.0))
    };
    assert!(with_unloaded(4_200.0).within_prefetch_reach());
    assert!(with_unloaded(4_200.0).prefetch_earlier());
    assert!(with_unloaded(13_200.0).within_prefetch_reach());
    assert!(with_unloaded(13_200.0).prefetch_later());
    assert!(!with_unloaded(9_000.0).within_prefetch_reach());
}

/// An exchange draws its steps on one strip above its prose, whatever
/// their order, and a row holds every item it aliases. The kept halves end
/// at the nearest row holding an item of the other half, not at the middle
/// item's own row (#3102).
#[test]
fn the_kept_halves_end_at_the_rows_of_the_items_a_slide_drops() {
    let ids = ["prompt", "step-1", "prose", "step-2", "next-prompt"];
    let items: Vec<_> = ids
        .iter()
        .map(|id| (item_id(id), *id))
        .chain([(item_id("turn"), "turn")])
        .collect();
    let row = |id: &str, y: f32, height: f32| Row {
        id: id.to_owned(),
        bounds: Rectangle::new(iced::Point::new(0.0, y), Size::new(800.0, height)),
        placeholder: false,
    };
    let mut anchor = Anchor::default();
    anchor.contexts.push(Context {
        rows: vec![
            row("prompt", 0.0, 100.0),
            // Both steps share the strip, which is drawn above the prose.
            row("step-1", 100.0, 300.0),
            row("step-2", 100.0, 300.0),
            row("prose", 400.0, 500.0),
            row("next-prompt", 900.0, 100.0),
            // A turn's own row spans every item, and is not one of them.
            row("turn", 0.0, 900.0),
        ],
        ..Context::default()
    });
    // The middle item is the prose: an earlier page drops step-2, drawn
    // above it, and a later page drops step-1, drawn on the same strip.
    let kept = anchor
        .kept(None, &items, Pivot { index: 2, items: 5 })
        .expect("rows on both sides of the middle item");
    assert_eq!(kept.older_end, 100.0);
    assert_eq!(kept.newer_start, 400.0);
    // Nothing is drawn yet for another transcript.
    assert!(
        anchor
            .kept(Some("child"), &items, Pivot { index: 2, items: 5 })
            .is_none()
    );
    // A held thumb asks only at the edge: a page landing mid-drag would
    // move the view under it.
    anchor.held = true;
    assert!(
        anchor
            .kept(None, &items, Pivot { index: 2, items: 5 })
            .is_none()
    );
}

/// A wheel near a loaded edge asks once for the page there, and only when
/// there is one: reading the newest messages of a live conversation sends
/// nothing to the model. Turning back, or a window that moved, asks again
/// (#3102).
#[test]
fn wheel_prefetch_asks_once_and_only_for_a_page_that_exists() {
    let at = |top: f32| Scroll::new(top, 10_000.0, 800.0).with_kept(kept(5_000.0, 5_000.0));
    let live = Pages {
        earlier: true,
        later: false,
    };
    assert_eq!(
        navigation_input(Some(8_540.0), 8_600.0, at(8_600.0), Some(-1.0), false, live),
        None
    );
    let mut anchor = Anchor::default();
    let ask = |anchor: &mut Anchor, from: f32, to: f32, pivot: &str| {
        let direction = navigation_input(
            Some(from),
            to,
            at(to),
            Some(if to < from { 1.0 } else { -1.0 }),
            false,
            live,
        );
        anchor.ahead_once(direction, true, at(to), Some(pivot))
    };
    assert_eq!(
        ask(&mut anchor, 660.0, 600.0, "a"),
        Some(view::Page::Earlier)
    );
    assert_eq!(ask(&mut anchor, 600.0, 540.0, "a"), None);
    // The reader turns back, then heads for the edge again.
    assert_eq!(ask(&mut anchor, 540.0, 600.0, "a"), None);
    assert_eq!(
        ask(&mut anchor, 600.0, 540.0, "a"),
        Some(view::Page::Earlier)
    );
    // A page arrived: the window slides around another item.
    assert_eq!(
        ask(&mut anchor, 600.0, 540.0, "b"),
        Some(view::Page::Earlier)
    );
    // At the edge itself every notch is passed on, as before.
    let edge = Scroll::new(0.0, 10_000.0, 800.0);
    for _ in 0..2 {
        assert_eq!(
            anchor.ahead_once(Some(view::Page::Earlier), true, edge, Some("b")),
            Some(view::Page::Earlier)
        );
    }
}

/// Coming back to the end has the window follow the newest items again, so
/// each notch that leaves it is told, though no item arrived between them to
/// move the window's middle. How the reader came back makes no difference.
#[test]
fn leaving_the_end_again_is_told_again() {
    let at = |top: f32| Scroll::new(top, 10_000.0, 800.0).with_kept(kept(5_000.0, 5_000.0));
    let live = Pages {
        earlier: true,
        later: false,
    };
    let (end, off) = (9_200.0, 9_140.0);
    assert!(at(end).at_bottom() && !at(off).at_bottom());
    let mut anchor = Anchor::default();
    let go = |anchor: &mut Anchor, from: f32, to: f32, wheel: Option<f32>| {
        let direction = navigation_input(Some(from), to, at(to), wheel, false, live);
        anchor.ahead_once(direction, wheel.is_some(), at(to), Some("a"))
    };
    // One notch back down, then End, which is no wheel.
    for back in [Some(-1.0), None] {
        assert_eq!(
            go(&mut anchor, end, off, Some(1.0)),
            Some(view::Page::Earlier)
        );
        assert_eq!(go(&mut anchor, off, end, back), Some(view::Page::Newer));
    }
    assert_eq!(
        go(&mut anchor, end, off, Some(1.0)),
        Some(view::Page::Earlier)
    );
    // Reading on from there is still told nothing.
    assert_eq!(go(&mut anchor, off, off - 60.0, Some(1.0)), None);
}

/// A wheel heading for a loaded edge asks for its page a couple of screens
/// ahead of it, so the page is there when the reader is; reading elsewhere
/// asks for nothing (#3102).
#[test]
fn wheel_toward_a_loaded_edge_fetches_ahead_of_the_reader() {
    let at = |top: f32| Scroll::new(top, 10_000.0, 800.0).with_kept(kept(5_000.0, 5_000.0));
    let near_top = at(600.0);
    assert!(!near_top.at_top() && near_top.prefetch_earlier());
    assert_eq!(
        navigation_input(Some(660.0), 600.0, near_top, Some(1.0), false, BOTH),
        Some(view::Page::Earlier)
    );
    // Wheeling away from that edge is reading.
    assert_eq!(
        navigation_input(Some(540.0), 600.0, near_top, Some(-1.0), false, BOTH),
        None
    );
    assert_eq!(
        navigation_input(Some(4_660.0), 4_600.0, at(4_600.0), Some(1.0), false, BOTH),
        None
    );
    assert_eq!(
        navigation_input(Some(8_540.0), 8_600.0, at(8_600.0), Some(-1.0), false, BOTH),
        Some(view::Page::Newer)
    );
}

#[test]
fn fitting_geometry_keeps_wheel_direction_without_inventing_input() {
    let fitting = Scroll::new(0.0, 200.0, 400.0);
    assert!(fitting.at_top() && fitting.at_bottom());
    assert_eq!(
        navigation_input(Some(0.0), 0.0, fitting, Some(1.0), false, BOTH),
        Some(view::Page::Earlier)
    );
    assert_eq!(
        navigation_input(Some(0.0), 0.0, fitting, Some(-1.0), false, BOTH),
        Some(view::Page::Newer)
    );
    for wheel in [None, Some(0.0)] {
        assert_eq!(
            navigation_input(Some(0.0), 0.0, fitting, wheel, false, BOTH),
            None
        );
    }
    assert_eq!(
        navigation_input(Some(0.0), 0.0, fitting, Some(-1.0), true, BOTH),
        None
    );
}

#[test]
fn thumb_touch_and_keyboard_moves_away_from_edges_do_not_page() {
    let top = Scroll::new(10.0, 1000.0, 400.0);
    assert!(navigation_input(Some(0.0), 10.0, top, None, false, BOTH).is_none());
    assert!(navigation_input(Some(20.0), 10.0, top, None, false, BOTH).is_some());
    let bottom = Scroll::new(590.0, 1000.0, 400.0);
    assert!(navigation_input(Some(600.0), 590.0, bottom, None, false, BOTH).is_none());
    assert!(navigation_input(Some(580.0), 590.0, bottom, None, false, BOTH).is_some());
}

#[test]
fn fitting_page_preserves_exchange_when_both_ends_grow() {
    let mut anchor = Anchor::default();
    anchor.layout(None, &rows(&[("short", 0.0, 300.0)]), geometry(300.0), None);
    let next = rows(&[
        ("older", 0.0, 500.0),
        ("short", 500.0, 300.0),
        ("newer", 800.0, 600.0),
    ]);
    assert_eq!(
        anchor.layout(None, &next, geometry(1400.0), Some(0.0)),
        Some(500.0)
    );
    assert_eq!(anchor.contexts[0].top, Some(500.0));
}

#[test]
fn simultaneous_prepend_and_streaming_append_preserve_visible_exchange() {
    let next = rows(&[
        ("older", 0.0, 300.0),
        ("a", 300.0, 500.0),
        ("b", 800.0, 500.0),
        ("c", 1300.0, 1200.0),
    ]);
    assert_eq!(
        reading().layout(None, &next, geometry(2500.0), Some(600.0)),
        Some(1200.0)
    );
}

#[test]
fn prepend_at_home_freezes_the_previous_first_exchange() {
    let mut anchor = reading();
    let next = rows(&[
        ("older", 0.0, 300.0),
        ("a", 300.0, 500.0),
        ("b", 800.0, 500.0),
        ("c", 1300.0, 1000.0),
    ]);
    assert_eq!(
        anchor.layout(None, &next, geometry(2300.0), Some(0.0)),
        Some(1600.0)
    );
    assert_eq!(
        anchor.layout(None, &next, geometry(2300.0), Some(300.0)),
        None
    );
}

#[test]
fn growth_above_and_front_eviction_preserve_surviving_rows() {
    let next = rows(&[
        ("a", 0.0, 800.0),
        ("b", 800.0, 500.0),
        ("c", 1300.0, 1000.0),
    ]);
    assert_eq!(
        reading().layout(None, &next, geometry(2300.0), Some(600.0)),
        Some(1000.0)
    );
    let next = rows(&[("b", 0.0, 500.0), ("c", 500.0, 1000.0)]);
    assert_eq!(
        reading().layout(None, &next, geometry(1500.0), Some(600.0)),
        Some(1000.0)
    );
    assert_eq!(
        reading().layout(None, &next, geometry(1500.0), Some(100.0)),
        Some(1100.0)
    );
}

#[test]
fn growing_row_above_the_painted_viewport_does_not_steal_the_anchor() {
    let mut anchor = Anchor::default();
    let previous = rows(&[
        ("preceding", 0.0, 100.0),
        ("reading", 100.0, 500.0),
        ("tail", 600.0, 1_000.0),
    ]);
    let geometry = geometry(1_600.0);
    anchor.layout(None, &previous, geometry, None);

    // The native viewport paints from 100.0. The logical top only overlaps
    // the preceding row by a quarter pixel, so the reading row anchors it.
    let next = rows(&[
        ("preceding", 0.0, 180.0),
        ("reading", 180.0, 500.0),
        ("tail", 680.0, 920.0),
    ]);
    assert_eq!(
        anchor.layout(None, &next, geometry, Some(99.75)),
        Some(1_020.25)
    );
    assert_eq!(anchor.contexts[0].top, Some(179.75));
}

#[test]
fn front_eviction_keeps_small_anchor_changes_and_wheel_input_until_they_add_up() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let element = |entries: &[(Option<&'static str>, f32)]| {
        let ids = entries
            .iter()
            .filter_map(|(id, _)| id.map(|id| (item_id(id), id)))
            .collect();
        let children = entries.iter().map(|&(id, height)| {
            let space = widget::Space::new().width(Length::Fill).height(height);
            match id {
                Some(id) => item(id, space),
                None => space.into(),
            }
        });
        transcript(
            widget::column::with_children(children),
            target,
            None,
            Vec::new(),
            false,
            ids,
        )
    };
    let viewport = Rectangle::with_size(Size::new(400.0, 400.0));
    let limits = layout::Limits::new(Size::ZERO, viewport.size());
    let mut pane = element(&[
        (Some("evicted"), 80.0),
        (Some("reading"), 500.0),
        (Some("tail"), 1_020.0),
    ]);
    let mut tree = Tree::new(&pane);
    let mut node = pane.as_widget_mut().layout(&mut tree, &renderer, &limits);
    operated(&mut pane, &mut tree, &node, &renderer, SetBottom(1_100.0));
    pane.as_widget_mut().layout(&mut tree, &renderer, &limits);

    // History space replaces the evicted row and its estimate is refined.
    // The streaming tail and new row balance it, keeping the total unchanged.
    let window = |gap| {
        element(&[
            (None, gap),
            (Some("reading"), 500.0),
            (Some("tail"), 1_020.0 - gap),
            (Some("arrived"), 80.0),
        ])
    };
    for shift in [0.25_f32, 0.5, 0.75, 1.0] {
        let gap = 80.0 - shift;
        pane = window(gap);
        tree.diff(pane.as_widget_mut());
        node = pane.as_widget_mut().layout(&mut tree, &renderer, &limits);
        assert_eq!(node.children()[0].size().height, 1_600.0);
        let reading = tree.state.downcast_ref::<ReaderState>().memory.0.borrow();
        let measured = reading.contexts[0]
            .rows
            .iter()
            .find(|row| row.id == "reading")
            .unwrap();
        assert_eq!(measured.bounds.y, gap);
        drop(reading);
        let logical = operated(
            &mut pane,
            &mut tree,
            &node,
            &renderer,
            ReadAnchorTop::default(),
        );
        let painted = operated(&mut pane, &mut tree, &node, &renderer, ReadTop::default());
        assert_eq!(logical.0, Some(100.0 - shift));
        assert_eq!(painted.0, logical.0.map(f32::round));
    }

    // This wheel movement is too small to move the painted position. The
    // next anchor correction must still account for the reader's movement.
    pane.as_widget_mut().update(
        &mut tree,
        &Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Pixels { x: 0.0, y: 0.25 },
        }),
        Layout::new(&node),
        mouse::Cursor::Available(iced::Point::new(50.0, 50.0)),
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut vec![]),
        &viewport,
    );
    let painted = operated(&mut pane, &mut tree, &node, &renderer, ReadTop::default());
    assert_eq!(painted.0, Some(99.0));

    pane = window(78.75);
    tree.diff(pane.as_widget_mut());
    let node = pane.as_widget_mut().layout(&mut tree, &renderer, &limits);
    let logical = operated(
        &mut pane,
        &mut tree,
        &node,
        &renderer,
        ReadAnchorTop::default(),
    );
    assert_eq!(logical.0, Some(98.5));

    let node = pane.as_widget_mut().layout(&mut tree, &renderer, &limits);
    let settled = operated(
        &mut pane,
        &mut tree,
        &node,
        &renderer,
        ReadAnchorTop::default(),
    );
    assert_eq!(
        settled.0, logical.0,
        "an unchanged layout keeps the corrected offset"
    );
}

#[test]
fn following_reader_stays_at_the_end_when_a_long_answer_window_slides() {
    // A streaming answer longer than one transcript window is presented
    // as parts. Parts outside the mounted range report their group's
    // placeholder bounds, so the first remembered row can be a later part
    // at the group's top.
    let mut anchor = Anchor::default();
    let parts = rows(&[
        ("part-9", 0.0, 9000.0),
        ("part-1", 0.0, 9000.0),
        ("part-24", 8600.0, 400.0),
    ]);
    anchor.layout(None, &parts, geometry(9000.0), None);
    assert_eq!(anchor.contexts[0].top, Some(8600.0));
    // The window evicts the first part. The later part is now measured
    // below its old placeholder, which is no history above the reader.
    let slid = rows(&[
        ("part-2", 0.0, 400.0),
        ("part-9", 2800.0, 400.0),
        ("part-25", 8500.0, 300.0),
    ]);
    assert_eq!(
        anchor.layout(None, &slid, geometry(8800.0), Some(8600.0)),
        None
    );
    assert_eq!(anchor.contexts[0].top, Some(8400.0));
}

#[test]
fn viewport_resize_and_live_end_use_the_current_native_offset() {
    let next = rows(&[
        ("a", 0.0, 500.0),
        ("b", 500.0, 500.0),
        ("c", 1000.0, 1200.0),
    ]);
    let mut resized = geometry(2200.0);
    resized.viewport = Size::new(300.0, 600.0);
    assert_eq!(
        reading().layout(None, &next, resized, Some(900.0)),
        Some(700.0)
    );
    assert_eq!(reading().layout(None, &next, resized, Some(1600.0)), None);
}

#[test]
fn shortened_exchange_clamps_its_internal_offset() {
    let next = rows(&[("a", 0.0, 500.0), ("b", 500.0, 50.0), ("c", 550.0, 1000.0)]);
    assert_eq!(
        reading().layout(None, &next, geometry(1550.0), Some(800.0)),
        Some(600.0)
    );
}

#[test]
fn separate_transcripts_restore_positions_and_have_deliberate_initial_edges() {
    let mut anchor = reading();
    let child = rows(&[("child", 0.0, 1600.0)]);
    assert_eq!(
        anchor.layout(Some("worker"), &child, geometry(1600.0), Some(600.0)),
        Some(1200.0)
    );
    let main = rows(&[
        ("a", 0.0, 500.0),
        ("b", 500.0, 500.0),
        ("c", 1000.0, 1200.0),
    ]);
    assert_eq!(
        anchor.layout(None, &main, geometry(2200.0), Some(300.0)),
        Some(1200.0)
    );
    assert_eq!(
        anchor.layout(Some("worker"), &child, geometry(1600.0), Some(600.0)),
        Some(900.0)
    );
}

#[test]
fn short_subagent_content_preserves_its_initial_top_when_it_grows() {
    let mut anchor = Anchor::default();
    let initial = rows(&[("child", 0.0, 100.0)]);
    assert_eq!(
        anchor.layout(Some("worker"), &initial, geometry(100.0), None),
        Some(0.0)
    );
    let grown = rows(&[("child", 0.0, 1600.0)]);
    assert_eq!(
        anchor.layout(Some("worker"), &grown, geometry(1600.0), Some(0.0)),
        Some(1200.0)
    );
    assert_eq!(
        anchor.layout(
            Some("worker"),
            &rows(&[("child", 0.0, 1800.0)]),
            geometry(1800.0),
            Some(1200.0)
        ),
        None,
        "End explicitly follows the live end after content becomes scrollable"
    );
}

#[test]
fn bounded_contexts_keep_main_even_after_many_workers() {
    let mut anchor = reading();
    let child = rows(&[("child", 0.0, 1600.0)]);
    for i in 0..64 {
        anchor.layout(
            Some(&format!("worker-{i}")),
            &child,
            geometry(1600.0),
            Some(600.0),
        );
    }
    assert_eq!(anchor.contexts.len(), 33);
    let main = rows(&[
        ("a", 0.0, 500.0),
        ("b", 500.0, 500.0),
        ("c", 1000.0, 1000.0),
    ]);
    assert_eq!(
        anchor.layout(None, &main, geometry(2000.0), Some(300.0)),
        Some(1000.0)
    );
}

#[test]
fn tool_output_without_message_anchors_preserves_reading_offset() {
    let mut anchor = Anchor::default();
    assert_eq!(anchor.layout(None, &[], geometry(2000.0), None), Some(0.0));
    assert_eq!(
        anchor.layout(None, &[], geometry(2200.0), Some(600.0)),
        Some(1200.0)
    );
    assert_eq!(
        anchor.layout(None, &[], geometry(2400.0), Some(1800.0)),
        None
    );
}

#[test]
fn rebuilt_named_anchors_match_the_active_widget_id_hash_map() {
    // This uses Iced's selected ID implementation, including its a11y
    // reexport, rather than an unused feature-gated copy of the type.
    let first = item_id("persisted-answer");
    let rebuilt = item_id("persisted-answer");
    assert_eq!(first, rebuilt);
    let mut anchors = std::collections::HashMap::new();
    anchors.insert(first, 300.0);
    assert_eq!(anchors.get(&rebuilt), Some(&300.0));
}

#[test]
fn regrouped_answer_and_tool_keep_their_measured_reading_position() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let element = |entries: Vec<(&'static str, f32)>, group| {
        let ids = entries.iter().map(|(id, _)| (item_id(id), *id)).collect();
        let children: Vec<Element<'static, Message>> = entries
            .into_iter()
            .map(|(id, height)| item(id, widget::Space::new().width(Length::Fill).height(height)))
            .collect();
        transcript(
            widget::container(widget::column::with_children(children)).id(Id::new(group)),
            target,
            None,
            Vec::new(),
            false,
            ids,
        )
    };
    let limits = layout::Limits::new(Size::ZERO, Size::new(400.0, 400.0));
    for top in [450.0, 850.0] {
        let mut initial = element(
            vec![("prompt", 300.0), ("answer", 500.0), ("tool", 600.0)],
            "old-group",
        );
        let mut tree = Tree::new(&initial);
        let node = initial
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        operated(
            &mut initial,
            &mut tree,
            &node,
            &renderer,
            SetBottom(1000.0 - top),
        );
        // A second layout captures the native reading position before the
        // prompt is evicted and the answer becomes the group's first row.
        initial
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let memory = tree.state.downcast_ref::<ReaderState>().memory.0.borrow();
        let context = &memory.contexts[0];
        assert_eq!(
            context
                .rows
                .iter()
                .find(|row| row.id == "answer")
                .map(|row| row.bounds.y),
            Some(300.0)
        );
        drop(memory);
        let mut next = element(
            vec![("answer", 500.0), ("tool", 600.0), ("newer", 1000.0)],
            "new-group",
        );
        tree.diff(next.as_widget_mut());
        let node = next.as_widget_mut().layout(&mut tree, &renderer, &limits);
        let actual = operated(&mut next, &mut tree, &node, &renderer, ReadTop::default());
        let memory = tree.state.downcast_ref::<ReaderState>().memory.0.borrow();
        let context = &memory.contexts[0];
        assert_eq!(
            actual.0,
            Some(top - 300.0),
            "rows={:?}, geometry={:?}, remembered={:?}",
            context
                .rows
                .iter()
                .map(|row| (&row.id, row.bounds))
                .collect::<Vec<_>>(),
            context.geometry,
            context.top
        );
    }
}

#[test]
fn forward_history_preserves_boundary_instead_of_following_new_page_end() {
    let mut anchor = Anchor::default();
    let previous = rows(&[("older", 0.0, 800.0), ("boundary", 800.0, 500.0)]);
    anchor.layout_measured(None, &previous, geometry(1300.0), None, false);
    let next = rows(&[("boundary", 0.0, 500.0), ("newer", 500.0, 1200.0)]);
    assert_eq!(
        anchor.layout_measured(None, &next, geometry(1700.0), Some(900.0), true),
        Some(1200.0)
    );
    assert_eq!(anchor.contexts[0].top, Some(100.0));
}

#[test]
fn backward_history_from_live_bottom_preserves_overlapping_exchange() {
    let mut anchor = Anchor::default();
    let previous = rows(&[("boundary", 0.0, 500.0), ("live", 500.0, 700.0)]);
    anchor.layout_measured(None, &previous, geometry(1200.0), None, true);
    let next = rows(&[("older", 0.0, 700.0), ("boundary", 700.0, 500.0)]);
    assert_eq!(
        anchor.layout_measured(None, &next, geometry(1200.0), Some(0.0), false),
        Some(100.0)
    );
    assert_eq!(anchor.contexts[0].top, Some(700.0));
}

#[test]
fn entirely_replaced_window_starts_at_its_newest_boundary() {
    assert_eq!(
        reading().layout(
            None,
            &rows(&[("older", 0.0, 900.0)]),
            geometry(900.0),
            Some(0.0)
        ),
        Some(0.0)
    );
}

/// The end carries a reader as far as the first line of an answer taller
/// than the pane and leaves them there to read it.
mod resting {
    use super::*;

    const FADE: f32 = crate::interaction::OVERFLOW_FADE;

    /// The reader's top once `entries` are laid out in `size`, `at` being
    /// where they scrolled since the last layout.
    fn lays_out(
        anchor: &mut Anchor,
        entries: &[(&str, f32, f32)],
        size: Geometry,
        at: Option<f32>,
        answer: Option<&str>,
    ) -> f32 {
        let history = History {
            answer: answer.map(Cow::Borrowed),
            ..History::default()
        };
        let laid_out = rows(entries);
        let placed = anchor.layout_following(
            None,
            &laid_out,
            &Names::default(),
            size,
            at,
            true,
            true,
            &history,
        );
        assert!(matches!(placed, Placement::Settled(_)));
        anchor.contexts[0].top.unwrap()
    }

    /// The question and an answer `height` tall, 1000 down.
    fn asked(height: f32) -> [(&'static str, f32, f32); 2] {
        [("work", 0.0, 1_000.0), ("answer", 1_000.0, height)]
    }

    fn grows(anchor: &mut Anchor, height: f32, at: Option<f32>) -> f32 {
        lays_out(
            anchor,
            &asked(height),
            geometry(1_000.0 + height),
            at,
            Some("answer"),
        )
    }

    #[test]
    fn an_answer_is_followed_until_its_first_line_would_leave() {
        let mut anchor = Anchor::default();
        assert_eq!(grows(&mut anchor, 100.0, None), 700.0);
        assert_eq!(grows(&mut anchor, 300.0, Some(700.0)), 900.0);
        assert!(anchor.contexts[0].resting().is_none());
        let rest = 1_000.0 - FADE;
        assert_eq!(grows(&mut anchor, 900.0, Some(900.0)), rest);
        assert_eq!(anchor.contexts[0].resting().unwrap().message, "answer");
        // They read on from there while the rest of it arrives.
        assert_eq!(grows(&mut anchor, 2_000.0, Some(rest)), rest);
        assert!(anchor.contexts[0].resting().is_some());
        assert_eq!(grows(&mut anchor, 2_000.0, Some(rest + 80.0)), rest + 80.0);
        assert!(anchor.contexts[0].resting().is_none());
    }

    #[test]
    fn one_who_was_away_follows_what_came_after_the_message_they_were_left_at() {
        let more = [
            ("work", 0.0, 1_000.0),
            ("answer", 1_000.0, 900.0),
            ("more", 1_900.0, 500.0),
            ("last", 2_400.0, 700.0),
        ];
        let rest = 1_000.0 - FADE;
        let left = || {
            let memory = Memory::default();
            assert_eq!(grows(&mut memory.0.borrow_mut(), 900.0, None), rest);
            memory
        };
        // In sight, the work after it leaves them to read.
        let memory = left();
        let worked = |memory: &Memory| {
            let mut anchor = memory.0.borrow_mut();
            lays_out(&mut anchor, &more[..3], geometry(2_400.0), Some(rest), None)
        };
        assert_eq!(worked(&memory), rest);
        assert_eq!(memory.resting().unwrap().message, "answer");
        // Out of sight it takes them along, to the end.
        let seen = |last: &str| Seen {
            last: last.into(),
            token: ChangeToken::of(&ItemContent::Text {
                text: last.into(),
                thinking: false,
                phase: chat::Phase::Final,
            }),
            later: 0,
        };
        memory.look_away(Some(seen("answer")));
        assert_eq!(worked(&memory), rest);
        // Gone again before it showed them anything, it is as they saw it.
        memory.look_away(Some(seen("more")));
        assert_eq!(memory.resting().unwrap().away.unwrap().last, "answer");
        memory.catch_up();
        // Not before the window holds the end, where it was held for them.
        {
            let mut anchor = memory.0.borrow_mut();
            anchor.layout_following(
                None,
                &rows(&more[..3]),
                &Names::default(),
                geometry(2_400.0),
                Some(rest),
                false,
                true,
                &History::default(),
            );
            assert_eq!(anchor.contexts[0].top, Some(rest));
        }
        assert_eq!(worked(&memory), 2_000.0);
        // Or to the next long message, where a second pass leaves them too.
        let memory = left();
        memory.catch_up();
        for at in [rest, 2_400.0 - FADE] {
            let mut anchor = memory.0.borrow_mut();
            let size = geometry(3_100.0);
            assert_eq!(
                lays_out(&mut anchor, &more, size, Some(at), Some("last")),
                2_400.0 - FADE
            );
        }
        assert_eq!(memory.resting().unwrap().message, "last");
        // Even one laid out below them before the window counted as newest.
        let memory = left();
        let size = geometry(3_100.0);
        lays_out(&mut memory.0.borrow_mut(), &more, size, Some(rest), None);
        memory.catch_up();
        assert_eq!(
            lays_out(
                &mut memory.0.borrow_mut(),
                &more,
                size,
                Some(rest),
                Some("last")
            ),
            2_400.0 - FADE
        );
    }

    #[test]
    fn one_who_goes_elsewhere_is_not_taken_along() {
        let left = || {
            let memory = Memory::default();
            grows(&mut memory.0.borrow_mut(), 900.0, None);
            memory.catch_up();
            assert!(memory.catching_up());
            memory
        };
        let memory = left();
        memory.0.borrow_mut().contexts[0].goes_elsewhere();
        assert!(!memory.catching_up());
        let more = [
            ("work", 0.0, 1_000.0),
            ("answer", 1_000.0, 900.0),
            ("last", 1_900.0, 700.0),
        ];
        let size = geometry(2_600.0);
        assert_eq!(
            lays_out(
                &mut memory.0.borrow_mut(),
                &more,
                size,
                Some(800.0),
                Some("last")
            ),
            800.0
        );
        let memory = left();
        memory.land(3, 0.0);
        assert!(!memory.catching_up());
        let memory = left();
        memory.request_edge(None, Edge::Start);
        assert!(!memory.catching_up());
    }

    #[test]
    fn an_answer_arrives_whatever_the_rows_before_it_are_estimated_at() {
        let mut anchor = Anchor::default();
        let work = [("work", 0.0, 3_000.0)];
        lays_out(&mut anchor, &work, geometry(3_000.0), None, None);
        // The transcript is shorter than it was, its answer included.
        assert_eq!(grows(&mut anchor, 900.0, Some(2_600.0)), 1_000.0 - FADE);
    }

    #[test]
    fn a_reader_who_goes_to_the_end_follows_it_from_there() {
        let mut anchor = Anchor::default();
        grows(&mut anchor, 300.0, None);
        let rest = grows(&mut anchor, 900.0, Some(900.0));
        assert!(rest < 1_500.0);
        assert_eq!(grows(&mut anchor, 1_000.0, Some(1_500.0)), 1_600.0);
        let mut anchor = Anchor::default();
        grows(&mut anchor, 900.0, None);
        assert_eq!(grows(&mut anchor, 900.0, Some(1_500.0)), 1_500.0);
        assert_eq!(grows(&mut anchor, 1_200.0, Some(1_500.0)), 1_800.0);
        // Even where the end was only a line past the place they rested at.
        let mut anchor = Anchor::default();
        let rest = grows(&mut anchor, 390.0, None);
        assert_eq!(rest, 1_000.0 - FADE);
        assert_eq!(grows(&mut anchor, 390.0, Some(990.0)), 990.0);
        assert_eq!(grows(&mut anchor, 450.0, Some(990.0)), 1_050.0);
    }

    #[test]
    fn a_long_answer_opens_at_its_first_line_and_a_short_one_at_its_end() {
        let rest = 1_000.0 - FADE;
        assert_eq!(grows(&mut Anchor::default(), 900.0, None), rest);
        assert_eq!(grows(&mut Anchor::default(), 200.0, None), 800.0);
        // One that came while the reader was elsewhere, all at once.
        let mut anchor = Anchor::default();
        let work = [("work", 0.0, 1_000.0)];
        lays_out(&mut anchor, &work, geometry(1_000.0), None, None);
        assert_eq!(grows(&mut anchor, 900.0, Some(600.0)), rest);
    }

    #[test]
    fn a_smaller_pane_keeps_the_end_in_view() {
        let mut anchor = Anchor::default();
        assert_eq!(grows(&mut anchor, 350.0, None), 950.0);
        let shorter = Geometry {
            viewport: Size::new(400.0, 300.0),
            content: Size::new(400.0, 1_350.0),
        };
        assert_eq!(
            lays_out(
                &mut anchor,
                &asked(350.0),
                shorter,
                Some(950.0),
                Some("answer")
            ),
            1_050.0
        );
        let narrower = Geometry {
            viewport: Size::new(300.0, 300.0),
            content: Size::new(300.0, 1_450.0),
        };
        assert_eq!(
            lays_out(
                &mut anchor,
                &asked(450.0),
                narrower,
                Some(1_050.0),
                Some("answer")
            ),
            1_150.0
        );
    }

    #[test]
    fn work_that_follows_an_answer_carries_the_reader_on() {
        let mut anchor = Anchor::default();
        grows(&mut anchor, 300.0, None);
        let next = [
            ("work", 0.0, 1_000.0),
            ("answer", 1_000.0, 300.0),
            ("more", 1_300.0, 400.0),
        ];
        assert_eq!(
            lays_out(&mut anchor, &next, geometry(1_700.0), Some(900.0), None),
            1_300.0
        );
    }

    #[test]
    fn an_answer_only_estimated_is_measured_before_the_reader_is_placed() {
        let mut anchor = Anchor::default();
        let laid_out = rows(&asked(900.0));
        let mut placeholders = Names::default();
        placeholders.insert("answer");
        let history = History {
            answer: Some(Cow::Borrowed("answer")),
            ..History::default()
        };
        let placed = anchor.layout_following(
            None,
            &laid_out,
            &placeholders,
            geometry(1_900.0),
            None,
            true,
            false,
            &history,
        );
        assert!(matches!(placed, Placement::Estimated(bottom) if bottom == 500.0 + FADE));
        assert_eq!(grows(&mut anchor, 1_200.0, None), 1_000.0 - FADE);
    }
}

/// A reader who moved into unloaded history lands on the item they asked
/// for once a window holds it, unless rows they still see place them. With
/// no such item, their distance into the conversation is kept rather than
/// sending them to its end (#3102).
#[test]
fn moving_into_unloaded_history_lands_where_the_reader_asked() {
    fn spaced(landing: Option<&str>) -> History<'_> {
        History {
            unloaded: view::Unloaded {
                before: 8_000.0,
                after: 0.0,
            },
            landing: landing.map(Cow::Borrowed),
            ..History::default()
        }
    }
    fn settle(
        anchor: &mut Anchor,
        rows: &[(&str, Rectangle)],
        top: Option<f32>,
        history: History<'_>,
    ) -> Option<f32> {
        match anchor.layout_following(
            None,
            rows,
            &Names::default(),
            geometry(10_000.0),
            top,
            false,
            true,
            &history,
        ) {
            Placement::Settled(pair) => pair.map(|(bottom, _)| bottom),
            Placement::Estimated(_) => unreachable!("a settling pass decides"),
        }
    }
    let window = rows(&[("a", 8_000.0, 1_000.0), ("b", 9_000.0, 1_000.0)]);
    let reader = |top| {
        let mut anchor = Anchor::default();
        settle(&mut anchor, &window, None, spaced(None));
        settle(&mut anchor, &window, Some(top), spaced(None));
        anchor
    };
    // The thumb took the reader to 4000, in the space; the window arrived.
    let mut anchor = reader(4_000.0);
    anchor.landing = Some(Landing {
        index: 40,
        at: 200.0,
    });
    let arrived = rows(&[("x", 3_000.0, 1_000.0), ("y", 4_000.0, 1_000.0)]);
    assert_eq!(
        settle(&mut anchor, &arrived, Some(4_000.0), spaced(Some("y"))),
        Some(9_600.0 - 3_800.0)
    );
    assert!(anchor.landing.is_none());

    // A row the reader still sees places them instead of the estimate.
    let mut anchor = reader(8_500.0);
    anchor.landing = Some(Landing {
        index: 40,
        at: 200.0,
    });
    let slid = rows(&[("y", 6_000.0, 1_000.0), ("a", 7_000.0, 1_000.0)]);
    assert_eq!(
        settle(&mut anchor, &slid, Some(8_500.0), spaced(Some("y"))),
        Some(9_600.0 - 7_500.0)
    );
    assert!(anchor.landing.is_none());

    // Nothing survives and nothing was asked for: keep the distance.
    let mut anchor = reader(4_000.0);
    settle(&mut anchor, &arrived, Some(4_000.0), spaced(None));
    assert_eq!(anchor.contexts[0].top, Some(4_000.0));

    // A page arrives below a reader who sees only the space. It held more
    // than the space it took was estimated at, and the rows below the
    // reader take that, not the space they see: they stay put.
    let mut anchor = reader(4_000.0);
    let prepended = rows(&[
        ("p", 7_500.0, 1_500.0),
        ("a", 9_000.0, 1_000.0),
        ("b", 10_000.0, 0.0),
    ]);
    settle(&mut anchor, &prepended, Some(4_000.0), spaced(None));
    assert_eq!(anchor.contexts[0].top, Some(4_000.0));
    // Once they see rows, the rows keep them still as the space changes.
    let mut anchor = reader(7_800.0);
    settle(&mut anchor, &prepended, Some(7_800.0), spaced(None));
    assert_eq!(anchor.contexts[0].top, Some(8_800.0));
}

/// A reader brought back goes to the rows they saw and as far down them,
/// though others they see now are still there, and once: where a window is
/// still on its way they stay until it has come.
#[test]
fn a_reader_brought_back_sees_the_rows_they_saw() {
    fn settle(
        memory: &Memory,
        rows: &[(&str, Rectangle)],
        top: Option<f32>,
        landing: Option<&str>,
    ) -> Option<f32> {
        let history = History {
            landing: landing.map(Cow::Borrowed),
            ..History::default()
        };
        match memory.0.borrow_mut().layout_following(
            None,
            rows,
            &Names::default(),
            geometry(4_000.0),
            top,
            true,
            true,
            &history,
        ) {
            Placement::Settled(pair) => pair.map(|(bottom, _)| bottom),
            Placement::Estimated(_) => unreachable!("a settling pass decides"),
        }
    }
    let top = |memory: &Memory| memory.0.borrow().contexts[0].top;
    let window = rows(&[
        ("a", 0.0, 1_000.0),
        ("b", 1_000.0, 1_000.0),
        ("c", 2_000.0, 2_000.0),
    ]);
    let memory = Memory::default();
    settle(&memory, &window, None, None);
    assert!(memory.reading(None).unwrap().at_end);
    settle(&memory, &window, Some(1_100.0), None);
    let mut reading = memory.reading(None).unwrap();
    assert!(!reading.at_end);
    assert_eq!(reading.rows().collect::<Vec<_>>(), [("b", -100.0)]);

    // They went on to where `c` is, and `a` has grown since.
    settle(&memory, &window, Some(2_500.0), None);
    memory.go_back(reading.clone());
    let grown = rows(&[
        ("a", 0.0, 1_300.0),
        ("b", 1_300.0, 1_000.0),
        ("c", 2_300.0, 1_700.0),
    ]);
    assert_eq!(
        settle(&memory, &grown, Some(2_500.0), None),
        Some(3_600.0 - 1_400.0)
    );
    assert_eq!(top(&memory), Some(1_400.0));
    settle(&memory, &grown, Some(2_000.0), None);
    assert_eq!(top(&memory), Some(2_000.0), "they are free to go on");

    // Of a window that is on its way, the rows they see now say nothing.
    reading.item = Some(ReadItem {
        id: "b".into(),
        index: 7,
        at: -100.0,
        known: None,
    });
    let away = rows(&[("x", 0.0, 2_000.0), ("y", 2_000.0, 2_000.0)]);
    settle(&memory, &away, Some(500.0), None);
    memory.go_back(reading.clone());
    memory.land(7, -100.0);
    assert_eq!(memory.returning(), Some((7, -100.0)));
    settle(&memory, &away, Some(500.0), None);
    assert_eq!(top(&memory), Some(500.0));
    settle(&memory, &window, Some(500.0), Some("b"));
    assert_eq!(top(&memory), Some(1_100.0));
    assert_eq!(memory.returning(), None);
    assert_eq!(memory.landing(), None);

    // A row they go to themselves needn't be one they saw.
    memory.go_to("c", 24.0);
    settle(&memory, &window, Some(1_100.0), None);
    assert_eq!(top(&memory), Some(1_976.0));
    assert_eq!(memory.offsets()["b"], -976.0);
    assert!(!memory.at_edge(Edge::Start) && !memory.at_edge(Edge::End));

    // Whatever else takes the reader somewhere goes before it.
    memory.go_back(reading.clone());
    memory.land(9, 0.0);
    assert_eq!(memory.returning(), None);
    memory.go_back(reading);
    memory.request_edge(None, Edge::Latest);
    assert_eq!(memory.returning(), None);
}

/// A reader brought back stays on the way to their place until it can hold
/// them: while a window that was asked for before can still take it away, and
/// while what is below it is too short for it, whose end they don't follow.
#[test]
fn a_reader_brought_back_is_held_until_their_place_is_there() {
    let lay = |memory: &Memory, laid: &[(&str, Rectangle)], height: f32, top: Option<f32>| {
        let mut anchor = memory.0.borrow_mut();
        anchor.layout(None, laid, geometry(height), top);
        anchor.contexts[0].top.unwrap()
    };
    let window = rows(&[("a", 0.0, 2_000.0), ("b", 2_000.0, 2_000.0)]);
    let memory = Memory::default();
    lay(&memory, &window, 4_000.0, None);
    lay(&memory, &window, 4_000.0, Some(3_000.0));
    let mut reading = memory.reading(None).unwrap();
    assert!(!reading.at_end);
    lay(&memory, &window, 4_000.0, Some(500.0));

    memory.go_back(reading.clone());
    let cold = rows(&[("a", 0.0, 600.0), ("b", 600.0, 400.0)]);
    memory.0.borrow_mut().unprepared = Some(1_000.0);
    assert_eq!(lay(&memory, &cold, 1_000.0, Some(500.0)), 600.0);
    assert!(memory.bound_for().is_some() && !memory.at_edge(Edge::End));
    assert_eq!(lay(&memory, &window, 4_000.0, Some(600.0)), 3_000.0);
    assert!(memory.bound_for().is_none());

    lay(&memory, &window, 4_000.0, Some(500.0));
    // What was folded meanwhile stays shorter, so its end is where they are.
    memory.0.borrow_mut().unprepared = None;
    memory.go_back(reading.clone());
    assert_eq!(lay(&memory, &cold, 1_000.0, Some(500.0)), 600.0);
    assert!(memory.bound_for().is_none());

    // The daemon can answer for each window before either arrives.
    lay(&memory, &window, 4_000.0, Some(500.0));
    reading.awaits = Some(Awaited::after(200));
    memory.go_back(reading);
    memory.window_came(200, false);
    assert_eq!(lay(&memory, &window, 4_000.0, Some(500.0)), 3_000.0);
    let away = rows(&[("x", 0.0, 4_000.0)]);
    let elsewhere = lay(&memory, &away, 4_000.0, Some(3_000.0));
    memory.window_came(36, true);
    assert!(memory.bound_for().is_some());
    memory.window_came(200, false);
    assert_eq!(lay(&memory, &window, 4_000.0, Some(elsewhere)), 3_000.0);
    assert!(memory.bound_for().is_none());

    // One gone to near the end comes as near as it can, and that is it.
    memory.go_to("b", -1_900.0);
    assert_eq!(lay(&memory, &window, 4_000.0, Some(3_000.0)), 3_600.0);
    assert!(memory.bound_for().is_none());
}

/// Where no measured row is in view, the one nearest the reader says where
/// they are: in the space for unloaded history, and once rows are prepared
/// anew while they scroll.
#[test]
fn a_reader_who_sees_no_row_is_still_somewhere() {
    let window = rows(&[("a", 2_000.0, 500.0), ("b", 2_500.0, 1_500.0)]);
    let memory = Memory::default();
    assert!(memory.reading(None).is_none());
    let lay = |top| {
        let mut anchor = memory.0.borrow_mut();
        anchor.layout(None, &window, geometry(4_000.0), top);
        anchor.contexts[0].top.unwrap()
    };
    let named = || {
        let reading = memory.reading(None).unwrap();
        assert!(reading.is_known());
        let rows = reading.rows();
        rows.map(|(id, at)| (id.to_owned(), at)).collect::<Vec<_>>()
    };
    lay(None);
    lay(Some(1_000.0));
    assert_eq!(named(), [("a".to_owned(), 1_000.0)]);

    lay(Some(2_600.0));
    memory.pass_unprepared(50.0);
    memory.pass_unprepared(50.0);
    assert_eq!(named(), [("b".to_owned(), -200.0)]);
    let reading = memory.reading(None).unwrap();
    lay(Some(2_000.0));
    memory.go_back(reading);
    assert_eq!(lay(Some(2_000.0)), 2_700.0);
    assert!(memory.bound_for().is_none());
}

/// Wherever the reader was to be brought back to, they stay where they scroll
/// to, also while the rows there are still being prepared.
#[test]
fn a_reader_who_scrolls_is_not_brought_back() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let memory = Memory::default();
    let make = |pending| {
        Observed {
            items: vec![(item_id("body"), "body")],
            memory: memory.clone(),
            pending,
            ..Observed::new(target)
        }
        .view(item(
            "body",
            widget::Space::new().height(2_000.0).width(Length::Fill),
        ))
    };
    let viewport = Rectangle::with_size(Size::new(400.0, 400.0));
    let limits = layout::Limits::new(Size::ZERO, viewport.size());
    let mut ready = make(false);
    let mut tree = Tree::new(&ready);
    let node = ready.as_widget_mut().layout(&mut tree, &renderer, &limits);
    operated(&mut ready, &mut tree, &node, &renderer, SetBottom(1_600.0));
    let place = memory.reading(None).unwrap();
    memory.go_back(place.clone());
    operated(&mut ready, &mut tree, &node, &renderer, SetBottom(800.0));
    assert!(memory.bound_for().is_none(), "an operation moved them");

    memory.go_back(place);
    let mut pending = make(true);
    let mut tree = Tree::new(&pending);
    let node = pending
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(tree.state.downcast_ref::<ReaderState>().revealing);
    pending.as_widget_mut().update(
        &mut tree,
        &Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Lines { x: 0.0, y: -1.0 },
        }),
        Layout::new(&node),
        mouse::Cursor::Available(iced::Point::new(50.0, 50.0)),
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut vec![]),
        &viewport,
    );
    assert!(memory.bound_for().is_none(), "a wheel moved them");
}

/// A list that comes over the top of the transcript, grows and goes covers
/// rows rather than moving them, except at the start, where there is nothing
/// to cover. One who follows the end stays there.
#[test]
fn a_list_over_the_transcript_leaves_its_rows_where_they_are() {
    // The list takes its height from the viewport, which begins under it.
    fn settle(memory: &Memory, covered: f32, top: Option<f32>) -> f32 {
        let mut next = geometry(4_000.0);
        next.viewport.height -= covered;
        let history = History {
            covered,
            ..History::default()
        };
        let window = rows(&[("a", 0.0, 1_000.0), ("b", 1_000.0, 3_000.0)]);
        memory.0.borrow_mut().layout_following(
            None,
            &window,
            &Names::default(),
            next,
            top,
            true,
            true,
            &history,
        );
        memory.0.borrow().contexts[0].top.unwrap()
    }
    // How far down the pane the reader sees the conversation's start.
    let place = |covered: f32, top: f32| covered - top;
    let memory = Memory::default();
    settle(&memory, 0.0, None);
    let read = settle(&memory, 0.0, Some(1_500.0));
    let reading = memory.reading(None).unwrap();
    for covered in [100.0, 260.0, 40.0, 0.0, 180.0] {
        let top = settle(&memory, covered, None);
        assert_eq!(place(covered, top), place(0.0, read), "{covered}");
    }
    // Going back to what was read before the list came puts it back there.
    settle(&memory, 180.0, Some(3_000.0));
    memory.go_back(reading);
    assert_eq!(settle(&memory, 0.0, None), read);

    // The first rows can be read under the list, and it goes from there.
    settle(&memory, 180.0, None);
    assert_eq!(settle(&memory, 180.0, Some(20.0)), 20.0);
    assert_eq!(settle(&memory, 0.0, None), 0.0);

    settle(&memory, 0.0, Some(3_600.0));
    assert_eq!(settle(&memory, 180.0, None), 4_000.0 - 220.0);
    assert_eq!(settle(&memory, 0.0, None), 3_600.0);
}

/// A reader taken to the conversation's start while its earliest history is
/// still on its way, as the top of the track or Home take them, stays at the
/// top as each page arrives, rather than with the rows they saw there (#3102).
#[test]
fn a_reader_sent_to_the_start_waits_there_for_its_pages() {
    fn settle(anchor: &mut Anchor, rows: &[(&str, Rectangle)], before: f32) -> Option<f32> {
        let history = History {
            unloaded: view::Unloaded { before, after: 0.0 },
            ..History::default()
        };
        match anchor.layout_following(
            None,
            rows,
            &Names::default(),
            geometry(10_000.0),
            None,
            false,
            true,
            &history,
        ) {
            Placement::Settled(pair) => pair.map(|(bottom, _)| bottom),
            Placement::Estimated(_) => unreachable!("a settling pass decides"),
        }
    }
    let travel = 10_000.0 - 400.0;
    let mut anchor = Anchor::default();
    settle(
        &mut anchor,
        &rows(&[("a", 8_000.0, 1_000.0), ("b", 9_000.0, 1_000.0)]),
        8_000.0,
    );
    let context = anchor.context_index(None);
    anchor.contexts[context].edge = Some(Edge::Start);
    // At the top of the space; the start is not loaded yet.
    assert_eq!(
        settle(
            &mut anchor,
            &rows(&[("a", 8_000.0, 1_000.0), ("b", 9_000.0, 1_000.0)]),
            8_000.0
        ),
        Some(travel)
    );
    assert_eq!(anchor.contexts[context].edge, Some(Edge::Start));
    // A page arrives above the rows the reader saw, and still is not the
    // start: they stay at the top rather than above the page.
    assert_eq!(
        settle(
            &mut anchor,
            &rows(&[("p", 4_000.0, 4_000.0), ("a", 8_000.0, 2_000.0)]),
            4_000.0
        ),
        Some(travel)
    );
    assert_eq!(anchor.contexts[context].edge, Some(Edge::Start));
    // The start arrives: the reader is on it, and the edge is spent.
    assert_eq!(
        settle(
            &mut anchor,
            &rows(&[("first", 0.0, 4_000.0), ("p", 4_000.0, 6_000.0)]),
            0.0
        ),
        Some(travel)
    );
    assert_eq!(anchor.contexts[context].top, Some(0.0));
    assert_eq!(anchor.contexts[context].edge, None);
}

#[test]
fn smooth_wheel_animates_across_frames_with_zero_idle_wakeups_and_zero_per_frame_model_messages() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let observations = Observations::default();
    let memory = Memory::default();
    let bounds = Rectangle::with_size(Size::new(720.0, 400.0));
    let limits = layout::Limits::new(Size::ZERO, bounds.size());
    let mut element = Observed {
        items: vec![(item_id("body"), "body")],
        observations: observations.clone(),
        memory,
        ..Observed::new(target)
    }
    .view(item(
        "body",
        widget::Space::new().height(2_000.0).width(Length::Fill),
    ));
    let mut tree = Tree::new(&element);
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    operated(&mut element, &mut tree, &node, &renderer, SetBottom(800.0));
    let t0 = iced::time::Instant::now() + std::time::Duration::from_secs(1);
    let cursor = mouse::Cursor::Available(iced::Point::new(50.0, 50.0));
    let mut messages = Vec::new();
    element.as_widget_mut().update(
        &mut tree,
        &Event::Window(iced::window::Event::RedrawRequested(t0)),
        Layout::new(&node),
        cursor,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut messages),
        &bounds,
    );
    messages.clear();

    // Send one wheel notch upward from mid-transcript (top 800 -> target 740).
    let mut shell = Shell::new(&mut messages);
    element.as_widget_mut().update(
        &mut tree,
        &Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Lines { x: 0.0, y: 1.0 },
        }),
        Layout::new(&node),
        cursor,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut shell,
        &bounds,
    );
    assert!(shell.is_event_captured());
    assert_eq!(
        shell.redraw_request(),
        iced::window::RedrawRequest::NextFrame
    );

    // Pump 16ms frames until settled: verify smooth progression, zero per-frame
    // model messages, and zero redraw requests once landed.
    let mut prev_top = 800.0_f32;
    let mut intermediate = 0usize;
    let mut settled_at = None;
    for step in 0..=15 {
        let now = t0 + std::time::Duration::from_millis(step * 16);
        let mut frame_messages = Vec::new();
        let mut shell = Shell::new(&mut frame_messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Window(iced::window::Event::RedrawRequested(now)),
            Layout::new(&node),
            cursor,
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut shell,
            &bounds,
        );
        let redraw_req = shell.redraw_request();
        assert!(
            frame_messages.is_empty(),
            "mid-transcript wheel animation must not emit per-frame model messages: {frame_messages:?}"
        );
        let read = operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            ReadAnchorTop::default(),
        );
        let top = read.0.unwrap();
        assert!(
            top <= prev_top + 1e-4,
            "monotonic upward: {top} > {prev_top}"
        );
        assert!(top >= 740.0 - 1e-4, "no overshoot past target: {top}");
        if top < 800.0 && top > 740.0 {
            intermediate += 1;
        }
        prev_top = top;
        if !read.2 {
            assert_eq!(top, 740.0);
            assert_eq!(
                redraw_req,
                iced::window::RedrawRequest::Wait,
                "final landing frame must not schedule another idle redraw"
            );
            settled_at = Some(step);
            break;
        }
        assert_eq!(redraw_req, iced::window::RedrawRequest::NextFrame);
    }
    assert!(
        intermediate >= 5,
        "expected smooth multi-frame glide, saw {intermediate} intermediate frames"
    );
    assert!(settled_at.is_some(), "wheel animation must settle");

    // Trackpad Pixels scroll cancels any in-flight wheel animation immediately.
    let mut dummy = Vec::new();
    element.as_widget_mut().update(
        &mut tree,
        &Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Lines { x: 0.0, y: 1.0 },
        }),
        Layout::new(&node),
        cursor,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut dummy),
        &bounds,
    );
    assert!(
        operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            ReadAnchorTop::default()
        )
        .2
    );
    element.as_widget_mut().update(
        &mut tree,
        &Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Pixels { x: 0.0, y: -15.0 },
        }),
        Layout::new(&node),
        cursor,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut dummy),
        &bounds,
    );
    let after_pixels = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        ReadAnchorTop::default(),
    );
    assert!(!after_pixels.2, "Pixels scroll must cancel wheel animation");
    assert_eq!(after_pixels.0, Some(755.0));
}

#[test]
fn transcript_anchor_shift_preserves_in_flight_wheel_animation() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let memory = Memory::default();
    let observations = Observations::default();
    let bounds = Rectangle::with_size(Size::new(720.0, 400.0));
    let limits = layout::Limits::new(Size::ZERO, bounds.size());
    let make = |tail_height: f32| {
        Observed {
            items: vec![(item_id("a"), "a"), (item_id("b"), "b")],
            observations: observations.clone(),
            memory: memory.clone(),
            ..Observed::new(target)
        }
        .view(
            widget::column::with_children(vec![
                item(
                    "a",
                    widget::Space::new().height(1_200.0).width(Length::Fill),
                ),
                item(
                    "b",
                    widget::Space::new().height(tail_height).width(Length::Fill),
                ),
            ])
            .width(Length::Fill),
        )
    };
    let mut element = make(800.0);
    let mut tree = Tree::new(&element);
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    operated(&mut element, &mut tree, &node, &renderer, SetBottom(800.0));
    let t0 = iced::time::Instant::now() + std::time::Duration::from_secs(1);
    let cursor = mouse::Cursor::Available(iced::Point::new(50.0, 50.0));
    for event in [
        Event::Window(iced::window::Event::RedrawRequested(t0)),
        Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Lines { x: 0.0, y: 1.0 },
        }),
        Event::Window(iced::window::Event::RedrawRequested(t0)),
        Event::Window(iced::window::Event::RedrawRequested(
            t0 + std::time::Duration::from_millis(40),
        )),
    ] {
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            cursor,
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut Shell::new(&mut Vec::new()),
            &bounds,
        );
    }
    let mid = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        ReadAnchorTop::default(),
    );
    let mid_top = mid.0.unwrap();
    assert!(mid.2, "wheel animation should still be in flight");
    assert!(mid_top > 740.0 && mid_top < 800.0);

    // Streaming growth below the reader increases total height by +200px,
    // triggering an anchor shift of bottom offset (+200px) while visual top
    // stays anchored at `mid_top`.
    let mut grown = make(1_000.0);
    tree.diff(grown.as_widget_mut());
    let grown_node = grown.as_widget_mut().layout(&mut tree, &renderer, &limits);
    let after_layout = operated(
        &mut grown,
        &mut tree,
        &grown_node,
        &renderer,
        ReadAnchorTop::default(),
    );
    assert!(
        after_layout.2,
        "layout anchor shift must preserve the in-flight wheel animation"
    );
    assert!(
        (after_layout.0.unwrap() - mid_top).abs() < 1e-3,
        "visual top stays anchored across tail growth"
    );
    assert!(
        (after_layout.1.unwrap() - 740.0).abs() < 1e-3,
        "animation target shifts with the anchor so it still lands at top 740.0"
    );

    // Completing the animation lands smoothly at visual top 740.0.
    grown.as_widget_mut().update(
        &mut tree,
        &Event::Window(iced::window::Event::RedrawRequested(
            t0 + std::time::Duration::from_millis(200),
        )),
        Layout::new(&grown_node),
        cursor,
        &renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Shell::new(&mut Vec::new()),
        &bounds,
    );
    let landed = operated(
        &mut grown,
        &mut tree,
        &grown_node,
        &renderer,
        ReadAnchorTop::default(),
    );
    assert!(!landed.2);
    assert!((landed.0.unwrap() - 740.0).abs() < 1e-3);
}

/// Scrolling onto a message still being prepared forgets the rows it left,
/// and must not hide the conversation as if it had never been read.
#[test]
fn moving_while_a_message_is_prepared_keeps_the_conversation_on_screen() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let memory = Memory::default();
    let make = |pending| {
        let ids = ["first", "middle", "last"];
        Observed {
            items: ids.iter().map(|id| (item_id(id), *id)).collect(),
            memory: memory.clone(),
            pending,
            ..Observed::new(target)
        }
        .view(widget::column::with_children(ids.map(|id| {
            item(id, widget::Space::new().height(500).width(Length::Fill))
        })))
    };
    let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, 400.0));
    assert!(memory.unread(None));
    let mut element = make(false);
    let mut tree = Tree::new(&element);
    drop(
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits),
    );
    assert!(!memory.unread(None));

    let mut element = make(true);
    tree.diff(element.as_widget_mut());
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    operated(&mut element, &mut tree, &node, &renderer, SetBottom(700.0));
    assert!(memory.0.borrow().contexts[0].rows.is_empty());
    drop(
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits),
    );
    assert!(!tree.state.downcast_ref::<ReaderState>().revealing);
}
