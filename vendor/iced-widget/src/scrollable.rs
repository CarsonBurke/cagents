//! Scrollables let users navigate an endless amount of content with a scrollbar.
//!
//! # Example
//! ```no_run
//! # mod iced { pub mod widget { pub use iced_widget::*; } }
//! # pub type State = ();
//! # pub type Element<'a, Message> = iced_widget::core::Element<'a, Message, iced_widget::Theme, iced_widget::Renderer>;
//! use iced::widget::{column, scrollable, space};
//!
//! enum Message {
//!     // ...
//! }
//!
//! fn view(state: &State) -> Element<'_, Message> {
//!     scrollable(column![
//!         "Scroll me!",
//!         space().height(3000),
//!         "You did it!",
//!     ]).into()
//! }
//! ```
use crate::container;
use crate::core::alignment;
use crate::core::border::{self, Border};
use crate::core::clipboard::DndDestinationRectangles;
use iced_runtime::core::widget::Id;
#[cfg(feature = "a11y")]
use std::borrow::Cow;

use crate::core::keyboard;
use crate::core::layout;
use crate::core::mouse;
use crate::core::overlay;
use crate::core::renderer;
use crate::core::text;
use crate::core::time::{Duration, Instant};
use crate::core::touch;
use crate::core::widget::operation::{self, Operation};
use crate::core::widget::tree::{self, Tree};
use crate::core::window;
use crate::core::{
    self, Background, Clipboard, Color, Element, Event, InputMethod, Layout,
    Length, Padding, Pixels, Point, Rectangle, Shadow, Shell, Size, Theme,
    Vector, Widget, id::Internal,
};

use iced_runtime::{Action, Task, task};
pub use operation::scrollable::{AbsoluteOffset, RelativeOffset};
/// A widget that can vertically display an infinite amount of content with a
/// scrollbar.
///
/// # Example
/// ```no_run
/// # mod iced { pub mod widget { pub use iced_widget::*; } }
/// # pub type State = ();
/// # pub type Element<'a, Message> = iced_widget::core::Element<'a, Message, iced_widget::Theme, iced_widget::Renderer>;
/// use iced::widget::{column, scrollable, space};
///
/// enum Message {
///     // ...
/// }
///
/// fn view(state: &State) -> Element<'_, Message> {
///     scrollable(column![
///         "Scroll me!",
///         space().height(3000),
///         "You did it!",
///     ]).into()
/// }
/// ```
pub struct Scrollable<
    'a,
    Message,
    Theme = crate::Theme,
    Renderer = crate::Renderer,
> where
    Theme: Catalog,
    Renderer: text::Renderer,
{
    id: Id,
    scrollbar_id: Id,
    #[cfg(feature = "a11y")]
    name: Option<Cow<'a, str>>,
    #[cfg(feature = "a11y")]
    description: Option<iced_accessibility::Description<'a>>,
    #[cfg(feature = "a11y")]
    label: Option<Vec<iced_accessibility::accesskit::NodeId>>,
    width: Length,
    height: Length,
    direction: Direction,
    auto_scroll: bool,
    overhang: f32,
    content: Element<'a, Message, Theme, Renderer>,
    on_scroll: Option<Box<dyn Fn(Viewport) -> Message + 'a>>,
    class: Theme::Class<'a>,
    last_status: Option<Status>,
}

impl<'a, Message, Theme, Renderer> Scrollable<'a, Message, Theme, Renderer>
where
    Theme: Catalog,
    Renderer: text::Renderer,
{
    /// Creates a new vertical [`Scrollable`].
    pub fn new(
        content: impl Into<Element<'a, Message, Theme, Renderer>>,
    ) -> Self {
        Self::with_direction(content, Direction::default())
    }

    /// Creates a new [`Scrollable`] with the given [`Direction`].
    pub fn with_direction(
        content: impl Into<Element<'a, Message, Theme, Renderer>>,
        direction: impl Into<Direction>,
    ) -> Self {
        Scrollable {
            id: Id::unique(),
            scrollbar_id: Id::unique(),
            #[cfg(feature = "a11y")]
            name: None,
            #[cfg(feature = "a11y")]
            description: None,
            #[cfg(feature = "a11y")]
            label: None,
            width: Length::Shrink,
            height: Length::Shrink,
            direction: direction.into(),
            auto_scroll: false,
            overhang: 0.0,
            content: content.into(),
            on_scroll: None,
            class: Theme::default(),
            last_status: None,
        }
        .enclose()
    }

    fn enclose(mut self) -> Self {
        let size_hint = self.content.as_widget().size_hint();

        if self.direction.horizontal().is_none() {
            self.width = self.width.enclose(size_hint.width);
        }

        if self.direction.vertical().is_none() {
            self.height = self.height.enclose(size_hint.height);
        }

        self
    }

    /// Makes the [`Scrollable`] scroll horizontally, with default [`Scrollbar`] settings.
    pub fn horizontal(self) -> Self {
        self.direction(Direction::Horizontal(Scrollbar::default()))
    }

    /// Sets the [`Direction`] of the [`Scrollable`].
    pub fn direction(mut self, direction: impl Into<Direction>) -> Self {
        self.direction = direction.into();
        self.enclose()
    }

    /// Sets the [`widget::Id`] of the [`Scrollable`].
    pub fn id(mut self, id: impl Into<core::widget::Id>) -> Self {
        self.id = id.into();
        self
    }

    /// Sets the width of the [`Scrollable`].
    pub fn width(mut self, width: impl Into<Length>) -> Self {
        self.width = width.into();
        self
    }

    /// Sets the height of the [`Scrollable`].
    pub fn height(mut self, height: impl Into<Length>) -> Self {
        self.height = height.into();
        self
    }

    /// Sets a function to call when the [`Scrollable`] is scrolled.
    ///
    /// The function takes the [`Viewport`] of the [`Scrollable`]
    pub fn on_scroll(mut self, f: impl Fn(Viewport) -> Message + 'a) -> Self {
        self.on_scroll = Some(Box::new(f));
        self
    }

    /// Anchors the vertical [`Scrollable`] direction to the top.
    pub fn anchor_top(self) -> Self {
        self.anchor_y(Anchor::Start)
    }

    /// Anchors the vertical [`Scrollable`] direction to the bottom.
    pub fn anchor_bottom(self) -> Self {
        self.anchor_y(Anchor::End)
    }

    /// Anchors the horizontal [`Scrollable`] direction to the left.
    pub fn anchor_left(self) -> Self {
        self.anchor_x(Anchor::Start)
    }

    /// Anchors the horizontal [`Scrollable`] direction to the right.
    pub fn anchor_right(self) -> Self {
        self.anchor_x(Anchor::End)
    }

    /// Sets the [`Anchor`] of the horizontal direction of the [`Scrollable`], if applicable.
    pub fn anchor_x(mut self, alignment: Anchor) -> Self {
        match &mut self.direction {
            Direction::Horizontal(horizontal)
            | Direction::Both { horizontal, .. } => {
                horizontal.alignment = alignment;
            }
            Direction::Vertical { .. } => {}
        }

        self
    }

    /// Sets the [`Anchor`] of the vertical direction of the [`Scrollable`], if applicable.
    pub fn anchor_y(mut self, alignment: Anchor) -> Self {
        match &mut self.direction {
            Direction::Vertical(vertical)
            | Direction::Both { vertical, .. } => {
                vertical.alignment = alignment;
            }
            Direction::Horizontal { .. } => {}
        }

        self
    }

    /// Embeds the [`Scrollbar`] into the [`Scrollable`], instead of floating on top of the
    /// content.
    ///
    /// The `spacing` provided will be used as space between the [`Scrollbar`] and the contents
    /// of the [`Scrollable`].
    pub fn spacing(mut self, new_spacing: impl Into<Pixels>) -> Self {
        match &mut self.direction {
            Direction::Horizontal(scrollbar)
            | Direction::Vertical(scrollbar) => {
                scrollbar.spacing = Some(new_spacing.into().0);
            }
            Direction::Both { .. } => {}
        }

        self
    }

    /// Sets whether the user should be allowed to auto-scroll the [`Scrollable`]
    /// with the middle mouse button.
    ///
    /// By default, it is disabled.
    pub fn auto_scroll(mut self, auto_scroll: bool) -> Self {
        self.auto_scroll = auto_scroll;
        self
    }

    /// Lets the content draw up to `overhang` outside the [`Scrollable`] at
    /// each side it isn't scrolled past, such as the focus ring of a control
    /// that lies against that side.
    ///
    /// By default, whatever reaches outside is cut off.
    pub fn overhang(mut self, overhang: impl Into<Pixels>) -> Self {
        self.overhang = overhang.into().0.max(0.0);
        self
    }

    /// Sets the scrollbar width of the [`Scrollbar`].
    pub fn scrollbar_width(mut self, width: impl Into<Pixels>) -> Self {
        let width = width.into().0.max(0.0);

        match &mut self.direction {
            Direction::Horizontal(scrollbar)
            | Direction::Vertical(scrollbar) => {
                scrollbar.width = width;
            }
            Direction::Both {
                horizontal,
                vertical,
            } => {
                horizontal.width = width;
                vertical.width = width;
            }
        }

        self
    }

    /// Sets the scroller width of the [`Scrollbar`].
    pub fn scroller_width(mut self, width: impl Into<Pixels>) -> Self {
        let width = width.into().0.max(0.0);

        match &mut self.direction {
            Direction::Horizontal(scrollbar)
            | Direction::Vertical(scrollbar) => {
                scrollbar.scroller_width = width;
            }
            Direction::Both {
                horizontal,
                vertical,
            } => {
                horizontal.scroller_width = width;
                vertical.scroller_width = width;
            }
        }

        self
    }

    /// Sets the padding at the start and end of the [`Scrollbar`].
    pub fn scrollbar_padding(mut self, padding: impl Into<Pixels>) -> Self {
        let padding = padding.into().0.max(0.0);

        match &mut self.direction {
            Direction::Horizontal(scrollbar)
            | Direction::Vertical(scrollbar) => {
                scrollbar.padding = padding;
            }
            Direction::Both {
                horizontal,
                vertical,
            } => {
                horizontal.padding = padding;
                vertical.padding = padding;
            }
        }

        self
    }

    /// Sets the style of this [`Scrollable`].
    #[must_use]
    pub fn style(mut self, style: impl Fn(&Theme, Status) -> Style + 'a) -> Self
    where
        Theme::Class<'a>: From<StyleFn<'a, Theme>>,
    {
        self.class = (Box::new(style) as StyleFn<'a, Theme>).into();
        self
    }

    /// Sets the style class of the [`Scrollable`].
    #[cfg(feature = "advanced")]
    #[must_use]
    pub fn class(mut self, class: impl Into<Theme::Class<'a>>) -> Self {
        self.class = class.into();
        self
    }

    #[cfg(feature = "a11y")]
    /// Sets the name of the [`Scrollable`].
    pub fn name(mut self, name: impl Into<Cow<'a, str>>) -> Self {
        self.name = Some(name.into());
        self
    }

    #[cfg(feature = "a11y")]
    /// Sets the description of the [`Scrollable`].
    pub fn description_widget(
        mut self,
        description: &impl iced_accessibility::Describes,
    ) -> Self {
        self.description = Some(iced_accessibility::Description::Id(
            description.description(),
        ));
        self
    }

    #[cfg(feature = "a11y")]
    /// Sets the description of the [`Scrollable`].
    pub fn description(mut self, description: impl Into<Cow<'a, str>>) -> Self {
        self.description =
            Some(iced_accessibility::Description::Text(description.into()));
        self
    }

    #[cfg(feature = "a11y")]
    /// Sets the label of the [`Scrollable`].
    pub fn label(mut self, label: &dyn iced_accessibility::Labels) -> Self {
        self.label =
            Some(label.label().into_iter().map(|l| l.into()).collect());
        self
    }
}

/// The direction of [`Scrollable`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Direction {
    /// Vertical scrolling
    Vertical(Scrollbar),
    /// Horizontal scrolling
    Horizontal(Scrollbar),
    /// Both vertical and horizontal scrolling
    Both {
        /// The properties of the vertical scrollbar.
        vertical: Scrollbar,
        /// The properties of the horizontal scrollbar.
        horizontal: Scrollbar,
    },
}

impl Direction {
    /// Returns the horizontal [`Scrollbar`], if any.
    pub fn horizontal(&self) -> Option<&Scrollbar> {
        match self {
            Self::Horizontal(scrollbar) => Some(scrollbar),
            Self::Both { horizontal, .. } => Some(horizontal),
            Self::Vertical(_) => None,
        }
    }

    /// Returns the vertical [`Scrollbar`], if any.
    pub fn vertical(&self) -> Option<&Scrollbar> {
        match self {
            Self::Vertical(scrollbar) => Some(scrollbar),
            Self::Both { vertical, .. } => Some(vertical),
            Self::Horizontal(_) => None,
        }
    }

    fn align(&self, delta: Vector) -> Vector {
        let horizontal_alignment =
            self.horizontal().map(|p| p.alignment).unwrap_or_default();

        let vertical_alignment =
            self.vertical().map(|p| p.alignment).unwrap_or_default();

        let align = |alignment: Anchor, delta: f32| match alignment {
            Anchor::Start => delta,
            Anchor::End => -delta,
        };

        Vector::new(
            align(horizontal_alignment, delta.x),
            align(vertical_alignment, delta.y),
        )
    }
}

impl Default for Direction {
    fn default() -> Self {
        Self::Vertical(Scrollbar::default())
    }
}

/// A scrollbar within a [`Scrollable`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Scrollbar {
    width: f32,
    margin: f32,
    scroller_width: f32,
    alignment: Anchor,
    spacing: Option<f32>,
    padding: f32,
}

impl Default for Scrollbar {
    /// A thin scroller centered in a rail twice as wide, all of which grabs
    /// it.
    fn default() -> Self {
        Self {
            width: 4.0,
            margin: 2.0,
            scroller_width: 4.0,
            alignment: Anchor::Start,
            spacing: None,
            padding: 0.0,
        }
    }
}

impl Scrollbar {
    /// Creates new [`Scrollbar`] for use in a [`Scrollable`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a [`Scrollbar`] with zero width to allow a [`Scrollable`] to scroll without a visible
    /// scroller.
    pub fn hidden() -> Self {
        Self::default().width(0).scroller_width(0).margin(0)
    }

    /// Sets the scrollbar width of the [`Scrollbar`] .
    pub fn width(mut self, width: impl Into<Pixels>) -> Self {
        self.width = width.into().0.max(0.0);
        self
    }

    /// Sets the scrollbar margin of the [`Scrollbar`] .
    pub fn margin(mut self, margin: impl Into<Pixels>) -> Self {
        self.margin = margin.into().0;
        self
    }

    /// Sets the scroller width of the [`Scrollbar`] .
    pub fn scroller_width(mut self, scroller_width: impl Into<Pixels>) -> Self {
        self.scroller_width = scroller_width.into().0.max(0.0);
        self
    }

    /// Sets the [`Anchor`] of the [`Scrollbar`] .
    pub fn anchor(mut self, alignment: Anchor) -> Self {
        self.alignment = alignment;
        self
    }

    /// Sets whether the [`Scrollbar`] should be embedded in the [`Scrollable`], using
    /// the given spacing between itself and the contents.
    ///
    /// An embedded [`Scrollbar`] will always be displayed, will take layout space,
    /// and will not float over the contents.
    pub fn spacing(mut self, spacing: impl Into<Pixels>) -> Self {
        self.spacing = Some(spacing.into().0);
        self
    }

    /// Sets the padding at the start and end of the [`Scrollbar`].
    pub fn padding(mut self, padding: impl Into<Pixels>) -> Self {
        self.padding = padding.into().0.max(0.0);
        self
    }
}

/// The anchor of the scroller of the [`Scrollable`] relative to its [`Viewport`]
/// on a given axis.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Anchor {
    /// Scroller is anchoer to the start of the [`Viewport`].
    #[default]
    Start,
    /// Content is aligned to the end of the [`Viewport`].
    End,
}

impl<Message, Theme, Renderer> Widget<Message, Theme, Renderer>
    for Scrollable<'_, Message, Theme, Renderer>
where
    Theme: Catalog,
    Renderer: text::Renderer,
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

    fn size(&self) -> Size<Length> {
        Size {
            width: self.width,
            height: self.height,
        }
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let mut layout = |right_padding, bottom_padding| {
            layout::padded(
                limits,
                self.width,
                self.height,
                Padding {
                    right: right_padding,
                    bottom: bottom_padding,
                    ..Padding::ZERO
                },
                |limits| {
                    let is_horizontal = self.direction.horizontal().is_some();
                    let is_vertical = self.direction.vertical().is_some();

                    let child_limits = layout::Limits::with_compression(
                        limits.min(),
                        Size::new(
                            if is_horizontal {
                                f32::INFINITY
                            } else {
                                limits.max().width
                            },
                            if is_vertical {
                                f32::INFINITY
                            } else {
                                limits.max().height
                            },
                        ),
                        Size::new(is_horizontal, is_vertical),
                    );

                    self.content.as_widget_mut().layout(
                        &mut tree.children[0],
                        renderer,
                        &child_limits,
                    )
                },
            )
        };

        match self.direction {
            Direction::Vertical(Scrollbar {
                width,
                margin,
                spacing: Some(spacing),
                ..
            })
            | Direction::Horizontal(Scrollbar {
                width,
                margin,
                spacing: Some(spacing),
                ..
            }) => {
                let is_vertical =
                    matches!(self.direction, Direction::Vertical(_));

                let padding = width + margin * 2.0 + spacing;
                let state = tree.state.downcast_mut::<State>();

                let status_quo = layout(
                    if is_vertical && state.is_scrollbar_visible {
                        padding
                    } else {
                        0.0
                    },
                    if !is_vertical && state.is_scrollbar_visible {
                        padding
                    } else {
                        0.0
                    },
                );

                let is_scrollbar_visible = if is_vertical {
                    status_quo.children()[0].size().height
                        > status_quo.size().height
                } else {
                    status_quo.children()[0].size().width
                        > status_quo.size().width
                };

                if state.is_scrollbar_visible == is_scrollbar_visible {
                    status_quo
                } else {
                    log::trace!("Scrollbar status quo has changed");
                    state.is_scrollbar_visible = is_scrollbar_visible;

                    layout(
                        if is_vertical && state.is_scrollbar_visible {
                            padding
                        } else {
                            0.0
                        },
                        if !is_vertical && state.is_scrollbar_visible {
                            padding
                        } else {
                            0.0
                        },
                    )
                }
            }
            _ => layout(0.0, 0.0),
        }
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let state = tree.state.downcast_mut::<State>();

        let bounds = layout.bounds();
        let content_layout = layout.children().next().unwrap();
        let content_bounds = content_layout.bounds();
        let translation =
            state.translation(self.direction, bounds, content_bounds);

        operation.scrollable(
            Some(&self.id),
            bounds,
            content_bounds,
            translation,
            state,
        );

        operation.traverse(&mut |operation| {
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout
                    .children()
                    .next()
                    .unwrap()
                    .with_virtual_offset(translation + layout.virtual_offset()),
                renderer,
                operation,
            );
        });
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
        _viewport: &Rectangle,
    ) {
        const AUTOSCROLL_DEADZONE: f32 = 20.0;
        const AUTOSCROLL_SMOOTHNESS: f32 = 1.5;

        let state = tree.state.downcast_mut::<State>();
        let bounds = layout.bounds();
        let cursor_over_scrollable = cursor.position_over(bounds);

        let content = layout.children().next().unwrap();
        let content_bounds = content.bounds();

        let scrollbars =
            Scrollbars::new(state, self.direction, bounds, content_bounds);

        let (mouse_over_y_scrollbar, mouse_over_x_scrollbar) =
            scrollbars.is_mouse_over(cursor);

        let last_offsets = (state.offset_x, state.offset_y);

        if let Some(last_scrolled) = state.last_scrolled {
            let clear_transaction = match event {
                Event::Mouse(
                    mouse::Event::ButtonPressed(_)
                    | mouse::Event::ButtonReleased(_)
                    | mouse::Event::CursorLeft,
                ) => true,
                Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                    last_scrolled.elapsed() > Duration::from_millis(100)
                }
                _ => last_scrolled.elapsed() > Duration::from_millis(1500),
            };

            if clear_transaction {
                state.last_scrolled = None;
            }
        }

        let mut update = || {
            if let Some(scroller_grabbed_at) = state.y_scroller_grabbed_at() {
                match event {
                    Event::Mouse(mouse::Event::CursorMoved { .. })
                    | Event::Touch(touch::Event::FingerMoved { .. }) => {
                        if let Some(scrollbar) = scrollbars.y {
                            let Some(cursor_position) =
                                cursor.land().position()
                            else {
                                return;
                            };

                            state.scroll_y_to(
                                scrollbar.scroll_percentage_y(
                                    scroller_grabbed_at,
                                    cursor_position,
                                ),
                                bounds,
                                content_bounds,
                            );

                            let _ = notify_scroll(
                                state,
                                &self.on_scroll,
                                bounds,
                                content_bounds,
                                shell,
                            );

                            shell.capture_event();
                        }
                    }
                    _ => {}
                }
            } else if mouse_over_y_scrollbar {
                match event {
                    Event::Mouse(mouse::Event::ButtonPressed(
                        mouse::Button::Left,
                    ))
                    | Event::Touch(touch::Event::FingerPressed { .. }) => {
                        let Some(cursor_position) = cursor.position() else {
                            return;
                        };

                        if let (Some(scroller_grabbed_at), Some(scrollbar)) = (
                            scrollbars.grab_y_scroller(cursor_position),
                            scrollbars.y,
                        ) {
                            state.scroll_y_to(
                                scrollbar.scroll_percentage_y(
                                    scroller_grabbed_at,
                                    cursor_position,
                                ),
                                bounds,
                                content_bounds,
                            );

                            state.interaction = Interaction::YScrollerGrabbed(
                                scroller_grabbed_at,
                            );

                            let _ = notify_scroll(
                                state,
                                &self.on_scroll,
                                bounds,
                                content_bounds,
                                shell,
                            );
                        }

                        shell.capture_event();
                    }
                    _ => {}
                }
            }

            if let Some(scroller_grabbed_at) = state.x_scroller_grabbed_at() {
                match event {
                    Event::Mouse(mouse::Event::CursorMoved { .. })
                    | Event::Touch(touch::Event::FingerMoved { .. }) => {
                        let Some(cursor_position) = cursor.land().position()
                        else {
                            return;
                        };

                        if let Some(scrollbar) = scrollbars.x {
                            state.scroll_x_to(
                                scrollbar.scroll_percentage_x(
                                    scroller_grabbed_at,
                                    cursor_position,
                                ),
                                bounds,
                                content_bounds,
                            );

                            let _ = notify_scroll(
                                state,
                                &self.on_scroll,
                                bounds,
                                content_bounds,
                                shell,
                            );
                        }

                        shell.capture_event();
                    }
                    _ => {}
                }
            } else if mouse_over_x_scrollbar {
                match event {
                    Event::Mouse(mouse::Event::ButtonPressed(
                        mouse::Button::Left,
                    ))
                    | Event::Touch(touch::Event::FingerPressed { .. }) => {
                        let Some(cursor_position) = cursor.position() else {
                            return;
                        };

                        if let (Some(scroller_grabbed_at), Some(scrollbar)) = (
                            scrollbars.grab_x_scroller(cursor_position),
                            scrollbars.x,
                        ) {
                            state.scroll_x_to(
                                scrollbar.scroll_percentage_x(
                                    scroller_grabbed_at,
                                    cursor_position,
                                ),
                                bounds,
                                content_bounds,
                            );

                            state.interaction = Interaction::XScrollerGrabbed(
                                scroller_grabbed_at,
                            );

                            let _ = notify_scroll(
                                state,
                                &self.on_scroll,
                                bounds,
                                content_bounds,
                                shell,
                            );

                            shell.capture_event();
                        }
                    }
                    _ => {}
                }
            }

            if matches!(state.interaction, Interaction::AutoScrolling { .. })
                && matches!(
                    event,
                    Event::Mouse(
                        mouse::Event::ButtonPressed(_)
                            | mouse::Event::WheelScrolled { .. }
                    ) | Event::Touch(_)
                        | Event::Keyboard(_)
                )
            {
                state.interaction = Interaction::None;
                shell.capture_event();
                shell.invalidate_layout();
                shell.request_redraw();
                return;
            }

            if state.last_scrolled.is_none()
                || !matches!(
                    event,
                    Event::Mouse(mouse::Event::WheelScrolled { .. })
                )
            {
                let translation =
                    state.translation(self.direction, bounds, content_bounds);

                let cursor = match cursor_over_scrollable {
                    Some(cursor_position)
                        if !(mouse_over_x_scrollbar
                            || mouse_over_y_scrollbar) =>
                    {
                        mouse::Cursor::Available(cursor_position + translation)
                    }
                    _ => cursor.levitate() + translation,
                };

                let had_input_method = shell.input_method().is_enabled();

                let c_event = match event.clone() {
                    Event::Dnd(dnd::DndEvent::Offer(
                        id,
                        dnd::OfferEvent::Enter {
                            x,
                            y,
                            mime_types,
                            surface,
                        },
                    )) => Event::Dnd(dnd::DndEvent::Offer(
                        id.clone(),
                        dnd::OfferEvent::Enter {
                            x: x + translation.x as f64,
                            y: y + translation.y as f64,
                            mime_types: mime_types.clone(),
                            surface: surface.clone(),
                        },
                    )),
                    Event::Dnd(dnd::DndEvent::Offer(
                        id,
                        dnd::OfferEvent::Motion { x, y },
                    )) => Event::Dnd(dnd::DndEvent::Offer(
                        id.clone(),
                        dnd::OfferEvent::Motion {
                            x: x + translation.x as f64,
                            y: y + translation.y as f64,
                        },
                    )),
                    Event::Touch(touch::Event::FingerLifted {
                        id,
                        position,
                    }) if matches!(
                        state.interaction,
                        Interaction::TouchScrolling(_)
                    ) =>
                    {
                        Event::Touch(touch::Event::FingerLost { id, position })
                    }
                    e => e,
                };
                self.content.as_widget_mut().update(
                    &mut tree.children[0],
                    &c_event,
                    content.with_virtual_offset(
                        translation + layout.virtual_offset(),
                    ),
                    cursor,
                    renderer,
                    clipboard,
                    shell,
                    &Rectangle {
                        y: bounds.y + translation.y,
                        x: bounds.x + translation.x,
                        ..bounds
                    },
                );

                if !had_input_method
                    && let InputMethod::Enabled { cursor, .. } =
                        shell.input_method_mut()
                {
                    *cursor = *cursor - translation;
                }
            };

            if matches!(
                event,
                Event::Mouse(mouse::Event::CursorMoved { .. })
                    | Event::Touch(touch::Event::FingerPressed { .. })
            ) {
                state.suppress_touch_hover = false;
            }

            if matches!(
                event,
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
                    | Event::Touch(
                        touch::Event::FingerLifted { .. }
                            | touch::Event::FingerLost { .. }
                    )
            ) {
                if matches!(state.interaction, Interaction::TouchScrolling(_)) {
                    state.suppress_touch_hover = true;
                }
                state.interaction = Interaction::None;
                state.touch_press_start = None;
                return;
            }

            if let Event::Touch(touch::Event::FingerPressed { .. }) = event {
                state.touch_press_start = cursor_over_scrollable;
            }

            if shell.is_event_captured() {
                return;
            }

            match event {
                Event::Mouse(mouse::Event::WheelScrolled { delta }) => {
                    if cursor_over_scrollable.is_none() {
                        return;
                    }

                    let is_lines =
                        matches!(*delta, mouse::ScrollDelta::Lines { .. });
                    let delta = match *delta {
                        mouse::ScrollDelta::Lines { x, y } => {
                            let is_shift_pressed =
                                state.keyboard_modifiers.shift();

                            // macOS automatically inverts the axes when Shift is pressed
                            let (x, y) = if cfg!(target_os = "macos")
                                && is_shift_pressed
                            {
                                (y, x)
                            } else {
                                (x, y)
                            };

                            let movement = if !is_shift_pressed {
                                Vector::new(x, y)
                            } else {
                                Vector::new(y, x)
                            };

                            // TODO: Configurable speed/friction (?)
                            -movement * 60.0
                        }
                        mouse::ScrollDelta::Pixels { x, y } => {
                            -Vector::new(x, y)
                        }
                    };
                    let aligned = self.direction.align(delta);

                    if is_lines && !crate::core::animation::reduced_motion() {
                        let started = state.wheel_scroll(
                            self.direction,
                            aligned,
                            bounds,
                            content_bounds,
                        );
                        let in_transaction = state.last_scrolled.is_some();

                        if started {
                            state.last_scrolled = Some(Instant::now());
                            shell.capture_event();
                            shell.request_redraw();
                        } else if in_transaction {
                            shell.capture_event();
                        }
                    } else {
                        state.scroll(aligned, bounds, content_bounds);

                        let has_scrolled = notify_scroll(
                            state,
                            &self.on_scroll,
                            bounds,
                            content_bounds,
                            shell,
                        );

                        let in_transaction = state.last_scrolled.is_some();

                        if has_scrolled || in_transaction {
                            shell.capture_event();
                        }
                    }
                }
                Event::Mouse(mouse::Event::ButtonPressed(
                    mouse::Button::Middle,
                )) if self.auto_scroll
                    && matches!(state.interaction, Interaction::None) =>
                {
                    let Some(origin) = cursor_over_scrollable else {
                        return;
                    };

                    state.wheel_animation.cancel_all();
                    state.interaction = Interaction::AutoScrolling {
                        origin,
                        current: origin,
                        last_frame: None,
                    };

                    shell.capture_event();
                    shell.invalidate_layout();
                    shell.request_redraw();
                }
                Event::Touch(event)
                    if matches!(
                        state.interaction,
                        Interaction::TouchScrolling(_)
                    ) || (!mouse_over_y_scrollbar
                        && !mouse_over_x_scrollbar) =>
                {
                    match event {
                        touch::Event::FingerPressed { .. } => {
                            let Some(position) = cursor_over_scrollable else {
                                return;
                            };

                            state.wheel_animation.cancel_all();
                            state.interaction =
                                Interaction::TouchScrolling(position);
                        }
                        touch::Event::FingerMoved { .. } => {
                            let Some(cursor_position) = cursor.position()
                            else {
                                return;
                            };

                            if !matches!(
                                state.interaction,
                                Interaction::TouchScrolling(_)
                            ) {
                                let Some(start) = state.touch_press_start
                                else {
                                    return;
                                };
                                if start.distance(cursor_position)
                                    < crate::DRAG_DEADBAND_DISTANCE
                                {
                                    return;
                                }
                                state.interaction =
                                    Interaction::TouchScrolling(start);
                            }

                            let Interaction::TouchScrolling(
                                scroll_box_touched_at,
                            ) = state.interaction
                            else {
                                return;
                            };

                            let delta = Vector::new(
                                scroll_box_touched_at.x - cursor_position.x,
                                scroll_box_touched_at.y - cursor_position.y,
                            );

                            state.scroll(
                                self.direction.align(delta),
                                bounds,
                                content_bounds,
                            );

                            state.interaction =
                                Interaction::TouchScrolling(cursor_position);

                            // TODO: bubble up touch movements if not consumed.
                            let _ = notify_scroll(
                                state,
                                &self.on_scroll,
                                bounds,
                                content_bounds,
                                shell,
                            );
                        }
                        _ => {}
                    }

                    shell.capture_event();
                }
                Event::Mouse(mouse::Event::CursorMoved { position }) => {
                    if let Interaction::AutoScrolling {
                        origin,
                        last_frame,
                        ..
                    } = state.interaction
                    {
                        let delta = *position - origin;

                        state.interaction = Interaction::AutoScrolling {
                            origin,
                            current: *position,
                            last_frame,
                        };

                        if (delta.x.abs() >= AUTOSCROLL_DEADZONE
                            || delta.y.abs() >= AUTOSCROLL_DEADZONE)
                            && last_frame.is_none()
                        {
                            shell.request_redraw();
                        }
                    }
                }
                Event::Keyboard(keyboard::Event::ModifiersChanged(
                    modifiers,
                )) => {
                    state.keyboard_modifiers = *modifiers;
                }
                Event::Window(window::Event::RedrawRequested(now)) => {
                    state.last_redraw = Some(*now);
                    if let Interaction::AutoScrolling {
                        origin,
                        current,
                        last_frame,
                    } = state.interaction
                    {
                        if last_frame == Some(*now) {
                            shell.request_redraw();
                            return;
                        }

                        state.interaction = Interaction::AutoScrolling {
                            origin,
                            current,
                            last_frame: None,
                        };

                        let mut delta = current - origin;

                        if delta.x.abs() < AUTOSCROLL_DEADZONE {
                            delta.x = 0.0;
                        }

                        if delta.y.abs() < AUTOSCROLL_DEADZONE {
                            delta.y = 0.0;
                        }
                        if delta.x != 0.0 || delta.y != 0.0 {
                            let time_delta =
                                if let Some(last_frame) = last_frame {
                                    *now - last_frame
                                } else {
                                    Duration::ZERO
                                };

                            let scroll_factor = time_delta.as_secs_f32();
                            state.scroll(
                                self.direction.align(Vector::new(
                                    delta.x.signum()
                                        * delta
                                            .x
                                            .abs()
                                            .powf(AUTOSCROLL_SMOOTHNESS)
                                        * scroll_factor,
                                    delta.y.signum()
                                        * delta
                                            .y
                                            .abs()
                                            .powf(AUTOSCROLL_SMOOTHNESS)
                                        * scroll_factor,
                                )),
                                bounds,
                                content_bounds,
                            );

                            let has_scrolled = notify_scroll(
                                state,
                                &self.on_scroll,
                                bounds,
                                content_bounds,
                                shell,
                            );

                            if has_scrolled || time_delta.is_zero() {
                                state.interaction =
                                    Interaction::AutoScrolling {
                                        origin,
                                        current,
                                        last_frame: Some(*now),
                                    };

                                shell.request_redraw();
                            }

                            return;
                        }
                    }

                    if state.wheel_animation.is_active() {
                        state.advance_wheel_animation(
                            *now,
                            bounds,
                            content_bounds,
                        );
                        let _ = notify_scroll(
                            state,
                            &self.on_scroll,
                            bounds,
                            content_bounds,
                            shell,
                        );
                        if state.wheel_animation.is_active() {
                            shell.request_redraw();
                        }
                    } else {
                        let _ = notify_viewport(
                            state,
                            &self.on_scroll,
                            bounds,
                            content_bounds,
                            shell,
                        );
                    }
                }
                _ => {}
            }
        };

        update();

        let status = if state.scrollers_grabbed() {
            Status::Dragged {
                is_horizontal_scrollbar_dragged: state
                    .x_scroller_grabbed_at()
                    .is_some(),
                is_vertical_scrollbar_dragged: state
                    .y_scroller_grabbed_at()
                    .is_some(),
                is_horizontal_scrollbar_disabled: scrollbars.is_x_disabled(),
                is_vertical_scrollbar_disabled: scrollbars.is_y_disabled(),
            }
        } else if cursor_over_scrollable.is_some() {
            Status::Hovered {
                is_horizontal_scrollbar_hovered: mouse_over_x_scrollbar,
                is_vertical_scrollbar_hovered: mouse_over_y_scrollbar,
                is_horizontal_scrollbar_disabled: scrollbars.is_x_disabled(),
                is_vertical_scrollbar_disabled: scrollbars.is_y_disabled(),
            }
        } else {
            Status::Active {
                is_horizontal_scrollbar_disabled: scrollbars.is_x_disabled(),
                is_vertical_scrollbar_disabled: scrollbars.is_y_disabled(),
            }
        };

        if let Event::Window(window::Event::RedrawRequested(_now)) = event {
            self.last_status = Some(status);
        }

        let is_redraw = matches!(
            event,
            Event::Window(window::Event::RedrawRequested(_))
        );

        if (!is_redraw && last_offsets != (state.offset_x, state.offset_y))
            || self
                .last_status
                .is_some_and(|last_status| last_status != status)
        {
            shell.request_redraw();
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        defaults: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_ref::<State>();

        let bounds = layout.bounds();
        let content_layout = layout.children().next().unwrap();
        let content_bounds = content_layout.bounds();

        let Some(visible_bounds) = bounds.intersection(viewport) else {
            return;
        };

        let scrollbars =
            Scrollbars::new(state, self.direction, bounds, content_bounds);

        let cursor_over_scrollable = cursor.position_over(bounds);
        let (mouse_over_y_scrollbar, mouse_over_x_scrollbar) =
            scrollbars.is_mouse_over(cursor);

        let translation =
            state.translation(self.direction, bounds, content_bounds);

        let cursor = match cursor_over_scrollable {
            _ if state.suppress_touch_hover
                || matches!(
                    state.interaction,
                    Interaction::TouchScrolling(_)
                ) =>
            {
                mouse::Cursor::Unavailable
            }
            Some(cursor_position)
                if !(mouse_over_x_scrollbar || mouse_over_y_scrollbar) =>
            {
                mouse::Cursor::Available(cursor_position + translation)
            }
            _ => mouse::Cursor::Unavailable,
        };

        let style = theme.style(
            &self.class,
            self.last_status.unwrap_or(Status::Active {
                is_horizontal_scrollbar_disabled: false,
                is_vertical_scrollbar_disabled: false,
            }),
        );

        container::draw_background(renderer, &style.container, layout.bounds());

        let content_clip = content_clip(
            bounds,
            content_bounds.size(),
            translation,
            self.overhang,
        )
        .intersection(viewport)
        .unwrap_or(visible_bounds);

        // Draw inner content
        if scrollbars.active() {
            renderer.with_layer(content_clip, |renderer| {
                renderer.with_translation(
                    Vector::new(-translation.x, -translation.y),
                    |renderer| {
                        self.content.as_widget().draw(
                            &tree.children[0],
                            renderer,
                            theme,
                            defaults,
                            content_layout.with_virtual_offset(
                                translation + layout.virtual_offset(),
                            ),
                            cursor,
                            &Rectangle {
                                y: content_clip.y + translation.y,
                                x: content_clip.x + translation.x,
                                ..content_clip
                            },
                        );
                    },
                );
            });

            let draw_scrollbar =
                |renderer: &mut Renderer,
                 style: Rail,
                 scrollbar: &internals::Scrollbar| {
                    if scrollbar.bounds.width > 0.0
                        && scrollbar.bounds.height > 0.0
                        && (style.background.is_some()
                            || (style.border.color != Color::TRANSPARENT
                                && style.border.width > 0.0))
                    {
                        renderer.fill_quad(
                            renderer::Quad {
                                bounds: scrollbar.bounds,
                                border: style.border,
                                ..renderer::Quad::default()
                            },
                            style.background.unwrap_or(Background::Color(
                                Color::TRANSPARENT,
                            )),
                        );
                    }

                    if let Some(scroller) = scrollbar.scroller {
                        fill_scroller(renderer, style.scroller, scroller.bounds);
                    }
                };

            renderer.with_layer(
                Rectangle {
                    width: (visible_bounds.width + 2.0).min(viewport.width),
                    height: (visible_bounds.height + 2.0).min(viewport.height),
                    ..visible_bounds
                },
                |renderer| {
                    if let Some(scrollbar) = scrollbars.y {
                        draw_scrollbar(
                            renderer,
                            style.vertical_rail,
                            &scrollbar,
                        );
                    }

                    if let Some(scrollbar) = scrollbars.x {
                        draw_scrollbar(
                            renderer,
                            style.horizontal_rail,
                            &scrollbar,
                        );
                    }

                    if let (Some(x), Some(y)) = (scrollbars.x, scrollbars.y) {
                        let background =
                            style.gap.or(style.container.background);

                        if let Some(background) = background {
                            renderer.fill_quad(
                                renderer::Quad {
                                    bounds: Rectangle {
                                        x: y.bounds.x,
                                        y: x.bounds.y,
                                        width: y.bounds.width,
                                        height: x.bounds.height,
                                    },
                                    ..renderer::Quad::default()
                                },
                                background,
                            );
                        }
                    }
                },
            );
        } else {
            self.content.as_widget().draw(
                &tree.children[0],
                renderer,
                theme,
                defaults,
                content_layout.with_virtual_offset(layout.virtual_offset()),
                cursor,
                &Rectangle {
                    x: content_clip.x + translation.x,
                    y: content_clip.y + translation.y,
                    ..content_clip
                },
            );
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        let state = tree.state.downcast_ref::<State>();
        let bounds = layout.bounds();
        let cursor_over_scrollable = cursor.position_over(bounds);

        let content_layout = layout.children().next().unwrap();
        let content_bounds = content_layout.bounds();

        let scrollbars =
            Scrollbars::new(state, self.direction, bounds, content_bounds);

        let (mouse_over_y_scrollbar, mouse_over_x_scrollbar) =
            scrollbars.is_mouse_over(cursor);

        if state.scrollers_grabbed()
            || cursor
                .position()
                .is_some_and(|position| scrollbars.over_scroller(position))
        {
            return mouse::Interaction::Scroller;
        }

        let translation =
            state.translation(self.direction, bounds, content_bounds);

        let cursor = match cursor_over_scrollable {
            _ if state.suppress_touch_hover
                || matches!(
                    state.interaction,
                    Interaction::TouchScrolling(_)
                ) =>
            {
                cursor.levitate() + translation
            }
            Some(cursor_position)
                if !(mouse_over_x_scrollbar || mouse_over_y_scrollbar) =>
            {
                mouse::Cursor::Available(cursor_position + translation)
            }
            _ => cursor.levitate() + translation,
        };

        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            content_layout.with_virtual_offset(layout.virtual_offset()),
            cursor,
            &Rectangle {
                y: bounds.y + translation.y,
                x: bounds.x + translation.x,
                ..bounds
            },
            renderer,
        )
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        let state = tree.state.downcast_ref::<State>();
        let bounds = layout.bounds();
        let content_layout = layout.children().next().unwrap();
        let content_bounds = content_layout.bounds();
        let visible_bounds = bounds.intersection(viewport).unwrap_or(*viewport);
        let offset = state.translation(self.direction, bounds, content_bounds);

        let overlay = self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout
                .children()
                .next()
                .unwrap()
                .with_virtual_offset(translation + layout.virtual_offset()),
            renderer,
            &visible_bounds,
            translation - offset,
        );

        let icon = if let Interaction::AutoScrolling { origin, .. } =
            state.interaction
        {
            let scrollbars =
                Scrollbars::new(state, self.direction, bounds, content_bounds);

            Some(overlay::Element::new(Box::new(AutoScrollIcon {
                origin,
                vertical: scrollbars.y.is_some(),
                horizontal: scrollbars.x.is_some(),
                class: &self.class,
            })))
        } else {
            None
        };

        match (overlay, icon) {
            (None, None) => None,
            (None, Some(icon)) => Some(icon),
            (Some(overlay), None) => Some(overlay),
            (Some(overlay), Some(icon)) => Some(overlay::Element::new(
                Box::new(overlay::Group::with_children(vec![overlay, icon])),
            )),
        }
    }

    #[cfg(feature = "a11y")]
    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        state: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        use iced_accessibility::{
            A11yId, A11yNode, A11yTree,
            accesskit::{Node, NodeId, Rect, Role},
        };
        if !matches!(state.state, tree::State::Some(_)) {
            return A11yTree::default();
        }
        let window = layout.bounds();
        let _is_hovered = cursor.is_over(window);
        let Rectangle {
            x,
            y,
            width,
            height,
        } = window - layout.virtual_offset();

        let my_state = state.state.downcast_ref::<State>();
        let content = layout.children().next().unwrap();
        let content_bounds = content.bounds();

        let translation = my_state.translation(
            self.direction,
            layout.bounds(),
            content_bounds,
        );

        let child_layout = layout.children().next().unwrap();
        let child_tree = &state.children[0];
        let child_tree = self.content.as_widget().a11y_nodes(
            child_layout
                .with_virtual_offset(translation + layout.virtual_offset()),
            &child_tree,
            cursor,
        );
        let bounds = Rect::new(
            x as f64,
            y as f64,
            (x + width) as f64,
            (y + height) as f64,
        );
        let mut node = Node::new(Role::ScrollView);
        node.set_bounds(bounds);
        if let Some(name) = self.name.as_ref() {
            node.set_label(name.clone());
        }
        match self.description.as_ref() {
            Some(iced_accessibility::Description::Id(id)) => {
                node.set_described_by(
                    id.iter()
                        .cloned()
                        .map(|id| NodeId::from(id))
                        .collect::<Vec<_>>(),
                );
            }
            Some(iced_accessibility::Description::Text(text)) => {
                node.set_description(text.clone());
            }
            None => {}
        }

        // TODO hover
        // if is_hovered {
        //     node.set_hovered();
        // }

        if let Some(label) = self.label.as_ref() {
            node.set_labelled_by(label.clone());
        }

        let content = layout.children().next().unwrap();
        let content_bounds = content.bounds();

        let mut scrollbar_node = Node::new(Role::ScrollBar);
        if matches!(state.state, tree::State::Some(_)) {
            let state = state.state.downcast_ref::<State>();
            let scrollbars = Scrollbars::new(
                state,
                self.direction,
                window,
                content_bounds,
            );
            for (window, content, offset, scrollbar) in scrollbars
                .x
                .iter()
                .map(|s| {
                    (window.width, content_bounds.width, translation.x, s)
                })
                .chain(scrollbars.y.iter().map(|s| {
                    (window.height, content_bounds.height, translation.y, s)
                }))
            {
                let scrollbar_bounds = scrollbar.total_bounds;
                let _is_hovered = cursor.is_over(scrollbar_bounds);
                let Rectangle {
                    x,
                    y,
                    width,
                    height,
                } = scrollbar_bounds - layout.virtual_offset();
                let bounds = Rect::new(
                    x as f64,
                    y as f64,
                    (x + width) as f64,
                    (y + height) as f64,
                );
                scrollbar_node.set_bounds(bounds);
                // TODO: hover
                // if is_hovered {
                //     scrollbar_node.set_hovered();
                // }
                scrollbar_node
                    .set_controls(vec![A11yId::Widget(self.id.clone()).into()]);
                scrollbar_node.set_min_numeric_value(0.0);
                scrollbar_node.set_max_numeric_value(100.0);
                scrollbar_node.set_numeric_value(
                    100.0 * offset as f64 / (content - window) as f64,
                );
            }
        }

        let child_tree = A11yTree::join(
            [
                child_tree,
                A11yTree::leaf(scrollbar_node, self.scrollbar_id.clone()),
            ]
            .into_iter(),
        );
        A11yTree::node_with_child_tree(
            A11yNode::new(node, self.id.clone()),
            child_tree,
        )
    }

    fn id(&self) -> Option<Id> {
        Some(Id(Internal::Set(vec![
            self.id.0.clone(),
            self.scrollbar_id.0.clone(),
        ])))
    }

    fn set_id(&mut self, id: Id) {
        if let Id(Internal::Set(list)) = id {
            if list.len() == 2 {
                self.id.0 = list[0].clone();
                self.scrollbar_id.0 = list[1].clone();
            }
        }
    }

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        dnd_rectangles: &mut crate::core::clipboard::DndDestinationRectangles,
    ) {
        let my_state = tree.state.downcast_ref::<State>();
        if let Some((c_layout, c_state)) =
            layout.children().zip(tree.children.iter()).next()
        {
            let mut my_dnd_rectangles = DndDestinationRectangles::new();
            let translation = my_state.translation(
                self.direction,
                layout.bounds(),
                c_layout.bounds(),
            );
            self.content.as_widget().drag_destinations(
                c_state,
                c_layout
                    .with_virtual_offset(translation + layout.virtual_offset()),
                renderer,
                &mut my_dnd_rectangles,
            );
            let mut my_dnd_rectangles = my_dnd_rectangles.into_rectangles();

            let bounds = layout.bounds();
            let content_bounds = c_layout.bounds();
            for r in &mut my_dnd_rectangles {
                let translation = my_state.translation(
                    self.direction,
                    bounds,
                    content_bounds,
                );
                r.rectangle.x -= translation.x as f64;
                r.rectangle.y -= translation.y as f64;
            }
            dnd_rectangles.append(&mut my_dnd_rectangles);
        }
    }
}

struct AutoScrollIcon<'a, Class> {
    origin: Point,
    vertical: bool,
    horizontal: bool,
    class: &'a Class,
}

impl<Class> AutoScrollIcon<'_, Class> {
    const SIZE: f32 = 40.0;
    const DOT: f32 = Self::SIZE / 10.0;
    const PADDING: f32 = Self::SIZE / 10.0;
}

impl<Message, Theme, Renderer> core::Overlay<Message, Theme, Renderer>
    for AutoScrollIcon<'_, Theme::Class<'_>>
where
    Renderer: text::Renderer,
    Theme: Catalog,
{
    fn layout(&mut self, _renderer: &Renderer, _bounds: Size) -> layout::Node {
        layout::Node::new(Size::new(Self::SIZE, Self::SIZE))
            .move_to(self.origin - Vector::new(Self::SIZE, Self::SIZE) / 2.0)
    }

    fn draw(
        &self,
        renderer: &mut Renderer,
        theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
    ) {
        let bounds = layout.bounds();
        let style = theme
            .style(
                self.class,
                Status::Active {
                    is_horizontal_scrollbar_disabled: false,
                    is_vertical_scrollbar_disabled: false,
                },
            )
            .auto_scroll;

        renderer.with_layer(Rectangle::INFINITE, |renderer| {
            renderer.fill_quad(
                renderer::Quad {
                    bounds,
                    border: style.border,
                    shadow: style.shadow,
                    snap: false,
                },
                style.background,
            );

            renderer.fill_quad(
                renderer::Quad {
                    bounds: Rectangle::new(
                        bounds.center()
                            - Vector::new(Self::DOT, Self::DOT) / 2.0,
                        Size::new(Self::DOT, Self::DOT),
                    ),
                    border: border::rounded(bounds.width),
                    snap: false,
                    ..renderer::Quad::default()
                },
                style.icon,
            );

            let arrow = core::Text {
                content: String::new(),
                bounds: bounds.size(),
                size: Pixels::from(12),
                line_height: text::LineHeight::Relative(1.0),
                font: Renderer::ICON_FONT,
                align_x: text::Alignment::Center,
                align_y: alignment::Vertical::Center,
                shaping: text::Shaping::Basic,
                wrapping: text::Wrapping::None,
                ellipsize: text::Ellipsize::None,
            };

            if self.vertical {
                renderer.fill_text(
                    core::Text {
                        content: Renderer::SCROLL_UP_ICON.to_string(),
                        align_y: alignment::Vertical::Top,
                        ..arrow
                    },
                    Point::new(bounds.center_x(), bounds.y + Self::PADDING),
                    style.icon,
                    bounds,
                );

                renderer.fill_text(
                    core::Text {
                        content: Renderer::SCROLL_DOWN_ICON.to_string(),
                        align_y: alignment::Vertical::Bottom,
                        ..arrow
                    },
                    Point::new(
                        bounds.center_x(),
                        bounds.y + bounds.height - Self::PADDING - 0.5,
                    ),
                    style.icon,
                    bounds,
                );
            }

            if self.horizontal {
                renderer.fill_text(
                    core::Text {
                        content: Renderer::SCROLL_LEFT_ICON.to_string(),
                        align_x: text::Alignment::Left,
                        ..arrow
                    },
                    Point::new(
                        bounds.x + Self::PADDING + 1.0,
                        bounds.center_y() + 1.0,
                    ),
                    style.icon,
                    bounds,
                );

                renderer.fill_text(
                    core::Text {
                        content: Renderer::SCROLL_RIGHT_ICON.to_string(),
                        align_x: text::Alignment::Right,
                        ..arrow
                    },
                    Point::new(
                        bounds.x + bounds.width - Self::PADDING - 1.0,
                        bounds.center_y() + 1.0,
                    ),
                    style.icon,
                    bounds,
                );
            }
        });
    }

    fn index(&self) -> f32 {
        f32::MAX
    }
}

impl<'a, Message, Theme, Renderer>
    From<Scrollable<'a, Message, Theme, Renderer>>
    for Element<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Theme: 'a + Catalog,
    Renderer: 'a + text::Renderer,
{
    fn from(
        text_input: Scrollable<'a, Message, Theme, Renderer>,
    ) -> Element<'a, Message, Theme, Renderer> {
        Element::new(text_input)
    }
}

/// Produces a [`Task`] that snaps the [`Scrollable`] with the given [`Id`]
/// to the provided [`RelativeOffset`].
pub fn snap_to<T>(id: Id, offset: RelativeOffset<Option<f32>>) -> Task<T> {
    task::effect(Action::widget(operation::scrollable::snap_to(id, offset)))
}

/// Produces a [`Task`] that scrolls the [`Scrollable`] with the given [`Id`]
/// to the provided [`AbsoluteOffset`].
pub fn scroll_to<T>(id: Id, offset: AbsoluteOffset<Option<f32>>) -> Task<T> {
    task::effect(Action::widget(operation::scrollable::scroll_to(id, offset)))
}

/// Produces a [`Task`] that scrolls the [`Scrollable`] with the given [`Id`]
/// by the provided [`AbsoluteOffset`].
pub fn scroll_by<T>(id: Id, offset: AbsoluteOffset) -> Task<T> {
    task::effect(Action::widget(operation::scrollable::scroll_by(id, offset)))
}

fn notify_scroll<Message>(
    state: &mut State,
    on_scroll: &Option<Box<dyn Fn(Viewport) -> Message + '_>>,
    bounds: Rectangle,
    content_bounds: Rectangle,
    shell: &mut Shell<'_, Message>,
) -> bool {
    if notify_viewport(state, on_scroll, bounds, content_bounds, shell) {
        state.last_scrolled = Some(Instant::now());

        true
    } else {
        false
    }
}

fn notify_viewport<Message>(
    state: &mut State,
    on_scroll: &Option<Box<dyn Fn(Viewport) -> Message + '_>>,
    bounds: Rectangle,
    content_bounds: Rectangle,
    shell: &mut Shell<'_, Message>,
) -> bool {
    if content_bounds.width <= bounds.width
        && content_bounds.height <= bounds.height
    {
        return false;
    }

    let viewport = Viewport {
        offset_x: state.offset_x,
        offset_y: state.offset_y,
        bounds,
        content_bounds,
    };

    // Don't publish redundant viewports to shell
    if let Some(last_notified) = state.last_notified {
        let last_relative_offset = last_notified.relative_offset();
        let current_relative_offset = viewport.relative_offset();

        let last_absolute_offset = last_notified.absolute_offset();
        let current_absolute_offset = viewport.absolute_offset();

        let unchanged = |a: f32, b: f32| {
            (a - b).abs() <= f32::EPSILON || (a.is_nan() && b.is_nan())
        };

        if last_notified.bounds == bounds
            && last_notified.content_bounds == content_bounds
            && unchanged(last_relative_offset.x, current_relative_offset.x)
            && unchanged(last_relative_offset.y, current_relative_offset.y)
            && unchanged(last_absolute_offset.x, current_absolute_offset.x)
            && unchanged(last_absolute_offset.y, current_absolute_offset.y)
        {
            return false;
        }
    }

    state.last_notified = Some(viewport);
    if let Some(on_scroll) = on_scroll {
        shell.publish(on_scroll(viewport));
    }

    true
}

/// Duration of one smooth mouse-wheel notch glide.
const WHEEL_ANIMATION_DURATION: Duration = Duration::from_millis(135);

/// Maximum delay between `WheelScrolled` and its first `RedrawRequested` for
/// which the animation starts from the input timestamp (eliminating a 1-frame
/// start delay while keeping synthetic clocks and post-stall frames smooth).
const WHEEL_START_SYNC_WINDOW: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy)]
struct AxisAnimation {
    start: f32,
    target: f32,
    /// Initial tangent `dp/du` in logical pixels per animation duration.
    initial_tangent: f32,
    queued_at: Instant,
    started_at: Option<Instant>,
    last_u: f32,
}

impl AxisAnimation {
    fn fresh(start: f32, target: f32, now: Instant) -> Self {
        let delta = target - start;
        Self {
            start,
            target,
            initial_tangent: 3.0 * delta,
            queued_at: now,
            started_at: None,
            last_u: 0.0,
        }
    }

    fn tangent_at(&self, u: f32) -> f32 {
        let u = u.clamp(0.0, 1.0);
        let delta = self.target - self.start;
        (1.0 - u) * (self.initial_tangent * (1.0 - 3.0 * u) + 6.0 * delta * u)
    }

    fn position_at(&self, u: f32) -> f32 {
        if u >= 1.0 {
            return self.target;
        }
        let u = u.clamp(0.0, 1.0);
        let u2 = u * u;
        let u3 = u2 * u;
        let delta = self.target - self.start;
        let pos = self.start
            + delta * (3.0 * u2 - 2.0 * u3)
            + self.initial_tangent * (u3 - 2.0 * u2 + u);
        pos.clamp(self.start.min(self.target), self.start.max(self.target))
    }

    fn retarget(
        current_anim: Option<Self>,
        current: f32,
        delta: f32,
        max_scroll: f32,
        last_redraw: Option<Instant>,
        wall_now: Instant,
    ) -> (Option<Self>, bool) {
        if !max_scroll.is_finite()
            || max_scroll <= 0.0
            || !current.is_finite()
            || !delta.is_finite()
            || delta == 0.0
        {
            return (current_anim, false);
        }

        if let Some(anim) = current_anim
            && (anim.target - current) * delta > 0.0
        {
            let new_target = (anim.target + delta).clamp(0.0, max_scroll);
            if (new_target - anim.target).abs() <= f32::EPSILON {
                return (Some(anim), false);
            }
            if anim.started_at.is_none() {
                let new_delta = new_target - anim.start;
                return (
                    Some(Self {
                        start: anim.start,
                        target: new_target,
                        initial_tangent: 3.0 * new_delta,
                        queued_at: anim.queued_at,
                        started_at: None,
                        last_u: 0.0,
                    }),
                    true,
                );
            }
            let new_delta = new_target - current;
            if new_delta.abs() <= f32::EPSILON {
                return (None, false);
            }
            let initial_tangent = if (anim.target - current).abs() < 1.0 {
                3.0 * new_delta
            } else {
                let limit = 3.0 * new_delta;
                anim.tangent_at(anim.last_u)
                    .clamp(limit.min(0.0), limit.max(0.0))
            };
            let started_at = last_redraw.filter(|&lr| {
                wall_now.saturating_duration_since(lr)
                    <= WHEEL_START_SYNC_WINDOW
            });
            return (
                Some(Self {
                    start: current,
                    target: new_target,
                    initial_tangent,
                    queued_at: wall_now,
                    started_at,
                    last_u: 0.0,
                }),
                true,
            );
        }

        let new_target = (current + delta).clamp(0.0, max_scroll);
        if (new_target - current).abs() <= f32::EPSILON {
            return (None, false);
        }
        (Some(Self::fresh(current, new_target, wall_now)), true)
    }

    fn advance(&mut self, now: Instant, max_scroll: f32) -> (f32, bool) {
        if !max_scroll.is_finite() || max_scroll <= 0.0 {
            return (0.0, false);
        }
        if crate::core::animation::reduced_motion() {
            return (self.target.clamp(0.0, max_scroll), false);
        }
        let current = self.position_at(self.last_u);
        if self.target > max_scroll || current > max_scroll {
            let old_tangent = self.tangent_at(self.last_u);
            let clamped_current = current.min(max_scroll);
            let clamped_target = self.target.min(max_scroll);
            let delta = clamped_target - clamped_current;
            if delta.abs() <= f32::EPSILON {
                return (clamped_target, false);
            }
            let limit = 3.0 * delta;
            self.start = clamped_current;
            self.target = clamped_target;
            self.initial_tangent =
                old_tangent.clamp(limit.min(0.0), limit.max(0.0));
            self.started_at = Some(now);
            self.last_u = 0.0;
        }
        let started_at = match self.started_at {
            Some(started) => started,
            None => {
                let started = if now >= self.queued_at
                    && now.saturating_duration_since(self.queued_at)
                        <= WHEEL_START_SYNC_WINDOW
                {
                    self.queued_at
                } else {
                    now
                };
                self.started_at = Some(started);
                started
            }
        };
        let elapsed = now.saturating_duration_since(started_at);
        let u = (elapsed.as_secs_f32()
            / WHEEL_ANIMATION_DURATION.as_secs_f32())
        .clamp(0.0, 1.0);
        self.last_u = u;
        if u >= 1.0 {
            return (self.target, false);
        }
        (self.position_at(u).clamp(0.0, max_scroll), true)
    }

    fn shift(&mut self, delta: f32, new_current: f32, max_scroll: f32) -> bool {
        if max_scroll <= 0.0 {
            return false;
        }
        let shifted_start = self.start + delta;
        let shifted_target = self.target + delta;
        if shifted_start >= 0.0
            && shifted_start <= max_scroll
            && shifted_target >= 0.0
            && shifted_target <= max_scroll
        {
            self.start = shifted_start;
            self.target = shifted_target;
            return true;
        }
        let clamped_target = shifted_target.clamp(0.0, max_scroll);
        let remaining = clamped_target - new_current;
        if remaining.abs() <= f32::EPSILON {
            return false;
        }
        let limit = 3.0 * remaining;
        self.initial_tangent = self
            .tangent_at(self.last_u)
            .clamp(limit.min(0.0), limit.max(0.0));
        self.start = new_current;
        self.target = clamped_target;
        self.started_at = None;
        self.queued_at = Instant::now();
        self.last_u = 0.0;
        true
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct WheelAnimation {
    x: Option<AxisAnimation>,
    y: Option<AxisAnimation>,
}

impl WheelAnimation {
    fn is_active(&self) -> bool {
        self.x.is_some() || self.y.is_some()
    }

    fn cancel_all(&mut self) {
        self.x = None;
        self.y = None;
    }
}

#[derive(Debug, Clone, Copy)]
struct State {
    offset_y: Offset,
    offset_x: Offset,
    interaction: Interaction,
    keyboard_modifiers: keyboard::Modifiers,
    last_notified: Option<Viewport>,
    last_scrolled: Option<Instant>,
    last_redraw: Option<Instant>,
    wheel_animation: WheelAnimation,
    is_scrollbar_visible: bool,
    touch_press_start: Option<Point>,
    suppress_touch_hover: bool,
}

#[derive(Debug, Clone, Copy)]
enum Interaction {
    None,
    YScrollerGrabbed(f32),
    XScrollerGrabbed(f32),
    TouchScrolling(Point),
    AutoScrolling {
        origin: Point,
        current: Point,
        last_frame: Option<Instant>,
    },
}

impl Default for State {
    fn default() -> Self {
        Self {
            offset_y: Offset::Absolute(0.0),
            offset_x: Offset::Absolute(0.0),
            interaction: Interaction::None,
            keyboard_modifiers: keyboard::Modifiers::default(),
            last_notified: None,
            last_scrolled: None,
            last_redraw: None,
            wheel_animation: WheelAnimation::default(),
            is_scrollbar_visible: true,
            touch_press_start: None,
            suppress_touch_hover: false,
        }
    }
}

impl operation::Scrollable for State {
    fn absolute_offset(
        &self,
        bounds: Rectangle,
        content_bounds: Rectangle,
    ) -> Option<AbsoluteOffset> {
        Some(
            Viewport {
                offset_x: self.offset_x,
                offset_y: self.offset_y,
                bounds,
                content_bounds,
            }
            .absolute_offset(),
        )
    }

    fn target_offset(
        &self,
        bounds: Rectangle,
        content_bounds: Rectangle,
    ) -> Option<AbsoluteOffset> {
        let current = self.absolute_offset(bounds, content_bounds)?;
        let max_x = (content_bounds.width - bounds.width).max(0.0);
        let max_y = (content_bounds.height - bounds.height).max(0.0);
        Some(AbsoluteOffset {
            x: self
                .wheel_animation
                .x
                .map_or(current.x, |anim| anim.target.clamp(0.0, max_x)),
            y: self
                .wheel_animation
                .y
                .map_or(current.y, |anim| anim.target.clamp(0.0, max_y)),
        })
    }

    fn is_wheel_animating(&self) -> bool {
        self.wheel_animation.is_active()
    }

    fn snap_to(&mut self, offset: RelativeOffset<Option<f32>>) {
        State::snap_to(self, offset);
    }

    fn scroll_to(&mut self, offset: AbsoluteOffset<Option<f32>>) {
        State::scroll_to(self, offset);
    }

    fn anchor_to(
        &mut self,
        offset: AbsoluteOffset<Option<f32>>,
        delta: AbsoluteOffset,
        bounds: Rectangle,
        content_bounds: Rectangle,
    ) {
        State::anchor_to(self, offset, delta, bounds, content_bounds);
    }

    fn scroll_by(
        &mut self,
        offset: AbsoluteOffset,
        bounds: Rectangle,
        content_bounds: Rectangle,
    ) {
        State::scroll_by(self, offset, bounds, content_bounds);
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Offset {
    Absolute(f32),
    Relative(f32),
}

impl Offset {
    fn absolute(self, viewport: f32, content: f32) -> f32 {
        match self {
            Offset::Absolute(absolute) => {
                absolute.min((content - viewport).max(0.0))
            }
            Offset::Relative(percentage) => {
                ((content - viewport) * percentage).max(0.0)
            }
        }
    }

    fn translation(
        self,
        viewport: f32,
        content: f32,
        alignment: Anchor,
    ) -> f32 {
        let offset = self.absolute(viewport, content);

        match alignment {
            Anchor::Start => offset,
            Anchor::End => ((content - viewport).max(0.0) - offset).max(0.0),
        }
    }
}

/// The current [`Viewport`] of the [`Scrollable`].
#[derive(Debug, Clone, Copy)]
pub struct Viewport {
    offset_x: Offset,
    offset_y: Offset,
    bounds: Rectangle,
    content_bounds: Rectangle,
}

impl Viewport {
    /// Returns the [`AbsoluteOffset`] of the current [`Viewport`].
    pub fn absolute_offset(&self) -> AbsoluteOffset {
        let x = self
            .offset_x
            .absolute(self.bounds.width, self.content_bounds.width);
        let y = self
            .offset_y
            .absolute(self.bounds.height, self.content_bounds.height);

        AbsoluteOffset { x, y }
    }

    /// Returns the [`AbsoluteOffset`] of the current [`Viewport`], but with its
    /// alignment reversed.
    ///
    /// This method can be useful to switch the alignment of a [`Scrollable`]
    /// while maintaining its scrolling position.
    pub fn absolute_offset_reversed(&self) -> AbsoluteOffset {
        let AbsoluteOffset { x, y } = self.absolute_offset();

        AbsoluteOffset {
            x: (self.content_bounds.width - self.bounds.width).max(0.0) - x,
            y: (self.content_bounds.height - self.bounds.height).max(0.0) - y,
        }
    }

    /// Returns the [`RelativeOffset`] of the current [`Viewport`].
    pub fn relative_offset(&self) -> RelativeOffset {
        let AbsoluteOffset { x, y } = self.absolute_offset();

        let x = x / (self.content_bounds.width - self.bounds.width);
        let y = y / (self.content_bounds.height - self.bounds.height);

        RelativeOffset { x, y }
    }

    /// Returns the bounds of the current [`Viewport`].
    pub fn bounds(&self) -> Rectangle {
        self.bounds
    }

    /// Returns the content bounds of the current [`Viewport`].
    pub fn content_bounds(&self) -> Rectangle {
        self.content_bounds
    }
}

impl State {
    fn new() -> Self {
        State::default()
    }

    fn scroll(
        &mut self,
        delta: Vector<f32>,
        bounds: Rectangle,
        content_bounds: Rectangle,
    ) {
        self.wheel_animation.cancel_all();

        if bounds.height < content_bounds.height {
            self.offset_y = Offset::Absolute(
                (self.offset_y.absolute(bounds.height, content_bounds.height)
                    + delta.y)
                    .clamp(0.0, content_bounds.height - bounds.height),
            );
        }

        if bounds.width < content_bounds.width {
            self.offset_x = Offset::Absolute(
                (self.offset_x.absolute(bounds.width, content_bounds.width)
                    + delta.x)
                    .clamp(0.0, content_bounds.width - bounds.width),
            );
        }
    }

    fn wheel_scroll(
        &mut self,
        direction: Direction,
        delta: Vector<f32>,
        bounds: Rectangle,
        content_bounds: Rectangle,
    ) -> bool {
        let now = Instant::now();
        let mut changed = false;

        if direction.vertical().is_some()
            && bounds.height < content_bounds.height
            && delta.y != 0.0
        {
            let max_y = content_bounds.height - bounds.height;
            let current_y =
                self.offset_y.absolute(bounds.height, content_bounds.height);
            let (next_anim, moved) = AxisAnimation::retarget(
                self.wheel_animation.y,
                current_y,
                delta.y,
                max_y,
                self.last_redraw,
                now,
            );
            self.wheel_animation.y = next_anim;
            if moved {
                self.offset_y = Offset::Absolute(current_y);
                changed = true;
            }
        }

        if direction.horizontal().is_some()
            && bounds.width < content_bounds.width
            && delta.x != 0.0
        {
            let max_x = content_bounds.width - bounds.width;
            let current_x =
                self.offset_x.absolute(bounds.width, content_bounds.width);
            let (next_anim, moved) = AxisAnimation::retarget(
                self.wheel_animation.x,
                current_x,
                delta.x,
                max_x,
                self.last_redraw,
                now,
            );
            self.wheel_animation.x = next_anim;
            if moved {
                self.offset_x = Offset::Absolute(current_x);
                changed = true;
            }
        }

        changed
    }

    fn advance_wheel_animation(
        &mut self,
        now: Instant,
        bounds: Rectangle,
        content_bounds: Rectangle,
    ) {
        if let Some(mut anim) = self.wheel_animation.y {
            let max_y = (content_bounds.height - bounds.height).max(0.0);
            let (pos, active) = anim.advance(now, max_y);
            self.offset_y = Offset::Absolute(pos);
            self.wheel_animation.y = active.then_some(anim);
        }

        if let Some(mut anim) = self.wheel_animation.x {
            let max_x = (content_bounds.width - bounds.width).max(0.0);
            let (pos, active) = anim.advance(now, max_x);
            self.offset_x = Offset::Absolute(pos);
            self.wheel_animation.x = active.then_some(anim);
        }
    }

    fn scroll_y_to(
        &mut self,
        percentage: f32,
        bounds: Rectangle,
        content_bounds: Rectangle,
    ) {
        self.wheel_animation.y = None;
        self.offset_y = Offset::Relative(percentage.clamp(0.0, 1.0));
        self.unsnap(bounds, content_bounds);
    }

    fn scroll_x_to(
        &mut self,
        percentage: f32,
        bounds: Rectangle,
        content_bounds: Rectangle,
    ) {
        self.wheel_animation.x = None;
        self.offset_x = Offset::Relative(percentage.clamp(0.0, 1.0));
        self.unsnap(bounds, content_bounds);
    }

    fn snap_to(&mut self, offset: RelativeOffset<Option<f32>>) {
        if let Some(x) = offset.x {
            self.wheel_animation.x = None;
            self.offset_x = Offset::Relative(x.clamp(0.0, 1.0));
        }

        if let Some(y) = offset.y {
            self.wheel_animation.y = None;
            self.offset_y = Offset::Relative(y.clamp(0.0, 1.0));
        }
    }

    fn scroll_to(&mut self, offset: AbsoluteOffset<Option<f32>>) {
        if let Some(x) = offset.x {
            self.wheel_animation.x = None;
            self.offset_x = Offset::Absolute(x.max(0.0));
        }

        if let Some(y) = offset.y {
            self.wheel_animation.y = None;
            self.offset_y = Offset::Absolute(y.max(0.0));
        }
    }

    fn anchor_to(
        &mut self,
        offset: AbsoluteOffset<Option<f32>>,
        delta: AbsoluteOffset,
        bounds: Rectangle,
        content_bounds: Rectangle,
    ) {
        if let Some(x) = offset.x {
            let max_x = (content_bounds.width - bounds.width).max(0.0);
            let clamped = x.max(0.0);
            self.offset_x = Offset::Absolute(clamped);
            if let Some(mut anim) = self.wheel_animation.x {
                let active =
                    anim.shift(delta.x, clamped.min(max_x), max_x);
                self.wheel_animation.x = active.then_some(anim);
            }
        }

        if let Some(y) = offset.y {
            let max_y = (content_bounds.height - bounds.height).max(0.0);
            let clamped = y.max(0.0);
            self.offset_y = Offset::Absolute(clamped);
            if let Some(mut anim) = self.wheel_animation.y {
                let active =
                    anim.shift(delta.y, clamped.min(max_y), max_y);
                self.wheel_animation.y = active.then_some(anim);
            }
        }
    }

    /// Scroll by the provided [`AbsoluteOffset`], shifting any active wheel
    /// animation's origin and target alongside the current offset.
    fn scroll_by(
        &mut self,
        offset: AbsoluteOffset,
        bounds: Rectangle,
        content_bounds: Rectangle,
    ) {
        if bounds.height < content_bounds.height {
            let max_y = content_bounds.height - bounds.height;
            let current_y =
                self.offset_y.absolute(bounds.height, content_bounds.height);
            let next_y = (current_y + offset.y).clamp(0.0, max_y);
            self.offset_y = Offset::Absolute(next_y);
            if let Some(mut anim) = self.wheel_animation.y {
                let active = anim.shift(offset.y, next_y, max_y);
                self.wheel_animation.y = active.then_some(anim);
            }
        } else {
            self.wheel_animation.y = None;
        }

        if bounds.width < content_bounds.width {
            let max_x = content_bounds.width - bounds.width;
            let current_x =
                self.offset_x.absolute(bounds.width, content_bounds.width);
            let next_x = (current_x + offset.x).clamp(0.0, max_x);
            self.offset_x = Offset::Absolute(next_x);
            if let Some(mut anim) = self.wheel_animation.x {
                let active = anim.shift(offset.x, next_x, max_x);
                self.wheel_animation.x = active.then_some(anim);
            }
        } else {
            self.wheel_animation.x = None;
        }
    }

    /// Unsnaps the current scroll position, if snapped, given the bounds of the
    /// [`Scrollable`] and its contents.
    fn unsnap(&mut self, bounds: Rectangle, content_bounds: Rectangle) {
        self.offset_x = Offset::Absolute(
            self.offset_x.absolute(bounds.width, content_bounds.width),
        );
        self.offset_y = Offset::Absolute(
            self.offset_y.absolute(bounds.height, content_bounds.height),
        );
    }

    /// Returns the scrolling translation of the [`State`], given a [`Direction`],
    /// the bounds of the [`Scrollable`] and its contents.
    fn translation(
        &self,
        direction: Direction,
        bounds: Rectangle,
        content_bounds: Rectangle,
    ) -> Vector {
        Vector::new(
            if let Some(horizontal) = direction.horizontal() {
                self.offset_x
                    .translation(
                        bounds.width,
                        content_bounds.width,
                        horizontal.alignment,
                    )
                    .round()
            } else {
                0.0
            },
            if let Some(vertical) = direction.vertical() {
                self.offset_y
                    .translation(
                        bounds.height,
                        content_bounds.height,
                        vertical.alignment,
                    )
                    .round()
            } else {
                0.0
            },
        )
    }

    fn scrollers_grabbed(&self) -> bool {
        matches!(
            self.interaction,
            Interaction::YScrollerGrabbed(_) | Interaction::XScrollerGrabbed(_),
        )
    }

    pub fn y_scroller_grabbed_at(&self) -> Option<f32> {
        let Interaction::YScrollerGrabbed(at) = self.interaction else {
            return None;
        };

        Some(at)
    }

    pub fn x_scroller_grabbed_at(&self) -> Option<f32> {
        let Interaction::XScrollerGrabbed(at) = self.interaction else {
            return None;
        };

        Some(at)
    }
}

#[derive(Debug)]
/// State of both [`Scrollbar`]s.
struct Scrollbars {
    y: Option<internals::Scrollbar>,
    x: Option<internals::Scrollbar>,
}

impl Scrollbars {
    /// Create y and/or x scrollbar(s) if content is overflowing the [`Scrollable`] bounds.
    fn new(
        state: &State,
        direction: Direction,
        bounds: Rectangle,
        content_bounds: Rectangle,
    ) -> Self {
        let translation = state.translation(direction, bounds, content_bounds);

        let show_scrollbar_x = direction
            .horizontal()
            .filter(|_scrollbar| content_bounds.width > bounds.width);

        let show_scrollbar_y = direction
            .vertical()
            .filter(|_scrollbar| content_bounds.height > bounds.height);

        let y_scrollbar = if let Some(vertical) = show_scrollbar_y {
            let Scrollbar {
                width,
                margin,
                scroller_width,
                padding,
                ..
            } = *vertical;

            // Adjust the height of the vertical scrollbar if the horizontal scrollbar
            // is present
            let x_scrollbar_height = show_scrollbar_x
                .map_or(0.0, |h| h.width.max(h.scroller_width) + h.margin);

            let total_scrollbar_width =
                width.max(scroller_width) + 2.0 * margin;

            // Total bounds of the scrollbar + margin + scroller width
            let total_scrollbar_bounds = Rectangle {
                x: bounds.x + bounds.width - total_scrollbar_width,
                y: bounds.y + padding,
                width: total_scrollbar_width,
                height: (bounds.height - x_scrollbar_height - 2.0 * padding)
                    .max(0.0),
            };

            // Bounds of just the scrollbar
            let scrollbar_bounds = Rectangle {
                x: bounds.x + bounds.width
                    - total_scrollbar_width / 2.0
                    - width / 2.0,
                y: bounds.y + padding,
                width,
                height: (bounds.height - x_scrollbar_height - 2.0 * padding)
                    .max(0.0),
            };

            let ratio = bounds.height / content_bounds.height;

            let scroller = if ratio >= 1.0 {
                None
            } else {
                let scroller_height =
                    scroller_length(scrollbar_bounds.height, ratio);
                let scroller_offset = scroller_offset(
                    translation.y,
                    content_bounds.height - bounds.height,
                    scrollbar_bounds.height - scroller_height,
                );

                let scroller_bounds = Rectangle {
                    x: bounds.x + bounds.width
                        - total_scrollbar_width / 2.0
                        - scroller_width / 2.0,
                    y: (scrollbar_bounds.y + scroller_offset).max(0.0),
                    width: scroller_width,
                    height: scroller_height,
                };

                Some(internals::Scroller {
                    bounds: scroller_bounds,
                })
            };

            Some(internals::Scrollbar {
                total_bounds: total_scrollbar_bounds,
                bounds: scrollbar_bounds,
                scroller,
                alignment: vertical.alignment,
                disabled: content_bounds.height <= bounds.height,
            })
        } else {
            None
        };

        let x_scrollbar = if let Some(horizontal) = show_scrollbar_x {
            let Scrollbar {
                width,
                margin,
                scroller_width,
                padding,
                ..
            } = *horizontal;

            // Need to adjust the width of the horizontal scrollbar if the vertical scrollbar
            // is present
            let scrollbar_y_width = y_scrollbar
                .map_or(0.0, |scrollbar| scrollbar.total_bounds.width);

            let total_scrollbar_height =
                width.max(scroller_width) + 2.0 * margin;

            // Total bounds of the scrollbar + margin + scroller width
            let total_scrollbar_bounds = Rectangle {
                x: bounds.x + padding,
                y: bounds.y + bounds.height - total_scrollbar_height,
                width: (bounds.width - scrollbar_y_width - 2.0 * padding)
                    .max(0.0),
                height: total_scrollbar_height,
            };

            // Bounds of just the scrollbar
            let scrollbar_bounds = Rectangle {
                x: bounds.x + padding,
                y: bounds.y + bounds.height
                    - total_scrollbar_height / 2.0
                    - width / 2.0,
                width: (bounds.width - scrollbar_y_width - 2.0 * padding)
                    .max(0.0),
                height: width,
            };

            let ratio = bounds.width / content_bounds.width;

            let scroller = if ratio >= 1.0 {
                None
            } else {
                let scroller_length =
                    scroller_length(scrollbar_bounds.width, ratio);
                let scroller_offset = scroller_offset(
                    translation.x,
                    content_bounds.width - bounds.width,
                    scrollbar_bounds.width - scroller_length,
                );

                let scroller_bounds = Rectangle {
                    x: (scrollbar_bounds.x + scroller_offset).max(0.0),
                    y: bounds.y + bounds.height
                        - total_scrollbar_height / 2.0
                        - scroller_width / 2.0,
                    width: scroller_length,
                    height: scroller_width,
                };

                Some(internals::Scroller {
                    bounds: scroller_bounds,
                })
            };

            Some(internals::Scrollbar {
                total_bounds: total_scrollbar_bounds,
                bounds: scrollbar_bounds,
                scroller,
                alignment: horizontal.alignment,
                disabled: content_bounds.width <= bounds.width,
            })
        } else {
            None
        };

        Self {
            y: y_scrollbar,
            x: x_scrollbar,
        }
    }

    fn is_mouse_over(&self, cursor: mouse::Cursor) -> (bool, bool) {
        if let Some(cursor_position) = cursor.position() {
            (
                self.y
                    .as_ref()
                    .map(|scrollbar| scrollbar.is_mouse_over(cursor_position))
                    .unwrap_or(false),
                self.x
                    .as_ref()
                    .map(|scrollbar| scrollbar.is_mouse_over(cursor_position))
                    .unwrap_or(false),
            )
        } else {
            (false, false)
        }
    }

    /// Whether `position` is beside a scroller in its rail, where a press
    /// grabs it.
    fn over_scroller(&self, position: Point) -> bool {
        let y = self.y.is_some_and(|bar| {
            bar.total_bounds.contains(position)
                && bar.scroller.is_some_and(|scroller| {
                    (scroller.bounds.y
                        ..scroller.bounds.y + scroller.bounds.height)
                        .contains(&position.y)
                })
        });
        let x = self.x.is_some_and(|bar| {
            bar.total_bounds.contains(position)
                && bar.scroller.is_some_and(|scroller| {
                    (scroller.bounds.x
                        ..scroller.bounds.x + scroller.bounds.width)
                        .contains(&position.x)
                })
        });
        y || x
    }

    fn is_y_disabled(&self) -> bool {
        self.y.map(|y| y.disabled).unwrap_or(false)
    }

    fn is_x_disabled(&self) -> bool {
        self.x.map(|x| x.disabled).unwrap_or(false)
    }

    fn grab_y_scroller(&self, cursor_position: Point) -> Option<f32> {
        let scrollbar = self.y?;
        let scroller = scrollbar.scroller?;

        if scrollbar.total_bounds.contains(cursor_position) {
            Some(if scroller.bounds.contains(cursor_position) {
                (cursor_position.y - scroller.bounds.y) / scroller.bounds.height
            } else {
                0.5
            })
        } else {
            None
        }
    }

    fn grab_x_scroller(&self, cursor_position: Point) -> Option<f32> {
        let scrollbar = self.x?;
        let scroller = scrollbar.scroller?;

        if scrollbar.total_bounds.contains(cursor_position) {
            Some(if scroller.bounds.contains(cursor_position) {
                (cursor_position.x - scroller.bounds.x) / scroller.bounds.width
            } else {
                0.5
            })
        } else {
            None
        }
    }

    fn active(&self) -> bool {
        self.y.is_some() || self.x.is_some()
    }
}

/// Where a [`Scrollable`] with `bounds` draws its content: up to `overhang`
/// outside each side, less however much of the content is scrolled past it.
/// So only what the content itself draws past its own edge shows there, and
/// what was scrolled away stays cut off.
fn content_clip(
    bounds: Rectangle,
    content: Size,
    translation: Vector,
    overhang: f32,
) -> Rectangle {
    let past = |scrolled: f32| (overhang - scrolled.max(0.0)).max(0.0);

    bounds.expand(Padding {
        top: past(translation.y),
        right: past(content.width - bounds.width - translation.x),
        bottom: past(content.height - bounds.height - translation.y),
        left: past(translation.x),
    })
}

/// The shortest a scroller gets, so it stays visible and easy to grab on
/// content many times taller than its viewport.
const MIN_SCROLLER_LENGTH: f32 = 32.0;

/// The length of a scroller showing `ratio` (below 1) of its content on a
/// track.
///
/// It is proportional to the visible share, but no shorter than
/// [`MIN_SCROLLER_LENGTH`], or half a track too short for that, so it always
/// leaves itself room to travel: a drag is read back across that travel.
///
/// It is public, as [`draw_scroller`] is, for a widget that scrolls its own
/// content to draw the same bar.
pub fn scroller_length(track: f32, ratio: f32) -> f32 {
    (track * ratio).max(MIN_SCROLLER_LENGTH.min(track / 2.0))
}

/// Draws the scroller of a [`Scrollable`] of `theme`'s default class at
/// `bounds`, for a widget that scrolls its own content.
pub fn draw_scroller<Theme: Catalog>(
    renderer: &mut impl crate::core::Renderer,
    theme: &Theme,
    bounds: Rectangle,
) {
    let style = theme.style(
        &Theme::default(),
        Status::Active {
            is_horizontal_scrollbar_disabled: false,
            is_vertical_scrollbar_disabled: false,
        },
    );
    fill_scroller(renderer, style.vertical_rail.scroller, bounds);
}

fn fill_scroller(
    renderer: &mut impl crate::core::Renderer,
    style: Scroller,
    bounds: Rectangle,
) {
    if bounds.width > 0.0
        && bounds.height > 0.0
        && (style.background != Background::Color(Color::TRANSPARENT)
            || (style.border.color != Color::TRANSPARENT
                && style.border.width > 0.0))
    {
        renderer.fill_quad(
            renderer::Quad {
                bounds,
                border: style.border,
                ..renderer::Quad::default()
            },
            style.background,
        );
    }
}

/// Where a scroller sits along its track: the share of `scrollable` content
/// travelled, across the `travel` the track leaves the scroller. A
/// proportional scroller lands where upstream put it; one held at the minimum
/// still reaches both ends, and matches how a drag reads it back
/// (`Scrollbar::scroll_percentage_y`).
fn scroller_offset(translation: f32, scrollable: f32, travel: f32) -> f32 {
    if scrollable > 0.0 {
        (translation / scrollable).clamp(0.0, 1.0) * travel.max(0.0)
    } else {
        0.0
    }
}

pub(super) mod internals {
    use crate::core::{Point, Rectangle};

    use super::Anchor;

    #[derive(Debug, Copy, Clone)]
    pub struct Scrollbar {
        pub total_bounds: Rectangle,
        pub bounds: Rectangle,
        pub scroller: Option<Scroller>,
        pub alignment: Anchor,
        pub disabled: bool,
    }

    impl Scrollbar {
        /// Returns whether the mouse is over the scrollbar or not.
        pub fn is_mouse_over(&self, cursor_position: Point) -> bool {
            self.total_bounds.contains(cursor_position)
        }

        /// Returns the y-axis scrolled percentage from the cursor position.
        pub fn scroll_percentage_y(
            &self,
            grabbed_at: f32,
            cursor_position: Point,
        ) -> f32 {
            if let Some(scroller) = self.scroller {
                let percentage = (cursor_position.y
                    - self.bounds.y
                    - scroller.bounds.height * grabbed_at)
                    / (self.bounds.height - scroller.bounds.height);

                match self.alignment {
                    Anchor::Start => percentage,
                    Anchor::End => 1.0 - percentage,
                }
            } else {
                0.0
            }
        }

        /// Returns the x-axis scrolled percentage from the cursor position.
        pub fn scroll_percentage_x(
            &self,
            grabbed_at: f32,
            cursor_position: Point,
        ) -> f32 {
            if let Some(scroller) = self.scroller {
                let percentage = (cursor_position.x
                    - self.bounds.x
                    - scroller.bounds.width * grabbed_at)
                    / (self.bounds.width - scroller.bounds.width);

                match self.alignment {
                    Anchor::Start => percentage,
                    Anchor::End => 1.0 - percentage,
                }
            } else {
                0.0
            }
        }
    }

    /// The handle of a [`Scrollbar`].
    #[derive(Debug, Clone, Copy)]
    pub struct Scroller {
        /// The bounds of the [`Scroller`].
        pub bounds: Rectangle,
    }
}

/// The possible status of a [`Scrollable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// The [`Scrollable`] can be interacted with.
    Active {
        /// Whether or not the horizontal scrollbar is disabled meaning the content isn't overflowing.
        is_horizontal_scrollbar_disabled: bool,
        /// Whether or not the vertical scrollbar is disabled meaning the content isn't overflowing.
        is_vertical_scrollbar_disabled: bool,
    },
    /// The [`Scrollable`] is being hovered.
    Hovered {
        /// Indicates if the horizontal scrollbar is being hovered.
        is_horizontal_scrollbar_hovered: bool,
        /// Indicates if the vertical scrollbar is being hovered.
        is_vertical_scrollbar_hovered: bool,
        /// Whether or not the horizontal scrollbar is disabled meaning the content isn't overflowing.
        is_horizontal_scrollbar_disabled: bool,
        /// Whether or not the vertical scrollbar is disabled meaning the content isn't overflowing.
        is_vertical_scrollbar_disabled: bool,
    },
    /// The [`Scrollable`] is being dragged.
    Dragged {
        /// Indicates if the horizontal scrollbar is being dragged.
        is_horizontal_scrollbar_dragged: bool,
        /// Indicates if the vertical scrollbar is being dragged.
        is_vertical_scrollbar_dragged: bool,
        /// Whether or not the horizontal scrollbar is disabled meaning the content isn't overflowing.
        is_horizontal_scrollbar_disabled: bool,
        /// Whether or not the vertical scrollbar is disabled meaning the content isn't overflowing.
        is_vertical_scrollbar_disabled: bool,
    },
}

/// The appearance of a scrollable.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Style {
    /// The [`container::Style`] of a scrollable.
    pub container: container::Style,
    /// The vertical [`Rail`] appearance.
    pub vertical_rail: Rail,
    /// The horizontal [`Rail`] appearance.
    pub horizontal_rail: Rail,
    /// The [`Background`] of the gap between a horizontal and vertical scrollbar.
    pub gap: Option<Background>,
    /// The appearance of the [`AutoScroll`] overlay.
    pub auto_scroll: AutoScroll,
}

/// The appearance of the scrollbar of a scrollable.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rail {
    /// The [`Background`] of a scrollbar.
    pub background: Option<Background>,
    /// The [`Border`] of a scrollbar.
    pub border: Border,
    /// The appearance of the [`Scroller`] of a scrollbar.
    pub scroller: Scroller,
}

/// The appearance of the scroller of a scrollable.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Scroller {
    /// The [`Background`] of the scroller.
    pub background: Background,
    /// The [`Border`] of the scroller.
    pub border: Border,
}

/// The appearance of the autoscroll overlay of a scrollable.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AutoScroll {
    /// The [`Background`] of the [`AutoScroll`] overlay.
    pub background: Background,
    /// The [`Border`] of the [`AutoScroll`] overlay.
    pub border: Border,
    /// Thje [`Shadow`] of the [`AutoScroll`] overlay.
    pub shadow: Shadow,
    /// The [`Color`] for the arrow icons of the [`AutoScroll`] overlay.
    pub icon: Color,
}

/// The theme catalog of a [`Scrollable`].
pub trait Catalog {
    /// The item class of the [`Catalog`].
    type Class<'a>;

    /// The default class produced by the [`Catalog`].
    fn default<'a>() -> Self::Class<'a>;

    /// The [`Style`] of a class with the given status.
    fn style(&self, class: &Self::Class<'_>, status: Status) -> Style;
}

/// A styling function for a [`Scrollable`].
pub type StyleFn<'a, Theme> = Box<dyn Fn(&Theme, Status) -> Style + 'a>;

impl Catalog for Theme {
    type Class<'a> = StyleFn<'a, Self>;

    fn default<'a>() -> Self::Class<'a> {
        Box::new(default)
    }

    fn style(&self, class: &Self::Class<'_>, status: Status) -> Style {
        class(self, status)
    }
}

/// The default style of a [`Scrollable`].
pub fn default(theme: &Theme, status: Status) -> Style {
    let palette = theme.extended_palette();

    let scrollbar = Rail {
        background: Some(palette.background.weak.color.into()),
        border: border::rounded(2),
        scroller: Scroller {
            background: palette.background.strongest.color.into(),
            border: border::rounded(2),
        },
    };

    let auto_scroll = AutoScroll {
        background: palette.background.base.color.scale_alpha(0.9).into(),
        border: border::rounded(u32::MAX)
            .width(1)
            .color(palette.background.base.text.scale_alpha(0.8)),
        shadow: Shadow {
            color: Color::BLACK.scale_alpha(0.7),
            offset: Vector::ZERO,
            blur_radius: 2.0,
        },
        icon: palette.background.base.text.scale_alpha(0.8),
    };

    match status {
        Status::Active { .. } => Style {
            container: container::Style::default(),
            vertical_rail: scrollbar,
            horizontal_rail: scrollbar,
            gap: None,
            auto_scroll,
        },
        Status::Hovered {
            is_horizontal_scrollbar_hovered,
            is_vertical_scrollbar_hovered,
            ..
        } => {
            let hovered_scrollbar = Rail {
                scroller: Scroller {
                    background: palette.primary.strong.color.into(),
                    ..scrollbar.scroller
                },
                ..scrollbar
            };

            Style {
                container: container::Style::default(),
                vertical_rail: if is_vertical_scrollbar_hovered {
                    hovered_scrollbar
                } else {
                    scrollbar
                },
                horizontal_rail: if is_horizontal_scrollbar_hovered {
                    hovered_scrollbar
                } else {
                    scrollbar
                },
                gap: None,
                auto_scroll,
            }
        }
        Status::Dragged {
            is_horizontal_scrollbar_dragged,
            is_vertical_scrollbar_dragged,
            ..
        } => {
            let dragged_scrollbar = Rail {
                scroller: Scroller {
                    background: palette.primary.base.color.into(),
                    ..scrollbar.scroller
                },
                ..scrollbar
            };

            Style {
                container: container::Style::default(),
                vertical_rail: if is_vertical_scrollbar_dragged {
                    dragged_scrollbar
                } else {
                    scrollbar
                },
                horizontal_rail: if is_horizontal_scrollbar_dragged {
                    dragged_scrollbar
                } else {
                    scrollbar
                },
                gap: None,
                auto_scroll,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Anchor, Direction, MIN_SCROLLER_LENGTH, Scrollbar, Scrollbars, State,
        scroller_length, scroller_offset,
    };
    use crate::core::{Point, Rectangle, Size};

    fn area(height: f32) -> Rectangle {
        Rectangle::new(Point::ORIGIN, Size::new(400.0, height))
    }

    #[test]
    fn a_scroller_on_very_tall_content_keeps_a_grabbable_length() {
        assert_eq!(scroller_length(800.0, 0.001), MIN_SCROLLER_LENGTH);
        assert_eq!(scroller_length(800.0, 0.5), 400.0);
        // A track too short for the minimum keeps half of itself to travel.
        assert_eq!(scroller_length(20.0, 0.001), 10.0);
        assert_eq!(scroller_length(20.0, 0.8), 16.0);
    }

    #[test]
    fn a_scroller_reaches_both_ends_of_its_track() {
        let (track, content, viewport) = (800.0, 800_000.0, 800.0);
        let length = scroller_length(track, viewport / content);
        let travel = track - length;
        let scrollable = content - viewport;

        assert_eq!(scroller_offset(0.0, scrollable, travel), 0.0);
        assert_eq!(scroller_offset(scrollable, scrollable, travel), travel);
        assert_eq!(
            scroller_offset(scrollable / 2.0, scrollable, travel),
            travel / 2.0
        );
    }

    #[test]
    fn a_proportional_scroller_sits_where_upstream_put_it() {
        let (track, content, viewport, translation) =
            (600.0, 1_800.0, 600.0, 450.0);
        let ratio = viewport / content;
        let length = scroller_length(track, ratio);
        let upstream = translation * ratio * track / viewport;

        let offset =
            scroller_offset(translation, content - viewport, track - length);
        assert!((offset - upstream).abs() < 1e-3, "{offset} != {upstream}");
    }

    /// Grabbing a scroller where it is drawn leaves the content where it
    /// was, and an empty or full track puts it at that end, on tracks long
    /// and short, either way up.
    #[test]
    fn a_grabbed_scroller_reads_back_the_position_it_shows() {
        for (viewport, content) in
            [(900.0, 900_000.0), (900.0, 1_800.0), (20.0, 100.0), (8.0, 9.0)]
        {
            for anchor in [Anchor::Start, Anchor::End] {
                let direction =
                    Direction::Vertical(Scrollbar::new().anchor(anchor));
                let (bounds, content_bounds) = (area(viewport), area(content));
                let case = format!("{viewport}/{content} {anchor:?}");

                for share in [0.0, 0.4, 1.0] {
                    let mut state = State::default();
                    state.scroll_y_to(share, bounds, content_bounds);
                    let shown =
                        state.translation(direction, bounds, content_bounds).y;
                    let bars = Scrollbars::new(
                        &state,
                        direction,
                        bounds,
                        content_bounds,
                    );
                    let bar = bars.y.expect("a vertical scrollbar");
                    let scroller = bar.scroller.expect("a scroller").bounds;
                    assert!(scroller.height < bar.bounds.height, "{case}");

                    let at = scroller.center();
                    let grabbed = bars.grab_y_scroller(at).expect("grabbed");
                    let read = bar.scroll_percentage_y(grabbed, at);
                    assert!(read.is_finite(), "{case}: {read}");
                    state.scroll_y_to(read, bounds, content_bounds);
                    let kept =
                        state.translation(direction, bounds, content_bounds).y;
                    assert!(
                        (kept - shown).abs() <= 1.0,
                        "{case} at {share}: grabbing moved {shown} to {kept}"
                    );

                    let top = (scroller.y - bar.bounds.y).abs() < 1e-3;
                    let bottom = (scroller.y + scroller.height
                        - bar.bounds.y
                        - bar.bounds.height)
                        .abs()
                        < 1e-3;
                    if shown == 0.0 {
                        assert!(top, "{case} at {share}: {scroller:?}");
                    }
                    if shown == content - viewport {
                        assert!(bottom, "{case} at {share}: {scroller:?}");
                    }
                }
            }
        }
    }

    use std::sync::RwLock;

    static REDUCED_MOTION_LOCK: RwLock<()> = RwLock::new(());

    struct ReducedMotionGuard;
    impl ReducedMotionGuard {
        fn enable() -> Self {
            crate::core::animation::set_reduced_motion(true);
            Self
        }
    }
    impl Drop for ReducedMotionGuard {
        fn drop(&mut self) {
            crate::core::animation::set_reduced_motion(false);
        }
    }

    #[test]
    fn wheel_notch_animates_smoothly_and_lands_exact_with_zero_overshoot() {
        let _lock = REDUCED_MOTION_LOCK.read().unwrap();
        use crate::core::time::{Duration, Instant};

        let direction = Direction::Vertical(Scrollbar::new());
        let (bounds, content_bounds) = (area(400.0), area(2_000.0));
        let mut state = State::default();

        assert!(state.wheel_scroll(
            direction,
            crate::core::Vector::new(0.0, 60.0),
            bounds,
            content_bounds,
        ));
        assert!(state.wheel_animation.is_active());
        assert_eq!(state.offset_y.absolute(400.0, 2_000.0), 0.0);

        let t0 = Instant::now() + Duration::from_secs(1);
        state.advance_wheel_animation(t0, bounds, content_bounds);
        assert!(state.wheel_animation.is_active());
        let mut prev = state.offset_y.absolute(400.0, 2_000.0);
        assert_eq!(prev, 0.0);

        let mut mid_frames = 0;
        for step in 1..=8 {
            let now = t0 + Duration::from_millis(step * 16);
            state.advance_wheel_animation(now, bounds, content_bounds);
            let cur = state.offset_y.absolute(400.0, 2_000.0);
            assert!(cur >= prev, "monotonic: {cur} < {prev}");
            assert!(cur <= 60.0, "no overshoot: {cur} > 60.0");
            if cur > 0.0 && cur < 60.0 {
                mid_frames += 1;
            }
            prev = cur;
        }
        assert!(mid_frames >= 5, "expected smooth intermediate frames, got {mid_frames}");
        assert!(state.wheel_animation.is_active());

        // Settles at exact target once duration elapses.
        state.advance_wheel_animation(
            t0 + super::WHEEL_ANIMATION_DURATION,
            bounds,
            content_bounds,
        );
        assert!(!state.wheel_animation.is_active());
        assert_eq!(state.offset_y.absolute(400.0, 2_000.0), 60.0);
    }

    #[test]
    fn rapid_notches_retarget_smoothly_and_reversal_pivots_from_current() {
        let _lock = REDUCED_MOTION_LOCK.read().unwrap();
        use crate::core::time::{Duration, Instant};

        let direction = Direction::Vertical(Scrollbar::new());
        let (bounds, content_bounds) = (area(400.0), area(2_000.0));
        let mut state = State::default();

        assert!(state.wheel_scroll(
            direction,
            crate::core::Vector::new(0.0, 60.0),
            bounds,
            content_bounds,
        ));
        let t0 = Instant::now() + Duration::from_secs(1);
        state.last_redraw = Some(t0);
        state.advance_wheel_animation(t0, bounds, content_bounds);
        let t1 = t0 + Duration::from_millis(32);
        state.last_redraw = Some(t1);
        state.advance_wheel_animation(t1, bounds, content_bounds);
        let mid = state.offset_y.absolute(400.0, 2_000.0);
        assert!(mid > 10.0 && mid < 55.0);

        // Second notch in the same direction extends target to 120.0 without jumping backwards.
        assert!(state.wheel_scroll(
            direction,
            crate::core::Vector::new(0.0, 60.0),
            bounds,
            content_bounds,
        ));
        let t2 = t1 + Duration::from_millis(16);
        state.last_redraw = Some(t2);
        state.advance_wheel_animation(t2, bounds, content_bounds);
        let after_retarget = state.offset_y.absolute(400.0, 2_000.0);
        assert!(after_retarget > mid && after_retarget < 120.0);

        // Reversing direction targets current - 60.0 (clamped to 0.0), not old_target - 60.0.
        assert!(state.wheel_scroll(
            direction,
            crate::core::Vector::new(0.0, -60.0),
            bounds,
            content_bounds,
        ));
        let expected_rev = (after_retarget - 60.0).max(0.0);
        let t3 = t2 + Duration::from_millis(200);
        state.advance_wheel_animation(t3, bounds, content_bounds);
        state.advance_wheel_animation(
            t3 + super::WHEEL_ANIMATION_DURATION,
            bounds,
            content_bounds,
        );
        assert!(!state.wheel_animation.is_active());
        assert!(
            (state.offset_y.absolute(400.0, 2_000.0) - expected_rev).abs() < 1e-3,
            "expected {expected_rev}, got {}",
            state.offset_y.absolute(400.0, 2_000.0)
        );
    }

    #[test]
    fn direct_scroll_and_programmatic_jumps_cancel_wheel_animation() {
        let _lock = REDUCED_MOTION_LOCK.read().unwrap();
        use super::{AbsoluteOffset, RelativeOffset};

        let direction = Direction::Vertical(Scrollbar::new());
        let (bounds, content_bounds) = (area(400.0), area(2_000.0));
        let mut state = State::default();

        state.wheel_scroll(
            direction,
            crate::core::Vector::new(0.0, 60.0),
            bounds,
            content_bounds,
        );
        assert!(state.wheel_animation.is_active());
        state.scroll(crate::core::Vector::new(0.0, 12.0), bounds, content_bounds);
        assert!(!state.wheel_animation.is_active());
        assert_eq!(state.offset_y.absolute(400.0, 2_000.0), 12.0);

        state.wheel_scroll(
            direction,
            crate::core::Vector::new(0.0, 60.0),
            bounds,
            content_bounds,
        );
        assert!(state.wheel_animation.is_active());
        state.scroll_to(AbsoluteOffset { x: None, y: Some(300.0) });
        assert!(!state.wheel_animation.is_active());
        assert_eq!(state.offset_y.absolute(400.0, 2_000.0), 300.0);

        state.wheel_scroll(
            direction,
            crate::core::Vector::new(0.0, 60.0),
            bounds,
            content_bounds,
        );
        assert!(state.wheel_animation.is_active());
        state.snap_to(RelativeOffset { x: None, y: Some(0.5) });
        assert!(!state.wheel_animation.is_active());

        state.wheel_scroll(
            direction,
            crate::core::Vector::new(0.0, 60.0),
            bounds,
            content_bounds,
        );
        assert!(state.wheel_animation.is_active());
        state.scroll_y_to(0.25, bounds, content_bounds);
        assert!(!state.wheel_animation.is_active());
    }

    #[test]
    fn scroll_by_and_anchor_to_shift_both_current_and_target_without_cancelling() {
        let _lock = REDUCED_MOTION_LOCK.read().unwrap();
        use super::AbsoluteOffset;
        use crate::core::time::{Duration, Instant};

        let direction = Direction::Vertical(Scrollbar::new());
        let (bounds, content_bounds) = (area(400.0), area(2_000.0));
        let mut state = State::default();
        state.scroll_to(AbsoluteOffset { x: None, y: Some(100.0) });

        state.wheel_scroll(
            direction,
            crate::core::Vector::new(0.0, 60.0),
            bounds,
            content_bounds,
        );
        let t0 = Instant::now() + Duration::from_secs(1);
        state.advance_wheel_animation(t0, bounds, content_bounds);
        state.advance_wheel_animation(
            t0 + Duration::from_millis(40),
            bounds,
            content_bounds,
        );
        let mid = state.offset_y.absolute(400.0, 2_000.0);
        assert!(mid > 100.0 && mid < 160.0);

        // Relative scroll_by shifts current and target by +200.0.
        state.scroll_by(
            AbsoluteOffset { x: 0.0, y: 200.0 },
            bounds,
            content_bounds,
        );
        assert!(state.wheel_animation.is_active());
        assert!((state.offset_y.absolute(400.0, 2_000.0) - (mid + 200.0)).abs() < 1e-3);

        // anchor_to shifts both by +100.0 more.
        let grown = area(2_100.0);
        state.anchor_to(
            AbsoluteOffset {
                x: None,
                y: Some(mid + 300.0),
            },
            AbsoluteOffset { x: 0.0, y: 100.0 },
            bounds,
            grown,
        );
        assert!(state.wheel_animation.is_active());

        // Animation finishes at original target + 200 + 100 = 460.0.
        state.advance_wheel_animation(
            t0 + super::WHEEL_ANIMATION_DURATION,
            bounds,
            grown,
        );
        assert!(!state.wheel_animation.is_active());
        assert_eq!(state.offset_y.absolute(400.0, 2_100.0), 460.0);
    }

    #[test]
    fn boundary_notches_do_not_start_animation() {
        let _lock = REDUCED_MOTION_LOCK.read().unwrap();
        let direction = Direction::Vertical(Scrollbar::new());
        let (bounds, content_bounds) = (area(400.0), area(2_000.0));
        let mut state = State::default();

        // At top (0.0), scrolling up (-60.0) does not animate.
        assert!(!state.wheel_scroll(
            direction,
            crate::core::Vector::new(0.0, -60.0),
            bounds,
            content_bounds,
        ));
        assert!(!state.wheel_animation.is_active());

        // At bottom (1600.0), scrolling down (+60.0) does not animate.
        state.scroll_to(super::AbsoluteOffset {
            x: None,
            y: Some(1_600.0),
        });
        assert!(!state.wheel_scroll(
            direction,
            crate::core::Vector::new(0.0, 60.0),
            bounds,
            content_bounds,
        ));
        assert!(!state.wheel_animation.is_active());
    }

    #[test]
    fn reduced_motion_snaps_in_flight_wheel_animation_immediately() {
        let _lock = REDUCED_MOTION_LOCK.write().unwrap();
        use crate::core::time::{Duration, Instant};

        let direction = Direction::Vertical(Scrollbar::new());
        let (bounds, content_bounds) = (area(400.0), area(2_000.0));
        let mut state = State::default();

        assert!(state.wheel_scroll(
            direction,
            crate::core::Vector::new(0.0, 60.0),
            bounds,
            content_bounds,
        ));
        assert!(state.wheel_animation.is_active());

        let _guard = ReducedMotionGuard::enable();
        let t0 = Instant::now() + Duration::from_secs(1);
        state.advance_wheel_animation(t0, bounds, content_bounds);
        assert!(!state.wheel_animation.is_active());
        assert_eq!(state.offset_y.absolute(400.0, 2_000.0), 60.0);
    }

    #[test]
    fn content_shrink_mid_animation_preserves_smooth_glide_down_and_up() {
        let _lock = REDUCED_MOTION_LOCK.read().unwrap();
        use super::AbsoluteOffset;
        use crate::core::time::{Duration, Instant};

        let direction = Direction::Vertical(Scrollbar::new());
        let bounds = area(400.0);
        let tall = area(2_000.0);

        // Case 1: Scrolling down toward 560, content shrinks so max_scroll=545 (< target, > current).
        let mut down = State::default();
        down.scroll_to(AbsoluteOffset {
            x: None,
            y: Some(500.0),
        });
        assert!(down.wheel_scroll(
            direction,
            crate::core::Vector::new(0.0, 60.0),
            bounds,
            tall,
        ));
        let t0 = Instant::now() + Duration::from_secs(1);
        down.advance_wheel_animation(t0, bounds, tall);
        let t1 = t0 + Duration::from_millis(20);
        down.advance_wheel_animation(t1, bounds, tall);
        let mid_down = down.offset_y.absolute(400.0, 2_000.0);
        assert!(mid_down > 500.0 && mid_down < 540.0);

        // Shrink content so max_scroll = 545.0: old positive tangent is preserved (not inverted!).
        let shrunk_down = area(945.0);
        let t2 = t1 + Duration::from_millis(16);
        down.advance_wheel_animation(t2, bounds, shrunk_down);
        assert!(down.wheel_animation.is_active());
        let anim = down.wheel_animation.y.unwrap();
        assert!(
            anim.initial_tangent >= 0.0,
            "shrinking target downward must keep non-negative tangent: {}",
            anim.initial_tangent
        );
        let pos_after_shrink = down.offset_y.absolute(400.0, 945.0);
        assert!(pos_after_shrink >= mid_down && pos_after_shrink <= 545.0);
        down.advance_wheel_animation(
            t2 + super::WHEEL_ANIMATION_DURATION,
            bounds,
            shrunk_down,
        );
        assert!(!down.wheel_animation.is_active());
        assert_eq!(down.offset_y.absolute(400.0, 945.0), 545.0);

        // Case 2: Scrolling up from 600 -> 540, content shrinks so max_scroll=570 (< current, > target).
        let mut up = State::default();
        up.scroll_to(AbsoluteOffset {
            x: None,
            y: Some(600.0),
        });
        assert!(up.wheel_scroll(
            direction,
            crate::core::Vector::new(0.0, -60.0),
            bounds,
            tall,
        ));
        up.advance_wheel_animation(t0, bounds, tall);
        up.advance_wheel_animation(t1, bounds, tall);
        let mid_up = up.offset_y.absolute(400.0, 2_000.0);
        assert!(mid_up > 570.0 && mid_up < 600.0);

        let shrunk_up = area(970.0);
        up.advance_wheel_animation(t2, bounds, shrunk_up);
        assert!(up.wheel_animation.is_active());
        let anim_up = up.wheel_animation.y.unwrap();
        assert!(
            anim_up.initial_tangent <= 0.0,
            "shrinking current while scrolling up must keep non-positive tangent: {}",
            anim_up.initial_tangent
        );
        let pos_up = up.offset_y.absolute(400.0, 970.0);
        assert!(pos_up <= 570.0 && pos_up >= 540.0);
        up.advance_wheel_animation(
            t2 + super::WHEEL_ANIMATION_DURATION,
            bounds,
            shrunk_up,
        );
        assert!(!up.wheel_animation.is_active());
        assert_eq!(up.offset_y.absolute(400.0, 970.0), 540.0);
    }

    #[test]
    fn coalesced_pre_frame_notches_and_horizontal_lines_animate_smoothly() {
        let _lock = REDUCED_MOTION_LOCK.read().unwrap();
        use crate::core::time::{Duration, Instant};

        let direction = Direction::Both {
            vertical: Scrollbar::new(),
            horizontal: Scrollbar::new(),
        };
        let bounds = Rectangle::new(Point::ORIGIN, Size::new(400.0, 400.0));
        let content_bounds =
            Rectangle::new(Point::ORIGIN, Size::new(2_000.0, 2_000.0));
        let mut state = State::default();

        // Three notches coalesce before any RedrawRequested frame runs.
        for _ in 0..3 {
            assert!(state.wheel_scroll(
                direction,
                crate::core::Vector::new(60.0, 60.0),
                bounds,
                content_bounds,
            ));
        }
        assert!(state.wheel_animation.x.is_some());
        assert!(state.wheel_animation.y.is_some());
        assert_eq!(state.wheel_animation.x.unwrap().target, 180.0);
        assert_eq!(state.wheel_animation.y.unwrap().target, 180.0);

        let t0 = Instant::now() + Duration::from_secs(1);
        state.advance_wheel_animation(t0, bounds, content_bounds);
        state.advance_wheel_animation(
            t0 + Duration::from_millis(45),
            bounds,
            content_bounds,
        );
        let mid_x = state.offset_x.absolute(400.0, 2_000.0);
        let mid_y = state.offset_y.absolute(400.0, 2_000.0);
        assert!(mid_x > 20.0 && mid_x < 180.0);
        assert!(mid_y > 20.0 && mid_y < 180.0);

        state.advance_wheel_animation(
            t0 + super::WHEEL_ANIMATION_DURATION,
            bounds,
            content_bounds,
        );
        assert!(!state.wheel_animation.is_active());
        assert_eq!(state.offset_x.absolute(400.0, 2_000.0), 180.0);
        assert_eq!(state.offset_y.absolute(400.0, 2_000.0), 180.0);
    }

    #[test]
    fn non_finite_delta_and_post_stall_retarget_stay_smooth() {
        let _lock = REDUCED_MOTION_LOCK.read().unwrap();
        use crate::core::time::{Duration, Instant};

        let direction = Direction::Vertical(Scrollbar::new());
        let (bounds, content_bounds) = (area(400.0), area(2_000.0));
        let mut state = State::default();

        // NaN / Infinity deltas are ignored without starting an animation.
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(!state.wheel_scroll(
                direction,
                crate::core::Vector::new(0.0, bad),
                bounds,
                content_bounds,
            ));
            assert!(!state.wheel_animation.is_active());
        }

        // Stale last_redraw (> WHEEL_START_SYNC_WINDOW in the past) must not
        // snap a retargeted notch in a single frame.
        assert!(state.wheel_scroll(
            direction,
            crate::core::Vector::new(0.0, 60.0),
            bounds,
            content_bounds,
        ));
        let stale = Instant::now() - Duration::from_millis(250);
        state.last_redraw = Some(stale);
        state.advance_wheel_animation(stale, bounds, content_bounds);
        state.advance_wheel_animation(
            stale + Duration::from_millis(30),
            bounds,
            content_bounds,
        );
        state.last_redraw = Some(stale + Duration::from_millis(30));

        // Retarget now (220ms after last_redraw): started_at should clear to None.
        assert!(state.wheel_scroll(
            direction,
            crate::core::Vector::new(0.0, 60.0),
            bounds,
            content_bounds,
        ));
        assert!(
            state.wheel_animation.y.unwrap().started_at.is_none(),
            "stale last_redraw must not be reused as started_at"
        );
        let now = Instant::now();
        state.advance_wheel_animation(now, bounds, content_bounds);
        assert!(
            state.wheel_animation.is_active(),
            "post-stall retarget must still animate instead of snapping in 1 frame"
        );
    }
}
