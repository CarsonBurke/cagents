//! The shell's single-choice dropdown (`Select`).
//!
//! Replaces stock `cosmic::widget::dropdown` across the application so every
//! select control shares the workbench's visual language:
//! - A trigger at [`design::DENSE_ROW_HEIGHT`] drawn as an ordinary
//!   command is, with the same borderless fill, padding, radius and focus
//!   ring as a secondary button, and the bundled [`Icon::ChevronDown`] glyph
//!   (never depending on a desktop icon theme).
//! - An elevated floating menu separated from its trigger by [`space::XS`] with
//!   a crisp border, theme-calibrated drop shadow, and concentric corner radii
//!   (`RADIUS_M - POPOVER_INSET == RADIUS_S`).
//! - Unified selectable option rows: subtle accent-tinted resting fill, medium
//!   weight, and bundled [`Icon::Check`] on the current selection, plus smooth
//!   pointer and keyboard navigation.

use std::{borrow::Cow, cell::RefCell, sync::LazyLock};

use cosmic::{
    Element, Renderer, Theme,
    iced::{
        Border, Color, Event, Length, Padding, Pixels, Point, Rectangle, Shadow, Size, Vector,
        advanced::{
            Clipboard, Layout, Renderer as _, Shell, Widget, layout, mouse, overlay, renderer, svg,
            text::{self, Text},
            widget::{Id, Operation, Tree, operation::Focusable, tree},
        },
        alignment, keyboard, touch,
        widget::scrollable,
    },
};
use iced_accessibility::{
    A11yId, A11yNode, A11yTree, IdEq,
    accesskit::{Action, Node, Rect, Role},
};

use crate::design::{self, space};

use super::{Icon, accessible_bounds::place};
use crate::agent::Provider;

static CHEVRON_DOWN: LazyLock<svg::Handle> =
    LazyLock::new(|| svg::Handle::from_memory(Icon::ChevronDown.svg()));
static CHECK_MARK: LazyLock<svg::Handle> =
    LazyLock::new(|| svg::Handle::from_memory(Icon::Check.svg()));

/// A secondary button's own padding, so its label and the select's line up.
pub(super) const TRIGGER_PAD_LEFT: f32 = space::M;
pub(super) const TRIGGER_PAD_RIGHT: f32 = space::S;
pub(super) const TRIGGER_CHEVRON_SIZE: f32 = design::COMPACT_ICON_SIZE as f32;
pub(super) const TRIGGER_CHEVRON_GAP: f32 = space::S;
pub(super) const MENU_GAP: f32 = space::XS;
/// What the rows of a menu that scrolls leave the scrollbar's rail, which lies
/// along the menu's border and has the menu's own inset besides.
const RAIL_ROOM: f32 = design::BORDER_WIDTH + design::SCROLLBAR_GUTTER - design::POPOVER_INSET;
const MENU_MAX_HEIGHT: f32 = 280.0;
const MENU_ROW_HEIGHT: f32 = design::DENSE_ROW_HEIGHT;
const MENU_ROW_GAP: f32 = design::POPOVER_ROW_GAP;
const MENU_ROW_PAD_X: f32 = design::POPOVER_ROW_INSET_X;
const MENU_CHECK_SIZE: f32 = design::LEADING_ICON_SIZE as f32;
const MENU_CHECK_GAP: f32 = space::S;
const PROVIDER_ICON_SIZE: f32 = design::LEADING_ICON_SIZE as f32;
/// What an option's icon takes before its words.
const PROVIDER_ICON_ROOM: f32 = PROVIDER_ICON_SIZE + space::S;
/// The least between an option and the name of whose it is.
const PROVIDER_NAME_GAP: f32 = space::L;

/// A single-choice select control styled in the shell's design system.
pub struct Select<'a, S, Message>
where
    S: AsRef<str> + Clone + 'static,
    [S]: ToOwned,
{
    id: Option<Id>,
    name: Option<Cow<'a, str>>,
    options: Cow<'a, [S]>,
    providers: Vec<Provider>,
    selected: Option<usize>,
    on_select: Box<dyn Fn(usize) -> Message + 'static>,
    placeholder: Option<Cow<'a, str>>,
    /// The placeholder asks for a choice that something waits for.
    asks: bool,
    width: Length,
    text_size: f32,
    quiet: bool,
    in_list: bool,
}

/// Builds a [`Select`] control over `options`.
pub fn select<'a, S, Message>(
    options: impl Into<Cow<'a, [S]>>,
    selected: Option<usize>,
    on_select: impl Fn(usize) -> Message + 'static,
) -> Select<'a, S, Message>
where
    S: AsRef<str> + Clone + 'static,
    [S]: ToOwned,
    Message: Clone + 'static,
{
    Select {
        id: None,
        name: None,
        options: options.into(),
        providers: Vec::new(),
        selected,
        on_select: Box::new(on_select),
        placeholder: None,
        asks: false,
        width: Length::Shrink,
        text_size: design::text_body(),
        quiet: false,
        in_list: false,
    }
}

impl<'a, S, Message> Select<'a, S, Message>
where
    S: AsRef<str> + Clone + 'static,
    [S]: ToOwned,
{
    pub fn width(mut self, width: impl Into<Length>) -> Self {
        self.width = width.into();
        self
    }

    pub fn placeholder(mut self, placeholder: impl Into<Cow<'a, str>>) -> Self {
        self.placeholder = Some(placeholder.into());
        self
    }

    /// Asks for a choice something waits for: `request`, as clear to read as a
    /// choice made, where a [`Self::placeholder`] is faint.
    pub fn asks(mut self, request: impl Into<Cow<'a, str>>) -> Self {
        self.asks = true;
        self.placeholder(request)
    }

    pub fn id(mut self, id: Id) -> Self {
        self.id = Some(id);
        self
    }

    /// Fills the trigger only under the pointer and while its menu is open,
    /// as the icons of a bar are.
    pub fn quiet(mut self) -> Self {
        self.quiet = true;
        self
    }

    /// Leaves the arrow keys to the list the control is in, which steps
    /// through its rows with them, until Enter or Space opens the menu.
    pub fn in_list(mut self) -> Self {
        self.in_list = true;
        self
    }

    /// What is being chosen, for assistive technology, which reads the choice
    /// after it. Give the words of the label drawn beside the control.
    pub fn name(mut self, name: impl Into<Cow<'a, str>>) -> Self {
        self.name = Some(name.into());
        self
    }

    pub fn text_size(mut self, size: f32) -> Self {
        self.text_size = size;
        self
    }

    /// Whose each option is, in their order: its icon goes before the option,
    /// and assistive technology reads its name there. The menu names each at
    /// the first of its options, so options of one provider belong together.
    pub fn providers(mut self, providers: Vec<Provider>) -> Self {
        debug_assert_eq!(providers.len(), self.options.len());
        self.providers = providers;
        self
    }

    /// The option at `index` as assistive technology reads it.
    fn spoken(&self, index: usize) -> Option<Cow<'_, str>> {
        let option = self.options.get(index)?.as_ref();
        Some(match self.providers.get(index) {
            Some(provider) => format!("{}, {option}", provider.label()).into(),
            None => option.into(),
        })
    }
}

/// The provider named at the option at `index`: whose it is, where the one
/// before is another's.
fn named_provider(providers: &[Provider], index: usize) -> Option<Provider> {
    let provider = *providers.get(index)?;
    let before = index
        .checked_sub(1)
        .and_then(|before| providers.get(before));
    (before != Some(&provider)).then_some(provider)
}

/// Draws `provider`'s icon at `x`, centred on `y`.
fn draw_provider(
    renderer: &mut Renderer,
    provider: Provider,
    x: f32,
    y: f32,
    color: Color,
    clip: Rectangle,
) {
    let handle = super::provider_icon(provider);
    let cosmic::widget::icon::Data::Svg(artwork) = handle.data else {
        return;
    };
    let mut artwork = svg::Svg::new(artwork);
    if handle.symbolic {
        artwork = artwork.color(color);
    }
    let bounds = Rectangle::new(
        Point::new(x, y - PROVIDER_ICON_SIZE / 2.0),
        Size::new(PROVIDER_ICON_SIZE, PROVIDER_ICON_SIZE),
    );
    svg::Renderer::draw_svg(renderer, artwork, bounds, clip);
}

/// Local widget state for [`Select`]. Exposed as `pub(crate)` so
/// [`crate::interaction::raised::CloseRaised`] can close an open select menu
/// when a modal or command palette opens above it.
#[derive(Debug)]
pub(crate) struct State {
    default_id: Id,
    is_open: bool,
    focused: bool,
    focus_visible: bool,
    highlighted: Option<usize>,
    scroll_y: f32,
    /// How far down the scrollbar's thumb a drag of it holds.
    thumb_grab: Option<f32>,
    scroll_to_highlighted: bool,
    source: Vec<String>,
    selected: Option<usize>,
    /// Each option's width in bold, as the menu draws the chosen one.
    measured_widths: Vec<f32>,
    /// Each option's width in the regular face, as the trigger and the menu
    /// draw the rest, which decides where they fade.
    regular_widths: Vec<f32>,
    /// The placeholder's width, while it shows.
    placeholder_width: f32,
    max_option_width: f32,
    /// Whose the options are, and the width of the name the menu ends each
    /// row with, or zero for one that has none.
    providers: Vec<Provider>,
    provider_widths: Vec<f32>,
    text_size: f32,
    /// The typography the widths were measured in.
    typography: u64,
    /// Where the open menu was last laid out, in the window.
    menu: Rectangle,
    /// What the runtime last moved this control's overlay by: minus every
    /// scroll offset above it.
    translation: Vector,
    list_id: Id,
    option_ids: RefCell<Vec<Id>>,
}

impl State {
    /// Measures each of the options, `source`, set at `text_size`.
    fn measure(&mut self, text_size: f32) {
        let typography = design::typography_epoch();
        let measure = |bold| {
            self.source
                .iter()
                .map(|label| measure_label(label, text_size, bold))
                .collect::<Vec<_>>()
        };
        self.measured_widths = measure(true);
        self.regular_widths = measure(false);
        self.max_option_width = self.measured_widths.iter().copied().fold(0.0, f32::max);
        self.provider_widths = (0..self.providers.len())
            .map(|index| {
                named_provider(&self.providers, index).map_or(0.0, |provider| {
                    measure_label(provider.label(), text_size, false)
                })
            })
            .collect();
        self.text_size = text_size;
        self.typography = typography;
    }

    /// The widest row of the menu, from its option to what follows it.
    fn max_row_width(&self) -> f32 {
        self.measured_widths
            .iter()
            .zip(&self.provider_widths)
            .filter(|(_, provider)| **provider > 0.0)
            .map(|(option, provider)| option + PROVIDER_NAME_GAP + provider)
            .fold(self.max_option_width, f32::max)
    }

    /// Whether the widths were measured for options now set at `text_size`.
    fn measured_at(&self, text_size: f32) -> bool {
        (self.text_size - text_size).abs() <= f32::EPSILON
            && self.typography == design::typography_epoch()
    }
}

impl Default for State {
    fn default() -> Self {
        Self {
            default_id: Id::unique(),
            is_open: false,
            focused: false,
            focus_visible: false,
            highlighted: None,
            scroll_y: 0.0,
            thumb_grab: None,
            scroll_to_highlighted: false,
            source: Vec::new(),
            selected: None,
            measured_widths: Vec::new(),
            regular_widths: Vec::new(),
            placeholder_width: 0.0,
            max_option_width: 0.0,
            providers: Vec::new(),
            provider_widths: Vec::new(),
            text_size: 0.0,
            typography: design::typography_epoch(),
            menu: Rectangle::default(),
            translation: Vector::ZERO,
            list_id: Id::unique(),
            option_ids: RefCell::default(),
        }
    }
}

impl State {
    pub(crate) fn close(&mut self) {
        self.is_open = false;
        self.highlighted = None;
        self.scroll_y = 0.0;
        self.thumb_grab = None;
        self.scroll_to_highlighted = false;
    }

    pub(super) fn open(&mut self, len: usize, selected: Option<usize>) {
        if len == 0 {
            return;
        }
        self.is_open = true;
        self.highlighted = selected.filter(|&i| i < len).or(Some(0));
        self.scroll_y = 0.0;
        self.thumb_grab = None;
        self.scroll_to_highlighted = true;
    }

    fn ensure_visible(&mut self, index: usize, viewport_height: f32) {
        let pitch = MENU_ROW_HEIGHT + MENU_ROW_GAP;
        let top = index as f32 * pitch;
        let bottom = top + MENU_ROW_HEIGHT;
        if top < self.scroll_y {
            self.scroll_y = top;
        } else if bottom > self.scroll_y + viewport_height {
            self.scroll_y = (bottom - viewport_height).max(0.0);
        }
    }
}

impl Focusable for State {
    fn is_focused(&self) -> bool {
        self.focused
    }

    fn focus(&mut self) {
        self.focused = true;
        self.focus_visible = true;
    }

    fn unfocus(&mut self) {
        self.focused = false;
        self.focus_visible = false;
        self.is_open = false;
    }
}

/// The focus of an empty, disabled [`Select`]: keyboard traversal passes it
/// over while other focus operations still see it.
struct PassedOver<'a>(&'a mut State);

impl Focusable for PassedOver<'_> {
    fn is_focused(&self) -> bool {
        self.0.is_focused()
    }

    fn focus(&mut self) {
        self.0.focus();
    }

    fn unfocus(&mut self) {
        self.0.unfocus();
    }

    fn is_focus_stop(&self) -> bool {
        false
    }
}

fn measure_label(label: &str, text_size: f32, bold: bool) -> f32 {
    let font = if bold {
        design::heading_font()
    } else {
        cosmic::font::default()
    };
    let paragraph = text::paragraph::Plain::<<Renderer as text::Renderer>::Paragraph>::new(Text {
        content: label.to_owned(),
        bounds: Size::new(f32::MAX, f32::MAX),
        size: Pixels(text_size),
        line_height: text::LineHeight::Absolute(Pixels(design::line_body())),
        font,
        align_x: text::Alignment::Left,
        align_y: alignment::Vertical::Top,
        shaping: text::Shaping::Advanced,
        wrapping: text::Wrapping::None,
        ellipsize: text::Ellipsize::None,
    });
    paragraph.min_width().ceil()
}

fn activation_key(key: &keyboard::Key) -> bool {
    matches!(key, keyboard::Key::Named(keyboard::key::Named::Enter))
        || matches!(key, keyboard::Key::Character(value) if value.as_str() == " ")
}

impl<'a, S, Message> Widget<Message, Theme, Renderer> for Select<'a, S, Message>
where
    S: AsRef<str> + Clone + 'static,
    [S]: ToOwned,
    Message: Clone + 'static,
{
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn diff(&mut self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<State>();
        let options_changed = state
            .source
            .iter()
            .map(String::as_str)
            .ne(self.options.iter().map(AsRef::as_ref))
            || state.providers != self.providers;
        let metrics_changed = !state.measured_at(self.text_size);
        if options_changed || state.selected != self.selected || metrics_changed {
            // An option whose words changed is still the one at its place, as
            // when a figure in it moves, so an open menu stays open. Where the
            // options changed places, the highlight goes with its own.
            let count_changed = state.source.len() != self.options.len();
            let moved = self.options.iter().enumerate().any(|(index, option)| {
                state.source.get(index).map(String::as_str) != Some(option.as_ref())
                    && state.source.iter().any(|was| was == option.as_ref())
            });
            let highlight = moved
                .then(|| state.source.get(state.highlighted?))
                .flatten()
                .and_then(|was| self.options.iter().position(|now| now.as_ref() == was));
            if options_changed || metrics_changed {
                state.source = self
                    .options
                    .iter()
                    .map(|item| item.as_ref().to_owned())
                    .collect();
                state.providers.clone_from(&self.providers);
                state.measure(self.text_size);
            }
            state.selected = self.selected;
            if self.options.is_empty() {
                state.focused = false;
                state.close();
            } else if count_changed || (moved && highlight.is_none()) {
                state.close();
            } else if moved {
                state.highlighted = highlight;
            }
        }
    }

    fn size(&self) -> Size<Length> {
        Size::new(self.width, Length::Fixed(design::DENSE_ROW_HEIGHT))
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let state = tree.state.downcast_mut::<State>();
        if state.measured_widths.len() != self.options.len() || !state.measured_at(self.text_size) {
            state.source = self
                .options
                .iter()
                .map(|item| item.as_ref().to_owned())
                .collect();
            state.providers.clone_from(&self.providers);
            state.measure(self.text_size);
        }
        state.placeholder_width = self
            .placeholder
            .as_deref()
            .filter(|_| self.selected.is_none())
            .map_or(0.0, |text| measure_label(text, self.text_size, false));
        let label_width = self
            .selected
            .and_then(|i| state.measured_widths.get(i).copied())
            .or_else(|| {
                self.placeholder
                    .is_some()
                    .then_some(state.placeholder_width)
            })
            .unwrap_or(state.max_option_width.max(48.0));
        let icon = self.selected.and_then(|i| self.providers.get(i));
        let intrinsic = Size::new(
            TRIGGER_PAD_LEFT
                + icon.map_or(0.0, |_| PROVIDER_ICON_ROOM)
                + label_width
                + TRIGGER_CHEVRON_GAP
                + TRIGGER_CHEVRON_SIZE
                + TRIGGER_PAD_RIGHT,
            design::DENSE_ROW_HEIGHT,
        );
        let size = limits.resolve(
            self.width,
            Length::Fixed(design::DENSE_ROW_HEIGHT),
            intrinsic,
        );
        layout::Node::new(size)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        _renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let state = tree.state.downcast_mut::<State>();
        let id = self.id.clone().unwrap_or_else(|| state.default_id.clone());
        if self.options.is_empty() {
            operation.focusable(Some(&id), layout.bounds(), &mut PassedOver(state));
        } else {
            operation.focusable(Some(&id), layout.bounds(), state);
        }
        if state.is_open {
            operation.custom(Some(&id), layout.bounds(), state);
        }
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<State>();
        let bounds = layout.bounds();

        if let Event::A11y(id, request) = event {
            if request.action != Action::Click {
                return;
            }
            let own = self.id.clone().unwrap_or_else(|| state.default_id.clone());
            if IdEq::eq(id, &own) {
                if self.options.is_empty() {
                    return;
                }
                if state.is_open {
                    state.close();
                } else {
                    // Another control may have the keyboard, and this one can't
                    // take it from it. The menu needs none: it takes the keys
                    // while it is open.
                    state.open(self.options.len(), self.selected);
                }
                shell.request_redraw();
                shell.capture_event();
            } else if state.is_open
                && let Some(index) = state
                    .option_ids
                    .get_mut()
                    .iter()
                    .position(|option| IdEq::eq(option, id))
                    .filter(|&index| index < self.options.len())
            {
                state.close();
                shell.publish((self.on_select)(index));
                shell.request_redraw();
                shell.capture_event();
            }
            return;
        }

        let press_pos = match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => cursor.position(),
            Event::Touch(touch::Event::FingerPressed { position, .. }) => Some(*position),
            _ => None,
        };
        if let Some(pos) = press_pos {
            state.focus_visible = false;
            if bounds.contains(pos) {
                if state.is_open {
                    state.close();
                } else {
                    state.focused = !self.options.is_empty();
                    state.open(self.options.len(), self.selected);
                }
                shell.request_redraw();
                shell.capture_event();
            } else {
                state.focused = false;
                if state.is_open {
                    state.close();
                    shell.request_redraw();
                }
            }
            return;
        }

        if let Event::Keyboard(keyboard::Event::KeyPressed {
            key,
            modifiers,
            repeat,
            ..
        }) = event
            && state.focused
            && modifiers.is_empty()
            && !state.is_open
        {
            let opens = activation_key(key)
                || (!self.in_list
                    && matches!(
                        key,
                        keyboard::Key::Named(
                            keyboard::key::Named::ArrowDown | keyboard::key::Named::ArrowUp
                        )
                    ));
            if opens && !repeat {
                state.focus_visible = true;
                state.open(self.options.len(), self.selected);
                shell.request_redraw();
                shell.capture_event();
            }
        }
    }

    fn mouse_interaction(
        &self,
        _tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        if !self.options.is_empty() && cursor.is_over(layout.bounds()) {
            mouse::Interaction::Pointer
        } else {
            mouse::Interaction::default()
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_ref::<State>();
        let bounds = layout.bounds();
        let hovered = cursor.is_over(bounds);
        let disabled = self.options.is_empty();
        let on: Color = theme.current_container().on.into();

        let background = if self.quiet && (disabled || !(hovered || state.is_open)) {
            Color::TRANSPARENT
        } else if disabled {
            design::lift_disabled(theme)
        } else {
            super::button::secondary_fill(theme, hovered, state.is_open)
        };

        // Keyboard focus draws a subtle neutral edge outside the filled
        // trigger (never an accent ring, and nothing after a pointer click).
        if state.focused
            && state.focus_visible
            && !disabled
            && !crate::interaction::pointer_pressed_last()
        {
            let ring = if theme.cosmic().is_high_contrast {
                design::BORDER_WIDTH * 1.5
            } else {
                design::BORDER_WIDTH
            };
            renderer.fill_quad(
                renderer::Quad {
                    bounds: Rectangle {
                        x: bounds.x - ring,
                        y: bounds.y - ring,
                        width: bounds.width + 2.0 * ring,
                        height: bounds.height + 2.0 * ring,
                    },
                    border: Border {
                        color: design::focus_edge(theme),
                        width: ring,
                        radius: design::RADIUS_S.into(),
                    },
                    shadow: Shadow::default(),
                    snap: true,
                },
                Color::TRANSPARENT,
            );
        }
        renderer.fill_quad(
            renderer::Quad {
                bounds,
                border: Border {
                    radius: design::RADIUS_S.into(),
                    ..Border::default()
                },
                shadow: Shadow::default(),
                snap: true,
            },
            background,
        );

        let chevron_x = bounds.x + bounds.width - TRIGGER_PAD_RIGHT - TRIGGER_CHEVRON_SIZE;
        let chevron_bounds = Rectangle {
            x: chevron_x,
            y: bounds.center_y() - TRIGGER_CHEVRON_SIZE / 2.0,
            width: TRIGGER_CHEVRON_SIZE,
            height: TRIGGER_CHEVRON_SIZE,
        };
        let chevron_color = if disabled {
            design::disabled_color(theme)
        } else if hovered || state.is_open {
            on
        } else {
            design::muted_icon_color(theme)
        };
        svg::Renderer::draw_svg(
            renderer,
            svg::Svg::new(CHEVRON_DOWN.clone()).color(chevron_color),
            chevron_bounds,
            *viewport,
        );

        let (label, is_placeholder) = match self.selected.and_then(|i| self.options.get(i)) {
            Some(option) => (Some(option.as_ref()), false),
            None => (self.placeholder.as_deref(), true),
        };
        if let Some(content) = label {
            let mut text_x = bounds.x + TRIGGER_PAD_LEFT;
            if let Some(provider) = self.selected.and_then(|i| self.providers.get(i)) {
                draw_provider(
                    renderer,
                    *provider,
                    text_x,
                    bounds.center_y(),
                    on,
                    *viewport,
                );
                text_x += PROVIDER_ICON_ROOM;
            }
            let text_width = (chevron_x - TRIGGER_CHEVRON_GAP - text_x).max(0.0);
            let text_color = if disabled {
                design::disabled_color(theme)
            } else if is_placeholder && !self.asks {
                design::field_placeholder_color(theme)
            } else {
                on
            };
            let text_clip = Rectangle {
                x: text_x,
                y: bounds.y,
                width: text_width,
                height: bounds.height,
            };
            if let Some(clip) = text_clip.intersection(viewport) {
                let natural = if is_placeholder {
                    state.placeholder_width
                } else {
                    self.selected
                        .and_then(|i| state.regular_widths.get(i).copied())
                        .unwrap_or(0.0)
                };
                super::fade_text::fill_faded(
                    renderer,
                    Text {
                        content: content.to_owned(),
                        bounds: Size::new(f32::INFINITY, design::line_body()),
                        size: Pixels(self.text_size),
                        line_height: text::LineHeight::Absolute(Pixels(design::line_body())),
                        font: cosmic::font::default(),
                        align_x: text::Alignment::Left,
                        align_y: alignment::Vertical::Center,
                        shaping: text::Shaping::Advanced,
                        wrapping: text::Wrapping::None,
                        ellipsize: text::Ellipsize::None,
                    },
                    Point::new(text_x, bounds.center_y()),
                    text_color,
                    clip,
                    natural,
                );
            }
        }
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        _renderer: &Renderer,
        _viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        let state = tree.state.downcast_mut::<State>();
        if !state.is_open || self.options.is_empty() {
            return None;
        }
        state.translation = translation;
        let trigger = layout.bounds() + translation;
        let count = self.options.len();
        let content_height = if count == 0 {
            0.0
        } else {
            count as f32 * MENU_ROW_HEIGHT + (count - 1) as f32 * MENU_ROW_GAP
        };
        let scrollbar_reserve = if content_height > MENU_MAX_HEIGHT - design::POPOVER_INSET * 2.0 {
            RAIL_ROOM
        } else {
            0.0
        };
        let menu_width = trigger.width.max(
            design::POPOVER_INSET * 2.0
                + MENU_ROW_PAD_X * 2.0
                + if self.providers.is_empty() {
                    0.0
                } else {
                    PROVIDER_ICON_ROOM
                }
                + state.max_row_width()
                + MENU_CHECK_GAP
                + MENU_CHECK_SIZE
                + scrollbar_reserve,
        );
        Some(overlay::Element::new(Box::new(MenuOverlay {
            state,
            options: &self.options,
            providers: &self.providers,
            selected: self.selected,
            on_select: self.on_select.as_ref(),
            trigger,
            menu_width,
            text_size: self.text_size,
        })))
    }

    /// The control and, while its menu is open, the options in it. The window
    /// reads only what its widgets say, never an overlay, so the control says
    /// what its menu holds. With the keyboard it names the highlighted option as
    /// its active descendant. Opened without it, by an assistive technology's
    /// click, its list holds the reader's focus instead, as a
    /// [`held_listbox`](super::listbox::held_listbox) does.
    fn a11y_nodes(&self, layout: Layout<'_>, tree: &Tree, _cursor: mouse::Cursor) -> A11yTree {
        let state = tree.state.downcast_ref::<State>();
        let bounds = layout.bounds() - layout.virtual_offset();
        let mut node = Node::new(Role::ComboBox);
        let value = self
            .selected
            .and_then(|i| self.spoken(i))
            .or_else(|| self.placeholder.as_deref().map(Cow::Borrowed));
        let value = value.as_deref();
        if let Some(value) = value {
            node.set_value(value);
        }
        if let Some(name) = self.name.as_deref().or(value) {
            node.set_label(name);
        }
        node.set_expanded(state.is_open);
        if !self.options.is_empty() {
            node.add_action(Action::Click);
            node.add_action(Action::Focus);
        } else {
            node.set_disabled();
        }
        let rect = |bounds: Rectangle| {
            Rect::new(
                f64::from(bounds.x),
                f64::from(bounds.y),
                f64::from(bounds.x + bounds.width),
                f64::from(bounds.y + bounds.height),
            )
        };
        node.set_bounds(rect(bounds));
        let id = self.id.clone().unwrap_or_else(|| state.default_id.clone());
        if !state.is_open || self.options.is_empty() {
            return A11yTree::leaf(node, id);
        }
        let mut ids = state.option_ids.borrow_mut();
        ids.resize_with(self.options.len(), Id::unique);
        let inner = inner_rect(state.menu);
        let options = A11yTree::join(ids.iter().take(self.options.len()).enumerate().map(
            |(index, id)| {
                let mut row = Node::new(Role::ListBoxOption);
                row.set_label(self.spoken(index).unwrap_or_default());
                row.set_selected(self.selected == Some(index));
                row.set_position_in_set(index);
                row.set_size_of_set(self.options.len());
                row.add_action(Action::Click);
                let y = inner.y + index as f32 * (MENU_ROW_HEIGHT + MENU_ROW_GAP) - state.scroll_y;
                row.set_bounds(rect(Rectangle::new(
                    Point::new(inner.x, y),
                    Size::new(inner.width, MENU_ROW_HEIGHT),
                )));
                A11yTree::leaf(row, id.clone())
            },
        ));
        let mut list = Node::new(Role::ListBox);
        if let Some(name) = self.name.as_deref().or(value) {
            list.set_label(name);
        }
        list.set_bounds(rect(state.menu));
        let active = state.highlighted.and_then(|index| ids.get(index));
        let holder = if state.focused {
            &mut node
        } else {
            list.set_modal();
            &mut list
        };
        if let Some(active) = active {
            holder.set_active_descendant(A11yId::from(active.clone()).into());
        }
        let mut popup =
            A11yTree::node_with_child_tree(A11yNode::new(list, state.list_id.clone()), options);
        // The menu is laid out in the window, but an ancestor that moves what is
        // in it by its own scroll offset has taken that off this layout's. Add
        // it back for them to remove, as an open context menu does.
        place(
            &mut popup,
            state.translation + layout.virtual_offset(),
            None,
        );
        node.set_controls(vec![A11yId::from(state.list_id.clone()).into()]);
        A11yTree::node_with_child_tree(A11yNode::new(node, id), popup)
    }
}

struct MenuOverlay<'a, S, Message> {
    state: &'a mut State,
    options: &'a [S],
    providers: &'a [Provider],
    selected: Option<usize>,
    on_select: &'a dyn Fn(usize) -> Message,
    trigger: Rectangle,
    menu_width: f32,
    text_size: f32,
}

impl<S: AsRef<str>, Message> MenuOverlay<'_, S, Message> {
    fn content_height(&self) -> f32 {
        let count = self.options.len();
        if count == 0 {
            return 0.0;
        }
        count as f32 * MENU_ROW_HEIGHT + (count - 1) as f32 * MENU_ROW_GAP
    }

    /// `content` as a row draws it, in bold where it is the chosen option.
    fn label(&self, content: &str, chosen: bool) -> Text {
        Text {
            content: content.to_owned(),
            bounds: Size::new(f32::INFINITY, design::line_body()),
            size: Pixels(self.text_size),
            line_height: text::LineHeight::Absolute(Pixels(design::line_body())),
            font: if chosen {
                design::heading_font()
            } else {
                cosmic::font::default()
            },
            align_x: text::Alignment::Left,
            align_y: alignment::Vertical::Center,
            shaping: text::Shaping::Advanced,
            wrapping: text::Wrapping::None,
            ellipsize: text::Ellipsize::None,
        }
    }

    fn is_scrollable(&self, inner_height: f32) -> bool {
        self.content_height() > inner_height + 0.5
    }

    fn row_width(&self, inner: Rectangle) -> f32 {
        if self.is_scrollable(inner.height) {
            (inner.width - RAIL_ROOM).max(0.0)
        } else {
            inner.width
        }
    }

    /// The scrollbar's rail and its thumb, in a menu that scrolls.
    fn scrollbar(&self, bounds: Rectangle) -> Option<(Rectangle, Rectangle)> {
        let inner = inner_rect(bounds);
        if !self.is_scrollable(inner.height) {
            return None;
        }
        let rail = Rectangle {
            x: bounds.x + bounds.width - design::BORDER_WIDTH - design::SCROLLBAR_GUTTER,
            width: design::SCROLLBAR_GUTTER,
            ..inner
        };
        let content = self.content_height();
        let height = scrollable::scroller_length(rail.height, inner.height / content);
        let progress = (self.state.scroll_y / (content - inner.height)).clamp(0.0, 1.0);
        let thumb = Rectangle {
            x: rail.x + design::SCROLLBAR_MARGIN,
            y: rail.y + progress * (rail.height - height),
            width: design::SCROLLBAR_THUMB_WIDTH,
            height,
        };
        Some((rail, thumb))
    }

    /// Scrolls to where a drag holding the thumb `grab` down it has `pointer`.
    fn drag_thumb(&mut self, bounds: Rectangle, pointer: f32, grab: f32) {
        let Some((rail, thumb)) = self.scrollbar(bounds) else {
            return;
        };
        let travel = rail.height - thumb.height;
        let progress = ((pointer - grab - rail.y) / travel).clamp(0.0, 1.0);
        self.state.scroll_y = progress * (self.content_height() - rail.height);
    }

    fn row_at(&self, bounds: Rectangle, position: Point) -> Option<usize> {
        let inner = inner_rect(bounds);
        if !inner.contains(position) || position.x >= inner.x + self.row_width(inner) {
            return None;
        }
        let y = position.y - inner.y + self.state.scroll_y;
        if y < 0.0 {
            return None;
        }
        let pitch = MENU_ROW_HEIGHT + MENU_ROW_GAP;
        let index = (y / pitch) as usize;
        let within_row = y - index as f32 * pitch;
        if index < self.options.len() && within_row <= MENU_ROW_HEIGHT {
            Some(index)
        } else {
            None
        }
    }
}

fn inner_rect(bounds: Rectangle) -> Rectangle {
    let inset = design::POPOVER_INSET;
    Rectangle {
        x: bounds.x + inset,
        y: bounds.y + inset,
        width: (bounds.width - inset * 2.0).max(0.0),
        height: (bounds.height - inset * 2.0).max(0.0),
    }
}

impl<S: AsRef<str>, Message: Clone> overlay::Overlay<Message, Theme, Renderer>
    for MenuOverlay<'_, S, Message>
{
    fn layout(&mut self, _renderer: &Renderer, bounds: Size) -> layout::Node {
        let inset = design::POPOVER_INSET;
        let padding = Padding::new(inset);
        let desired_height = self.content_height() + padding.y();
        let space_below =
            (bounds.height - (self.trigger.y + self.trigger.height) - MENU_GAP - space::S).max(0.0);
        let space_above = (self.trigger.y - MENU_GAP - space::S).max(0.0);
        let place_below =
            space_below >= desired_height.min(MENU_MAX_HEIGHT) || space_below >= space_above;
        let available_height = if place_below {
            space_below
        } else {
            space_above
        };
        let height = desired_height
            .min(MENU_MAX_HEIGHT)
            .min(available_height.max(MENU_ROW_HEIGHT + padding.y()));
        let width = self
            .menu_width
            .min((bounds.width - space::L).max(self.trigger.width));
        let x = self
            .trigger
            .x
            .min((bounds.width - width - space::S).max(space::S))
            .max(space::S);
        let y = if place_below {
            self.trigger.y + self.trigger.height + MENU_GAP
        } else {
            (self.trigger.y - MENU_GAP - height).max(space::S)
        };
        let inner_height = (height - padding.y()).max(0.0);
        let max_scroll = (self.content_height() - inner_height).max(0.0);
        if self.state.scroll_to_highlighted {
            self.state.scroll_to_highlighted = false;
            if let Some(index) = self.state.highlighted {
                let pitch = MENU_ROW_HEIGHT + MENU_ROW_GAP;
                let row_center = index as f32 * pitch + MENU_ROW_HEIGHT / 2.0;
                self.state.scroll_y = (row_center - inner_height / 2.0).max(0.0);
            }
        }
        self.state.scroll_y = self.state.scroll_y.clamp(0.0, max_scroll);
        self.state.menu = Rectangle::new(Point::new(x, y), Size::new(width, height));
        layout::Node::new(self.state.menu.size()).move_to(self.state.menu.position())
    }

    fn update(
        &mut self,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
    ) {
        let bounds = layout.bounds();
        let inner = inner_rect(bounds);
        let max_scroll = (self.content_height() - inner.height).max(0.0);

        if let Some(grab) = self.state.thumb_grab
            && let Event::Mouse(mouse::Event::CursorMoved { position })
            | Event::Touch(touch::Event::FingerMoved { position, .. }) = event
        {
            self.drag_thumb(bounds, position.y, grab);
            shell.request_redraw();
            shell.capture_event();
            return;
        }
        match event {
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
            | Event::Touch(touch::Event::FingerLifted { .. } | touch::Event::FingerLost { .. }) => {
                self.state.thumb_grab = None
            }
            Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                if let Some(next) = cursor.position().and_then(|pos| self.row_at(bounds, pos))
                    && self.state.highlighted != Some(next)
                {
                    self.state.highlighted = Some(next);
                    shell.request_redraw();
                }
            }
            Event::Mouse(mouse::Event::WheelScrolled { delta }) if cursor.is_over(bounds) => {
                if max_scroll > 0.0 {
                    let dy = match delta {
                        mouse::ScrollDelta::Lines { y, .. } => -y * MENU_ROW_HEIGHT,
                        mouse::ScrollDelta::Pixels { y, .. } => -y,
                    };
                    let next = (self.state.scroll_y + dy).clamp(0.0, max_scroll);
                    if (next - self.state.scroll_y).abs() > f32::EPSILON {
                        self.state.scroll_y = next;
                        shell.request_redraw();
                    }
                }
                shell.capture_event();
            }
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
            | Event::Touch(touch::Event::FingerPressed { .. }) => {
                let pos = match event {
                    Event::Touch(touch::Event::FingerPressed { position, .. }) => Some(*position),
                    _ => cursor.position(),
                };
                if let Some(pos) = pos {
                    if let Some((rail, thumb)) = self.scrollbar(bounds)
                        && rail.contains(pos)
                    {
                        // Beside the thumb, it comes to the pointer.
                        let grab = if (thumb.y..thumb.y + thumb.height).contains(&pos.y) {
                            pos.y - thumb.y
                        } else {
                            thumb.height / 2.0
                        };
                        self.state.thumb_grab = Some(grab);
                        self.drag_thumb(bounds, pos.y, grab);
                        shell.request_redraw();
                        shell.capture_event();
                        return;
                    }
                    if let Some(index) = self.row_at(bounds, pos) {
                        self.state.close();
                        shell.publish((self.on_select)(index));
                        shell.request_redraw();
                        shell.capture_event();
                        return;
                    }
                    if bounds.contains(pos) {
                        shell.capture_event();
                        return;
                    }
                    // Click outside (or back on trigger) closes the menu.
                    self.state.close();
                    shell.request_redraw();
                    if self.trigger.contains(pos) {
                        shell.capture_event();
                    }
                }
            }
            Event::Mouse(mouse::Event::ButtonPressed(_)) => {
                if !cursor.is_over(bounds) {
                    self.state.close();
                    shell.request_redraw();
                }
            }
            Event::Keyboard(keyboard::Event::KeyPressed {
                key,
                modifiers,
                repeat,
                ..
            }) => {
                use keyboard::key::Named;
                if matches!(key, keyboard::Key::Named(Named::Tab))
                    && (modifiers.is_empty() || *modifiers == keyboard::Modifiers::SHIFT)
                {
                    self.state.close();
                    shell.request_redraw();
                    return;
                }
                // A key that chooses nothing stops here rather than typing
                // into what the menu is open over.
                if crate::interaction::types(event) {
                    shell.capture_event();
                }
                if crate::interaction::types(event)
                    || (modifiers.is_empty() && *key == keyboard::Key::Named(Named::Escape))
                {
                    crate::interaction::rest_menu_key(event);
                }
                if !modifiers.is_empty() {
                    return;
                }
                match key {
                    keyboard::Key::Named(Named::Escape) => {
                        if !repeat {
                            crate::interaction::note_menu_escape();
                        }
                        self.state.close();
                        shell.request_redraw();
                        shell.capture_event();
                    }
                    k if activation_key(k) => {
                        if !repeat
                            && let Some(index) =
                                self.state.highlighted.filter(|&i| i < self.options.len())
                        {
                            self.state.close();
                            shell.publish((self.on_select)(index));
                        }
                        shell.request_redraw();
                        shell.capture_event();
                    }
                    keyboard::Key::Named(Named::ArrowDown) => {
                        let last = self.options.len().saturating_sub(1);
                        let next = self.state.highlighted.map_or(0, |i| (i + 1).min(last));
                        self.state.highlighted = Some(next);
                        self.state.ensure_visible(next, inner.height);
                        shell.request_redraw();
                        shell.capture_event();
                    }
                    keyboard::Key::Named(Named::ArrowUp) => {
                        let last = self.options.len().saturating_sub(1);
                        let next = self.state.highlighted.map_or(last, |i| i.saturating_sub(1));
                        self.state.highlighted = Some(next);
                        self.state.ensure_visible(next, inner.height);
                        shell.request_redraw();
                        shell.capture_event();
                    }
                    keyboard::Key::Named(Named::Home) => {
                        self.state.highlighted = Some(0);
                        self.state.ensure_visible(0, inner.height);
                        shell.request_redraw();
                        shell.capture_event();
                    }
                    keyboard::Key::Named(Named::End) => {
                        let last = self.options.len().saturating_sub(1);
                        self.state.highlighted = Some(last);
                        self.state.ensure_visible(last, inner.height);
                        shell.request_redraw();
                        shell.capture_event();
                    }
                    _ => {}
                }
            }
            Event::InputMethod(_) if crate::interaction::types(event) => shell.capture_event(),
            _ => {}
        }
    }

    fn mouse_interaction(
        &self,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        let bounds = layout.bounds();
        if self.state.thumb_grab.is_some() {
            return mouse::Interaction::Scroller;
        }
        if cursor
            .position()
            .and_then(|pos| self.row_at(bounds, pos))
            .is_some()
        {
            mouse::Interaction::Pointer
        } else {
            mouse::Interaction::default()
        }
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
        let inner = inner_rect(bounds);
        let on: Color = theme.current_container().component.on.into();

        // Elevated floating menu surface: crisp 1px border + theme shadow.
        renderer.fill_quad(
            renderer::Quad {
                bounds,
                border: Border {
                    color: design::elevated_border(theme),
                    width: design::BORDER_WIDTH,
                    radius: design::RADIUS_M.into(),
                },
                shadow: design::elevation_shadow(theme),
                snap: true,
            },
            design::floating_fill(theme),
        );

        let row_width = self.row_width(inner);
        let high_contrast = theme.cosmic().is_high_contrast;

        let pitch = MENU_ROW_HEIGHT + MENU_ROW_GAP;
        renderer.with_layer(inner, |renderer| {
            for (index, option) in self.options.iter().enumerate() {
                let row_y = inner.y + index as f32 * pitch - self.state.scroll_y;
                if row_y + MENU_ROW_HEIGHT < inner.y || row_y > inner.y + inner.height {
                    continue;
                }
                let row = Rectangle {
                    x: inner.x,
                    y: row_y,
                    width: row_width,
                    height: MENU_ROW_HEIGHT,
                };
                let is_selected = self.selected == Some(index);
                let is_highlighted = self.state.highlighted == Some(index);

                // The pointer and the keys move the one highlighted row; the
                // current choice is said by its check mark.
                if is_highlighted {
                    let border = if high_contrast {
                        Border {
                            color: design::focus_edge(theme),
                            width: design::BORDER_WIDTH * 1.5,
                            radius: design::RADIUS_S.into(),
                        }
                    } else {
                        Border {
                            radius: design::RADIUS_S.into(),
                            ..Default::default()
                        }
                    };
                    renderer.fill_quad(
                        renderer::Quad {
                            bounds: row,
                            border,
                            shadow: Shadow::default(),
                            snap: true,
                        },
                        design::chosen_fill(theme),
                    );
                }

                let check_x = row.x + row.width - MENU_ROW_PAD_X - MENU_CHECK_SIZE;
                if is_selected {
                    let check_bounds = Rectangle {
                        x: check_x,
                        y: row.center_y() - MENU_CHECK_SIZE / 2.0,
                        width: MENU_CHECK_SIZE,
                        height: MENU_CHECK_SIZE,
                    };
                    svg::Renderer::draw_svg(
                        renderer,
                        svg::Svg::new(CHECK_MARK.clone()).color(design::accent_color(theme)),
                        check_bounds,
                        inner,
                    );
                }

                let mut text_x = row.x + MENU_ROW_PAD_X;
                if let Some(provider) = self.providers.get(index) {
                    draw_provider(renderer, *provider, text_x, row.center_y(), on, inner);
                    text_x += PROVIDER_ICON_ROOM;
                }
                let mut text_width = (check_x - MENU_CHECK_GAP - text_x).max(0.0);
                if let Some(provider) = named_provider(self.providers, index) {
                    let width = self
                        .state
                        .provider_widths
                        .get(index)
                        .copied()
                        .unwrap_or(0.0);
                    let name_x = (check_x - MENU_CHECK_GAP - width).max(text_x);
                    let slot = Rectangle {
                        x: name_x,
                        width: text_x + text_width - name_x,
                        ..row
                    };
                    if let Some(slot) = slot.intersection(&inner) {
                        super::fade_text::fill_faded(
                            renderer,
                            self.label(provider.label(), false),
                            Point::new(name_x, row.center_y()),
                            design::muted_color(theme),
                            slot,
                            width,
                        );
                    }
                    text_width = (name_x - PROVIDER_NAME_GAP - text_x).max(0.0);
                }
                let widths = if is_selected {
                    &self.state.measured_widths
                } else {
                    &self.state.regular_widths
                };
                let slot = Rectangle {
                    x: text_x,
                    width: text_width,
                    ..row
                };
                let Some(slot) = slot.intersection(&inner) else {
                    continue;
                };
                super::fade_text::fill_faded(
                    renderer,
                    self.label(option.as_ref(), is_selected),
                    Point::new(text_x, row.center_y()),
                    on,
                    slot,
                    widths.get(index).copied().unwrap_or(0.0),
                );
            }
        });
        if let Some((_, thumb)) = self.scrollbar(bounds) {
            scrollable::draw_scroller(renderer, theme, thumb);
        }
    }
}

impl<'a, S, Message> From<Select<'a, S, Message>> for Element<'a, Message>
where
    S: AsRef<str> + Clone + 'static,
    [S]: ToOwned,
    Message: Clone + 'static,
{
    fn from(select: Select<'a, S, Message>) -> Self {
        Element::new(select)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_controls::accessibility_probe::headless_renderer;

    #[test]
    fn select_opens_on_click_selects_option_and_closes_on_escape() {
        let renderer = headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 300.0));
        let mut element: Element<'_, usize> = select(
            &["Most usage left first", "Soonest reset first", "By name"][..],
            Some(0),
            |idx| idx,
        )
        .into();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        assert_eq!(node.size().height, design::DENSE_ROW_HEIGHT);

        // Initially closed.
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

        // Click trigger opens the menu.
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Layout::new(&node),
            mouse::Cursor::Available(node.bounds().center()),
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        assert!(messages.is_empty());

        // Overlay lays out MENU_GAP below the trigger and selects item 1 on click.
        let mut overlay = element
            .as_widget_mut()
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &viewport,
                Vector::ZERO,
            )
            .expect("menu overlay is open");
        let menu_node = overlay.as_overlay_mut().layout(&renderer, viewport.size());
        assert_eq!(
            menu_node.bounds().y,
            node.bounds().y + node.bounds().height + MENU_GAP,
            "menu sits MENU_GAP below trigger"
        );
        let second_row_center = Point::new(
            menu_node.bounds().center_x(),
            menu_node.bounds().y
                + design::POPOVER_INSET
                + MENU_ROW_HEIGHT
                + MENU_ROW_GAP
                + MENU_ROW_HEIGHT / 2.0,
        );
        overlay.as_overlay_mut().update(
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Layout::new(&menu_node),
            mouse::Cursor::Available(second_row_center),
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
        );
        assert_eq!(messages, vec![1]);
        drop(overlay);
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
                .is_none(),
            "menu closed after selection"
        );
    }

    /// #1962: a dropdown says what it chooses, then what is chosen.
    #[test]
    fn a_named_select_announces_its_name_and_its_choice() {
        let renderer = headless_renderer();
        let announced = |select: Select<'static, &'static str, usize>| {
            let mut element: Element<'_, usize> = select.into();
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(400.0, 300.0)),
            );
            let nodes = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                mouse::Cursor::Unavailable,
            );
            let node = nodes.root().first().expect("a11y root").node();
            (
                node.label().map(str::to_owned),
                node.value().map(str::to_owned),
            )
        };
        let themes = |selected| select(&["Light", "Dark"][..], selected, |index| index);
        assert_eq!(
            announced(themes(Some(1)).name("App theme")),
            (Some("App theme".into()), Some("Dark".into()))
        );
        assert_eq!(
            announced(themes(None).name("App theme")),
            (Some("App theme".into()), None)
        );
        assert_eq!(
            announced(themes(Some(1))),
            (Some("Dark".into()), Some("Dark".into()))
        );
        // An icon says whose an option is, so its name is read with it.
        let accounts = select(&["Auto", "Auto"][..], Some(1), |index| index)
            .providers(vec![Provider::Claude, Provider::Codex])
            .name("Account");
        assert_eq!(
            announced(accounts),
            (
                Some("Account".into()),
                Some(format!("{}, Auto", Provider::Codex.label()))
            )
        );
    }

    /// Two providers' first options can be worded alike, so the menu says
    /// whose each is and makes room for it.
    #[test]
    fn a_menu_names_each_provider_once() {
        let providers = [Provider::Claude, Provider::Claude, Provider::Codex];
        let named: Vec<_> = (0..4)
            .map(|index| named_provider(&providers, index))
            .collect();
        assert_eq!(
            named,
            [Some(Provider::Claude), None, Some(Provider::Codex), None]
        );

        let renderer = headless_renderer();
        let menu_width = |providers: Vec<Provider>| {
            let mut element: Element<'_, usize> =
                select(&["Auto", "Work", "Auto"][..], Some(0), |index| index)
                    .providers(providers)
                    .into();
            let mut tree = Tree::new(element.as_widget());
            let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 300.0));
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, viewport.size()),
            );
            let state = tree.state.downcast_mut::<State>();
            state.open(3, Some(0));
            let named = state
                .provider_widths
                .iter()
                .map(|width| *width > 0.0)
                .collect::<Vec<_>>();
            let mut overlay = element
                .as_widget_mut()
                .overlay(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &viewport,
                    Vector::ZERO,
                )
                .expect("the menu is open");
            let width = overlay
                .as_overlay_mut()
                .layout(&renderer, viewport.size())
                .size()
                .width;
            (named, width)
        };
        let (named, width) = menu_width(providers.to_vec());
        assert_eq!(named, [true, false, true]);
        let auto = measure_label("Auto", design::text_body(), true);
        let codex = measure_label(Provider::Codex.label(), design::text_body(), false);
        assert!(width >= PROVIDER_ICON_ROOM + auto + PROVIDER_NAME_GAP + codex);
    }

    /// A figure in an option moves while the menu is open.
    #[test]
    fn an_open_menu_outlasts_a_change_of_its_options_words() {
        let build = |options: &'static [&'static str]| -> Element<'static, usize> {
            select(options, Some(0), |index| index).into()
        };
        let mut element = build(&["Home", "Work · 43% left"]);
        let mut tree = Tree::new(element.as_widget());
        tree.diff(element.as_widget_mut());
        tree.state.downcast_mut::<State>().open(2, Some(0));
        let mut moved = build(&["Home", "Work · 42% left"]);
        tree.diff(moved.as_widget_mut());
        assert!(tree.state.downcast_ref::<State>().is_open);
        // The highlight follows its option to another place.
        let mut reordered = build(&["Work · 42% left", "Home"]);
        tree.diff(reordered.as_widget_mut());
        let state = tree.state.downcast_ref::<State>();
        assert!(state.is_open);
        assert_eq!(state.highlighted, Some(1));
        // One that can't be told from the rest any more isn't guessed at.
        let mut renamed = build(&["Personal", "Work · 42% left"]);
        tree.diff(renamed.as_widget_mut());
        assert!(!tree.state.downcast_ref::<State>().is_open);
        tree.state.downcast_mut::<State>().open(2, Some(0));
        let mut shorter = build(&["Home"]);
        tree.diff(shorter.as_widget_mut());
        assert!(!tree.state.downcast_ref::<State>().is_open);
    }

    #[test]
    fn select_keeps_stable_a11y_id_across_rebuilds() {
        let renderer = headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 300.0));
        let mut first: Element<'_, usize> = select(&["Alpha", "Beta"][..], Some(0), |i| i).into();
        let mut tree = Tree::new(first.as_widget());
        let node = first.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let id_before = first
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable)
            .root()
            .first()
            .expect("a11y root")
            .id()
            .clone();

        let mut second: Element<'_, usize> = select(&["Alpha", "Beta"][..], Some(1), |i| i).into();
        tree.diff(second.as_widget_mut());
        let node2 = second.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let id_after = second
            .as_widget()
            .a11y_nodes(Layout::new(&node2), &tree, mouse::Cursor::Unavailable)
            .root()
            .first()
            .expect("a11y root")
            .id()
            .clone();
        assert_eq!(id_before, id_after);
    }

    #[test]
    fn select_hovering_row_gap_preserves_highlight_for_keyboard_commit() {
        let renderer = headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 300.0));
        let mut element: Element<'_, usize> =
            select(&["First", "Second", "Third"][..], Some(0), |i| i).into();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Layout::new(&node),
            mouse::Cursor::Available(node.bounds().center()),
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );

        let mut overlay = element
            .as_widget_mut()
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &viewport,
                Vector::ZERO,
            )
            .expect("open");
        let menu_node = overlay.as_overlay_mut().layout(&renderer, viewport.size());
        // Move cursor right into the 2px gap between row 0 and row 1.
        let gap_point = Point::new(
            menu_node.bounds().center_x(),
            menu_node.bounds().y + design::POPOVER_INSET + MENU_ROW_HEIGHT + MENU_ROW_GAP / 2.0,
        );
        overlay.as_overlay_mut().update(
            &Event::Mouse(mouse::Event::CursorMoved {
                position: gap_point,
            }),
            Layout::new(&menu_node),
            mouse::Cursor::Available(gap_point),
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
        );
        // Pressing Enter must still commit the preserved highlight (index 0).
        overlay.as_overlay_mut().update(
            &Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::Enter),
                modified_key: keyboard::Key::Named(keyboard::key::Named::Enter),
                physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Enter),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            }),
            Layout::new(&menu_node),
            mouse::Cursor::Available(gap_point),
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
        );
        assert_eq!(messages, vec![0]);
    }

    /// The thumb of a long menu is dragged as any scrollbar's is, and its rail
    /// chooses nothing.
    #[test]
    fn a_long_menu_scrolls_by_its_thumb() {
        let renderer = headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 500.0));
        let options: Vec<String> = (0..50).map(|i| format!("Option {i:02}")).collect();
        let mut element: Element<'_, usize> = select(options, Some(0), |i| i).into();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        tree.state.downcast_mut::<State>().open(50, Some(0));
        let mut messages = Vec::new();
        let mut overlay = element
            .as_widget_mut()
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &viewport,
                Vector::ZERO,
            )
            .expect("open");
        let menu = overlay.as_overlay_mut().layout(&renderer, viewport.size());
        let bounds = menu.bounds();
        let x = bounds.x + bounds.width
            - design::BORDER_WIDTH
            - design::SCROLLBAR_MARGIN
            - design::SCROLLBAR_THUMB_WIDTH / 2.0;
        let top = bounds.y + design::POPOVER_INSET + 4.0;
        for (event, y) in [
            (mouse::Event::ButtonPressed(mouse::Button::Left), top),
            (
                mouse::Event::CursorMoved {
                    position: Point::new(x, top + 2_000.0),
                },
                top + 2_000.0,
            ),
            (
                mouse::Event::ButtonReleased(mouse::Button::Left),
                top + 2_000.0,
            ),
        ] {
            overlay.as_overlay_mut().update(
                &Event::Mouse(event),
                Layout::new(&menu),
                mouse::Cursor::Available(Point::new(x, y)),
                &renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
            );
        }
        drop(overlay);
        let state = tree.state.downcast_ref::<State>();
        let inner = bounds.height - design::POPOVER_INSET * 2.0;
        let content = 50.0 * (MENU_ROW_HEIGHT + MENU_ROW_GAP) - MENU_ROW_GAP;
        assert!((state.scroll_y - (content - inner)).abs() < 0.5);
        assert!(state.is_open && state.thumb_grab.is_none());
        assert!(messages.is_empty());
    }

    #[test]
    fn select_scrolls_selected_option_into_view_on_open_and_navigates_with_keyboard() {
        let renderer = headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 500.0));
        let options: Vec<String> = (0..50).map(|i| format!("Option {i:02}")).collect();
        let mut element: Element<'_, usize> = select(options, Some(40), |i| i).into();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Layout::new(&node),
            mouse::Cursor::Available(node.bounds().center()),
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );

        let mut overlay = element
            .as_widget_mut()
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &viewport,
                Vector::ZERO,
            )
            .expect("open");
        let menu_node = overlay.as_overlay_mut().layout(&renderer, viewport.size());
        drop(overlay);
        let state = tree.state.downcast_ref::<State>();
        let inner_h = menu_node.bounds().height - design::POPOVER_INSET * 2.0;
        let row40_top = 40.0 * (MENU_ROW_HEIGHT + MENU_ROW_GAP);
        assert!(
            state.scroll_y > 0.0
                && row40_top >= state.scroll_y
                && row40_top + MENU_ROW_HEIGHT <= state.scroll_y + inner_h,
            "selected row 40 must be scrolled into view on open (scroll_y={}, inner_h={inner_h})",
            state.scroll_y
        );

        // Home jumps to 0, ArrowDown to 1, Escape closes without emitting.
        let key_press = |named: keyboard::key::Named| {
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(named),
                modified_key: keyboard::Key::Named(named),
                physical_key: keyboard::key::Physical::Code(keyboard::key::Code::ArrowDown),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            })
        };
        let mut overlay = element
            .as_widget_mut()
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &viewport,
                Vector::ZERO,
            )
            .expect("open");
        // A letter chooses nothing, and stops at the menu.
        let letter = keyboard::Key::Character("a".into());
        let mut shell = Shell::new(&mut messages);
        overlay.as_overlay_mut().update(
            &Event::Keyboard(keyboard::Event::KeyPressed {
                key: letter.clone(),
                modified_key: letter,
                physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyA),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: Some("a".into()),
                repeat: false,
            }),
            Layout::new(&menu_node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut shell,
        );
        assert!(shell.is_event_captured());
        for named in [
            keyboard::key::Named::Home,
            keyboard::key::Named::ArrowDown,
            keyboard::key::Named::Escape,
        ] {
            overlay.as_overlay_mut().update(
                &key_press(named),
                Layout::new(&menu_node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
            );
        }
        drop(overlay);
        assert!(messages.is_empty());
        assert!(!tree.state.downcast_ref::<State>().is_open);
        let mut held = key_press(keyboard::key::Named::Escape);
        if let Event::Keyboard(keyboard::Event::KeyPressed { repeat, .. }) = &mut held {
            *repeat = true;
        }
        assert!(
            crate::interaction::follows_menu_key(&held),
            "held on, Escape is still the menu's"
        );
    }

    #[test]
    fn select_flips_above_trigger_when_near_bottom_edge() {
        let renderer = headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 220.0));
        let mut element: Element<'_, usize> =
            select(&["One", "Two", "Three", "Four"][..], Some(0), |i| i).into();
        let mut tree = Tree::new(element.as_widget());
        let node = element
            .as_widget_mut()
            .layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, viewport.size()),
            )
            .move_to(Point::new(16.0, 180.0));
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Layout::new(&node),
            mouse::Cursor::Available(node.bounds().center()),
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        let mut overlay = element
            .as_widget_mut()
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &viewport,
                Vector::ZERO,
            )
            .expect("open");
        let menu_node = overlay.as_overlay_mut().layout(&renderer, viewport.size());
        assert!(
            menu_node.bounds().y + menu_node.bounds().height <= node.bounds().y,
            "menu flips above trigger near viewport bottom"
        );
    }

    /// In a list, the arrows pass the select by, and Enter still opens it.
    #[test]
    fn a_select_in_a_list_leaves_the_arrows_to_it() {
        use keyboard::key::Named;
        let renderer = headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 300.0));
        let opens = |in_list: bool, named: Named| {
            let control = select(&["First", "Second"][..], Some(0), |index| index);
            let mut element: Element<'_, usize> = if in_list {
                control.in_list().into()
            } else {
                control.into()
            };
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, viewport.size()),
            );
            tree.state.downcast_mut::<State>().focus();
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                &mut tree,
                &Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(named),
                    modified_key: keyboard::Key::Named(named),
                    physical_key: keyboard::key::Physical::Unidentified(
                        keyboard::key::NativeCode::Unidentified,
                    ),
                    location: keyboard::Location::Standard,
                    modifiers: keyboard::Modifiers::empty(),
                    text: None,
                    repeat: false,
                }),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            tree.state.downcast_ref::<State>().is_open
        };
        assert!(opens(false, Named::ArrowDown));
        assert!(!opens(true, Named::ArrowDown));
        assert!(!opens(true, Named::ArrowUp));
        assert!(opens(true, Named::Enter));
    }

    /// A reader opens the select, hears the option the arrows reach, and picks one.
    #[test]
    fn a_reader_opens_a_select_and_chooses_from_it() {
        use iced_accessibility::accesskit::{ActionRequest, NodeId, TreeId};
        let renderer = headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 300.0));
        let mut element: Element<'_, usize> =
            select(&["First", "Second", "Third"][..], Some(0), |index| index).into();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let read = |element: &Element<'_, usize>, tree: &Tree| -> Vec<(NodeId, Node)> {
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), tree, mouse::Cursor::Unavailable)
                .into()
        };
        let click = |element: &mut Element<'_, usize>, tree: &mut Tree, target: NodeId| {
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                tree,
                &Event::A11y(
                    Id::from(target.0),
                    ActionRequest {
                        action: Action::Click,
                        target_tree: TreeId::ROOT,
                        target_node: target,
                        data: None,
                    },
                ),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            messages
        };
        // What `role` names as its highlighted option, by that option's name.
        let active = |nodes: &[(NodeId, Node)], role: Role| {
            let id = nodes
                .iter()
                .find(|(_, node)| node.role() == role)?
                .1
                .active_descendant()?;
            let (_, option) = nodes.iter().find(|(node, _)| *node == id)?;
            option.label().map(str::to_owned)
        };
        let closed = read(&element, &tree);
        assert_eq!(closed.len(), 1);
        assert!(click(&mut element, &mut tree, closed[0].0).is_empty());

        let key = keyboard::Key::Named(keyboard::key::Named::ArrowDown);
        {
            let mut menu = element
                .as_widget_mut()
                .overlay(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &viewport,
                    Vector::ZERO,
                )
                .expect("the click opened the menu");
            let laid_out = menu.as_overlay_mut().layout(&renderer, viewport.size());
            menu.as_overlay_mut().update(
                &Event::Keyboard(keyboard::Event::KeyPressed {
                    key: key.clone(),
                    modified_key: key,
                    physical_key: keyboard::key::Physical::Unidentified(
                        keyboard::key::NativeCode::Unidentified,
                    ),
                    location: keyboard::Location::Standard,
                    modifiers: keyboard::Modifiers::empty(),
                    text: None,
                    repeat: false,
                }),
                Layout::new(&laid_out),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut Shell::new(&mut Vec::new()),
            );
        }
        let open = read(&element, &tree);
        assert_eq!(active(&open, Role::ListBox).as_deref(), Some("Second"));
        assert!(
            open.iter().any(|(_, node)| node.is_modal()),
            "the list holds the reader's focus, which the select doesn't have"
        );
        tree.state.downcast_mut::<State>().focus();
        let focused = read(&element, &tree);
        assert_eq!(active(&focused, Role::ComboBox).as_deref(), Some("Second"));
        assert!(!focused.iter().any(|(_, node)| node.is_modal()));
        let third = open
            .iter()
            .find(|(_, node)| node.label() == Some("Third"))
            .expect("every option is read")
            .0;
        assert_eq!(click(&mut element, &mut tree, third), [2]);
        assert_eq!(read(&element, &tree).len(), 1, "it closed");
    }

    /// Tab and Shift+Tab pass over an empty, disabled select instead of
    /// landing on it and losing focus on the next diff.
    #[test]
    fn empty_select_is_passed_over_by_tab_traversal() {
        use cosmic::iced::advanced::widget::operation::{self, Outcome, focusable};
        use cosmic::widget;
        use std::sync::{Arc, Mutex};

        let renderer = headless_renderer();
        let limits = layout::Limits::new(Size::ZERO, Size::new(400.0, 200.0));
        let before = Id::new("test.select.tab.before");
        let empty_id = Id::new("test.select.tab.empty");
        let after = Id::new("test.select.tab.after");
        let build = || -> Element<'static, u8> {
            let empty: &[&str] = &[];
            widget::column::with_children(vec![
                widget::button::custom(widget::text("Before"))
                    .id(before.clone())
                    .on_press(1_u8)
                    .into(),
                select(empty, None, |_| 0_u8).id(empty_id.clone()).into(),
                widget::button::custom(widget::text("After"))
                    .id(after.clone())
                    .on_press(2_u8)
                    .into(),
            ])
            .into()
        };
        let run = |element: &mut Element<'static, u8>,
                   tree: &mut Tree,
                   mut operation: Box<dyn Operation>| {
            let node = element.as_widget_mut().layout(tree, &renderer, &limits);
            loop {
                element.as_widget_mut().operate(
                    tree,
                    Layout::new(&node),
                    &renderer,
                    operation.as_mut(),
                );
                match operation.finish() {
                    Outcome::Chain(next) => operation = next,
                    _ => break,
                }
            }
        };
        let focused = |element: &mut Element<'static, u8>, tree: &mut Tree| {
            let found: Arc<Mutex<Option<Id>>> = Arc::default();
            let sink = Arc::clone(&found);
            run(
                element,
                tree,
                Box::new(operation::map(focusable::find_focused(), move |id| {
                    *sink.lock().unwrap() = Some(id);
                })),
            );
            found.lock().unwrap().clone()
        };

        let mut view = build();
        let mut tree = Tree::new(&view);
        for expected in [&before, &after, &before] {
            run(&mut view, &mut tree, Box::new(focusable::focus_next()));
            view = build();
            tree.diff(view.as_widget_mut());
            assert_eq!(focused(&mut view, &mut tree), Some(expected.clone()));
        }
        for expected in [&after, &before] {
            run(&mut view, &mut tree, Box::new(focusable::focus_previous()));
            view = build();
            tree.diff(view.as_widget_mut());
            assert_eq!(focused(&mut view, &mut tree), Some(expected.clone()));
        }
    }
}
