//! Transfers keyboard focus to a fallback control when the focusable control
//! that had it disappears from the wrapped subtree during `Tree::diff`: one
//! control watched by its [`Id`] ([`focus_fallbacks`]), or any at all
//! ([`region_focus_fallback`]). One that is only rebuilt, or drawn elsewhere
//! in the subtree, under the same [`Id`] gets its focus back instead.

use super::pointer_presses;
use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
    widget::{Id, Operation, Tree, operation, tree},
};
use cosmic::iced::{Event, Length, Rectangle, Size, Vector, mouse, touch, window};
use cosmic::{Element, Renderer, Theme};

/// What can take keyboard focus from the controls of a
/// [`region_focus_fallback`] without the reader's asking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Watch {
    /// Nothing, so `content` isn't searched for the control with focus.
    Off,
    /// They are rebuilt in place. One no longer drawn, because it is out of
    /// view or became another kind of row, loses its focus.
    Rebuilt,
    /// They come and go.
    Leaving,
}

/// Wraps `content` so that if any control inside it had keyboard focus and
/// loses it on a subsequent diff, the control with its [`Id`] has focus
/// again, wherever in `content` it now is. Where there is none, and the
/// control was one of those that come and go, focus transfers to `fallback`
/// instead of being dropped. A control needs no [`Id`] for that.
///
/// `fallback` is the one of the diff that takes the control away. `watch`
/// goes by the frame before it: a control focused while it was set still
/// hands on when the diff that takes it clears it.
pub fn region_focus_fallback<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    watch: Watch,
    fallback: Id,
) -> Element<'a, Message> {
    Element::new(FocusFallback {
        content: content.into(),
        pairs: Vec::new(),
        region: Some((watch, fallback)),
        aside: None,
        owner: None,
    })
}

/// [`region_focus_fallback`] for all of `content` but the container `aside`,
/// such as a long list that keeps its own focus. It isn't searched for the
/// control with focus.
///
/// `on_handover` is called once, as `fallback` is given focus and before it can
/// take a key. It hears whether the control left by itself: with no press of
/// the pointer since the one that put the keyboard there, which may have been
/// the last press of all. The next event asks `tells` what the application has
/// to hear of it. That event may be another key, so `tells` mustn't take the
/// key pressed last for the one that took the control away.
pub fn region_focus_fallback_beside<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    watch: Watch,
    fallback: Id,
    aside: Id,
    on_handover: impl Fn(bool) + 'a,
    tells: impl Fn() -> Option<Message> + 'a,
) -> Element<'a, Message> {
    Element::new(FocusFallback {
        content: content.into(),
        pairs: Vec::new(),
        region: Some((watch, fallback)),
        aside: Some(aside),
        owner: Some(Owner {
            on_handover: Box::new(on_handover),
            tells: Box::new(tells),
        }),
    })
}

/// Wraps `content` so that if the `source` of a pair had keyboard focus and
/// disappears (`Some` -> `None`) on a subsequent diff, keyboard focus transfers
/// to its `fallback` instead of being dropped.
///
/// The wrapper itself carries no widget [`Id`], so iced's `Tree::take_all_named`
/// never extracts its state during a window-wide diff. Placed at a stable
/// ancestor above every pair whose placement can move within the subtree (for
/// example, a standalone section transitioning inline inside another section).
pub fn focus_fallbacks<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    pairs: Vec<(Option<Id>, Id)>,
) -> Element<'a, Message> {
    Element::new(FocusFallback {
        content: content.into(),
        pairs,
        region: None,
        aside: None,
        owner: None,
    })
}

struct FocusFallback<'a, Message> {
    content: Element<'a, Message>,
    pairs: Vec<(Option<Id>, Id)>,
    /// How any control inside is watched, and its fallback.
    region: Option<(Watch, Id)>,
    /// The container inside that isn't watched.
    aside: Option<Id>,
    owner: Option<Owner<'a, Message>>,
}

/// Who hears that a region's fallback is given focus.
struct Owner<'a, Message> {
    /// Called as it is given focus, with whether the control that had it left
    /// by itself.
    on_handover: Box<dyn Fn(bool) + 'a>,
    /// Asked by the next event for what the application is told of it.
    tells: Box<dyn Fn() -> Option<Message> + 'a>,
}

struct Watched {
    source: Option<Id>,
    fallback: Id,
    focused: bool,
    bounds: Option<Rectangle>,
}

/// The control inside a watched region that has keyboard focus.
struct Held {
    id: Option<Id>,
    bounds: Option<Rectangle>,
    /// Whether focus goes to the fallback once the control is gone.
    hands_on: bool,
}

/// Where a region's focus goes if the control that had it lost it in a diff.
struct Handover {
    /// The control, where it is still drawn.
    same: Option<Id>,
    fallback: Option<Id>,
    /// The [`pointer_presses`] as the control took the keyboard.
    since: u64,
}

#[derive(Default)]
struct FocusFallbackState {
    watched: Vec<Watched>,
    pending_fallback: Option<Id>,
    held: Option<Held>,
    /// The control last found in `held`, and the [`pointer_presses`] as it
    /// took the keyboard. [`Self::forget`] leaves it: the control may have
    /// focus still, and a press since then is what this tells.
    taken: Option<(Option<Id>, u64)>,
    /// Set by a diff while a control was in `held`.
    pending_region: Option<Handover>,
    /// Whether the fallback was given focus and the application isn't told.
    handed_over: bool,
}

impl FocusFallbackState {
    /// Forgets which controls had focus, as the pointer has moved on.
    fn forget(&mut self) {
        for entry in &mut self.watched {
            entry.focused = false;
        }
        self.held = None;
    }
}

struct ProbeSources<'a> {
    watched: &'a mut [Watched],
    /// Whichever control has focus, watched by its Id or not.
    held: Option<Held>,
    /// A control looked for by its Id, and whether it is there.
    sought: Option<(Id, bool)>,
    offset: Vector,
    clip: Option<Rectangle>,
    entering: Option<(Vector, Rectangle)>,
    /// The container to pass over, and whether the next one entered is it.
    aside: Option<&'a Id>,
    passing: bool,
}

impl<'a> ProbeSources<'a> {
    fn new(watched: &'a mut [Watched], aside: Option<&'a Id>) -> Self {
        Self {
            watched,
            held: None,
            sought: None,
            offset: Vector::ZERO,
            clip: None,
            entering: None,
            aside,
            passing: false,
        }
    }

    fn shown(&self, bounds: Rectangle) -> Option<Rectangle> {
        let moved = bounds + self.offset;
        match self.clip {
            Some(clip) => moved.intersection(&clip),
            None => Some(moved),
        }
    }
}

impl Operation<()> for ProbeSources<'_> {
    fn container(&mut self, id: Option<&Id>, _bounds: Rectangle) {
        self.passing = id.is_some() && id == self.aside;
    }

    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        bounds: Rectangle,
        _content_bounds: Rectangle,
        translation: Vector,
        _state: &mut dyn operation::Scrollable,
    ) {
        self.entering = Some((translation, bounds));
    }

    fn focusable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        let shown = self.shown(bounds);
        if state.is_focused() {
            self.held = Some(Held {
                id: id.cloned(),
                bounds: shown,
                hands_on: false,
            });
        }
        let Some(id) = id else {
            return;
        };
        if let Some((sought, found)) = &mut self.sought {
            *found |= sought == id;
        }
        for entry in self.watched.iter_mut() {
            if entry.source.as_ref() == Some(id) {
                entry.focused = state.is_focused();
                entry.bounds = shown;
            }
        }
    }

    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<()>)) {
        if std::mem::take(&mut self.passing) {
            return;
        }
        let outer = (self.offset, self.clip);
        if let Some((translation, bounds)) = self.entering.take() {
            let clip = bounds + self.offset;
            self.clip = Some(self.clip.map_or(clip, |outer| {
                outer
                    .intersection(&clip)
                    .unwrap_or(Rectangle::new(clip.position(), Size::ZERO))
            }));
            self.offset -= translation;
        }
        operate(self);
        (self.offset, self.clip) = outer;
    }
}

impl<Message> FocusFallback<'_, Message> {
    fn refresh_source_focus(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer) {
        let state = tree.state.downcast_mut::<FocusFallbackState>();
        let watch = self.region.as_ref().map_or(Watch::Off, |(watch, _)| *watch);
        if watch == Watch::Off {
            state.held = None;
            state.taken = None;
        }
        if watch == Watch::Off && !state.watched.iter().any(|entry| entry.source.is_some()) {
            return;
        }
        for entry in &mut state.watched {
            entry.focused = false;
            entry.bounds = None;
        }
        let mut probe = ProbeSources::new(&mut state.watched, self.aside.as_ref());
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut probe);
        state.held = probe.held.filter(|_| watch != Watch::Off).map(|held| Held {
            hands_on: watch == Watch::Leaving,
            ..held
        });
        let taken = state.taken.take();
        state.taken = state.held.as_ref().map(|held| {
            taken
                .filter(|(id, _)| *id == held.id)
                .unwrap_or_else(|| (held.id.clone(), pointer_presses()))
        });
    }

    /// Where a pending region's focus goes, unless a control inside still
    /// has it, and the [`Handover::since`] if that is on to the fallback from
    /// another control.
    fn region_target(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
    ) -> Option<(Id, Option<u64>)> {
        let Handover {
            same,
            fallback,
            since,
        } = tree
            .state
            .downcast_mut::<FocusFallbackState>()
            .pending_region
            .take()?;
        let mut probe = ProbeSources::new(&mut [], self.aside.as_ref());
        probe.sought = same.map(|id| (id, false));
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut probe);
        if probe.held.is_some() {
            return None;
        }
        match probe.sought {
            Some((same, true)) => Some((same, None)),
            sought => fallback.map(|fallback| {
                let hands_over = sought.is_none_or(|(gone, _)| gone != fallback);
                (fallback, hands_over.then_some(since))
            }),
        }
    }

    fn apply_pending_fallback(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
    ) -> bool {
        let region = self.region_target(tree, layout, renderer);
        let state = tree.state.downcast_mut::<FocusFallbackState>();
        let Some((target, hands_over)) = state
            .pending_fallback
            .take()
            .map(|target| (target, None))
            .or(region)
        else {
            return false;
        };
        if let Some(since) = hands_over
            && let Some(owner) = &self.owner
        {
            // An operation has no way to publish a message, so the next event
            // asks for it.
            (owner.on_handover)(since == pointer_presses());
            state.handed_over = true;
        }
        let mut focus = operation::focusable::focus::<()>(target);
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut focus);
        true
    }
}

impl<Message> Widget<Message, Theme, Renderer> for FocusFallback<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<FocusFallbackState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(FocusFallbackState {
            watched: self
                .pairs
                .iter()
                .map(|(source, fallback)| Watched {
                    source: source.clone(),
                    fallback: fallback.clone(),
                    focused: false,
                    bounds: None,
                })
                .collect(),
            ..FocusFallbackState::default()
        })
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<FocusFallbackState>();
        let previous = std::mem::take(&mut state.watched);
        state.watched = self
            .pairs
            .iter()
            .map(|(source, fallback)| {
                let old = previous.iter().find(|entry| entry.fallback == *fallback);
                if let Some(old) = old {
                    if old.source.is_some() && source.is_none() && old.focused {
                        state.pending_fallback = Some(fallback.clone());
                    } else if source.is_some() && state.pending_fallback.as_ref() == Some(fallback)
                    {
                        state.pending_fallback = None;
                    }
                    let same_source = old.source == *source;
                    Watched {
                        source: source.clone(),
                        fallback: fallback.clone(),
                        focused: same_source && old.focused,
                        bounds: if same_source { old.bounds } else { None },
                    }
                } else {
                    Watched {
                        source: source.clone(),
                        fallback: fallback.clone(),
                        focused: false,
                        bounds: None,
                    }
                }
            })
            .collect();
        if state
            .pending_fallback
            .as_ref()
            .is_some_and(|target| !state.watched.iter().any(|entry| entry.fallback == *target))
        {
            state.pending_fallback = None;
        }
        // Whether the control is gone shows only once the content is laid
        // out, as a list decides then which of its rows it holds.
        state.pending_region = self
            .region
            .as_ref()
            .zip(state.held.as_ref().zip(state.taken.as_ref()))
            .map(|((_, fallback), (held, (_, since)))| Handover {
                same: held.id.clone(),
                fallback: held.hands_on.then(|| fallback.clone()),
                since: *since,
            });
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
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.apply_pending_fallback(tree, layout, renderer);
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
        self.refresh_source_focus(tree, layout, renderer);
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
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(_))
            | Event::Touch(touch::Event::FingerPressed { .. }) => {
                let already_captured = shell.is_event_captured();
                let state = tree.state.downcast_mut::<FocusFallbackState>();
                state.pending_fallback = None;
                state.pending_region = None;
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
                let point = cursor.position();
                if already_captured || point.is_none_or(|p| !layout.bounds().contains(p)) {
                    // An earlier widget captured the press, or it landed
                    // outside this subtree.
                    tree.state.downcast_mut::<FocusFallbackState>().forget();
                } else {
                    self.refresh_source_focus(tree, layout, renderer);
                    if shell.is_event_captured() {
                        // A sibling earlier in `self.content` (e.g. the section
                        // header toggle before the grip) may have captured the
                        // press before the grip saw it. Clear `focused` for any
                        // source whose bounds did not contain the pointer.
                        let state = tree.state.downcast_mut::<FocusFallbackState>();
                        state.held = state.held.take().filter(|held| {
                            point.is_some_and(|p| held.bounds.is_some_and(|b| b.contains(p)))
                        });
                        for entry in &mut state.watched {
                            if !point.is_some_and(|p| entry.bounds.is_some_and(|b| b.contains(p))) {
                                entry.focused = false;
                            }
                        }
                    }
                    // A press on the control that has the keyboard puts it
                    // there again.
                    let state = tree.state.downcast_mut::<FocusFallbackState>();
                    if let Some(held) = &state.held
                        && let Some((_, since)) = &mut state.taken
                        && point.is_some_and(|p| held.bounds.is_some_and(|b| b.contains(p)))
                    {
                        *since = pointer_presses();
                    }
                }
            }
            Event::Window(window::Event::RedrawRequested(_)) => {
                if self.apply_pending_fallback(tree, layout, renderer) {
                    shell.request_redraw();
                }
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
                self.refresh_source_focus(tree, layout, renderer);
            }
            Event::Keyboard(_) => {
                // Delegate first so an in-flight Enter meant for the vanished
                // source never triggers the fallback control on the same event.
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
                if self.apply_pending_fallback(tree, layout, renderer) {
                    shell.request_redraw();
                }
                self.refresh_source_focus(tree, layout, renderer);
            }
            Event::A11y(..) => {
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
                self.refresh_source_focus(tree, layout, renderer);
            }
            _ => {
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
            }
        }
        let state = tree.state.downcast_mut::<FocusFallbackState>();
        if std::mem::take(&mut state.handed_over)
            && let Some(message) = self.owner.as_ref().and_then(|owner| (owner.tells)())
        {
            shell.publish(message);
        }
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

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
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
        state: &Tree,
        p: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.content
            .as_widget()
            .a11y_nodes(layout, &state.children[0], p)
    }

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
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
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::advanced::widget::operation::focusable;
    use cosmic::iced::{Point, keyboard, time::Instant};
    use cosmic::widget;

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Msg {
        Title,
        Grip,
        Chevron,
        HandedOver,
    }

    fn header(show_grip: bool, grip_id: Id, chevron_id: Id, other_id: Id) -> Element<'static, Msg> {
        let mut row = Vec::new();
        row.push(
            widget::button::text("Title")
                .id(other_id)
                .width(100)
                .height(30)
                .on_press(Msg::Title)
                .into(),
        );
        if show_grip {
            row.push(
                widget::button::text("Grip")
                    .id(grip_id.clone())
                    .width(80)
                    .height(30)
                    .on_press(Msg::Grip)
                    .into(),
            );
        }
        row.push(
            widget::button::text("Chevron")
                .id(chevron_id.clone())
                .width(80)
                .height(30)
                .on_press(Msg::Chevron)
                .into(),
        );
        focus_fallbacks(
            widget::row::with_children(row),
            vec![(show_grip.then_some(grip_id), chevron_id)],
        )
    }

    fn focused_id(
        element: &mut Element<'static, Msg>,
        tree: &mut Tree,
        node: &layout::Node,
        renderer: &Renderer,
    ) -> Option<Id> {
        let mut op = focusable::find_focused();
        element.as_widget_mut().operate(
            tree,
            Layout::new(node),
            renderer,
            &mut operation::black_box(&mut op),
        );
        match op.finish() {
            operation::Outcome::Some(id) => Some(id),
            _ => None,
        }
    }

    fn focus_id(
        element: &mut Element<'static, Msg>,
        tree: &mut Tree,
        node: &layout::Node,
        renderer: &Renderer,
        id: Id,
    ) {
        let mut op = focusable::focus::<()>(id);
        element
            .as_widget_mut()
            .operate(tree, Layout::new(node), renderer, &mut op);
    }

    #[test]
    fn focus_transfers_to_fallback_under_both_diff_and_diff_isolated() {
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let limits = layout::Limits::new(Size::ZERO, Size::new(300.0, 40.0));
        let grip = Id::new("test.grip");
        let chevron = Id::new("test.chevron");
        let other = Id::new("test.other");

        for isolated in [false, true] {
            // 1. Focused grip disappears -> focus moves to chevron.
            let mut el = header(true, grip.clone(), chevron.clone(), other.clone());
            let mut tree = Tree::new(el.as_widget());
            let node = el.as_widget_mut().layout(&mut tree, &renderer, &limits);
            focus_id(&mut el, &mut tree, &node, &renderer, grip.clone());
            assert_eq!(
                focused_id(&mut el, &mut tree, &node, &renderer),
                Some(grip.clone())
            );

            let mut next = header(false, grip.clone(), chevron.clone(), other.clone());
            if isolated {
                tree.diff_isolated(next.as_widget_mut());
            } else {
                tree.diff(next.as_widget_mut());
            }
            let node = next.as_widget_mut().layout(&mut tree, &renderer, &limits);
            assert_eq!(
                focused_id(&mut next, &mut tree, &node, &renderer),
                Some(chevron.clone()),
                "isolated={isolated}: focus must land on chevron when focused grip disappears"
            );

            // 2. Unfocused grip disappears (focus is on Title) -> Title keeps focus.
            let mut el = header(true, grip.clone(), chevron.clone(), other.clone());
            let mut tree = Tree::new(el.as_widget());
            let node = el.as_widget_mut().layout(&mut tree, &renderer, &limits);
            focus_id(&mut el, &mut tree, &node, &renderer, grip.clone());
            focus_id(&mut el, &mut tree, &node, &renderer, other.clone());
            assert_eq!(
                focused_id(&mut el, &mut tree, &node, &renderer),
                Some(other.clone())
            );

            let mut next = header(false, grip.clone(), chevron.clone(), other.clone());
            if isolated {
                tree.diff_isolated(next.as_widget_mut());
            } else {
                tree.diff(next.as_widget_mut());
            }
            let node = next.as_widget_mut().layout(&mut tree, &renderer, &limits);
            assert_eq!(
                focused_id(&mut next, &mut tree, &node, &renderer),
                Some(other.clone()),
                "isolated={isolated}: removing an unfocused grip must not steal focus"
            );
        }
    }

    #[test]
    fn inflight_enter_does_not_activate_chevron_and_earlier_click_clears_tracked_focus() {
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let viewport = Rectangle::with_size(Size::new(300.0, 40.0));
        let limits = layout::Limits::new(Size::ZERO, viewport.size());
        let grip = Id::new("test.grip");
        let chevron = Id::new("test.chevron");
        let other = Id::new("test.other");

        // 1. In-flight Enter arriving before RedrawRequested must NOT toggle
        //    the chevron, and focus must still transfer to the chevron after.
        let mut el = header(true, grip.clone(), chevron.clone(), other.clone());
        let mut tree = Tree::new(el.as_widget());
        let node = el.as_widget_mut().layout(&mut tree, &renderer, &limits);
        focus_id(&mut el, &mut tree, &node, &renderer, grip.clone());

        let mut next = header(false, grip.clone(), chevron.clone(), other.clone());
        tree.diff_isolated(next.as_widget_mut());
        let node = next.as_widget_mut().layout(&mut tree, &renderer, &limits);

        let enter = Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Enter),
            modified_key: keyboard::Key::Named(keyboard::key::Named::Enter),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        });
        let mut messages = Vec::new();
        next.as_widget_mut().update(
            &mut tree,
            &enter,
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        assert!(
            !messages.contains(&Msg::Chevron),
            "in-flight Enter must not activate chevron: {messages:?}"
        );
        assert_eq!(
            focused_id(&mut next, &mut tree, &node, &renderer),
            Some(chevron.clone())
        );

        // 2. Clicking the earlier Title button (which captures the press before
        //    the grip sees it) clears tracked grip focus, so a later grip
        //    removal does not spuriously focus chevron.
        let mut el = header(true, grip.clone(), chevron.clone(), other.clone());
        let mut tree = Tree::new(el.as_widget());
        let node = el.as_widget_mut().layout(&mut tree, &renderer, &limits);
        focus_id(&mut el, &mut tree, &node, &renderer, grip.clone());
        let mut messages = Vec::new();
        el.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Layout::new(&node),
            mouse::Cursor::Available(Point::new(20.0, 15.0)),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        assert_eq!(
            focused_id(&mut el, &mut tree, &node, &renderer),
            None,
            "a press on another control takes the keyboard off the grip"
        );
        let mut next = header(false, grip.clone(), chevron.clone(), other.clone());
        tree.diff_isolated(next.as_widget_mut());
        let node = next.as_widget_mut().layout(&mut tree, &renderer, &limits);
        let mut messages = Vec::new();
        next.as_widget_mut().update(
            &mut tree,
            &Event::Window(window::Event::RedrawRequested(Instant::now())),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        assert_ne!(
            focused_id(&mut next, &mut tree, &node, &renderer),
            Some(chevron),
            "clicking an earlier sibling must prevent stale grip focus handoff"
        );
    }

    /// The owner hears that the fallback was given focus before a key can
    /// reach it, and only then: the event that carries its message may be a key
    /// that had nothing to do with it. It hears whether the pointer has pressed
    /// since the control took focus.
    #[test]
    fn a_region_tells_its_owner_when_the_fallback_is_given_focus() {
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let viewport = Rectangle::with_size(Size::new(300.0, 40.0));
        let limits = layout::Limits::new(Size::ZERO, viewport.size());
        let [grip, chevron, other] = ["grip", "chevron", "other"].map(Id::new);
        let button = |id: &Id, press: Msg| -> Element<'static, Msg> {
            widget::button::text("Press")
                .id(id.clone())
                .width(80)
                .height(30)
                .on_press(press)
                .into()
        };
        let given = &std::cell::RefCell::new(Vec::new());
        for (held, goes, pressed) in [
            (&grip, true, false),
            (&grip, true, true),
            (&other, false, false),
        ] {
            let region = |show_grip: bool| {
                let mut row = vec![button(&other, Msg::Title), button(&chevron, Msg::Chevron)];
                row.extend(show_grip.then(|| button(&grip, Msg::Grip)));
                region_focus_fallback_beside(
                    widget::row::with_children(row),
                    Watch::Leaving,
                    chevron.clone(),
                    Id::new("aside"),
                    move |by_itself| given.borrow_mut().push(by_itself),
                    || Some(Msg::HandedOver),
                )
            };
            given.borrow_mut().clear();
            super::super::note_pointer_press();
            let mut before = region(true);
            let mut tree = Tree::new(before.as_widget());
            let node = before.as_widget_mut().layout(&mut tree, &renderer, &limits);
            let mut focus = focusable::focus::<()>(held.clone());
            before
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut focus);
            if pressed {
                super::super::note_pointer_press();
            }

            let mut after = region(false);
            tree.diff(after.as_widget_mut());
            let node = after.as_widget_mut().layout(&mut tree, &renderer, &limits);
            let mut count = focusable::count();
            after.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &mut operation::black_box(&mut count),
            );
            let told: Vec<_> = goes.then_some(!pressed).into_iter().collect();
            assert_eq!(*given.borrow(), told, "with the operation that moved it");
            let mut messages = Vec::new();
            for _ in 0..2 {
                after.as_widget_mut().update(
                    &mut tree,
                    &Event::Window(window::Event::RedrawRequested(Instant::now())),
                    Layout::new(&node),
                    mouse::Cursor::Unavailable,
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &viewport,
                );
            }
            assert_eq!(messages.contains(&Msg::HandedOver), goes);
            assert!(messages.len() <= 1, "told once: {messages:?}");
            assert_eq!(*given.borrow(), told, "not again with the next event");
        }
    }

    #[test]
    fn scrolled_hit_test_and_cross_subtree_fallback_preserve_focus_truthfully() {
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let viewport = Rectangle::with_size(Size::new(200.0, 60.0));
        let limits = layout::Limits::new(Size::ZERO, viewport.size());
        let scroll_id = Id::new("test.scroll");
        let top_btn = Id::new("test.top");
        let grip = Id::new("test.scrolled.grip");
        let chevron = Id::new("test.scrolled.chevron");

        // Top spacer button (0..40) + Grip (40..70) + Chevron (70..100) inside
        // a 60px scrollable scrolled 40px down: Grip is now drawn at y=0..30!
        let make = |inline: bool| -> Element<'static, Msg> {
            let content: Element<'static, Msg> = if !inline {
                widget::column::with_children(vec![
                    widget::button::text("Top")
                        .id(top_btn.clone())
                        .width(200)
                        .height(40)
                        .on_press(Msg::Title)
                        .into(),
                    widget::button::text("Grip")
                        .id(grip.clone())
                        .width(200)
                        .height(30)
                        .on_press(Msg::Grip)
                        .into(),
                    widget::button::text("Chevron")
                        .id(chevron.clone())
                        .width(200)
                        .height(30)
                        .on_press(Msg::Chevron)
                        .into(),
                ])
                .into()
            } else {
                // Grip removed and Chevron moved into a nested container
                // (mirroring standalone Workspace transitioning inline).
                widget::container(
                    widget::button::text("Chevron")
                        .id(chevron.clone())
                        .width(200)
                        .height(30)
                        .on_press(Msg::Chevron),
                )
                .into()
            };
            focus_fallbacks(
                widget::scrollable(content).id(scroll_id.clone()).height(60),
                vec![((!inline).then(|| grip.clone()), chevron.clone())],
            )
        };

        let mut el = make(false);
        let mut tree = Tree::new(el.as_widget());
        let node = el.as_widget_mut().layout(&mut tree, &renderer, &limits);
        let mut scroll = operation::scrollable::scroll_to::<()>(
            scroll_id.clone(),
            operation::scrollable::AbsoluteOffset {
                x: None,
                y: Some(40.0),
            },
        );
        el.as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut scroll);
        focus_id(&mut el, &mut tree, &node, &renderer, grip.clone());

        // Clicking at y=45 (Grip's *unscrolled* y, which now shows Chevron)
        // must NOT falsely treat Grip as hit-tested under scroll.
        let mut messages = Vec::new();
        el.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Layout::new(&node),
            mouse::Cursor::Available(Point::new(50.0, 45.0)),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        let state = tree.state.downcast_ref::<FocusFallbackState>();
        assert!(
            !state.watched[0].focused,
            "click at unscrolled grip rect while scrolled must clear tracked focus"
        );

        // Re-focus Grip, then move Chevron into nested container with Grip gone:
        // focus transfers across subtrees to Chevron.
        focus_id(&mut el, &mut tree, &node, &renderer, grip.clone());
        let mut inlined = make(true);
        tree.diff_isolated(inlined.as_widget_mut());
        let node = inlined
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert_eq!(
            focused_id(&mut inlined, &mut tree, &node, &renderer),
            Some(chevron)
        );
    }
}
