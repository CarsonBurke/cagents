//! A radio button for one of a list's mutually exclusive choices, with a
//! third look for the choice made on the reader's behalf.
//!
//! A list whose choice can be left to the app, such as which account new
//! chats start on, has an "Automatic" choice of its own. While it is chosen,
//! the row the app picked is still worth pointing at: that row's ring is
//! dashed, in the accent, so it reads as "in use" without reading as the
//! reader's choice.

use std::borrow::Cow;

use cosmic::iced::advanced::{
    Layout, Widget, layout, renderer,
    widget::{Tree, tree},
};
use cosmic::iced::{Color, Length, Rectangle, Size, mouse};
use cosmic::widget::canvas;
use cosmic::{Element, Renderer, Theme, widget};

use crate::design;

/// How a [`choice_radio`] is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// Not chosen: a quiet ring.
    Off,
    /// The reader's choice: an accent ring around an accent dot.
    Chosen,
    /// Not the reader's choice, but the one the app made for them: a dashed
    /// accent ring.
    InUse,
}

/// The mark's diameter.
const SIZE: f32 = 16.0;
const STROKE: f32 = 1.5;
const DOT: f32 = 8.0;
/// The dashed ring's dashes, about eight around the circle.
const DASH: [f32; 2] = [3.2, 2.6];

/// A radio button drawn as `choice`, announced by `name`, that sends
/// `on_press` when pressed, or is disabled without it. It is a target the
/// size of a compact control, with the mark centered in it.
///
/// Assistive technology hears a radio button, checked only when it is the
/// reader's [`Choice::Chosen`]; the one the app chose for them also says so.
pub fn choice_radio<'a, Message: Clone + 'a>(
    choice: Choice,
    name: impl Into<Cow<'a, str>>,
    on_press: Option<Message>,
) -> Element<'a, Message> {
    let mut button = widget::button::custom(
        widget::container(Element::new(Mark { choice }))
            .center_x(Length::Fixed(design::DENSE_ROW_HEIGHT))
            .center_y(Length::Fixed(design::DENSE_ROW_HEIGHT)),
    )
    .name(name)
    .selected(choice == Choice::Chosen)
    .class(super::button::quiet_class())
    .padding(0)
    .on_press_maybe(on_press);
    if choice == Choice::InUse {
        button = button.description("In use, chosen automatically");
    }
    crate::interaction::radio(button, choice == Choice::Chosen)
}

/// The mark alone, for a control that holds a choice's words as well and
/// tells assistive technology which it is ([`crate::interaction::radio`]).
pub fn choice_mark<'a, Message: 'a>(choice: Choice) -> Element<'a, Message> {
    Element::new(Mark { choice })
}

struct Mark {
    choice: Choice,
}

#[derive(Default)]
struct State {
    dashes: canvas::Cache,
    drawn: std::cell::Cell<Option<(Color, Size)>>,
}

impl<Message> Widget<Message, Theme, Renderer> for Mark {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fixed(SIZE), Length::Fixed(SIZE))
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::atomic(limits, SIZE, SIZE)
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        use cosmic::iced::advanced::Renderer as _;
        use cosmic::iced::advanced::graphics::geometry::Renderer as _;

        let bounds = layout.bounds();
        if !bounds.intersects(viewport) {
            return;
        }
        let accent = design::accent_color(theme);
        let ring = |renderer: &mut Renderer, color: Color| {
            renderer.fill_quad(
                renderer::Quad {
                    bounds,
                    border: cosmic::iced::Border {
                        color,
                        width: STROKE,
                        radius: (SIZE / 2.0).into(),
                    },
                    ..Default::default()
                },
                Color::TRANSPARENT,
            );
        };
        match self.choice {
            Choice::Off => ring(renderer, design::faint_color(theme)),
            Choice::Chosen => {
                ring(renderer, accent);
                let inset = (SIZE - DOT) / 2.0;
                renderer.fill_quad(
                    renderer::Quad {
                        bounds: Rectangle {
                            x: bounds.x + inset,
                            y: bounds.y + inset,
                            width: DOT,
                            height: DOT,
                        },
                        border: cosmic::iced::Border {
                            radius: (DOT / 2.0).into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                    accent,
                );
            }
            Choice::InUse => {
                let state = tree.state.downcast_ref::<State>();
                let key = (accent, bounds.size());
                if state.drawn.replace(Some(key)) != Some(key) {
                    state.dashes.clear();
                }
                let geometry = state.dashes.draw(renderer, bounds.size(), |frame| {
                    frame.stroke(
                        &canvas::Path::circle(frame.center(), (SIZE - STROKE) / 2.0),
                        canvas::Stroke {
                            line_dash: canvas::LineDash {
                                segments: &DASH,
                                offset: 0,
                            },
                            ..canvas::Stroke::default()
                                .with_width(STROKE)
                                .with_color(accent)
                        },
                    );
                });
                renderer
                    .with_translation(cosmic::iced::Vector::new(bounds.x, bounds.y), |renderer| {
                        renderer.draw_geometry(geometry)
                    });
            }
        }
    }
}

/// The width of a [`choice_radio`]'s target, for a column of them.
pub const CHOICE_RADIO_WIDTH: f32 = design::DENSE_ROW_HEIGHT;
