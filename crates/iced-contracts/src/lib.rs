//! Focused contracts against the UI's vendored iced core and graphics.

// Keep shared-cache artifacts tied to the checkout even outside the test harness.
const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

#[cfg(test)]
mod reconciliation {
    use iced::widget::{
        Id, Tree,
        tree::{NAMED, State, Tag},
    };
    use iced::{Layout, Widget, layout, mouse, renderer};
    use iced_core as iced;

    // These contracts reconcile state trees without creating or using a renderer.
    // An uninhabited renderer keeps that boundary explicit in debug and release.
    enum Renderer {}

    impl renderer::Renderer for Renderer {
        fn start_layer(&mut self, _: iced::Rectangle) {
            match *self {}
        }

        fn end_layer(&mut self) {
            match *self {}
        }

        fn start_transformation(&mut self, _: iced::Transformation) {
            match *self {}
        }

        fn end_transformation(&mut self) {
            match *self {}
        }

        fn fill_quad(&mut self, _: renderer::Quad, _: impl Into<iced::Background>) {
            match *self {}
        }

        fn reset(&mut self, _: iced::Rectangle) {
            match *self {}
        }

        fn allocate_image(
            &mut self,
            _: &iced::image::Handle,
            _: impl FnOnce(Result<iced::image::Allocation, iced::image::Error>) + Send + 'static,
        ) {
            match *self {}
        }
    }

    include!("../../../tests/support/iced_tree.rs");
}

/// A named widget rebuilt with a fresh numeric ID keeps the ID it already
/// published, so a queued native action still reaches the same control.
#[cfg(test)]
mod native_identity {
    use iced::widget::{
        Id, Tree, Widget,
        tree::{NAMED, State, Tag},
    };
    use iced::{Clipboard, Event, Layout, Length, Rectangle, Shell, Size, layout, mouse, renderer};
    use iced_accessibility::{A11yTree, IdEq, accesskit};
    use iced_core as iced;
    use std::marker::PhantomData;

    struct CacheReset;

    impl CacheReset {
        fn new() -> Self {
            NAMED.with(|named| named.borrow_mut().clear());
            Self
        }
    }

    impl Drop for CacheReset {
        fn drop(&mut self) {
            NAMED.with(|named| named.borrow_mut().clear());
        }
    }

    struct OriginalKind;
    struct ReplacementKind;

    struct ControlState(u32);

    /// A native-action-capable widget using the same numeric ID conversion
    /// and matching contract as the Winit backend and COSMIC buttons.
    struct Control<Kind> {
        id: Id,
        initial: u32,
        kind: PhantomData<Kind>,
    }

    impl<Kind> Control<Kind> {
        fn new(name: &str, initial: u32) -> Self {
            Self {
                id: Id::new(name.to_owned()),
                initial,
                kind: PhantomData,
            }
        }
    }

    impl<Kind: 'static> Widget<u32, (), ()> for Control<Kind> {
        fn size(&self) -> Size<Length> {
            Size::new(Length::Shrink, Length::Shrink)
        }

        fn layout(
            &mut self,
            _tree: &mut Tree,
            _renderer: &(),
            _limits: &layout::Limits,
        ) -> layout::Node {
            layout::Node::new(Size::new(80.0, 24.0))
        }

        fn draw(
            &self,
            _tree: &Tree,
            _renderer: &mut (),
            _theme: &(),
            _style: &renderer::Style,
            _layout: Layout<'_>,
            _cursor: mouse::Cursor,
            _viewport: &Rectangle,
        ) {
        }

        fn tag(&self) -> Tag {
            Tag::of::<(Kind, ControlState)>()
        }

        fn state(&self) -> State {
            State::new(ControlState(self.initial))
        }

        fn id(&self) -> Option<Id> {
            Some(self.id.clone())
        }

        fn set_id(&mut self, id: Id) {
            self.id = id;
        }

        fn a11y_nodes(
            &self,
            _layout: Layout<'_>,
            _tree: &Tree,
            _cursor: mouse::Cursor,
        ) -> A11yTree {
            let mut node = accesskit::Node::new(accesskit::Role::Button);
            node.add_action(accesskit::Action::Click);
            A11yTree::leaf(node, self.id.clone())
        }

        fn update(
            &mut self,
            tree: &mut Tree,
            event: &Event,
            _layout: Layout<'_>,
            _cursor: mouse::Cursor,
            _renderer: &(),
            _clipboard: &mut dyn Clipboard,
            shell: &mut Shell<'_, u32>,
            _viewport: &Rectangle,
        ) {
            if let Event::A11y(id, request) = event
                && IdEq::eq(id, &self.id)
                && request.action == accesskit::Action::Click
            {
                let count = &mut tree.state.downcast_mut::<ControlState>().0;
                *count += 1;
                shell.publish(*count);
                shell.capture_event();
            }
        }
    }

    fn published_id(control: &dyn Widget<u32, (), ()>, tree: &Tree) -> accesskit::NodeId {
        let layout = layout::Node::new(Size::new(80.0, 24.0));
        let nodes = control.a11y_nodes(Layout::new(&layout), tree, mouse::Cursor::Unavailable);
        assert_eq!(nodes.root().len(), 1);
        nodes.root()[0].id().clone().into()
    }

    fn click(
        control: &mut dyn Widget<u32, (), ()>,
        tree: &mut Tree,
        published: accesskit::NodeId,
    ) -> Vec<u32> {
        let request = accesskit::ActionRequest {
            action: accesskit::Action::Click,
            target_tree: accesskit::TreeId::ROOT,
            target_node: published,
            data: None,
        };
        // Exactly the native conversion: the request has only the numeric ID,
        // not the logical name used when the widget was originally built.
        let event = Event::A11y(Id::from(u128::from(request.target_node.0) as u64), request);
        let layout = layout::Node::new(Size::new(80.0, 24.0));
        let mut messages = Vec::new();
        control.update(
            tree,
            &event,
            Layout::new(&layout),
            mouse::Cursor::Unavailable,
            &(),
            &mut iced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &Rectangle::with_size(Size::new(80.0, 24.0)),
        );
        messages
    }

    #[test]
    fn named_rebuild_keeps_published_native_action_and_state() {
        let _reset = CacheReset::new();
        for extract in [false, true] {
            let original = Control::<OriginalKind>::new("same-control", 7);
            let mut tree = Tree::new(&original as &dyn Widget<u32, (), ()>);
            let published = published_id(&original, &tree);
            tree.state.downcast_mut::<ControlState>().0 = 41;
            if extract {
                NAMED.with(|named| *named.borrow_mut() = tree.take_all_named());
            }
            let mut rebuilt = Control::<OriginalKind>::new("same-control", 99);
            assert_ne!(published_id(&rebuilt, &tree), published);
            tree.diff(&mut rebuilt as &mut dyn Widget<u32, (), ()>);
            assert_eq!(tree.state.downcast_ref::<ControlState>().0, 41);
            // Before the fix the state survives, but this native numeric
            // request matches no current widget and publishes no message.
            assert_eq!(click(&mut rebuilt, &mut tree, published), vec![42]);
            assert_eq!(published_id(&rebuilt, &tree), published);
            assert_eq!(tree.state.downcast_ref::<ControlState>().0, 42);
            assert!(NAMED.with(|named| named.borrow().is_empty()));
        }
    }

    #[test]
    fn different_named_owner_does_not_inherit_native_action_or_state() {
        let _reset = CacheReset::new();
        let original = Control::<OriginalKind>::new("old-control", 7);
        let mut tree = Tree::new(&original as &dyn Widget<u32, (), ()>);
        let published = published_id(&original, &tree);
        NAMED.with(|named| *named.borrow_mut() = tree.take_all_named());
        let mut replacement = Control::<OriginalKind>::new("new-control", 99);
        tree.diff(&mut replacement as &mut dyn Widget<u32, (), ()>);
        assert_eq!(tree.state.downcast_ref::<ControlState>().0, 99);
        assert_ne!(published_id(&replacement, &tree), published);
        assert!(click(&mut replacement, &mut tree, published).is_empty());
        let current = published_id(&replacement, &tree);
        assert_eq!(click(&mut replacement, &mut tree, current), vec![100]);
    }

    #[test]
    fn different_widget_tag_does_not_inherit_same_named_native_action() {
        let _reset = CacheReset::new();
        let original = Control::<OriginalKind>::new("same-name", 7);
        let mut tree = Tree::new(&original as &dyn Widget<u32, (), ()>);
        let published = published_id(&original, &tree);
        NAMED.with(|named| *named.borrow_mut() = tree.take_all_named());
        let mut replacement = Control::<ReplacementKind>::new("same-name", 99);
        tree.diff(&mut replacement as &mut dyn Widget<u32, (), ()>);
        assert_eq!(tree.tag, Tag::of::<(ReplacementKind, ControlState)>());
        assert_eq!(tree.state.downcast_ref::<ControlState>().0, 99);
        assert_ne!(published_id(&replacement, &tree), published);
        assert!(click(&mut replacement, &mut tree, published).is_empty());
        let current = published_id(&replacement, &tree);
        assert_eq!(click(&mut replacement, &mut tree, current), vec![100]);
    }

    #[test]
    fn unmounted_named_owner_does_not_reuse_retired_native_action() {
        let _reset = CacheReset::new();
        let original = Control::<OriginalKind>::new("reused-name", 7);
        let mut original_tree = Tree::new(&original as &dyn Widget<u32, (), ()>);
        let retired = published_id(&original, &original_tree);
        NAMED.with(|named| *named.borrow_mut() = original_tree.take_all_named());
        drop(original_tree);
        let mut tree = Tree::empty();
        let mut replacement = Control::<OriginalKind>::new("reused-name", 99);
        tree.diff(&mut replacement as &mut dyn Widget<u32, (), ()>);
        assert_eq!(tree.state.downcast_ref::<ControlState>().0, 99);
        assert_ne!(published_id(&replacement, &tree), retired);
        assert!(click(&mut replacement, &mut tree, retired).is_empty());
        let current = published_id(&replacement, &tree);
        assert_eq!(click(&mut replacement, &mut tree, current), vec![100]);
    }
}

/// The renderer keeps a group's prepared glyphs while its paragraphs and
/// editors are the ones it last drew. One reshaped, edited or dropped since is
/// not. Cached text the group drew stays shaped while the group is kept.
#[cfg(test)]
mod drawn_identity {
    use iced_core::text::{self, Editor as _, Paragraph as _, editor};
    use iced_core::{Font, Pixels, Size, alignment};
    use iced_graphics::text::{Editor, Paragraph, cache};

    fn sample<Content>(content: Content) -> text::Text<Content> {
        text::Text {
            content,
            bounds: Size::new(200.0, 100.0),
            size: Pixels(14.0),
            line_height: text::LineHeight::default(),
            font: Font::DEFAULT,
            align_x: text::Alignment::Default,
            align_y: alignment::Vertical::Top,
            shaping: text::Shaping::Basic,
            wrapping: text::Wrapping::Word,
            ellipsize: text::Ellipsize::default(),
        }
    }

    fn paragraph(content: &str) -> Paragraph {
        Paragraph::with_text(sample(content))
    }

    /// Given other room and another limit at once, a rich paragraph that was
    /// only resized would keep the old limit.
    #[test]
    fn a_paragraph_is_shaped_again_for_another_line_limit() {
        let lines = |count| text::Ellipsize::End(text::EllipsizeHeightLimit::Lines(count));
        let shown = Paragraph::with_text(text::Text {
            ellipsize: lines(2),
            ..sample("Parser cache work")
        });
        let compared = |ellipsize| {
            shown.compare(text::Text {
                bounds: Size::new(80.0, 100.0),
                ellipsize,
                ..sample(())
            })
        };
        assert_eq!(compared(lines(2)), text::Difference::Bounds);
        assert_eq!(compared(lines(3)), text::Difference::Shape);
    }

    #[test]
    fn a_drawn_paragraph_stays_the_same_only_until_reshaped_or_dropped() {
        let mut current = paragraph("Parser cache work");
        let drawn = current.downgrade();
        assert!(current.downgrade().is_same_live(&drawn));
        assert!(
            !paragraph("Parser cache work")
                .downgrade()
                .is_same_live(&drawn)
        );

        // Reshaping while the last frame still refers to the paragraph must
        // not leave that frame's glyphs looking current.
        current.resize(Size::new(80.0, 100.0));
        assert!(!current.downgrade().is_same_live(&drawn));

        let reshaped = current.downgrade();
        drop(current);
        assert!(!reshaped.is_same_live(&reshaped.clone()));
    }

    #[test]
    fn a_drawn_editor_stays_the_same_only_until_edited_or_dropped() {
        let mut current = Editor::with_text("Parser cache work");
        let drawn = current.downgrade();
        assert!(current.downgrade().is_same_live(&drawn));
        assert!(
            !Editor::with_text("Parser cache work")
                .downgrade()
                .is_same_live(&drawn)
        );

        current.perform(editor::Action::Edit(editor::Edit::Insert('!')));
        assert!(!current.downgrade().is_same_live(&drawn));

        let edited = current.downgrade();
        drop(current);
        assert!(!edited.is_same_live(&edited.clone()));
    }

    #[test]
    fn kept_cached_text_survives_a_trim() {
        let mut font_system = iced_graphics::text::font_system()
            .write()
            .expect("Write font system");
        let mut cache = iced_graphics::text::Cache::new();
        let key = |content| cache::Key {
            content,
            size: 14.0,
            line_height: 18.0,
            font: Font::DEFAULT,
            bounds: Size::new(200.0, 100.0),
            shaping: text::Shaping::Basic,
            align_x: text::Alignment::Default,
        };

        let (kept, _) = cache.allocate(font_system.raw(), key("Kept"));
        let (dropped, _) = cache.allocate(font_system.raw(), key("Dropped"));
        cache.trim();

        cache.keep(kept);
        cache.trim();
        assert!(cache.get(&kept).is_some());
        assert!(cache.get(&dropped).is_none());

        cache.trim();
        assert!(cache.get(&kept).is_none());
    }
}

/// The renderer presents a layer stack again without preparing it while the
/// stack's revision holds, so the revision must change with anything drawn,
/// clipped or reset. The renderer reads it before merging, the only other
/// change it makes, so merging must leave it alone.
#[cfg(test)]
mod layer_revision {
    use iced_core::{Point, Rectangle, Size};
    use iced_graphics::layer::{self, Stack};

    #[derive(Debug, Default)]
    struct Layer {
        bounds: Rectangle,
        primitives: usize,
    }

    impl layer::Layer for Layer {
        fn with_bounds(bounds: Rectangle) -> Self {
            Self {
                bounds,
                primitives: 0,
            }
        }

        fn bounds(&self) -> Rectangle {
            self.bounds
        }

        fn flush(&mut self) {}

        fn resize(&mut self, bounds: Rectangle) {
            self.bounds = bounds;
        }

        fn reset(&mut self) {
            self.primitives = 0;
        }

        fn start(&self) -> usize {
            usize::from(self.primitives > 0)
        }

        fn end(&self) -> usize {
            usize::from(self.primitives > 0)
        }

        fn merge(&mut self, layer: &mut Self) {
            self.primitives += std::mem::take(&mut layer.primitives);
        }
    }

    fn draw(stack: &mut Stack<Layer>) {
        stack.current_mut().0.primitives += 1;
    }

    #[test]
    fn a_stack_revision_changes_only_when_its_layers_may_have() {
        let bounds = Rectangle::new(Point::ORIGIN, Size::new(8.0, 8.0));
        let mut stack = Stack::<Layer>::new();

        draw(&mut stack);
        stack.push_clip(bounds);
        draw(&mut stack);
        stack.pop_clip();

        let drawn = stack.revision();
        stack.merge();
        assert_eq!(stack.revision(), drawn, "merging is the renderer's own");

        draw(&mut stack);
        assert_ne!(stack.revision(), drawn, "drawing changes the layers");

        let drawn = stack.revision();
        stack.push_clip(bounds);
        assert_ne!(stack.revision(), drawn, "a clip adds a layer");

        let drawn = stack.revision();
        stack.reset(bounds);
        assert_ne!(stack.revision(), drawn, "a reset clears the layers");
    }
}

#[cfg(test)]
mod present_timing {
    use iced_graphics::present::{self, Stage};

    // A shell that does not trace frames never enables timing, and then
    // presenting reads no clock and reports nothing.
    #[test]
    fn untimed_until_enabled() {
        std::thread::spawn(|| {
            present::begin();
            present::lap(Stage::Acquire);
            present::layers(3);
            present::end();
            assert!(present::take().is_none());
        })
        .join()
        .unwrap();
    }

    // Each stage accumulates its laps, the layer count is kept, and a
    // presentation is reported once.
    #[test]
    fn reports_each_stage_once() {
        std::thread::spawn(|| {
            present::enable();
            present::begin();
            present::lap(Stage::Acquire);
            present::lap(Stage::Render);
            present::lap(Stage::Render);
            present::lap(Stage::Finish);
            present::layers(7);
            present::end();
            let timing = present::take().expect("a timed presentation");
            assert!(timing.total >= timing.acquire + timing.render + timing.finish);
            assert_eq!(timing.layers, Some(7));
            assert!(timing.cpu.is_some());
            assert!(present::take().is_none());

            // Laps outside a presentation are ignored.
            present::lap(Stage::Swap);
            assert!(present::take().is_none());
        })
        .join()
        .unwrap();
    }
}

#[cfg(test)]
mod subscription_events {
    //! The runtime's subscription tracker keeps every event for a listener
    //! whose stream waits on the runtime (#3644).

    use futures::channel::mpsc;
    use futures::executor::LocalPool;
    use futures::task::LocalSpawnExt;
    use iced_core::event::{self, Status};
    use iced_core::keyboard::{self, Key, Location, Modifiers, key};
    use iced_core::{Point, mouse, window};
    use iced_futures::subscription::{self, Event, Tracker};
    use std::time::{Duration, Instant};

    fn press(window: window::Id, index: usize) -> Event {
        Event::Interaction {
            window,
            event: event::Event::Keyboard(keyboard::Event::KeyPressed {
                key: Key::Character("a".into()),
                modified_key: Key::Character("a".into()),
                physical_key: key::Physical::Unidentified(key::NativeCode::Unidentified),
                location: Location::Standard,
                modifiers: Modifiers::empty(),
                text: Some(index.to_string().into()),
                repeat: false,
            }),
            status: Status::Ignored,
        }
    }

    fn redraw(window: window::Id, at: Instant) -> Event {
        Event::Interaction {
            window,
            event: event::Event::Window(window::Event::RedrawRequested(at)),
            status: Status::Ignored,
        }
    }

    fn cursor(window: window::Id, x: f32, status: Status) -> Event {
        Event::Interaction {
            window,
            event: event::Event::Mouse(mouse::Event::CursorMoved {
                position: Point::new(x, 0.0),
            }),
            status,
        }
    }

    /// A listener that forwards every event to a runtime that accepts one
    /// message at a time, as the shell's proxy does when it is full.
    struct Listener {
        tracker: Tracker,
        pool: LocalPool,
        messages: mpsc::Receiver<Event>,
    }

    impl Listener {
        fn new() -> Self {
            let (sender, messages) = mpsc::channel(0);
            let mut tracker = Tracker::new();
            let pool = LocalPool::new();
            let recipes = subscription::into_recipes(subscription::filter_map("listener", Some));

            for future in tracker.update(recipes.into_iter(), sender) {
                pool.spawner().spawn_local(future).unwrap();
            }

            Self {
                tracker,
                pool,
                messages,
            }
        }

        /// Runs the listener until it waits, without accepting anything.
        fn stall(&mut self) {
            self.pool.run_until_stalled();
        }

        /// Accepts messages until the listener has nothing more to send.
        fn drain(&mut self) -> Vec<Event> {
            let mut received = Vec::new();

            loop {
                self.pool.run_until_stalled();

                match self.messages.try_recv() {
                    Ok(message) => received.push(message),
                    Err(_) => return received,
                }
            }
        }
    }

    #[test]
    fn a_listener_waiting_on_the_runtime_loses_no_key() {
        let window = window::Id::unique();
        let start = Instant::now();
        let mut listener = Listener::new();

        listener.tracker.broadcast(press(window, 0));
        listener.stall();

        // The upstream tracker held 101 events here and dropped the rest.
        for index in 1..=300 {
            listener.tracker.broadcast(press(window, index));
            listener
                .tracker
                .broadcast(redraw(window, start + Duration::from_millis(index as u64)));
        }

        let keys: Vec<_> = listener
            .drain()
            .into_iter()
            .filter_map(|event| match event {
                Event::Interaction {
                    event: event::Event::Keyboard(keyboard::Event::KeyPressed { text, .. }),
                    ..
                } => text.map(|text| text.parse::<usize>().unwrap()),
                _ => None,
            })
            .collect();

        assert_eq!(keys, (0..=300).collect::<Vec<_>>());
    }

    #[test]
    fn redraws_and_cursor_moves_coalesce_only_across_each_other() {
        let window = window::Id::unique();
        let other = window::Id::unique();
        let start = Instant::now();
        let later = start + Duration::from_millis(16);
        let mut listener = Listener::new();

        listener.tracker.broadcast(press(window, 0));
        listener.stall();

        // A pointer moving during an animation alternates the two kinds.
        let queued = [
            cursor(window, 1.0, Status::Ignored),
            redraw(window, start),
            cursor(window, 2.0, Status::Ignored),
            redraw(other, start),
            cursor(window, 3.0, Status::Captured),
            redraw(window, later),
            press(window, 1),
            cursor(window, 4.0, Status::Captured),
            Event::SystemThemeChanged(iced_core::theme::Mode::Dark),
            Event::SystemThemeChanged(iced_core::theme::Mode::Dark),
        ];

        for event in queued {
            listener.tracker.broadcast(event);
        }

        assert_eq!(
            listener.drain(),
            [
                press(window, 0),
                cursor(window, 2.0, Status::Ignored),
                redraw(other, start),
                cursor(window, 3.0, Status::Captured),
                redraw(window, later),
                press(window, 1),
                cursor(window, 4.0, Status::Captured),
                Event::SystemThemeChanged(iced_core::theme::Mode::Dark),
                Event::SystemThemeChanged(iced_core::theme::Mode::Dark),
            ]
        );
    }
}

#[cfg(test)]
mod smooth_wheel_contracts {
    use iced_core::animation;
    use iced_core::widget::operation::{
        Scrollable,
        scrollable::{AbsoluteOffset, RelativeOffset},
    };
    use iced_core::{Point, Rectangle, Size};

    struct DummyScrollable {
        offset: AbsoluteOffset,
    }

    impl Scrollable for DummyScrollable {
        fn absolute_offset(&self, _: Rectangle, _: Rectangle) -> Option<AbsoluteOffset> {
            Some(self.offset)
        }

        fn snap_to(&mut self, offset: RelativeOffset<Option<f32>>) {
            if let Some(x) = offset.x {
                self.offset.x = x;
            }
            if let Some(y) = offset.y {
                self.offset.y = y;
            }
        }

        fn scroll_to(&mut self, offset: AbsoluteOffset<Option<f32>>) {
            if let Some(x) = offset.x {
                self.offset.x = x;
            }
            if let Some(y) = offset.y {
                self.offset.y = y;
            }
        }

        fn scroll_by(&mut self, offset: AbsoluteOffset, _: Rectangle, _: Rectangle) {
            self.offset.x += offset.x;
            self.offset.y += offset.y;
        }
    }

    #[test]
    fn reduced_motion_preference_round_trips() {
        assert!(!animation::reduced_motion());
        animation::set_reduced_motion(true);
        assert!(animation::reduced_motion());
        animation::set_reduced_motion(false);
        assert!(!animation::reduced_motion());
    }

    #[test]
    fn scrollable_operation_defaults_preserve_existing_implementors() {
        let mut dummy = DummyScrollable {
            offset: AbsoluteOffset { x: 10.0, y: 25.0 },
        };
        let bounds = Rectangle::new(Point::ORIGIN, Size::new(400.0, 400.0));
        let content = Rectangle::new(Point::ORIGIN, Size::new(400.0, 2000.0));

        assert!(!dummy.is_wheel_animating());
        assert_eq!(
            dummy.target_offset(bounds, content),
            Some(AbsoluteOffset { x: 10.0, y: 25.0 })
        );
        dummy.anchor_to(
            AbsoluteOffset {
                x: None,
                y: Some(120.0),
            },
            AbsoluteOffset { x: 0.0, y: 95.0 },
            bounds,
            content,
        );
        assert_eq!(dummy.offset, AbsoluteOffset { x: 10.0, y: 120.0 });
    }
}

/// First-class subtree isolation and scoped layout-invalidation primitives in
/// `iced-core` (#8080).
#[cfg(test)]
mod isolated_subtree_primitives {
    use iced_core::layout::{self, Layout};
    use iced_core::widget::operation;
    use iced_core::widget::tree::{NAMED, State, Tag, Tree};
    use iced_core::widget::{Id, Widget};
    use iced_core::{Length, Rectangle, Shell, Size, mouse, renderer};

    struct NamedLeaf {
        id: Id,
        initial: u32,
    }

    impl Widget<(), (), ()> for NamedLeaf {
        fn size(&self) -> Size<Length> {
            Size::new(Length::Shrink, Length::Shrink)
        }
        fn tag(&self) -> Tag {
            Tag::of::<u32>()
        }
        fn state(&self) -> State {
            State::new(self.initial)
        }
        fn id(&self) -> Option<Id> {
            Some(self.id.clone())
        }
        fn set_id(&mut self, id: Id) {
            self.id = id;
        }
        fn layout(&mut self, _: &mut Tree, _: &(), _: &layout::Limits) -> layout::Node {
            layout::Node::new(Size::ZERO)
        }
        fn draw(
            &self,
            _: &Tree,
            _: &mut (),
            _: &(),
            _: &renderer::Style,
            _: Layout<'_>,
            _: mouse::Cursor,
            _: &Rectangle,
        ) {
        }
    }

    struct Wrapper {
        id: Option<Id>,
        isolated: bool,
        child: Box<dyn Widget<(), (), ()>>,
    }

    impl Widget<(), (), ()> for Wrapper {
        fn size(&self) -> Size<Length> {
            Size::new(Length::Shrink, Length::Shrink)
        }
        fn tag(&self) -> Tag {
            Tag::of::<Self>()
        }
        fn id(&self) -> Option<Id> {
            self.id.clone()
        }
        fn set_id(&mut self, id: Id) {
            self.id = Some(id);
        }
        fn children(&self) -> Vec<Tree> {
            let child = if self.isolated {
                Tree::new_isolated(self.child.as_ref())
            } else {
                Tree::new(self.child.as_ref())
            };
            vec![child]
        }
        fn diff(&mut self, tree: &mut Tree) {
            if self.isolated {
                tree.children[0].diff_isolated(self.child.as_mut());
            } else {
                tree.children[0].diff(self.child.as_mut());
            }
        }
        fn layout(&mut self, _: &mut Tree, _: &(), _: &layout::Limits) -> layout::Node {
            layout::Node::new(Size::ZERO)
        }
        fn draw(
            &self,
            _: &Tree,
            _: &mut (),
            _: &(),
            _: &renderer::Style,
            _: Layout<'_>,
            _: mouse::Cursor,
            _: &Rectangle,
        ) {
        }
    }

    /// Mimics transparent wrappers like `iced_widget::Container` or
    /// `iced_core::element::Map` that forward `tag`, `state`, `children`, and
    /// `diff` directly to their inner widget.
    struct TransparentProxy {
        inner: Box<dyn Widget<(), (), ()>>,
    }

    impl Widget<(), (), ()> for TransparentProxy {
        fn size(&self) -> Size<Length> {
            self.inner.size()
        }
        fn tag(&self) -> Tag {
            self.inner.tag()
        }
        fn state(&self) -> State {
            self.inner.state()
        }
        fn children(&self) -> Vec<Tree> {
            self.inner.children()
        }
        fn diff(&mut self, tree: &mut Tree) {
            self.inner.diff(tree);
        }
        fn layout(&mut self, _: &mut Tree, _: &(), _: &layout::Limits) -> layout::Node {
            layout::Node::new(Size::ZERO)
        }
        fn draw(
            &self,
            _: &Tree,
            _: &mut (),
            _: &(),
            _: &renderer::Style,
            _: Layout<'_>,
            _: mouse::Cursor,
            _: &Rectangle,
        ) {
        }
    }

    #[test]
    fn isolated_subtree_blocks_outer_take_all_named_and_survives_named_parent_move() {
        NAMED.with(|n| n.borrow_mut().clear());
        // Named outer container (like VirtualCard's id_container) -> transparent proxy -> isolated wrapper -> named leaf.
        let root = Wrapper {
            id: Some(Id::new("card-outer")),
            isolated: false,
            child: Box::new(TransparentProxy {
                inner: Box::new(Wrapper {
                    id: None,
                    isolated: true,
                    child: Box::new(NamedLeaf {
                        id: Id::new("inner-leaf"),
                        initial: 7,
                    }),
                }),
            }),
        };
        let mut tree = Tree::new(&root as &dyn Widget<(), (), ()>);
        assert!(!tree.children[0].isolated_named);
        assert!(tree.children[0].children[0].isolated_named);
        *tree.children[0].children[0].state.downcast_mut::<u32>() = 42;

        // Taking named states at the window level captures `card-outer` and moves
        // the isolated child intact without descending into `inner-leaf`.
        let extracted = tree.take_all_named();
        assert!(extracted.contains_key("card-outer"));
        assert!(!extracted.contains_key("inner-leaf"));

        // Restoring cached named states puts `card-outer` and the untouched
        // isolated subtree back with its live state.
        NAMED.with(|n| *n.borrow_mut() = extracted);
        tree.restore_cached_named_states();
        assert!(NAMED.with(|n| n.borrow().is_empty()));
        assert!(tree.children[0].children[0].isolated_named);
        assert_eq!(
            *tree.children[0].children[0].state.downcast_ref::<u32>(),
            42
        );
    }

    #[test]
    fn isolated_child_directly_under_named_parent_stays_private() {
        NAMED.with(|n| n.borrow_mut().clear());
        // Named outer wrapper whose direct child is itself a named isolated root.
        let root = Wrapper {
            id: Some(Id::new("outer-named")),
            isolated: true,
            child: Box::new(NamedLeaf {
                id: Id::new("inner-root"),
                initial: 11,
            }),
        };
        let mut tree = Tree::new(&root as &dyn Widget<(), (), ()>);
        assert!(tree.children[0].isolated_named);
        *tree.children[0].state.downcast_mut::<u32>() = 88;

        let extracted = tree.take_all_named();
        assert!(extracted.contains_key("outer-named"));
        assert!(!extracted.contains_key("inner-root"));

        NAMED.with(|n| *n.borrow_mut() = extracted);
        tree.restore_cached_named_states();
        assert!(NAMED.with(|n| n.borrow().is_empty()));
        assert!(tree.children[0].isolated_named);
        assert_eq!(*tree.children[0].state.downcast_ref::<u32>(), 88);
    }

    #[test]
    fn diff_isolated_preserves_isolation_across_root_tag_change() {
        NAMED.with(|n| n.borrow_mut().clear());
        let initial = NamedLeaf {
            id: Id::new("leaf"),
            initial: 3,
        };
        let mut child = Tree::new_isolated(&initial as &dyn Widget<(), (), ()>);
        assert!(child.isolated_named);

        let mut replacement = Wrapper {
            id: None,
            isolated: false,
            child: Box::new(NamedLeaf {
                id: Id::new("leaf"),
                initial: 9,
            }),
        };
        child.diff_isolated(&mut replacement as &mut dyn Widget<(), (), ()>);
        assert!(child.isolated_named);
        assert_eq!(*child.children[0].state.downcast_ref::<u32>(), 3);

        child.diff_in_place_isolated(&mut replacement as &mut dyn Widget<(), (), ()>);
        assert!(child.isolated_named);
        assert_eq!(*child.children[0].state.downcast_ref::<u32>(), 3);
        NAMED.with(|n| n.borrow_mut().clear());
    }

    #[test]
    fn diff_isolated_and_in_place_preserve_outer_named_map_even_on_panic() {
        NAMED.with(|n| n.borrow_mut().clear());
        let mut outer_leaf = NamedLeaf {
            id: Id::new("outer-state"),
            initial: 99,
        };
        let mut outer_tree = Tree::new(&outer_leaf as &dyn Widget<(), (), ()>);
        let outer_named = outer_tree.take_all_named();
        NAMED.with(|n| *n.borrow_mut() = outer_named);

        let mut inner = NamedLeaf {
            id: Id::new("inner-state"),
            initial: 5,
        };
        let mut inner_tree = Tree::new(&inner as &dyn Widget<(), (), ()>);
        *inner_tree.state.downcast_mut::<u32>() = 17;

        // `diff_isolated` reconciles `inner-state` using its own private scope
        // while leaving `outer-state` untouched in the outer `NAMED` map.
        inner.initial = 100;
        inner_tree.diff_isolated(&mut inner as &mut dyn Widget<(), (), ()>);
        assert_eq!(*inner_tree.state.downcast_ref::<u32>(), 17);
        assert!(NAMED.with(|n| n.borrow().contains_key("outer-state")));

        // `diff_in_place_isolated` reconciles a named leaf in place without
        // sweeping and leaves `outer-state` intact.
        inner_tree.diff_in_place_isolated(&mut inner as &mut dyn Widget<(), (), ()>);
        assert_eq!(*inner_tree.state.downcast_ref::<u32>(), 17);
        assert!(NAMED.with(|n| n.borrow().contains_key("outer-state")));

        // Even if a widget panics inside `diff_isolated`, `NamedGuard` restores
        // the enclosing window's `NAMED` map during unwind.
        struct PanicOnDiff;
        impl Widget<(), (), ()> for PanicOnDiff {
            fn size(&self) -> Size<Length> {
                Size::new(Length::Shrink, Length::Shrink)
            }
            fn diff(&mut self, _: &mut Tree) {
                panic!("simulated diff panic");
            }
            fn layout(&mut self, _: &mut Tree, _: &(), _: &layout::Limits) -> layout::Node {
                layout::Node::new(Size::ZERO)
            }
            fn draw(
                &self,
                _: &Tree,
                _: &mut (),
                _: &(),
                _: &renderer::Style,
                _: Layout<'_>,
                _: mouse::Cursor,
                _: &Rectangle,
            ) {
            }
        }
        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut panicker = PanicOnDiff;
            inner_tree.diff_isolated(&mut panicker as &mut dyn Widget<(), (), ()>);
        }));
        assert!(unwind.is_err());
        assert!(NAMED.with(|n| n.borrow().contains_key("outer-state")));

        // Outer named state still reconciles cleanly afterward.
        outer_leaf.initial = 1;
        outer_tree.diff(&mut outer_leaf as &mut dyn Widget<(), (), ()>);
        assert_eq!(*outer_tree.state.downcast_ref::<u32>(), 99);
        NAMED.with(|n| n.borrow_mut().clear());
    }

    #[test]
    fn shell_track_layout_invalidation_preserves_prior_flag() {
        let mut messages: Vec<()> = Vec::new();
        let mut shell = Shell::new(&mut messages);

        assert!(!shell.track_layout_invalidation(|_| {}));
        assert!(!shell.is_layout_invalid());

        assert!(shell.track_layout_invalidation(|s| s.invalidate_layout()));
        assert!(shell.is_layout_invalid());

        // Subsequent non-invalidating child returns false while keeping outer flag true.
        assert!(!shell.track_layout_invalidation(|_| {}));
        assert!(shell.is_layout_invalid());
    }

    #[test]
    fn operation_track_layout_invalidation_nests_and_isolates_siblings() {
        let (_, outer_changed) = operation::track_layout_invalidation(|| {
            let (_, sibling_a) = operation::track_layout_invalidation(|| {});
            let (_, sibling_b) = operation::track_layout_invalidation(|| {
                operation::invalidate_layout();
            });
            let (_, sibling_c) = operation::track_layout_invalidation(|| {});
            assert!(!sibling_a);
            assert!(sibling_b);
            assert!(!sibling_c);
        });
        assert!(outer_changed);

        let (_, clean) = operation::track_layout_invalidation(|| {});
        assert!(!clean);
    }
}

/// Positional sibling shifts must never stamp a stored `Id::unique()` or a
/// departed `Internal::Custom` ID onto a neighboring widget in the same frame.
#[cfg(test)]
mod sibling_shift_identity {
    use iced_core::id::{Id, Internal};
    use iced_core::widget::{
        Tree,
        tree::{NAMED, State, Tag},
    };
    use iced_core::{Layout, Length, Rectangle, Size, Widget, layout, mouse, renderer};
    use std::collections::HashSet;

    enum Renderer {}

    impl renderer::Renderer for Renderer {
        fn start_layer(&mut self, _: Rectangle) {
            match *self {}
        }

        fn end_layer(&mut self) {}

        fn start_transformation(&mut self, _: iced_core::Transformation) {
            match *self {}
        }

        fn end_transformation(&mut self) {}

        fn fill_quad(&mut self, _: renderer::Quad, _: impl Into<iced_core::Background>) {
            match *self {}
        }

        fn reset(&mut self, _: Rectangle) {
            match *self {}
        }

        fn allocate_image(
            &mut self,
            _: &iced_core::image::Handle,
            _: impl FnOnce(Result<iced_core::image::Allocation, iced_core::image::Error>)
            + Send
            + 'static,
        ) {
            match *self {}
        }
    }

    struct PopoverTag;
    struct TooltipTag;
    struct ButtonTag;
    struct RowTag;

    struct Button {
        id: Id,
    }

    impl Button {
        fn fresh() -> Self {
            Self { id: Id::unique() }
        }

        fn with_id(id: Id) -> Self {
            Self { id }
        }
    }

    impl Widget<(), (), Renderer> for Button {
        fn size(&self) -> Size<Length> {
            Size::new(Length::Shrink, Length::Shrink)
        }

        fn tag(&self) -> Tag {
            Tag::of::<ButtonTag>()
        }

        fn state(&self) -> State {
            State::new(0_u32)
        }

        fn id(&self) -> Option<Id> {
            Some(self.id.clone())
        }

        fn set_id(&mut self, id: Id) {
            self.id = id;
        }

        fn layout(&mut self, _: &mut Tree, _: &Renderer, _: &layout::Limits) -> layout::Node {
            layout::Node::new(Size::ZERO)
        }

        fn draw(
            &self,
            _: &Tree,
            _: &mut Renderer,
            _: &(),
            _: &renderer::Style,
            _: Layout<'_>,
            _: mouse::Cursor,
            _: &Rectangle,
        ) {
        }
    }

    struct Tooltip {
        id: Id,
        content: Button,
    }

    impl Tooltip {
        fn new(content: Button) -> Self {
            Self {
                id: Id::unique(),
                content,
            }
        }
    }

    impl Widget<(), (), Renderer> for Tooltip {
        fn size(&self) -> Size<Length> {
            Size::new(Length::Shrink, Length::Shrink)
        }

        fn tag(&self) -> Tag {
            Tag::of::<TooltipTag>()
        }

        fn state(&self) -> State {
            State::new(0_u32)
        }

        fn id(&self) -> Option<Id> {
            Some(self.id.clone())
        }

        fn set_id(&mut self, id: Id) {
            self.id = id;
        }

        fn children(&self) -> Vec<Tree> {
            vec![Tree::new(&self.content as &dyn Widget<(), (), Renderer>)]
        }

        fn diff(&mut self, tree: &mut Tree) {
            let mut children = [&mut self.content as &mut dyn Widget<(), (), Renderer>];
            tree.diff_children(&mut children);
        }

        fn layout(&mut self, _: &mut Tree, _: &Renderer, _: &layout::Limits) -> layout::Node {
            layout::Node::new(Size::ZERO)
        }

        fn draw(
            &self,
            _: &Tree,
            _: &mut Renderer,
            _: &(),
            _: &renderer::Style,
            _: Layout<'_>,
            _: mouse::Cursor,
            _: &Rectangle,
        ) {
        }
    }

    struct Popover {
        id: Id,
    }

    impl Popover {
        fn fresh() -> Self {
            Self { id: Id::unique() }
        }
    }

    impl Widget<(), (), Renderer> for Popover {
        fn size(&self) -> Size<Length> {
            Size::new(Length::Shrink, Length::Shrink)
        }

        fn tag(&self) -> Tag {
            Tag::of::<PopoverTag>()
        }

        fn state(&self) -> State {
            State::new(0_u32)
        }

        fn id(&self) -> Option<Id> {
            Some(self.id.clone())
        }

        fn set_id(&mut self, id: Id) {
            self.id = id;
        }

        fn layout(&mut self, _: &mut Tree, _: &Renderer, _: &layout::Limits) -> layout::Node {
            layout::Node::new(Size::ZERO)
        }

        fn draw(
            &self,
            _: &Tree,
            _: &mut Renderer,
            _: &(),
            _: &renderer::Style,
            _: Layout<'_>,
            _: mouse::Cursor,
            _: &Rectangle,
        ) {
        }
    }

    enum Item {
        Popover(Popover),
        Tooltip(Tooltip),
    }

    impl Item {
        fn as_widget(&self) -> &dyn Widget<(), (), Renderer> {
            match self {
                Self::Popover(popover) => popover,
                Self::Tooltip(tooltip) => tooltip,
            }
        }

        fn as_widget_mut(&mut self) -> &mut dyn Widget<(), (), Renderer> {
            match self {
                Self::Popover(popover) => popover,
                Self::Tooltip(tooltip) => tooltip,
            }
        }

        fn button_id(&self) -> &Id {
            match self {
                Self::Tooltip(tooltip) => &tooltip.content.id,
                Self::Popover(_) => panic!("expected tooltip item"),
            }
        }

        fn tooltip_id(&self) -> &Id {
            match self {
                Self::Tooltip(tooltip) => &tooltip.id,
                Self::Popover(_) => panic!("expected tooltip item"),
            }
        }
    }

    struct Row {
        children: Vec<Item>,
    }

    impl Widget<(), (), Renderer> for Row {
        fn size(&self) -> Size<Length> {
            Size::new(Length::Shrink, Length::Shrink)
        }

        fn tag(&self) -> Tag {
            Tag::of::<RowTag>()
        }

        fn children(&self) -> Vec<Tree> {
            self.children
                .iter()
                .map(|child| Tree::new(child.as_widget()))
                .collect()
        }

        fn diff(&mut self, tree: &mut Tree) {
            let mut children: Vec<&mut dyn Widget<(), (), Renderer>> =
                self.children.iter_mut().map(Item::as_widget_mut).collect();
            tree.diff_children(&mut children);
        }

        fn layout(&mut self, _: &mut Tree, _: &Renderer, _: &layout::Limits) -> layout::Node {
            layout::Node::new(Size::ZERO)
        }

        fn draw(
            &self,
            _: &Tree,
            _: &mut Renderer,
            _: &(),
            _: &renderer::Style,
            _: Layout<'_>,
            _: mouse::Cursor,
            _: &Rectangle,
        ) {
        }
    }

    fn collect_numeric(internal: &Internal, seen: &mut HashSet<u64>) {
        match internal {
            Internal::Unique(n) | Internal::Custom(n, _) => {
                assert!(seen.insert(*n), "duplicate numeric widget ID {n}");
            }
            Internal::Set(items) => {
                for item in items {
                    collect_numeric(item, seen);
                }
            }
        }
    }

    fn assert_unique_tree_ids(tree: &Tree) {
        let mut seen = HashSet::new();
        let mut stack = vec![tree];
        while let Some(node) = stack.pop() {
            if let Some(id) = &node.id {
                collect_numeric(&id.0, &mut seen);
            }
            stack.extend(node.children.iter());
        }
    }

    #[test]
    fn removing_leading_sibling_before_stored_unique_never_duplicates_ids() {
        let stored = Id::unique();
        let frame1 = Row {
            children: vec![
                Item::Popover(Popover::fresh()),
                Item::Tooltip(Tooltip::new(Button::with_id(stored.clone()))),
                Item::Tooltip(Tooltip::new(Button::fresh())),
            ],
        };
        let mut tree = Tree::new(&frame1 as &dyn Widget<(), (), Renderer>);

        let neighbor = Id::unique();
        let mut frame2 = Row {
            children: vec![
                Item::Tooltip(Tooltip::new(Button::with_id(stored.clone()))),
                Item::Tooltip(Tooltip::new(Button::with_id(neighbor.clone()))),
            ],
        };
        tree.diff(&mut frame2 as &mut dyn Widget<(), (), Renderer>);

        assert_eq!(frame2.children[0].button_id(), &stored);
        assert_eq!(frame2.children[1].button_id(), &neighbor);
        assert_unique_tree_ids(&tree);
    }

    #[test]
    fn inserting_leading_sibling_before_stored_unique_preserves_owner() {
        let stored = Id::unique();
        let frame1 = Row {
            children: vec![Item::Tooltip(Tooltip::new(Button::with_id(stored.clone())))],
        };
        let mut tree = Tree::new(&frame1 as &dyn Widget<(), (), Renderer>);

        let inserted = Id::unique();
        let mut frame2 = Row {
            children: vec![
                Item::Tooltip(Tooltip::new(Button::with_id(inserted.clone()))),
                Item::Tooltip(Tooltip::new(Button::with_id(stored.clone()))),
            ],
        };
        tree.diff(&mut frame2 as &mut dyn Widget<(), (), Renderer>);

        assert_eq!(frame2.children[0].button_id(), &inserted);
        assert_eq!(frame2.children[1].button_id(), &stored);
        assert_unique_tree_ids(&tree);
    }

    struct NamedReset;

    impl NamedReset {
        fn new() -> Self {
            NAMED.with(|named| named.borrow_mut().clear());
            Self
        }
    }

    impl Drop for NamedReset {
        fn drop(&mut self) {
            NAMED.with(|named| named.borrow_mut().clear());
        }
    }

    #[test]
    fn wrapped_custom_moving_out_does_not_stamp_custom_onto_anonymous_sibling() {
        let _reset = NamedReset::new();
        let frame1 = Row {
            children: vec![
                Item::Popover(Popover::fresh()),
                Item::Tooltip(Tooltip::new(Button::with_id(Id::new("action")))),
                Item::Tooltip(Tooltip::new(Button::fresh())),
            ],
        };
        let mut tree = Tree::new(&frame1 as &dyn Widget<(), (), Renderer>);
        NAMED.with(|named| *named.borrow_mut() = tree.take_all_named());

        let mut frame2 = Row {
            children: vec![
                Item::Tooltip(Tooltip::new(Button::with_id(Id::new("action")))),
                Item::Tooltip(Tooltip::new(Button::fresh())),
            ],
        };
        tree.diff(&mut frame2 as &mut dyn Widget<(), (), Renderer>);

        assert!(matches!(
            frame2.children[0].button_id(),
            Id(Internal::Custom(_, name)) if name == "action"
        ));
        assert!(matches!(
            frame2.children[1].button_id(),
            Id(Internal::Unique(_))
        ));
        assert_unique_tree_ids(&tree);
        assert_eq!(tree.take_all_named().len(), 1);
    }

    #[test]
    fn prepending_before_two_same_tag_wrapped_siblings_prevents_duplicates() {
        let stored = Id::unique();
        let frame1 = Row {
            children: vec![
                Item::Tooltip(Tooltip::new(Button::with_id(stored.clone()))),
                Item::Tooltip(Tooltip::new(Button::fresh())),
            ],
        };
        let mut tree = Tree::new(&frame1 as &dyn Widget<(), (), Renderer>);

        let mut frame2 = Row {
            children: vec![
                Item::Tooltip(Tooltip::new(Button::fresh())),
                Item::Tooltip(Tooltip::new(Button::with_id(stored.clone()))),
                Item::Tooltip(Tooltip::new(Button::fresh())),
            ],
        };
        tree.diff(&mut frame2 as &mut dyn Widget<(), (), Renderer>);

        let ids: HashSet<&Id> = frame2.children.iter().map(Item::button_id).collect();
        assert_eq!(ids.len(), 3);
        assert_unique_tree_ids(&tree);
    }

    #[test]
    fn anonymous_siblings_keep_stable_unique_ids_across_unchanged_frames() {
        let frame1 = Row {
            children: vec![
                Item::Tooltip(Tooltip::new(Button::fresh())),
                Item::Tooltip(Tooltip::new(Button::fresh())),
            ],
        };
        let tip0 = frame1.children[0].tooltip_id().clone();
        let btn0 = frame1.children[0].button_id().clone();
        let tip1 = frame1.children[1].tooltip_id().clone();
        let btn1 = frame1.children[1].button_id().clone();

        let mut tree = Tree::new(&frame1 as &dyn Widget<(), (), Renderer>);
        let mut frame2 = Row {
            children: vec![
                Item::Tooltip(Tooltip::new(Button::fresh())),
                Item::Tooltip(Tooltip::new(Button::fresh())),
            ],
        };
        tree.diff(&mut frame2 as &mut dyn Widget<(), (), Renderer>);

        assert_eq!(frame2.children[0].tooltip_id(), &tip0);
        assert_eq!(frame2.children[0].button_id(), &btn0);
        assert_eq!(frame2.children[1].tooltip_id(), &tip1);
        assert_eq!(frame2.children[1].button_id(), &btn1);
        assert_unique_tree_ids(&tree);
    }
}
