//! Keep an explicitly selected or moving focused tab inside its native viewport.
//! Manual scroll changes are not reveal triggers, even while a tab has focus.
//! The selected tab is revealed with its Stop control, and clear of the fade
//! at an edge the strip continues past.
//! While the pointer holds the strip, a tab already in view is not scrolled
//! further into it, which would slide the tabs under the pointer; it is
//! revealed whole once the pointer leaves.
use crate::app::Message;
use cosmic::iced::{
    self, Event, Length, Rectangle, Size, Vector,
    advanced::{
        Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
        widget::{Id, Operation, Tree, operation, tree},
    },
    mouse,
};
use cosmic::{Element, Renderer, Theme};

pub(super) fn view<'a>(
    content: impl Into<Element<'a, Message>>,
    scroll: Id,
    held: bool,
    selected: Option<Id>,
    stop: Id,
) -> Element<'a, Message> {
    Element::new(Reveal {
        content: content.into(),
        scroll,
        held,
        selected,
        stop,
    })
}

struct Reveal<'a> {
    content: Element<'a, Message>,
    scroll: Id,
    held: bool,
    selected: Option<Id>,
    /// The selected tab's Stop control, beside it, revealed with it.
    stop: Id,
}

#[derive(Default)]
struct Memory {
    selected: Option<Id>,
    selected_at: Option<f32>,
    focused: Option<(Id, f32, f32)>,
    width: Option<f32>,
    /// Whether the selected tab's reveal was held back while the pointer
    /// was on the strip, to be made once it leaves.
    deferred: bool,
}

#[derive(Clone, Copy)]
struct Scroll {
    viewport: Rectangle,
    content: Rectangle,
    offset: f32,
}

struct Measure<'a> {
    scroll_id: &'a Id,
    selected_id: Option<&'a Id>,
    stop_id: Option<&'a Id>,
    scroll: Option<Scroll>,
    selected: Option<Rectangle>,
    stop: Option<Rectangle>,
    focused: Option<(Id, Rectangle)>,
    /// Every tab's horizontal extent, in window coordinates.
    tabs: Vec<(f32, f32)>,
}

impl<'a> Measure<'a> {
    fn new(scroll_id: &'a Id, selected_id: Option<&'a Id>, stop_id: Option<&'a Id>) -> Self {
        Self {
            scroll_id,
            selected_id,
            stop_id,
            scroll: None,
            selected: None,
            stop: None,
            focused: None,
            tabs: Vec::new(),
        }
    }

    /// The selected tab's bounds, with its Stop control's when it has one.
    fn selected(&self) -> Option<Rectangle> {
        let tab = self.selected?;
        Some(self.stop.map_or(tab, |stop| tab.union(&stop)))
    }
}
impl Operation for Measure<'_> {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }
    fn scrollable(
        &mut self,
        id: Option<&Id>,
        viewport: Rectangle,
        content: Rectangle,
        translation: Vector,
        _: &mut dyn operation::Scrollable,
    ) {
        if id == Some(self.scroll_id) {
            self.scroll = Some(Scroll {
                viewport,
                content,
                offset: translation.x,
            });
        }
    }
    fn focusable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        if id.is_some() && id == self.selected_id {
            self.selected = Some(bounds);
        }
        if id.is_some() && id == self.stop_id {
            self.stop = Some(bounds);
        } else {
            self.tabs.push((bounds.x, bounds.x + bounds.width));
        }
        if state.is_focused()
            && let Some(id) = id
        {
            self.focused = Some((id.clone(), bounds));
        }
    }
}

struct Offset<'a>(&'a Id, f32);
impl Operation for Offset<'_> {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }
    fn scrollable(
        &mut self,
        id: Option<&Id>,
        _: Rectangle,
        _: Rectangle,
        _: Vector,
        state: &mut dyn operation::Scrollable,
    ) {
        if id == Some(self.0) {
            state.scroll_to(operation::scrollable::AbsoluteOffset {
                x: Some(self.1),
                y: None,
            });
        }
    }
}

impl Reveal<'_> {
    fn reconcile(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer) {
        let mut measure = Measure::new(&self.scroll, self.selected.as_ref(), Some(&self.stop));
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut measure);
        let Some(scroll) = measure.scroll else {
            return;
        };
        let selected = measure.selected();
        let focused = measure.focused.map(|(id, bounds)| {
            let position = (id, bounds.x - scroll.content.x, bounds.width);
            (position, bounds)
        });
        let selected_at = measure.selected.map(|bounds| bounds.x - scroll.content.x);
        let memory = tree.state.downcast_mut::<Memory>();
        let resized = memory.width != Some(scroll.viewport.width);
        // Leaving the tabs for the main view, which sits before them, takes
        // the strip back to its start, so it reads from its first tab rather
        // than from wherever the last one left it.
        let home = self.selected.is_none() && memory.selected.is_some() && scroll.offset > 0.0;
        // Whether the reveal is of the selection, which may wait for the
        // pointer, rather than of keyboard focus, which the reader moved
        // there themselves and so never waits.
        let (selection, target) = if self.selected != memory.selected {
            (true, selected)
        } else if !self.held && std::mem::take(&mut memory.deferred) {
            (false, selected)
        } else if focused
            .as_ref()
            .is_some_and(|(position, _)| Some(position) != memory.focused.as_ref() || resized)
        {
            (false, focused.as_ref().map(|(_, bounds)| *bounds))
        } else if selected_at.is_some() && (selected_at != memory.selected_at || resized) {
            // A re-sort can carry the selected tab past the edge; bring it
            // back, but leave manual browsing alone while it stays put.
            (true, selected)
        } else {
            (false, None)
        };
        // Under the pointer, a tab that shows at least in part, as one just
        // pressed does, waits to be revealed until the pointer leaves; one
        // chosen from elsewhere, as from the chooser, may not show at all.
        let in_view = |bounds: &Rectangle| {
            let left = bounds.x - scroll.content.x;
            left < scroll.offset + scroll.viewport.width && left + bounds.width > scroll.offset
        };
        let target = if selection && self.held && target.as_ref().is_some_and(in_view) {
            memory.deferred = true;
            None
        } else {
            // A reveal made now, or a new selection, supersedes one held.
            if target.is_some() || self.selected != memory.selected {
                memory.deferred = false;
            }
            target
        };
        memory.selected.clone_from(&self.selected);
        memory.selected_at = selected_at;
        memory.focused = focused.map(|(position, _)| position);
        memory.width = Some(scroll.viewport.width);
        if home {
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut Offset(&self.scroll, 0.0),
            );
        } else if let Some(bounds) = target {
            // Focusable bounds use unscrolled content coordinates. Native
            // translation, not text length or tab index, supplies the offset.
            // Kept clear of the fade at an edge the strip continues past;
            // at its own ends there is none, and the clamp lets it reach.
            let margin = crate::interaction::OVERFLOW_FADE.min(scroll.viewport.width / 4.0);
            let left = bounds.x - scroll.content.x - margin;
            let right = bounds.x - scroll.content.x + bounds.width + margin;
            let offset = if left < scroll.offset {
                left
            } else if right > scroll.offset + scroll.viewport.width {
                // An oversized tab reveals its start rather than hiding its
                // name just to fit the trailing edge of an impossible width.
                left.min(right - scroll.viewport.width)
            } else {
                scroll.offset
            }
            .clamp(0.0, (scroll.content.width - scroll.viewport.width).max(0.0));
            let tabs: Vec<(f32, f32)> = measure
                .tabs
                .iter()
                .map(|(start, end)| (start - scroll.content.x, end - scroll.content.x))
                .collect();
            let target = (
                bounds.x - scroll.content.x,
                bounds.x - scroll.content.x + bounds.width,
            );
            let moved = (offset - scroll.offset).abs() > f32::EPSILON;
            let offset = if moved {
                whole_neighbour(
                    offset,
                    offset < scroll.offset,
                    &tabs,
                    target,
                    margin,
                    scroll.viewport.width,
                )
                .clamp(0.0, (scroll.content.width - scroll.viewport.width).max(0.0))
            } else {
                offset
            };
            if (offset - scroll.offset).abs() > f32::EPSILON {
                self.content.as_widget_mut().operate(
                    &mut tree.children[0],
                    layout,
                    renderer,
                    &mut Offset(&self.scroll, offset),
                );
            }
        }
    }
}

/// `offset`, moved so the edge it brought next to `target` shows the tab
/// beside it whole, rather than across its label, where `target` still fits
/// clear of the fade. A reveal toward the start (`leftward`) shows the
/// previous tab from its start, one toward the end the next tab to its end.
/// The far edge falls where it must; the fade covers a label it cuts.
/// Positions are in the strip's content coordinates.
fn whole_neighbour(
    offset: f32,
    leftward: bool,
    tabs: &[(f32, f32)],
    target: (f32, f32),
    margin: f32,
    viewport: f32,
) -> f32 {
    let snapped = if leftward {
        tabs.iter()
            .map(|(start, _)| *start)
            .filter(|start| *start <= offset)
            .max_by(f32::total_cmp)
            .filter(|start| start + viewport >= target.1 + margin)
    } else {
        tabs.iter()
            .map(|(_, end)| *end)
            .filter(|end| *end >= offset + viewport)
            .min_by(f32::total_cmp)
            .map(|end| end - viewport)
            .filter(|snapped| *snapped <= target.0 - margin)
    };
    snapped.unwrap_or(offset)
}

impl Widget<Message, Theme, Renderer> for Reveal<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<Memory>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(Memory::default())
    }
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }
    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }
    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }
    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let node = self
            .content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        self.reconcile(tree, Layout::new(&node), renderer);
        node
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
        self.reconcile(tree, layout, renderer);
    }
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        self.reconcile(tree, layout, renderer);
    }
    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }
    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, Theme, Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.content
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor)
    }
    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.content.as_widget().drag_destinations(
            &tree.children[0],
            layout,
            renderer,
            destinations,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{
        Cagents,
        chat_ui::{self, Action, Runtime, Target, card_control_id},
    };
    use cosmic::Application as _;
    use cosmic::iced::{
        advanced::clipboard,
        keyboard,
        runtime::{UserInterface, user_interface::Cache},
    };
    use std::sync::Arc;

    fn runtime() -> (Runtime, Arc<crate::chat::client::ClientHandle>) {
        let (mut runtime, handle) = chat_ui::view::prepared_runtime_for_test(&[]);
        Arc::make_mut(&mut runtime.snapshot).subagents = (0..1000)
            .map(|index| crate::chat::Subagent {
                id: format!("child-{index}"),
                kind: format!("Agent {index}"),
                description: String::new(),
                status: if index == 999 {
                    crate::chat::ToolStatus::Succeeded
                } else {
                    crate::chat::ToolStatus::Running
                },
                waiting: false,
                model: None,
                detail: String::new(),
                background: true,
                items: Vec::new(),
            })
            .collect();
        (runtime, handle)
    }

    fn measure(
        ui: &mut UserInterface<'_, Message, Theme, Renderer>,
        renderer: &Renderer,
        target: Target,
    ) -> Scroll {
        let scroll_id = card_control_id(target.card, "chat-subagent-tabs");
        let mut measure = Measure::new(&scroll_id, None, None);
        ui.operate(renderer, &mut measure);
        measure.scroll.expect("actual horizontal viewport")
    }

    /// Where the native button `id` is, if it is mounted.
    fn native_bounds(
        ui: &UserInterface<'_, Message, Theme, Renderer>,
        id: &Id,
    ) -> Option<iced_accessibility::accesskit::Rect> {
        let accessible = ui.a11y_nodes(mouse::Cursor::Unavailable);
        accessible
            .root()
            .iter()
            .chain(accessible.children())
            .find(|node| {
                node.id() == &iced_accessibility::A11yId::Widget(id.clone())
                    && node.node().role() == iced_accessibility::accesskit::Role::Button
            })
            .and_then(|node| node.node().bounds())
    }

    fn assert_visible(ui: &UserInterface<'_, Message, Theme, Renderer>, scroll: Scroll, id: &Id) {
        let bounds = native_bounds(ui, id).expect("the exact native tab is accessible");
        assert!(
            bounds.x0 >= f64::from(scroll.viewport.x) - 0.5
                && bounds.x1 <= f64::from(scroll.viewport.x + scroll.viewport.width) + 0.5,
            "native tab {bounds:?} is outside viewport {:?}",
            scroll.viewport
        );
    }

    fn chat(app: &Cagents, target: Target) -> &Runtime {
        match app.cards.get(&target.card).unwrap() {
            crate::app::CardRuntime::Chat(runtime) => runtime,
            _ => panic!("native chat"),
        }
    }

    fn enter() -> Event {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Enter),
            modified_key: keyboard::Key::Named(keyboard::key::Named::Enter),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Enter),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        })
    }

    #[test]
    fn chooser_selection_reveals_exact_tail_tab_without_resetting_manual_scroll() {
        let (mut runtime, _handle) = runtime();
        let mut app = crate::app::tests::context_inspector_test_app(true);
        runtime.target.card = app.workspace.focused().unwrap();
        let target = runtime.target;
        app.card_state_mut(target.card).unwrap().kind =
            crate::model::CardKind::Chat(runtime.session.clone());
        app.cards.insert(
            target.card,
            crate::app::CardRuntime::Chat(Box::new(runtime)),
        );
        let mut renderer = crate::app::tests::headless_renderer();
        let viewport = Size::new(360.0, 100.0);
        let mut ui = UserInterface::build(
            chat(&app, target).child_navigation(360.0, true),
            viewport,
            Cache::new(),
            &mut renderer,
        );
        assert_eq!(measure(&mut ui, &renderer, target).offset, 0.0);
        let cache = ui.into_cache();
        drop(app.handle_chat_ui(Action::SubagentPicker(target, true)));
        drop(app.handle_chat_ui(Action::SubagentQuery(target, "999".into())));
        let mut messages = Vec::new();
        {
            let mut chooser = UserInterface::build(
                chat(&app, target)
                    .child_picker_view()
                    .expect("open chooser"),
                Size::new(360.0, 600.0),
                Cache::new(),
                &mut renderer,
            );
            chooser.operate(
                &renderer,
                &mut operation::focusable::focus::<()>(card_control_id(
                    target.card,
                    "chat-subagent-search",
                )),
            );
            chooser.update(
                &[enter()],
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
        }
        assert!(messages.iter().any(|message| matches!(message,
            Message::ChatUi(Action::SelectSubagent(actual, Some(id))) if *actual == target && id == "child-999")));
        for message in messages {
            drop(app.update(message));
        }
        assert!(chat(&app, target).child_picker.is_none());
        assert_eq!(
            chat(&app, target).selected_subagent.as_deref(),
            Some("child-999")
        );
        let mut ui = UserInterface::build(
            chat(&app, target).child_navigation(360.0, true),
            viewport,
            cache,
            &mut renderer,
        );
        let scroll = measure(&mut ui, &renderer, target);
        assert!(scroll.offset > 0.0);
        assert_visible(
            &ui,
            scroll,
            &card_control_id(target.card, "chat-subagent-tab-child-999"),
        );
        ui.operate(
            &renderer,
            &mut Offset(&card_control_id(target.card, "chat-subagent-tabs"), 0.0),
        );
        assert_eq!(
            measure(&mut ui, &renderer, target).offset,
            0.0,
            "manual browsing must not snap back to the selected tail"
        );
        let mut ui = UserInterface::build(
            chat(&app, target).child_navigation(360.0, true),
            viewport,
            ui.into_cache(),
            &mut renderer,
        );
        assert_eq!(
            measure(&mut ui, &renderer, target).offset,
            0.0,
            "an unchanged selected identity must preserve manual scroll across rebuild"
        );
        // Back on the main view, the strip reads from its first tab again
        // rather than from wherever the last selection left it.
        ui.operate(
            &renderer,
            &mut Offset(&card_control_id(target.card, "chat-subagent-tabs"), 120.0),
        );
        assert!(measure(&mut ui, &renderer, target).offset > 0.0);
        let cache = ui.into_cache();
        drop(app.handle_chat_ui(Action::SelectSubagent(target, None)));
        let mut ui = UserInterface::build(
            chat(&app, target).child_navigation(360.0, true),
            viewport,
            cache,
            &mut renderer,
        );
        assert_eq!(measure(&mut ui, &renderer, target).offset, 0.0);
    }

    #[test]
    fn focused_status_reorder_reveals_live_tab_and_preserves_exact_activation() {
        let (mut runtime, _handle) = runtime();
        let target = runtime.target;
        let focused = card_control_id(target.card, "chat-subagent-tab-child-20");
        let scroll_id = card_control_id(target.card, "chat-subagent-tabs");
        let mut renderer = crate::app::tests::headless_renderer();
        let viewport = Size::new(360.0, 100.0);
        let mut ui = UserInterface::build(
            runtime.child_navigation(360.0, true),
            viewport,
            Cache::new(),
            &mut renderer,
        );
        ui.operate(
            &renderer,
            &mut operation::focusable::focus::<()>(focused.clone()),
        );
        assert_eq!(
            runtime.child_tab_focus.borrow().as_deref(),
            Some("child-20")
        );
        let before = measure(&mut ui, &renderer, target);
        assert!(before.offset > 0.0);
        assert_visible(&ui, before, &focused);
        ui.operate(&renderer, &mut Offset(&scroll_id, 0.0));
        assert_eq!(
            measure(&mut ui, &renderer, target).offset,
            0.0,
            "manual scrolling alone must not reveal an unchanged focused tab"
        );
        let mut ui = UserInterface::build(
            runtime.child_navigation(360.0, true),
            viewport,
            ui.into_cache(),
            &mut renderer,
        );
        assert_eq!(
            measure(&mut ui, &renderer, target).offset,
            0.0,
            "manual scroll survives unchanged focused identity and geometry on rebuild"
        );
        let cache = ui.into_cache();
        Arc::make_mut(&mut runtime.snapshot).subagents[20].status =
            crate::chat::ToolStatus::Succeeded;
        let mut ui = UserInterface::build(
            runtime.child_navigation(360.0, true),
            viewport,
            cache,
            &mut renderer,
        );
        let after = measure(&mut ui, &renderer, target);
        assert!(
            after.offset > before.offset,
            "the focused tab moved past the working prefix"
        );
        assert_visible(&ui, after, &focused);
        assert_eq!(
            runtime.child_tab_focus.borrow().as_deref(),
            Some("child-20")
        );
        let mut native_focus = Measure::new(&scroll_id, None, None);
        ui.operate(&renderer, &mut native_focus);
        assert_eq!(native_focus.focused.map(|(id, _)| id), Some(focused));
        let mut messages = Vec::new();
        ui.update(
            &[enter()],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        assert!(messages.iter().any(|message| matches!(message,
            Message::ChatUi(Action::SelectSubagent(actual, Some(id))) if *actual == target && id == "child-20")));
        assert!(
            runtime.child_cache.is_empty(),
            "revealing tabs must not prepare hidden transcripts"
        );
    }

    #[test]
    fn a_selected_tab_carried_off_screen_by_a_reorder_comes_back_into_view() {
        let (mut runtime, _handle) = runtime();
        let target = runtime.target;
        let selected = card_control_id(target.card, "chat-subagent-tab-child-0");
        let scroll_id = card_control_id(target.card, "chat-subagent-tabs");
        runtime.selected_subagent = Some("child-0".into());
        let mut renderer = crate::app::tests::headless_renderer();
        let viewport = Size::new(360.0, 100.0);
        let mut ui = UserInterface::build(
            runtime.child_navigation(360.0, true),
            viewport,
            Cache::new(),
            &mut renderer,
        );
        let before = measure(&mut ui, &renderer, target);
        assert_visible(&ui, before, &selected);
        let mut ui = UserInterface::build(
            runtime.child_navigation(360.0, true),
            viewport,
            ui.into_cache(),
            &mut renderer,
        );
        assert_eq!(
            measure(&mut ui, &renderer, target).offset,
            before.offset,
            "an unmoved selected tab leaves the scroll alone"
        );
        ui.operate(&renderer, &mut Offset(&scroll_id, 0.0));
        let cache = ui.into_cache();
        // Finishing sends it behind every working agent, past the edge.
        Arc::make_mut(&mut runtime.snapshot).subagents[0].status =
            crate::chat::ToolStatus::Succeeded;
        let mut ui = UserInterface::build(
            runtime.child_navigation(360.0, true),
            viewport,
            cache,
            &mut renderer,
        );
        let after = measure(&mut ui, &renderer, target);
        assert!(after.offset > 0.0, "the moved selection is revealed");
        assert_visible(&ui, after, &selected);
        ui.operate(&renderer, &mut Offset(&scroll_id, 0.0));
        let mut ui = UserInterface::build(
            runtime.child_navigation(360.0, true),
            viewport,
            ui.into_cache(),
            &mut renderer,
        );
        assert_eq!(
            measure(&mut ui, &renderer, target).offset,
            0.0,
            "manual browsing away from a settled selection does not snap back"
        );
    }

    /// #5712: a tab chosen under the pointer where the strip's edge cuts it
    /// waits, so the strip does not slide under the pointer, and once the
    /// pointer leaves it is revealed whole with its Stop control, clear of
    /// the fade at the edge the strip continues past.
    #[test]
    fn a_tab_chosen_under_the_pointer_is_revealed_with_its_stop_once_the_pointer_leaves() {
        let (mut runtime, _handle) = runtime();
        Arc::make_mut(&mut runtime.snapshot)
            .capabilities
            .stop_subagent = true;
        let target = runtime.target;
        let tab = |id: &str| card_control_id(target.card, &format!("chat-subagent-tab-{id}"));
        let stop = card_control_id(target.card, super::super::STOP_CONTROL);
        let mut renderer = crate::app::tests::headless_renderer();
        let viewport = Size::new(360.0, 100.0);
        let mut ui = UserInterface::build(
            runtime.child_navigation(360.0, true),
            viewport,
            Cache::new(),
            &mut renderer,
        );
        let start = measure(&mut ui, &renderer, target);
        assert_eq!(start.offset, 0.0);
        let edge = f64::from(start.viewport.x + start.viewport.width);
        let cut = runtime
            .snapshot
            .subagents
            .iter()
            .map(|child| child.id.clone())
            .find(|id| native_bounds(&ui, &tab(id)).is_some_and(|b| b.x0 < edge && b.x1 > edge))
            .expect("a tab the strip's edge cuts");
        let cache = ui.into_cache();

        runtime.child_strip_hold = Some(runtime.child_strip_now());
        runtime.selected_subagent = Some(cut.clone());
        let mut ui = UserInterface::build(
            runtime.child_navigation(360.0, true),
            viewport,
            cache,
            &mut renderer,
        );
        assert_eq!(
            measure(&mut ui, &renderer, target).offset,
            0.0,
            "the strip holds still under the pointer"
        );
        assert_eq!(native_bounds(&ui, &stop), None, "no Stop appears under it");
        let cache = ui.into_cache();

        runtime.child_strip_hold = None;
        let mut ui = UserInterface::build(
            runtime.child_navigation(360.0, true),
            viewport,
            cache,
            &mut renderer,
        );
        let after = measure(&mut ui, &renderer, target);
        assert!(after.offset > 0.0, "revealed once the pointer leaves");
        assert_visible(&ui, after, &tab(&cut));
        let stop = native_bounds(&ui, &stop).expect("its Stop, now it is free to widen");
        assert!(
            stop.x1
                <= f64::from(
                    after.viewport.x + after.viewport.width - crate::interaction::OVERFLOW_FADE
                ) + 0.5,
            "its Stop {stop:?} is clear of the fade at {:?}",
            after.viewport
        );
    }

    /// A reveal shows the tab beside the one it brings in whole, where both
    /// fit, rather than cutting that tab's label at the edge.
    #[test]
    fn a_reveal_shows_the_neighbouring_tab_whole() {
        // Tabs of 60 with 4 between them.
        let tabs: Vec<(f32, f32)> = (0..10)
            .map(|n| (n as f32 * 64.0, n as f32 * 64.0 + 60.0))
            .collect();
        // Toward the end: bringing in the tab at 320..380 with 24 of margin
        // would end at 404, across the next tab; it ends at that tab's end.
        let offset = 404.0 - 200.0;
        assert_eq!(
            whole_neighbour(offset, false, &tabs, (320.0, 380.0), 24.0, 200.0),
            444.0 - 200.0
        );
        // Toward the start: from 296 back to the previous tab's start.
        assert_eq!(
            whole_neighbour(296.0, true, &tabs, (320.0, 380.0), 24.0, 200.0),
            256.0
        );
        // Where the neighbour and the tab together don't fit, it stays.
        assert_eq!(
            whole_neighbour(296.0, true, &tabs, (320.0, 380.0), 24.0, 120.0),
            296.0
        );
        assert_eq!(
            whole_neighbour(284.0, false, &tabs, (320.0, 380.0), 24.0, 120.0),
            284.0
        );
    }
}
