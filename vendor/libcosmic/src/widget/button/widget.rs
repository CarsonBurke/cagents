// Copyright 2019 H�ctor Ram�n, Iced contributors
// Copyright 2023 System76 <info@system76.com>
// SPDX-License-Identifier: MIT

//! Allow your users to perform actions by pressing a button.
//!
//! A [`Button`] has some local [`State`].

use iced::Alignment;
use iced_runtime::core::widget::Id;
use iced_runtime::{Action, Task, keyboard, task};

use iced_core::event::{self, Event};
use iced_core::renderer::{self, Quad, Renderer};
use iced_core::widget::Operation;
use iced_core::widget::tree::{self, Tree};
use iced_core::{
    Background, Border, Clipboard, Color, Layout, Length, Padding, Point, Rectangle, Shadow, Shell,
    Size, Vector, Widget, layout, mouse, overlay, svg, touch,
};
use iced_renderer::core::widget::operation;

use crate::theme::THEME;

pub use super::style::{Catalog, Style};

/// Internally defines different button widget variants.
enum Variant<Message> {
    Normal,
    Image {
        close_icon: svg::Handle,
        on_remove: Option<Message>,
    },
}

/// A generic button which emits a message when pressed.
#[allow(missing_debug_implementations)]
#[must_use]
pub struct Button<'a, Message> {
    id: Id,
    #[cfg(feature = "a11y")]
    name: Option<std::borrow::Cow<'a, str>>,
    #[cfg(feature = "a11y")]
    description: Option<iced_accessibility::Description<'a>>,
    #[cfg(feature = "a11y")]
    label: Option<Vec<iced_accessibility::accesskit::NodeId>>,
    content: crate::Element<'a, Message>,
    on_press: Option<Box<dyn Fn(Vector, Rectangle) -> Message + 'a>>,
    on_press_down: Option<Box<dyn Fn(Vector, Rectangle) -> Message + 'a>>,
    width: Length,
    height: Length,
    padding: Padding,
    selected: bool,
    style: crate::theme::Button,
    variant: Variant<Message>,
    force_enabled: bool,
    focus_stop: bool,
    tab_stop: bool,
    acts_on_press: bool,
    #[cfg(feature = "a11y")]
    current: bool,
}

impl<'a, Message: Clone + 'a> Button<'a, Message> {
    /// Creates a new [`Button`] with the given content.
    pub(super) fn new(content: impl Into<crate::Element<'a, Message>>) -> Self {
        Self {
            id: Id::unique(),
            #[cfg(feature = "a11y")]
            name: None,
            #[cfg(feature = "a11y")]
            description: None,
            #[cfg(feature = "a11y")]
            label: None,
            content: content.into(),
            on_press: None,
            on_press_down: None,
            width: Length::Shrink,
            height: Length::Shrink,
            padding: Padding::new(5.0),
            selected: false,
            style: crate::theme::Button::default(),
            variant: Variant::Normal,
            force_enabled: false,
            focus_stop: false,
            tab_stop: true,
            acts_on_press: false,
            #[cfg(feature = "a11y")]
            current: false,
        }
    }

    pub fn new_image(
        content: impl Into<crate::Element<'a, Message>>,
        on_remove: Option<Message>,
    ) -> Self {
        Self {
            id: Id::unique(),
            #[cfg(feature = "a11y")]
            name: None,
            #[cfg(feature = "a11y")]
            description: None,
            force_enabled: false,
            focus_stop: false,
            tab_stop: true,
            acts_on_press: false,
            #[cfg(feature = "a11y")]
            current: false,
            #[cfg(feature = "a11y")]
            label: None,
            content: content.into(),
            on_press: None,
            on_press_down: None,
            width: Length::Shrink,
            height: Length::Shrink,
            padding: Padding::new(5.0),
            selected: false,
            style: crate::theme::Button::default(),
            variant: Variant::Image {
                on_remove,
                close_icon: crate::widget::icon::from_name("window-close-symbolic")
                    .size(8)
                    .icon()
                    .into_svg_handle()
                    .unwrap_or_else(|| {
                        let bytes: &'static [u8] = &[];
                        iced_core::svg::Handle::from_memory(bytes)
                    }),
            },
        }
    }

    /// Sets the [`Id`] of the [`Button`].
    #[inline]
    pub fn id(mut self, id: Id) -> Self {
        self.id = id;
        self
    }

    /// Sets the width of the [`Button`].
    #[inline]
    pub fn width(mut self, width: impl Into<Length>) -> Self {
        self.width = width.into();
        self
    }

    /// Sets the height of the [`Button`].
    #[inline]
    pub fn height(mut self, height: impl Into<Length>) -> Self {
        self.height = height.into();
        self
    }

    /// Sets the [`Padding`] of the [`Button`].
    #[inline]
    pub fn padding<P: Into<Padding>>(mut self, padding: P) -> Self {
        self.padding = padding.into();
        self
    }

    /// Sets the message that will be produced when the [`Button`] is pressed and released.
    ///
    /// Unless `on_press` or `on_press_down` is called, the [`Button`] will be disabled.
    #[inline]
    pub fn on_press(mut self, on_press: Message) -> Self {
        self.on_press = Some(Box::new(move |_, _| on_press.clone()));
        self
    }

    /// Sets the message that will be produced when the [`Button`] is pressed and released.
    ///
    /// Unless `on_press` or `on_press_down` is called, the [`Button`] will be disabled.
    #[inline]
    pub fn on_press_with_rectangle(
        mut self,
        on_press: impl Fn(Vector, Rectangle) -> Message + 'a,
    ) -> Self {
        self.on_press = Some(Box::new(on_press));
        self
    }

    /// Sets the message that will be produced when the [`Button`] is pressed,
    ///
    /// Unless `on_press` or `on_press_down` is called, the [`Button`] will be disabled.
    #[inline]
    pub fn on_press_down(mut self, on_press: Message) -> Self {
        self.on_press_down = Some(Box::new(move |_, _| on_press.clone()));
        self
    }

    /// Sets the message that will be produced when the [`Button`] is pressed,
    ///
    /// Unless `on_press` or `on_press_down` is called, the [`Button`] will be disabled.
    #[inline]
    pub fn on_press_down_with_rectange(
        mut self,
        on_press: impl Fn(Vector, Rectangle) -> Message + 'a,
    ) -> Self {
        self.on_press_down = Some(Box::new(on_press));
        self
    }

    /// Sets the message that will be produced when the [`Button`] is pressed,
    /// if `Some`.
    ///
    /// If `None`, the [`Button`] will be disabled.
    #[inline]
    pub fn on_press_maybe(mut self, on_press: Option<Message>) -> Self {
        if let Some(m) = on_press {
            self.on_press(m)
        } else {
            self.on_press = None;
            self
        }
    }

    /// Sets the message that will be produced when the [`Button`] is pressed and released.
    ///
    /// Unless `on_press` or `on_press_down` is called, the [`Button`] will be disabled.
    #[inline]
    pub fn on_press_maybe_with_rectangle(
        mut self,
        on_press: impl Fn(Vector, Rectangle) -> Message + 'a,
    ) -> Self {
        self.on_press = Some(Box::new(on_press));
        self
    }

    /// Sets the message that will be produced when the [`Button`] is pressed,
    /// if `Some`.
    ///
    /// If `None`, the [`Button`] will be disabled.
    #[inline]
    pub fn on_press_down_maybe(mut self, on_press: Option<Message>) -> Self {
        if let Some(m) = on_press {
            self.on_press(m)
        } else {
            self.on_press_down = None;
            self
        }
    }

    /// Sets the message that will be produced when the [`Button`] is pressed and released.
    ///
    /// Unless `on_press` or `on_press_down` is called, the [`Button`] will be disabled.
    #[inline]
    pub fn on_press_down_maybe_with_rectangle(
        mut self,
        on_press: impl Fn(Vector, Rectangle) -> Message + 'a,
    ) -> Self {
        self.on_press_down = Some(Box::new(on_press));
        self
    }

    /// Sets the the [`Button`] to enabled whether or not it has handlers for on press.
    #[inline]
    pub fn force_enabled(mut self, enabled: bool) -> Self {
        self.force_enabled = enabled;
        self
    }

    /// Keeps the [`Button`] a Tab stop while it is disabled, for one disabled
    /// for a moment, so the keyboard can rest on it until it is back.
    #[inline]
    pub fn focus_stop(mut self, focus_stop: bool) -> Self {
        self.focus_stop = focus_stop;
        self
    }

    /// Whether Tab stops at the [`Button`], as it does by default. One that
    /// does what the control beside it does, such as a row's chevron, needs no
    /// stop of its own. It can still be pressed, and focused by its id.
    #[inline]
    pub fn tab_stop(mut self, tab_stop: bool) -> Self {
        self.tab_stop = tab_stop;
        self
    }

    /// Has the mouse do what `on_press` gives as it is pressed, rather than as
    /// it is let go over the [`Button`], for one that only shows something
    /// else, such as a list's row. A press can't be taken back by moving away,
    /// so not for one that makes, changes or deletes anything. A finger, which
    /// may be about to scroll, still acts as it lifts.
    #[inline]
    pub fn acts_on_press(mut self, acts_on_press: bool) -> Self {
        self.acts_on_press = acts_on_press;
        self
    }

    /// Announces the [`Button`] as the selected one of its list, which
    /// [`Self::selected`] only draws.
    #[cfg(feature = "a11y")]
    #[inline]
    pub fn current(mut self, current: bool) -> Self {
        self.current = current;
        self
    }

    /// Sets the widget to a selected state.
    ///
    /// Displays a selection indicator on image buttons.
    #[inline]
    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;

        self
    }

    /// Sets the style variant of this [`Button`].
    #[inline]
    pub fn class(mut self, style: crate::theme::Button) -> Self {
        self.style = style;
        self
    }

    #[cfg(feature = "a11y")]
    /// Sets the name of the [`Button`].
    pub fn name(mut self, name: impl Into<std::borrow::Cow<'a, str>>) -> Self {
        self.name = Some(name.into());
        self
    }

    #[cfg(feature = "a11y")]
    /// Sets the description of the [`Button`].
    pub fn description_widget<T: iced_accessibility::Describes>(mut self, description: &T) -> Self {
        self.description = Some(iced_accessibility::Description::Id(
            description.description(),
        ));
        self
    }

    #[cfg(feature = "a11y")]
    /// Sets the description of the [`Button`].
    pub fn description(mut self, description: impl Into<std::borrow::Cow<'a, str>>) -> Self {
        self.description = Some(iced_accessibility::Description::Text(description.into()));
        self
    }

    #[cfg(feature = "a11y")]
    /// Sets the label of the [`Button`].
    pub fn label(mut self, label: &dyn iced_accessibility::Labels) -> Self {
        self.label = Some(label.label().into_iter().map(|l| l.into()).collect());
        self
    }
}

impl<'a, Message: 'a + Clone> Widget<Message, crate::Theme, crate::Renderer>
    for Button<'a, Message>
{
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::new())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }

    fn size(&self) -> iced_core::Size<Length> {
        iced_core::Size::new(self.width, self.height)
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &crate::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout(
            renderer,
            limits,
            self.width,
            self.height,
            self.padding,
            |renderer, limits| {
                self.content
                    .as_widget_mut()
                    .layout(&mut tree.children[0], renderer, limits)
            },
        )
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &crate::Renderer,
        operation: &mut dyn Operation<()>,
    ) {
        operation.container(None, layout.bounds());
        operation.traverse(&mut |operation| {
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout
                    .children()
                    .next()
                    .unwrap()
                    .with_virtual_offset(layout.virtual_offset()),
                renderer,
                operation,
            );
        });
        let state = tree.state.downcast_mut::<State>();
        let stops = self.tab_stop
            && (self.on_press.is_some() || self.on_press_down.is_some() || self.focus_stop);
        if stops {
            operation.focusable(Some(&self.id), layout.bounds(), state);
        } else {
            operation.focusable(Some(&self.id), layout.bounds(), &mut PassedOver(state));
        }
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &crate::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if let Variant::Image {
            on_remove: Some(on_remove),
            ..
        } = &self.variant
        {
            // Capture mouse/touch events on the removal button
            match event {
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
                | Event::Touch(touch::Event::FingerPressed { .. }) => {
                    if let Some(position) = cursor.position() {
                        if removal_bounds(layout.bounds(), 4.0).contains(position) {
                            shell.publish(on_remove.clone());
                            shell.capture_event();
                            return;
                        }
                    }
                }

                _ => (),
            }
        }
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout
                .children()
                .next()
                .unwrap()
                .with_virtual_offset(layout.virtual_offset()),
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        if shell.is_event_captured() {
            // A press that another widget took has moved the keyboard on. One
            // on a control inside the button leaves it where it is.
            if matches!(
                event,
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
                    | Event::Touch(touch::Event::FingerPressed { .. })
            ) && !cursor.is_over(layout.bounds())
            {
                let state = tree.state.downcast_mut::<State>();
                if state.is_focused {
                    state.unfocus();
                    shell.request_redraw();
                }
            }
            return;
        }

        let (on_press, on_press_down) = match event {
            Event::Mouse(_) if self.acts_on_press => (None, self.on_press.as_deref()),
            _ => (self.on_press.as_deref(), self.on_press_down.as_deref()),
        };
        update(
            self.id.clone(),
            event,
            layout,
            cursor,
            shell,
            on_press,
            on_press_down,
            || tree.state.downcast_mut::<State>(),
        )
    }

    #[allow(clippy::too_many_lines)]
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut crate::Renderer,
        theme: &crate::Theme,
        renderer_style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        if !viewport.intersects(&bounds) {
            return;
        }

        // FIXME: Why is there no content layout
        let Some(content_layout) = layout.children().next() else {
            return;
        };

        let mut headerbar_alpha = None;

        let is_enabled =
            self.on_press.is_some() || self.on_press_down.is_some() || self.force_enabled;
        let is_mouse_over = cursor.position().is_some_and(|p| bounds.contains(p));

        let state = tree.state.downcast_ref::<State>();

        let mut styling = if !is_enabled {
            let disabled = theme.disabled(&self.style);
            // A button disabled while it holds the keyboard keeps its focus
            // ring, so the keyboard isn't left somewhere it can't be seen.
            if state.is_focused {
                let focused = theme.active(true, self.selected, &self.style);
                let resting = theme.active(false, self.selected, &self.style);
                let mut style = Style {
                    outline_width: focused.outline_width,
                    outline_color: focused.outline_color,
                    ..disabled
                };
                // A ring drawn inside the button is a border that only focus
                // gives it.
                if (focused.border_width, focused.border_color)
                    != (resting.border_width, resting.border_color)
                {
                    style.border_width = focused.border_width;
                    style.border_color = focused.border_color;
                }
                // A soft focus fill applied to a quiet button must stay
                // visible while it is disabled so keyboard focus is never lost.
                if focused.background != resting.background {
                    style.background = focused.background;
                }
                style
            } else {
                disabled
            }
        } else if is_mouse_over {
            if state.is_pressed {
                if !self.selected && matches!(self.style, crate::theme::Button::HeaderBar) {
                    headerbar_alpha = Some(0.8);
                }

                theme.pressed(state.is_focused, self.selected, &self.style)
            } else {
                if !self.selected && matches!(self.style, crate::theme::Button::HeaderBar) {
                    headerbar_alpha = Some(0.8);
                }
                theme.hovered(state.is_focused, self.selected, &self.style)
            }
        } else {
            if !self.selected && matches!(self.style, crate::theme::Button::HeaderBar) {
                headerbar_alpha = Some(0.75);
            }

            theme.active(state.is_focused, self.selected, &self.style)
        };
        if matches!(
            self.style,
            crate::theme::Button::MenuItem | crate::theme::Button::MenuFolder
        ) {
            match theme.list_item_position {
                Some((Alignment::Start, _)) => {
                    styling.border_radius =
                        styling.border_radius.bottom(theme.cosmic().radius_0()[3]);
                }
                Some((Alignment::End, _)) => {
                    styling.border_radius = styling.border_radius.top(theme.cosmic().radius_0()[0]);
                }
                Some((Alignment::Center, _)) => {}
                None => {
                    styling.border_radius = theme.cosmic().radius_0().into();
                }
            }
        }

        let mut icon_color = styling.icon_color.unwrap_or(renderer_style.icon_color);

        // Menu roots share the color that icons get in the header.
        let mut text_color = if matches!(self.style, crate::theme::Button::MenuRoot) {
            icon_color
        } else {
            styling.text_color.unwrap_or(renderer_style.text_color)
        };

        if let Some(alpha) = headerbar_alpha {
            icon_color.a = alpha;
            text_color.a = alpha;
        }

        draw::<_, crate::Theme>(
            renderer,
            bounds,
            *viewport,
            &styling,
            |renderer, _styling| {
                self.content.as_widget().draw(
                    &tree.children[0],
                    renderer,
                    theme,
                    &renderer::Style {
                        icon_color,
                        text_color,
                        scale_factor: renderer_style.scale_factor,
                    },
                    content_layout.with_virtual_offset(layout.virtual_offset()),
                    cursor,
                    &viewport.intersection(&bounds).unwrap_or_default(),
                );
            },
            matches!(self.variant, Variant::Image { .. }),
        );

        if let Variant::Image {
            close_icon,
            on_remove,
        } = &self.variant
        {
            renderer.with_layer(*viewport, |renderer| {
                let selection_background = theme.selection_background();

                let c_rad = THEME.lock().unwrap().cosmic().corner_radii;

                if self.selected {
                    renderer.fill_quad(
                        Quad {
                            bounds: Rectangle {
                                width: 24.0,
                                height: 20.0,
                                x: bounds.x + styling.border_width,
                                y: bounds.y + (bounds.height - 20.0 - styling.border_width),
                            },
                            border: Border {
                                radius: [
                                    c_rad.radius_0[0],
                                    c_rad.radius_s[1],
                                    c_rad.radius_0[2],
                                    c_rad.radius_s[3],
                                ]
                                .into(),
                                ..Default::default()
                            },
                            shadow: Shadow::default(),
                            snap: true,
                        },
                        selection_background,
                    );

                    let svg_handle = svg::Svg::new(crate::widget::common::object_select().clone())
                        .color(icon_color);
                    let bounds = Rectangle {
                        width: 16.0,
                        height: 16.0,
                        x: bounds.x + 5.0 + styling.border_width,
                        y: bounds.y + (bounds.height - 18.0 - styling.border_width),
                    };
                    if bounds.intersects(viewport) {
                        iced_core::svg::Renderer::draw_svg(renderer, svg_handle, bounds, bounds);
                    }
                }

                if on_remove.is_some() {
                    if let Some(position) = cursor.position() {
                        if bounds.contains(position) {
                            let bounds = removal_bounds(layout.bounds(), 4.0);
                            renderer.fill_quad(
                                renderer::Quad {
                                    bounds,
                                    shadow: Shadow::default(),
                                    border: Border {
                                        radius: c_rad.radius_m.into(),
                                        ..Default::default()
                                    },
                                    snap: true,
                                },
                                selection_background,
                            );
                            let svg_handle = svg::Svg::new(close_icon.clone()).color(icon_color);
                            iced_core::svg::Renderer::draw_svg(
                                renderer,
                                svg_handle,
                                Rectangle {
                                    width: 16.0,
                                    height: 16.0,
                                    x: bounds.x + 4.0,
                                    y: bounds.y + 4.0,
                                },
                                Rectangle {
                                    width: 16.0,
                                    height: 16.0,
                                    x: bounds.x + 4.0,
                                    y: bounds.y + 4.0,
                                },
                            );
                        }
                    }
                }
            });
        }
    }

    fn mouse_interaction(
        &self,
        _tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &crate::Renderer,
    ) -> mouse::Interaction {
        mouse_interaction(
            layout.with_virtual_offset(layout.virtual_offset()),
            cursor,
            self.on_press.is_some(),
        )
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &crate::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, crate::Theme, crate::Renderer>> {
        // The child layout is already absolute; `translation` stays the
        // ancestors' screen offset rather than also gaining this position.
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout
                .children()
                .next()?
                .with_virtual_offset(layout.virtual_offset()),
            renderer,
            viewport,
            translation,
        )
    }

    #[cfg(feature = "a11y")]
    /// get the a11y nodes for the widget
    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        state: &Tree,
        p: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        use iced_accessibility::accesskit::{Action, Node, NodeId, Rect, Role};
        use iced_accessibility::{A11yNode, A11yTree};
        // TODO why is state None sometimes?
        if matches!(state.state, iced_core::widget::tree::State::None) {
            tracing::info!("Button state is missing.");
            return A11yTree::default();
        }

        let child_layout = layout.children().next().unwrap();
        let child_tree = state.children.first();

        let Rectangle {
            x,
            y,
            width,
            height,
        } = layout.bounds() - layout.virtual_offset();
        let bounds = Rect::new(x as f64, y as f64, (x + width) as f64, (y + height) as f64);
        let is_hovered = state.state.downcast_ref::<State>().is_hovered;

        let mut node = Node::new(Role::Button);
        node.add_action(Action::Focus);
        node.add_action(Action::Click);
        node.set_bounds(bounds);
        let child_tree = child_tree.map(|child_tree| {
            self.content.as_widget().a11y_nodes(
                child_layout.with_virtual_offset(layout.virtual_offset()),
                child_tree,
                p,
            )
        });

        if let Some(name) = self.name.as_ref().filter(|name| !name.is_empty()) {
            node.set_label(name.clone());
        } else if self.label.is_none()
            && let Some(name) = child_tree.as_ref().and_then(name_from_content)
        {
            node.set_label(name);
        }
        match self.description.as_ref() {
            Some(iced_accessibility::Description::Id(id)) => {
                node.set_described_by(id.iter().cloned().map(NodeId::from).collect::<Vec<_>>());
            }
            Some(iced_accessibility::Description::Text(text)) => {
                node.set_description(text.clone());
            }
            None => {}
        }

        if let Some(label) = self.label.as_ref() {
            node.set_labelled_by(label.clone());
        }

        if self.on_press.is_none() {
            node.set_disabled();
        }
        if self.current {
            node.set_selected(true);
        }
        // TODO hover
        // if is_hovered {
        //     node.set_hovered();
        // }

        if let Some(child_tree) = child_tree {
            A11yTree::node_with_child_tree(A11yNode::new(node, self.id.clone()), child_tree)
        } else {
            A11yTree::leaf(node, self.id.clone())
        }
    }

    fn id(&self) -> Option<Id> {
        Some(self.id.clone())
    }

    fn set_id(&mut self, id: Id) {
        self.id = id;
    }
}

/// The text a button shows, in reading order, as the name of one given none.
/// A control inside it has a name of its own, so its text is left out.
#[cfg(feature = "a11y")]
fn name_from_content(content: &iced_accessibility::A11yTree) -> Option<String> {
    use iced_accessibility::A11yNode;
    use iced_accessibility::accesskit::{Action, NodeId, Role};

    fn collect<'a>(node: &'a A11yNode, descendants: &'a [A11yNode], words: &mut Vec<&'a str>) {
        let node = node.node();
        if node.supports_action(Action::Click) || node.supports_action(Action::Focus) {
            return;
        }
        if matches!(node.role(), Role::Label | Role::Paragraph) {
            words.extend(node.label().filter(|text| !text.trim().is_empty()));
            return;
        }
        for child in node.children() {
            if let Some(child) = descendants
                .iter()
                .find(|node| NodeId::from(node.id().clone()) == *child)
            {
                collect(child, descendants, words);
            }
        }
    }

    let mut words = Vec::new();
    for node in content.root() {
        collect(node, content.children(), &mut words);
    }
    (!words.is_empty()).then(|| words.join(" "))
}

impl<'a, Message: Clone + 'a> From<Button<'a, Message>> for crate::Element<'a, Message> {
    fn from(button: Button<'a, Message>) -> Self {
        Self::new(button)
    }
}

/// The local state of a [`Button`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(clippy::struct_field_names)]
pub struct State {
    is_hovered: bool,
    is_pressed: bool,
    is_focused: bool,
    held: keyboard::Held,
}

impl State {
    /// Creates a new [`State`].
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns whether the [`Button`] is currently focused or not.
    #[inline]
    pub fn is_focused(self) -> bool {
        self.is_focused
    }

    /// Returns whether the [`Button`] is currently hovered or not.
    #[inline]
    pub fn is_hovered(self) -> bool {
        self.is_hovered
    }

    /// Focuses the [`Button`].
    #[inline]
    pub fn focus(&mut self) {
        self.is_focused = true;
    }

    /// Unfocuses the [`Button`].
    #[inline]
    pub fn unfocus(&mut self) {
        self.is_focused = false;
    }
}

/// Processes the given [`Event`] and updates the [`State`] of a [`Button`]
/// accordingly.
#[allow(clippy::needless_pass_by_value, clippy::too_many_arguments)]
pub fn update<'a, Message: Clone>(
    _id: Id,
    event: &Event,
    layout: Layout<'_>,
    cursor: mouse::Cursor,
    shell: &mut Shell<'_, Message>,
    on_press: Option<&dyn Fn(Vector, Rectangle) -> Message>,
    on_press_down: Option<&dyn Fn(Vector, Rectangle) -> Message>,
    state: impl FnOnce() -> &'a mut State,
) {
    match event {
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
        | Event::Touch(touch::Event::FingerPressed { .. }) => {
            // Unfocus the button on clicks in case another widget was clicked.
            let state = state();
            state.unfocus();

            if on_press.is_some() || on_press_down.is_some() {
                let bounds = layout.bounds();

                if cursor.is_over(bounds) {
                    state.is_pressed = true;
                    shell.request_redraw();

                    if let Some(on_press_down) = on_press_down {
                        let msg = (on_press_down)(layout.virtual_offset(), layout.bounds());
                        shell.publish(msg);
                    }

                    shell.capture_event();
                    return;
                }
            }
        }
        Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
        | Event::Touch(touch::Event::FingerLifted { .. }) => {
            if let Some(on_press) = on_press {
                let state = state();

                if state.is_pressed {
                    state.is_pressed = false;

                    let bounds = layout.bounds();

                    if cursor.is_over(bounds) {
                        let msg = (on_press)(layout.virtual_offset(), layout.bounds());
                        shell.publish(msg);
                    }

                    shell.capture_event();
                    return;
                }
            } else {
                // Also one disabled between a press and its release: left
                // pressed, it would take a later release for its own.
                let state = state();
                if state.is_pressed {
                    state.is_pressed = false;
                    shell.request_redraw();
                }
            }
        }
        #[cfg(feature = "a11y")]
        Event::A11y(event_id, iced_accessibility::accesskit::ActionRequest { action, .. })
            if iced_accessibility::IdEq::eq(event_id, &_id) =>
        {
            let state = state();
            if let Some(on_press) = matches!(action, iced_accessibility::accesskit::Action::Click)
                .then_some(on_press)
                .flatten()
            {
                state.is_pressed = false;
                let msg = (on_press)(layout.virtual_offset(), layout.bounds());

                shell.publish(msg);
            }
            shell.capture_event();
            return;
        }
        Event::Keyboard(key_event) => {
            let state = state();
            // A held Enter presses only the button it went down on, not the
            // one its press handed focus to.
            let admitted = state.held.admits(key_event, state.is_focused);
            if let Some(on_press) = on_press
                && let keyboard::Event::KeyPressed { key, .. } = key_event
                && state.is_focused
                && *key == keyboard::Key::Named(keyboard::key::Named::Enter)
            {
                if admitted {
                    shell.publish((on_press)(layout.virtual_offset(), layout.bounds()));
                }
                shell.capture_event();
            }
        }
        Event::Mouse(mouse::Event::CursorMoved { .. })
        | Event::Touch(touch::Event::FingerMoved { .. }) => {
            let state = state();
            let is_hovered = cursor.is_over(layout.bounds());
            if state.is_hovered != is_hovered {
                state.is_hovered = is_hovered;
                shell.request_redraw();
            }
        }
        Event::Touch(touch::Event::FingerLost { .. }) | Event::Mouse(mouse::Event::CursorLeft) => {
            let state = state();

            if state.is_hovered || state.is_pressed {
                shell.request_redraw();
            }
            state.is_hovered = false;
            state.is_pressed = false;
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
pub fn draw<Renderer: iced_core::Renderer, Theme>(
    renderer: &mut Renderer,
    bounds: Rectangle,
    viewport_bounds: Rectangle,
    styling: &super::style::Style,
    draw_contents: impl FnOnce(&mut Renderer, &Style),
    is_image: bool,
) where
    Theme: super::style::Catalog,
{
    let doubled_border_width = styling.border_width * 2.0;
    let doubled_outline_width = styling.outline_width * 2.0;

    if styling.outline_width > 0.0 {
        renderer.fill_quad(
            renderer::Quad {
                bounds: Rectangle {
                    x: bounds.x - styling.border_width - styling.outline_width,
                    y: bounds.y - styling.border_width - styling.outline_width,
                    width: bounds.width + doubled_border_width + doubled_outline_width,
                    height: bounds.height + doubled_border_width + doubled_outline_width,
                },
                border: Border {
                    width: styling.outline_width,
                    color: styling.outline_color,
                    radius: styling.border_radius,
                },
                shadow: Shadow::default(),
                snap: true,
            },
            Color::TRANSPARENT,
        );
    }

    if styling.background.is_some() || styling.border_width > 0.0 {
        if styling.shadow_offset != Vector::default() {
            // TODO: Implement proper shadow support
            renderer.fill_quad(
                renderer::Quad {
                    bounds: Rectangle {
                        x: bounds.x + styling.shadow_offset.x,
                        y: bounds.y + styling.shadow_offset.y,
                        width: bounds.width,
                        height: bounds.height,
                    },
                    border: Border {
                        radius: styling.border_radius,
                        ..Default::default()
                    },
                    shadow: Shadow::default(),
                    snap: true,
                },
                Background::Color([0.0, 0.0, 0.0, 0.5].into()),
            );
        }

        // Draw the button background first.
        if let Some(background) = styling.background {
            renderer.fill_quad(
                renderer::Quad {
                    bounds,
                    border: Border {
                        radius: styling.border_radius,
                        ..Default::default()
                    },
                    shadow: Shadow::default(),
                    snap: true,
                },
                background,
            );
        }

        // Then button overlay if any.
        if let Some(overlay) = styling.overlay {
            renderer.fill_quad(
                renderer::Quad {
                    bounds,
                    border: Border {
                        radius: styling.border_radius,
                        ..Default::default()
                    },
                    shadow: Shadow::default(),
                    snap: true,
                },
                overlay,
            );
        }

        // Then draw the button contents onto the background.
        draw_contents(renderer, styling);

        let mut clipped_bounds = viewport_bounds.intersection(&bounds).unwrap_or_default();
        clipped_bounds.height += styling.border_width;
        clipped_bounds.width += 1.0;

        // Finish by drawing the border above the contents.
        renderer.with_layer(clipped_bounds, |renderer| {
            renderer.fill_quad(
                renderer::Quad {
                    bounds,
                    border: Border {
                        width: styling.border_width,
                        color: styling.border_color,
                        radius: styling.border_radius,
                    },
                    shadow: Shadow::default(),
                    snap: true,
                },
                Color::TRANSPARENT,
            );
        })
    } else {
        draw_contents(renderer, styling);
    }
}

/// Computes the layout of a [`Button`].
pub fn layout<Renderer>(
    renderer: &Renderer,
    limits: &layout::Limits,
    width: Length,
    height: Length,
    padding: Padding,
    layout_content: impl FnOnce(&Renderer, &layout::Limits) -> layout::Node,
) -> layout::Node {
    let limits = limits.width(width).height(height);

    // The content keeps its own height rather than being stretched to a
    // fixed-height button's: text and a row stretched that way draw what
    // they hold from their top, so a label in a fixed-height row sat high
    // unless every caller filled and centred its content itself. Content
    // that fills keeps filling, and the minimum width stays, so a label
    // centred across a fixed-width button stays centred.
    let content_limits = limits.shrink(padding);
    let content_limits = layout::Limits::with_compression(
        Size::new(content_limits.min().width, 0.0),
        content_limits.max(),
        content_limits.compression(),
    );
    let mut content = layout_content(renderer, &content_limits);
    let padding = padding.fit(content.size(), limits.max());
    let size = limits
        .shrink(padding)
        .resolve(width, height, content.size())
        .expand(padding);

    // A button taller than its content centres it vertically, as
    // libcosmic's own text and icon buttons do with a row of their height.
    let slack = (size.height - padding.top - padding.bottom - content.size().height).max(0.0);
    content = content.move_to(Point::new(padding.left, padding.top + slack / 2.0));

    layout::Node::with_children(size, vec![content])
}

/// Returns the [`mouse::Interaction`] of a [`Button`].
#[must_use]
pub fn mouse_interaction(
    layout: Layout<'_>,
    cursor: mouse::Cursor,
    is_enabled: bool,
) -> mouse::Interaction {
    let is_mouse_over = cursor.is_over(layout.bounds());

    if is_mouse_over && is_enabled {
        mouse::Interaction::Pointer
    } else {
        mouse::Interaction::default()
    }
}

/// Produces a [`Task`] that focuses the [`Button`] with the given [`Id`].
pub fn focus<Message: 'static>(id: Id) -> Task<Message> {
    task::effect(Action::Widget(Box::new(operation::focusable::focus(id))))
}

impl operation::Focusable for State {
    #[inline]
    fn is_focused(&self) -> bool {
        Self::is_focused(*self)
    }

    #[inline]
    fn focus(&mut self) {
        Self::focus(self);
    }

    #[inline]
    fn unfocus(&mut self) {
        Self::unfocus(self);
    }
}

/// The focus of a [`Button`] that is no Tab stop: keyboard traversal passes
/// it over, while operations still find it and focus aimed at it by id lands.
struct PassedOver<'a>(&'a mut State);

impl operation::Focusable for PassedOver<'_> {
    #[inline]
    fn is_focused(&self) -> bool {
        self.0.is_focused()
    }

    #[inline]
    fn focus(&mut self) {
        self.0.focus();
    }

    #[inline]
    fn unfocus(&mut self) {
        self.0.unfocus();
    }

    #[inline]
    fn is_focus_stop(&self) -> bool {
        false
    }
}

fn removal_bounds(bounds: Rectangle, offset: f32) -> Rectangle {
    Rectangle {
        x: bounds.x + bounds.width - 12.0 - offset,
        y: bounds.y - 12.0 + offset,
        width: 24.0,
        height: 24.0,
    }
}
