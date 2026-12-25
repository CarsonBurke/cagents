//! An editable combobox for settings rows: a single-line text field paired with
//! a floating suggestion menu styled like [`crate::ui_controls::select::Select`].
//!
//! People can either type any value directly or pick from the offered options.
//! Clicking the trailing chevron opens the full list; typing into the field
//! filters suggestions case-insensitively without hijacking Enter unless the
//! user navigates into the list with the arrow keys or clicks a row.

use std::{borrow::Cow, cell::RefCell, rc::Rc, sync::LazyLock};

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
    },
};
use iced_accessibility::{
    A11yId, A11yNode, A11yTree, IdEq,
    accesskit::{Action, Node, Rect, Role},
};

use crate::{
    design::{self, space},
    interaction::{Raised, rest_menu_key},
    ui_controls::{
        Icon,
        accessible_bounds::place,
        button,
        field::{self, TextInput},
    },
};

static CHEVRON_DOWN: LazyLock<svg::Handle> =
    LazyLock::new(|| svg::Handle::from_memory(Icon::ChevronDown.svg()));
static CHECK_MARK: LazyLock<svg::Handle> =
    LazyLock::new(|| svg::Handle::from_memory(Icon::Check.svg()));

const DEFAULT_WIDTH: f32 = 240.0;
const TOGGLE_WIDTH: f32 = design::DENSE_ROW_HEIGHT;
const TOGGLE_GAP: f32 = space::XS;
const TRIGGER_CHEVRON_SIZE: f32 = design::COMPACT_ICON_SIZE as f32;
const MENU_GAP: f32 = space::XS;
const MENU_MAX_HEIGHT: f32 = 280.0;
const MENU_ROW_HEIGHT: f32 = design::DENSE_ROW_HEIGHT;
const MENU_ROW_GAP: f32 = design::POPOVER_ROW_GAP;
const MENU_ROW_PAD_X: f32 = design::POPOVER_ROW_INSET_X;
const MENU_CHECK_SIZE: f32 = design::LEADING_ICON_SIZE as f32;
const MENU_CHECK_GAP: f32 = space::S;

/// One selectable option in a [`Combobox`]'s suggestion menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComboboxOption {
    /// What the menu row shows.
    pub label: String,
    /// What selecting this row writes to the field. May be empty for a
    /// default/unset option whose label explains what empty means.
    pub value: String,
}

impl ComboboxOption {
    pub fn new(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
        }
    }
}

/// An editable text field with a floating suggestion menu.
pub struct Combobox<'a, Message> {
    name: Cow<'a, str>,
    value: Cow<'a, str>,
    options: Vec<ComboboxOption>,
    on_select: Rc<dyn Fn(String) -> Message + 'a>,
    width: Length,
    text_size: f32,
    input: TextInput<'a, Message>,
}

/// Builds a [`Combobox`] with accessible `name`, `placeholder`, current
/// `value`, offered `options`, `on_input` for keystrokes, and `on_select` for
/// picking a suggestion or pressing Enter.
pub fn combobox<'a, Message: Clone + 'static>(
    name: impl Into<Cow<'a, str>>,
    placeholder: impl Into<Cow<'a, str>>,
    value: impl Into<Cow<'a, str>>,
    options: Vec<ComboboxOption>,
    on_input: impl Fn(String) -> Message + 'a,
    on_select: impl Fn(String) -> Message + 'a,
) -> Combobox<'a, Message> {
    let name = name.into();
    let placeholder = placeholder.into();
    let value = value.into();
    let on_select: Rc<dyn Fn(String) -> Message + 'a> = Rc::new(on_select);
    let submit = on_select.clone();
    let input = field::text(placeholder, value.clone())
        .name(name.clone())
        .on_input(on_input)
        .on_submit(move |submitted| submit(submitted))
        .width(Length::Fill);
    Combobox {
        name,
        value,
        options,
        on_select,
        width: Length::Fixed(DEFAULT_WIDTH),
        text_size: design::text_body(),
        input,
    }
}

impl<'a, Message: Clone + 'static> Combobox<'a, Message> {
    pub fn width(mut self, width: impl Into<Length>) -> Self {
        self.width = width.into();
        self
    }

    pub fn error(mut self, error: impl Into<Cow<'a, str>>) -> Self {
        self.input = self.input.error(error);
        self
    }

    pub fn text_size(mut self, size: f32) -> Self {
        self.text_size = size;
        self
    }

    fn selected_index(&self) -> Option<usize> {
        let trimmed = self.value.trim();
        self.options.iter().position(|option| {
            if trimmed.is_empty() {
                option.value.is_empty()
            } else {
                !option.value.is_empty() && option.value.eq_ignore_ascii_case(trimmed)
            }
        })
    }

    fn visible_indices(&self, filtering: bool) -> Vec<usize> {
        let query = self.value.trim();
        if !filtering || query.is_empty() {
            return (0..self.options.len()).collect();
        }
        let needle = query.to_lowercase();
        self.options
            .iter()
            .enumerate()
            .filter_map(|(index, option)| {
                let matches = option.label.to_lowercase().contains(&needle)
                    || option.value.to_lowercase().contains(&needle);
                matches.then_some(index)
            })
            .collect()
    }

    fn menu_visible(&self, state: &State) -> bool {
        state.is_open && !self.visible_indices(state.filtering).is_empty()
    }
}

#[derive(Debug)]
struct State {
    toggle_id: Id,
    list_id: Id,
    option_ids: RefCell<Vec<Id>>,
    raised: Raised,
    is_open: bool,
    filtering: bool,
    input_focused: bool,
    highlighted: Option<usize>,
    scroll_y: f32,
    scroll_to_highlighted: bool,
    last_value: String,
    source: Vec<String>,
    measured_widths: Vec<f32>,
    max_option_width: f32,
    text_size: f32,
    menu: Rectangle,
    translation: Vector,
}

impl State {
    fn new(initial_value: &str) -> Self {
        Self {
            toggle_id: Id::unique(),
            list_id: Id::unique(),
            option_ids: RefCell::default(),
            raised: Raised::default(),
            is_open: false,
            filtering: false,
            input_focused: false,
            highlighted: None,
            scroll_y: 0.0,
            scroll_to_highlighted: false,
            last_value: initial_value.to_owned(),
            source: Vec::new(),
            measured_widths: Vec::new(),
            max_option_width: 0.0,
            text_size: 0.0,
            menu: Rectangle::default(),
            translation: Vector::ZERO,
        }
    }

    fn close(&mut self) {
        self.is_open = false;
        self.filtering = false;
        self.highlighted = None;
        self.scroll_y = 0.0;
        self.scroll_to_highlighted = false;
    }

    fn open_all(&mut self, len: usize, selected: Option<usize>) {
        if len == 0 {
            return;
        }
        self.is_open = true;
        self.filtering = false;
        self.highlighted = selected.filter(|&i| i < len).or(Some(0));
        self.scroll_y = 0.0;
        self.scroll_to_highlighted = true;
    }

    fn open_unhighlighted(&mut self) {
        self.is_open = true;
        self.filtering = false;
        self.highlighted = None;
        self.scroll_y = 0.0;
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

fn probe_focus<Message: Clone + 'static>(
    input: &mut TextInput<'_, Message>,
    tree: &mut Tree,
    layout: Layout<'_>,
    renderer: &Renderer,
) -> bool {
    struct Focused(bool);
    impl Operation for Focused {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn focusable(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn Focusable) {
            self.0 |= state.is_focused();
        }
    }
    let mut probe = Focused(false);
    input.operate(tree, layout, renderer, &mut probe);
    probe.0
}

fn focus_input<Message: Clone + 'static>(
    input: &mut TextInput<'_, Message>,
    tree: &mut Tree,
    layout: Layout<'_>,
    renderer: &Renderer,
) -> bool {
    struct Focus(bool);
    impl Operation for Focus {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn focusable(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn Focusable) {
            state.focus();
            self.0 |= state.is_focused();
        }
    }
    let mut op = Focus(false);
    input.operate(tree, layout, renderer, &mut op);
    op.0
}

fn toggle_bounds(bounds: Rectangle) -> Rectangle {
    let width = TOGGLE_WIDTH.min(bounds.width);
    Rectangle {
        x: bounds.x + bounds.width - width,
        y: bounds.y,
        width,
        height: bounds.height,
    }
}

fn measure_label(label: &str, text_size: f32) -> f32 {
    let paragraph = text::paragraph::Plain::<<Renderer as text::Renderer>::Paragraph>::new(Text {
        content: label.to_owned(),
        bounds: Size::new(f32::MAX, f32::MAX),
        size: Pixels(text_size),
        line_height: text::LineHeight::Absolute(Pixels(design::LINE_BODY)),
        font: design::heading_font(),
        align_x: text::Alignment::Left,
        align_y: alignment::Vertical::Top,
        shaping: text::Shaping::Advanced,
        wrapping: text::Wrapping::None,
        ellipsize: text::Ellipsize::None,
    });
    paragraph.min_width().ceil()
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

impl<Message: Clone + 'static> Widget<Message, Theme, Renderer> for Combobox<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::new(&self.value))
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(
            &self.input as &dyn Widget<Message, Theme, Renderer>,
        )]
    }

    fn diff(&mut self, tree: &mut Tree) {
        if tree.children.len() == 1 {
            tree.children[0].diff(&mut self.input as &mut dyn Widget<Message, Theme, Renderer>);
        } else {
            tree.children = self.children();
        }
        let state = tree.state.downcast_mut::<State>();
        let options_changed = state
            .source
            .iter()
            .map(String::as_str)
            .ne(self.options.iter().map(|option| option.label.as_str()));
        let metrics_changed = (state.text_size - self.text_size).abs() > f32::EPSILON;
        if options_changed || metrics_changed {
            state.source = self
                .options
                .iter()
                .map(|option| option.label.clone())
                .collect();
            state.measured_widths = state
                .source
                .iter()
                .map(|label| measure_label(label, self.text_size))
                .collect();
            state.max_option_width = state.measured_widths.iter().copied().fold(0.0, f32::max);
            state.text_size = self.text_size;
            if self.options.is_empty() {
                state.close();
            }
        }
        if state.last_value != self.value.as_ref() {
            state.last_value = self.value.as_ref().to_owned();
            if state.input_focused && !self.options.is_empty() {
                state.filtering = true;
                state.is_open = true;
                state.highlighted = None;
                state.scroll_y = 0.0;
                state.scroll_to_highlighted = false;
            }
        }
        let visible_len = self.visible_indices(state.filtering).len();
        if state.is_open && visible_len == 0 {
            state.close();
        } else if let Some(index) = state.highlighted
            && index >= visible_len
        {
            state.highlighted = visible_len.checked_sub(1);
        }
    }

    fn size(&self) -> Size<Length> {
        Size::new(self.width, Length::Fixed(design::DENSE_ROW_HEIGHT))
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let state = tree.state.downcast_mut::<State>();
        if state.measured_widths.len() != self.options.len()
            || (state.text_size - self.text_size).abs() > f32::EPSILON
        {
            state.measured_widths = self
                .options
                .iter()
                .map(|option| measure_label(&option.label, self.text_size))
                .collect();
            state.max_option_width = state.measured_widths.iter().copied().fold(0.0, f32::max);
            state.text_size = self.text_size;
        }
        let intrinsic = Size::new(DEFAULT_WIDTH, design::DENSE_ROW_HEIGHT);
        let size = limits.resolve(
            self.width,
            Length::Fixed(design::DENSE_ROW_HEIGHT),
            intrinsic,
        );
        let input_width = (size.width - TOGGLE_WIDTH - TOGGLE_GAP).max(0.0);
        let input_limits = layout::Limits::new(
            Size::new(input_width, size.height),
            Size::new(input_width, size.height),
        );
        let input_node = self
            .input
            .layout(&mut tree.children[0], renderer, &input_limits);
        layout::Node::with_children(size, vec![input_node])
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        if self.menu_visible(tree.state.downcast_ref::<State>()) {
            tree.state
                .downcast_mut::<State>()
                .raised
                .offer(layout.bounds(), None, operation);
        }
        let input_layout = layout.children().next().expect("combobox input layout");
        self.input
            .operate(&mut tree.children[0], input_layout, renderer, operation);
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
        {
            let state = tree.state.downcast_mut::<State>();
            if state.raised.take() {
                state.close();
                shell.request_redraw();
            }
        }
        let bounds = layout.bounds();
        let input_layout = layout.children().next().expect("combobox input layout");
        let toggle = toggle_bounds(bounds);

        if let Event::A11y(id, request) = event
            && request.action == Action::Click
        {
            let is_toggle = IdEq::eq(id, &tree.state.downcast_ref::<State>().toggle_id);
            if is_toggle {
                if self.options.is_empty() {
                    return;
                }
                let shown = self.menu_visible(tree.state.downcast_ref::<State>());
                let selected = self.selected_index();
                let state = tree.state.downcast_mut::<State>();
                if shown {
                    state.close();
                } else {
                    state.open_all(self.options.len(), selected);
                }
                shell.request_redraw();
                shell.capture_event();
                return;
            }
            let (shown, filtering) = {
                let state = tree.state.downcast_ref::<State>();
                (self.menu_visible(state), state.filtering)
            };
            if shown {
                let visible = self.visible_indices(filtering);
                let clicked = tree
                    .state
                    .downcast_mut::<State>()
                    .option_ids
                    .get_mut()
                    .iter()
                    .take(visible.len())
                    .position(|option| IdEq::eq(option, id));
                if let Some(row_idx) = clicked {
                    let chosen = self.options[visible[row_idx]].value.clone();
                    let state = tree.state.downcast_mut::<State>();
                    state.last_value = chosen.clone();
                    state.close();
                    shell.publish((self.on_select)(chosen));
                    shell.request_redraw();
                    shell.capture_event();
                    return;
                }
            }
        }

        let press_pos = match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => cursor.position(),
            Event::Touch(touch::Event::FingerPressed { position, .. }) => Some(*position),
            _ => None,
        };
        if let Some(pos) = press_pos {
            if toggle.contains(pos) {
                let shown = self.menu_visible(tree.state.downcast_ref::<State>());
                let selected = self.selected_index();
                if shown {
                    tree.state.downcast_mut::<State>().close();
                } else if !self.options.is_empty() {
                    let focused = focus_input(
                        &mut self.input,
                        &mut tree.children[0],
                        input_layout,
                        renderer,
                    );
                    let state = tree.state.downcast_mut::<State>();
                    state.input_focused = focused;
                    state.open_all(self.options.len(), selected);
                }
                shell.request_redraw();
                shell.capture_event();
                return;
            }
            if input_layout.bounds().contains(pos) {
                self.input.update(
                    &mut tree.children[0],
                    event,
                    input_layout,
                    cursor,
                    renderer,
                    clipboard,
                    shell,
                    viewport,
                );
                let focused = probe_focus(
                    &mut self.input,
                    &mut tree.children[0],
                    input_layout,
                    renderer,
                );
                let shown = self.menu_visible(tree.state.downcast_ref::<State>());
                let state = tree.state.downcast_mut::<State>();
                state.input_focused = focused;
                if !shown && !self.options.is_empty() {
                    state.open_unhighlighted();
                    shell.request_redraw();
                }
                return;
            }
            let state = tree.state.downcast_mut::<State>();
            if state.is_open {
                state.close();
                shell.request_redraw();
            }
            self.input.update(
                &mut tree.children[0],
                event,
                input_layout,
                cursor,
                renderer,
                clipboard,
                shell,
                viewport,
            );
            let focused = probe_focus(
                &mut self.input,
                &mut tree.children[0],
                input_layout,
                renderer,
            );
            tree.state.downcast_mut::<State>().input_focused = focused;
            return;
        }

        if matches!(event, Event::Mouse(mouse::Event::ButtonPressed(_))) {
            let state = tree.state.downcast_mut::<State>();
            if state.is_open {
                state.close();
                shell.request_redraw();
            }
        }

        if let Event::Keyboard(keyboard::Event::KeyPressed {
            key,
            modifiers,
            repeat,
            ..
        }) = event
            && modifiers.is_empty()
            && !repeat
            && !self.options.is_empty()
            && !self.menu_visible(tree.state.downcast_ref::<State>())
            && matches!(
                key,
                keyboard::Key::Named(
                    keyboard::key::Named::ArrowDown | keyboard::key::Named::ArrowUp
                )
            )
            && probe_focus(
                &mut self.input,
                &mut tree.children[0],
                input_layout,
                renderer,
            )
        {
            let selected = self.selected_index();
            let state = tree.state.downcast_mut::<State>();
            state.input_focused = true;
            state.open_all(self.options.len(), selected);
            shell.request_redraw();
            shell.capture_event();
            return;
        }

        self.input.update(
            &mut tree.children[0],
            event,
            input_layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        let focused = probe_focus(
            &mut self.input,
            &mut tree.children[0],
            input_layout,
            renderer,
        );
        tree.state.downcast_mut::<State>().input_focused = focused;
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        let toggle = toggle_bounds(layout.bounds());
        if !self.options.is_empty() && cursor.is_over(toggle) {
            return mouse::Interaction::Pointer;
        }
        let input_layout = layout.children().next().expect("combobox input layout");
        self.input
            .mouse_interaction(&tree.children[0], input_layout, cursor, viewport, renderer)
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
        let state = tree.state.downcast_ref::<State>();
        let input_layout = layout.children().next().expect("combobox input layout");
        self.input.draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            input_layout,
            cursor,
            viewport,
        );

        let shown = self.menu_visible(state);
        let toggle = toggle_bounds(layout.bounds());
        let hovered = cursor.is_over(toggle);
        let disabled = self.options.is_empty();
        let on: Color = theme.current_container().on.into();
        let background = if disabled {
            button::disabled_fill(theme)
        } else {
            button::secondary_fill(theme, hovered, shown)
        };
        renderer.fill_quad(
            renderer::Quad {
                bounds: toggle,
                border: Border {
                    radius: design::RADIUS_S.into(),
                    ..Border::default()
                },
                shadow: Shadow::default(),
                snap: true,
            },
            background,
        );
        let chevron_bounds = Rectangle {
            x: toggle.center_x() - TRIGGER_CHEVRON_SIZE / 2.0,
            y: toggle.center_y() - TRIGGER_CHEVRON_SIZE / 2.0,
            width: TRIGGER_CHEVRON_SIZE,
            height: TRIGGER_CHEVRON_SIZE,
        };
        let chevron_color = if disabled {
            design::disabled_color(theme)
        } else if hovered || shown {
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
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        let (is_open, filtering) = {
            let state = tree.state.downcast_mut::<State>();
            if state.raised.take() {
                state.close();
            }
            (state.is_open, state.filtering)
        };
        let visible = if is_open {
            self.visible_indices(filtering)
        } else {
            Vec::new()
        };
        if !is_open || visible.is_empty() {
            let input_layout = layout.children().next().expect("combobox input layout");
            return self.input.overlay(
                &mut tree.children[0],
                input_layout,
                renderer,
                viewport,
                translation,
            );
        }
        let selected_opt = self.selected_index();
        let selected = selected_opt.and_then(|opt| visible.iter().position(|&idx| idx == opt));
        let state = tree.state.downcast_mut::<State>();
        state.translation = translation;
        let trigger = layout.bounds() + translation;
        let input_bounds = layout
            .children()
            .next()
            .expect("combobox input layout")
            .bounds()
            + translation;
        let toggle_rect = toggle_bounds(layout.bounds()) + translation;
        let count = visible.len();
        let content_height = count as f32 * MENU_ROW_HEIGHT + (count - 1) as f32 * MENU_ROW_GAP;
        let scrollbar_reserve = if content_height > MENU_MAX_HEIGHT - design::POPOVER_INSET * 2.0 {
            design::SCROLLBAR_GUTTER
        } else {
            0.0
        };
        let menu_width = trigger.width.max(
            design::POPOVER_INSET * 2.0
                + MENU_ROW_PAD_X * 2.0
                + state.max_option_width
                + MENU_CHECK_GAP
                + MENU_CHECK_SIZE
                + scrollbar_reserve,
        );
        Some(overlay::Element::new(Box::new(MenuOverlay {
            state,
            options: &self.options,
            visible,
            selected,
            on_select: self.on_select.as_ref(),
            trigger,
            input_bounds,
            toggle_bounds: toggle_rect,
            menu_width,
            text_size: self.text_size,
        })))
    }

    fn a11y_nodes(&self, layout: Layout<'_>, tree: &Tree, cursor: mouse::Cursor) -> A11yTree {
        let state = tree.state.downcast_ref::<State>();
        let input_layout = layout
            .children()
            .next()
            .expect("combobox input layout")
            .with_virtual_offset(layout.virtual_offset());
        let field_tree = self
            .input
            .a11y_nodes(input_layout, &tree.children[0], cursor);
        let rect = |bounds: Rectangle| {
            Rect::new(
                f64::from(bounds.x),
                f64::from(bounds.y),
                f64::from(bounds.x + bounds.width),
                f64::from(bounds.y + bounds.height),
            )
        };
        let visible = self.visible_indices(state.filtering);
        let shown = state.is_open && !visible.is_empty();
        let toggle = toggle_bounds(layout.bounds()) - layout.virtual_offset();
        let mut toggle_node = Node::new(Role::Button);
        toggle_node.set_label(format!("Choose {}", self.name));
        toggle_node.set_expanded(shown);
        toggle_node.set_bounds(rect(toggle));
        if self.options.is_empty() {
            toggle_node.set_disabled();
        } else {
            toggle_node.add_action(Action::Click);
        }
        if !shown {
            return A11yTree::join(
                [
                    field_tree,
                    A11yTree::leaf(toggle_node, state.toggle_id.clone()),
                ]
                .into_iter(),
            );
        }
        let selected_opt = self.selected_index();
        let mut ids = state.option_ids.borrow_mut();
        ids.resize_with(visible.len(), Id::unique);
        let inner = inner_rect(state.menu);
        let options = A11yTree::join(visible.iter().zip(ids.iter()).enumerate().map(
            |(row_idx, (&opt_idx, id))| {
                let mut row = Node::new(Role::ListBoxOption);
                row.set_label(self.options[opt_idx].label.as_str());
                row.set_selected(selected_opt == Some(opt_idx));
                row.set_position_in_set(row_idx);
                row.set_size_of_set(visible.len());
                row.add_action(Action::Click);
                let y =
                    inner.y + row_idx as f32 * (MENU_ROW_HEIGHT + MENU_ROW_GAP) - state.scroll_y;
                row.set_bounds(rect(Rectangle::new(
                    Point::new(inner.x, y),
                    Size::new(inner.width, MENU_ROW_HEIGHT),
                )));
                A11yTree::leaf(row, id.clone())
            },
        ));
        let mut list = Node::new(Role::ListBox);
        list.set_label(self.name.as_ref());
        list.set_bounds(rect(state.menu));
        if let Some(active) = state.highlighted.and_then(|index| ids.get(index)) {
            list.set_active_descendant(A11yId::from(active.clone()).into());
        }
        let mut popup =
            A11yTree::node_with_child_tree(A11yNode::new(list, state.list_id.clone()), options);
        place(
            &mut popup,
            state.translation + layout.virtual_offset(),
            None,
        );
        toggle_node.set_controls(vec![A11yId::from(state.list_id.clone()).into()]);
        A11yTree::join(
            [
                field_tree,
                A11yTree::leaf(toggle_node, state.toggle_id.clone()),
                popup,
            ]
            .into_iter(),
        )
    }
}

struct MenuOverlay<'a, Message> {
    state: &'a mut State,
    options: &'a [ComboboxOption],
    visible: Vec<usize>,
    selected: Option<usize>,
    on_select: &'a dyn Fn(String) -> Message,
    trigger: Rectangle,
    input_bounds: Rectangle,
    toggle_bounds: Rectangle,
    menu_width: f32,
    text_size: f32,
}

impl<Message> MenuOverlay<'_, Message> {
    fn content_height(&self) -> f32 {
        let count = self.visible.len();
        if count == 0 {
            return 0.0;
        }
        count as f32 * MENU_ROW_HEIGHT + (count - 1) as f32 * MENU_ROW_GAP
    }

    fn is_scrollable(&self, inner_height: f32) -> bool {
        self.content_height() > inner_height + 0.5
    }

    fn row_width(&self, inner: Rectangle) -> f32 {
        if self.is_scrollable(inner.height) {
            (inner.width - design::SCROLLBAR_GUTTER).max(0.0)
        } else {
            inner.width
        }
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
        if index < self.visible.len() && within_row <= MENU_ROW_HEIGHT {
            Some(index)
        } else {
            None
        }
    }
}

impl<Message: Clone> overlay::Overlay<Message, Theme, Renderer> for MenuOverlay<'_, Message> {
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
            if let Some(index) = self.state.highlighted.or(self.selected) {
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

        match event {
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
                    if let Some(row_idx) = self.row_at(bounds, pos) {
                        let chosen = self.options[self.visible[row_idx]].value.clone();
                        self.state.last_value = chosen.clone();
                        self.state.close();
                        shell.publish((self.on_select)(chosen));
                        shell.request_redraw();
                        shell.capture_event();
                        return;
                    }
                    if bounds.contains(pos) {
                        shell.capture_event();
                        return;
                    }
                    if self.input_bounds.contains(pos) {
                        // Keep the menu open while editing or placing the cursor
                        // inside the text input.
                        return;
                    }
                    self.state.close();
                    shell.request_redraw();
                    if self.toggle_bounds.contains(pos) {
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
                if !modifiers.is_empty() {
                    return;
                }
                match key {
                    keyboard::Key::Named(Named::Escape) => {
                        rest_menu_key(event);
                        self.state.close();
                        shell.request_redraw();
                        shell.capture_event();
                    }
                    keyboard::Key::Named(Named::Enter) => {
                        if !repeat
                            && let Some(row_idx) =
                                self.state.highlighted.filter(|&i| i < self.visible.len())
                        {
                            rest_menu_key(event);
                            let chosen = self.options[self.visible[row_idx]].value.clone();
                            self.state.last_value = chosen.clone();
                            self.state.close();
                            shell.publish((self.on_select)(chosen));
                            shell.request_redraw();
                            shell.capture_event();
                        } else if !repeat {
                            // No suggestion highlighted: close the menu and let
                            // the text input submit the typed value as-is.
                            self.state.close();
                            shell.request_redraw();
                        }
                    }
                    keyboard::Key::Named(Named::ArrowDown) => {
                        let last = self.visible.len().saturating_sub(1);
                        let next = match self.state.highlighted {
                            Some(i) => (i + 1).min(last),
                            None if !self.state.filtering => {
                                self.selected.map_or(0, |selected| (selected + 1).min(last))
                            }
                            None => 0,
                        };
                        self.state.highlighted = Some(next);
                        self.state.ensure_visible(next, inner.height);
                        shell.request_redraw();
                        shell.capture_event();
                    }
                    keyboard::Key::Named(Named::ArrowUp) => {
                        let last = self.visible.len().saturating_sub(1);
                        let next = match self.state.highlighted {
                            Some(i) => i.saturating_sub(1),
                            None if !self.state.filtering => self
                                .selected
                                .map_or(last, |selected| selected.saturating_sub(1)),
                            None => last,
                        };
                        self.state.highlighted = Some(next);
                        self.state.ensure_visible(next, inner.height);
                        shell.request_redraw();
                        shell.capture_event();
                    }
                    _ => {}
                }
            }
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

        let content_height = self.content_height();
        let scrollable = self.is_scrollable(inner.height);
        let row_width = self.row_width(inner);
        let high_contrast = theme.cosmic().is_high_contrast;

        let pitch = MENU_ROW_HEIGHT + MENU_ROW_GAP;
        renderer.with_layer(inner, |renderer| {
            for (row_idx, &opt_idx) in self.visible.iter().enumerate() {
                let row_y = inner.y + row_idx as f32 * pitch - self.state.scroll_y;
                if row_y + MENU_ROW_HEIGHT < inner.y || row_y > inner.y + inner.height {
                    continue;
                }
                let row = Rectangle {
                    x: inner.x,
                    y: row_y,
                    width: row_width,
                    height: MENU_ROW_HEIGHT,
                };
                let is_selected = self.selected == Some(row_idx);
                let is_highlighted = self.state.highlighted == Some(row_idx);

                let fill = match (is_selected, is_highlighted) {
                    (true, true) => Some(design::selected_option_hover_fill(theme)),
                    (true, false) => Some(design::selected_option_fill(theme)),
                    (false, true) => Some(design::option_hover_fill(theme)),
                    (false, false) => None,
                };
                if let Some(fill) = fill {
                    let border = if is_highlighted && high_contrast {
                        Border {
                            color: design::accent_color(theme),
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
                        fill,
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

                let text_width = (check_x - MENU_CHECK_GAP - (row.x + MENU_ROW_PAD_X)).max(0.0);
                text::Renderer::fill_text(
                    renderer,
                    Text {
                        content: self.options[opt_idx].label.clone(),
                        bounds: Size::new(text_width, design::LINE_BODY),
                        size: Pixels(self.text_size),
                        line_height: text::LineHeight::Absolute(Pixels(design::LINE_BODY)),
                        font: if is_selected {
                            design::heading_font()
                        } else {
                            cosmic::font::default()
                        },
                        align_x: text::Alignment::Left,
                        align_y: alignment::Vertical::Center,
                        shaping: text::Shaping::Advanced,
                        wrapping: text::Wrapping::None,
                        ellipsize: text::Ellipsize::End(text::EllipsizeHeightLimit::Lines(1)),
                    },
                    Point::new(row.x + MENU_ROW_PAD_X, row.center_y()),
                    on,
                    inner,
                );
            }

            if scrollable {
                let thumb_w = 4.0;
                let track_h = inner.height;
                let visible_ratio = (track_h / content_height).clamp(0.0, 1.0);
                let thumb_h = (track_h * visible_ratio).clamp(24.0, track_h);
                let max_scroll = (content_height - track_h).max(1.0);
                let progress = (self.state.scroll_y / max_scroll).clamp(0.0, 1.0);
                let thumb_y = inner.y + progress * (track_h - thumb_h);
                let thumb_x = inner.x + inner.width - thumb_w - 2.0;
                renderer.fill_quad(
                    renderer::Quad {
                        bounds: Rectangle {
                            x: thumb_x,
                            y: thumb_y,
                            width: thumb_w,
                            height: thumb_h,
                        },
                        border: Border {
                            radius: (thumb_w / 2.0).into(),
                            ..Default::default()
                        },
                        shadow: Shadow::default(),
                        snap: true,
                    },
                    design::ink_tint(theme, if theme.cosmic().is_dark { 0.24 } else { 0.22 }),
                );
            }
        });
    }
}

impl<'a, Message: Clone + 'static> From<Combobox<'a, Message>> for Element<'a, Message> {
    fn from(combobox: Combobox<'a, Message>) -> Self {
        Element::new(combobox)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_controls::accessibility_probe::headless_renderer;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum EventMsg {
        Input(String),
        Select(String),
    }

    fn font_options() -> Vec<ComboboxOption> {
        vec![
            ComboboxOption::new("System monospace", ""),
            ComboboxOption::new("DejaVu Sans Mono", "DejaVu Sans Mono"),
            ComboboxOption::new("Fira Code", "Fira Code"),
            ComboboxOption::new("JetBrains Mono", "JetBrains Mono"),
        ]
    }

    fn key_press(key: keyboard::Key) -> Event {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        })
    }

    #[test]
    fn chevron_opens_full_list_and_clicking_a_row_selects_it() {
        let renderer = headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 400.0));
        let mut element: Element<'_, EventMsg> = combobox(
            "Font",
            "System monospace",
            "Fira Code",
            font_options(),
            EventMsg::Input,
            EventMsg::Select,
        )
        .into();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        assert_eq!(node.size().height, design::DENSE_ROW_HEIGHT);

        let toggle = toggle_bounds(node.bounds());
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Layout::new(&node),
            mouse::Cursor::Available(toggle.center()),
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        assert!(messages.is_empty());

        let mut overlay = element
            .as_widget_mut()
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &viewport,
                Vector::ZERO,
            )
            .expect("chevron click opens menu");
        let menu_node = overlay.as_overlay_mut().layout(&renderer, viewport.size());
        // Click row 3 ("JetBrains Mono").
        let row3_center = Point::new(
            menu_node.bounds().center_x(),
            menu_node.bounds().y
                + design::POPOVER_INSET
                + 3.0 * (MENU_ROW_HEIGHT + MENU_ROW_GAP)
                + MENU_ROW_HEIGHT / 2.0,
        );
        overlay.as_overlay_mut().update(
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Layout::new(&menu_node),
            mouse::Cursor::Available(row3_center),
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
        );
        assert_eq!(messages, vec![EventMsg::Select("JetBrains Mono".into())]);
        drop(overlay);
        assert!(!tree.state.downcast_ref::<State>().is_open);
    }

    #[test]
    fn typing_filters_options_and_space_is_not_captured_by_menu() {
        let renderer = headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 400.0));
        let build = |value: &str| -> Element<'_, EventMsg> {
            combobox(
                "Font",
                "System monospace",
                value.to_owned(),
                font_options(),
                EventMsg::Input,
                EventMsg::Select,
            )
            .into()
        };
        let mut element = build("");
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        // Click input to focus it.
        let input_center = node.children()[0].bounds().center();
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Layout::new(&node),
            mouse::Cursor::Available(input_center),
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut Shell::new(&mut Vec::new()),
            &viewport,
        );
        assert!(tree.state.downcast_ref::<State>().input_focused);

        // Simulate draft changing to "fira" while input is focused.
        let mut filtered = build("fira");
        tree.diff(filtered.as_widget_mut());
        let node = filtered.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let state = tree.state.downcast_ref::<State>();
        assert!(state.is_open && state.filtering);
        assert_eq!(state.highlighted, None);

        // Space passes through to the text input rather than selecting a row.
        let mut messages = Vec::new();
        {
            let mut overlay = filtered
                .as_widget_mut()
                .overlay(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &viewport,
                    Vector::ZERO,
                )
                .expect("matching option keeps menu open");
            let menu_node = overlay.as_overlay_mut().layout(&renderer, viewport.size());
            let mut shell = Shell::new(&mut messages);
            overlay.as_overlay_mut().update(
                &key_press(keyboard::Key::Character(" ".into())),
                Layout::new(&menu_node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut shell,
            );
            assert!(!shell.is_event_captured());
            assert!(messages.is_empty());

            // ArrowDown highlights the sole match ("Fira Code"), Enter picks it.
            overlay.as_overlay_mut().update(
                &key_press(keyboard::Key::Named(keyboard::key::Named::ArrowDown)),
                Layout::new(&menu_node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
            );
            overlay.as_overlay_mut().update(
                &key_press(keyboard::Key::Named(keyboard::key::Named::Enter)),
                Layout::new(&menu_node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
            );
        }
        assert_eq!(messages, vec![EventMsg::Select("Fira Code".into())]);
        assert!(!tree.state.downcast_ref::<State>().is_open);
    }

    #[test]
    fn non_matching_custom_value_hides_empty_menu_and_preserves_a11y_value() {
        let renderer = headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 400.0));
        let mut element: Element<'_, EventMsg> = combobox(
            "Font",
            "System monospace",
            "Custom Mono",
            font_options(),
            EventMsg::Input,
            EventMsg::Select,
        )
        .into();
        let mut tree = Tree::new(element.as_widget());
        let state = tree.state.downcast_mut::<State>();
        state.is_open = true;
        state.filtering = true;
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        assert!(
            element
                .as_widget_mut()
                .overlay(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &viewport,
                    Vector::ZERO,
                )
                .is_none(),
            "no empty menu floats when no installed option matches"
        );
        let nodes =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let has_value = nodes.root().iter().chain(nodes.children()).any(|node| {
            node.node().label() == Some("Font") && node.node().value() == Some("Custom Mono")
        });
        assert!(has_value);
        let toggle_expanded = nodes
            .root()
            .iter()
            .chain(nodes.children())
            .find_map(|entry| {
                let entry = entry.node();
                if entry.label() == Some("Choose Font") {
                    entry.is_expanded()
                } else {
                    None
                }
            });
        assert_eq!(toggle_expanded, Some(false));
    }

    #[test]
    fn typing_non_matching_value_closes_menu_so_one_chevron_click_opens_full_list() {
        let renderer = headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 400.0));
        let build = |value: &str| -> Element<'_, EventMsg> {
            combobox(
                "Font",
                "System monospace",
                value.to_owned(),
                font_options(),
                EventMsg::Input,
                EventMsg::Select,
            )
            .into()
        };
        let mut element = build("");
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        // Click input to focus it and open the menu.
        let input_center = node.children()[0].bounds().center();
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Layout::new(&node),
            mouse::Cursor::Available(input_center),
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut Shell::new(&mut Vec::new()),
            &viewport,
        );
        assert!(tree.state.downcast_ref::<State>().is_open);

        // Typing a non-matching custom font closes the menu cleanly in diff.
        let mut custom = build("UnknownMono");
        tree.diff(custom.as_widget_mut());
        let node = custom.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        assert!(
            !tree.state.downcast_ref::<State>().is_open,
            "empty filtered list must not leave state.is_open true"
        );
        assert!(
            custom
                .as_widget_mut()
                .overlay(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &viewport,
                    Vector::ZERO,
                )
                .is_none()
        );
        let nodes =
            custom
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let expanded = nodes
            .root()
            .iter()
            .chain(nodes.children())
            .find_map(|entry| {
                let entry = entry.node();
                if entry.label() == Some("Choose Font") {
                    entry.is_expanded()
                } else {
                    None
                }
            });
        assert_eq!(expanded, Some(false));

        // One single chevron click opens the full unfiltered list and focuses
        // the input so further typing filters immediately.
        let toggle = toggle_bounds(node.bounds());
        let mut messages = Vec::new();
        custom.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Layout::new(&node),
            mouse::Cursor::Available(toggle.center()),
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        assert!(tree.state.downcast_ref::<State>().is_open);
        assert!(tree.state.downcast_ref::<State>().input_focused);
        assert!(
            custom
                .as_widget_mut()
                .overlay(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &viewport,
                    Vector::ZERO,
                )
                .is_some(),
            "one chevron click must open the full list"
        );
    }

    #[test]
    fn a11y_nodes_propagate_virtual_offset_to_input_and_toggle() {
        let renderer = headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 400.0));
        let mut element: Element<'_, EventMsg> = combobox(
            "Font",
            "System monospace",
            "Fira Code",
            font_options(),
            EventMsg::Input,
            EventMsg::Select,
        )
        .into();
        let mut tree = Tree::new(element.as_widget());
        let node = element
            .as_widget_mut()
            .layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, viewport.size()),
            )
            .move_to(Point::new(20.0, 100.0));
        let offset = Vector::new(0.0, 40.0);
        let nodes = element.as_widget().a11y_nodes(
            Layout::new(&node).with_virtual_offset(offset),
            &tree,
            mouse::Cursor::Unavailable,
        );
        for label in ["Font", "Choose Font"] {
            let bounds = nodes
                .root()
                .iter()
                .chain(nodes.children())
                .find_map(|entry| {
                    let entry = entry.node();
                    if entry.label() == Some(label) {
                        entry.bounds()
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| panic!("missing a11y node {label:?}"));
            assert!(
                (bounds.y0 - 60.0).abs() < 0.5,
                "{label} y0 should subtract virtual_offset (100 - 40 = 60), got {bounds:?}"
            );
        }
    }

    #[test]
    fn arrow_down_from_unfiltered_unhighlighted_menu_starts_from_selected_option() {
        let renderer = headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 400.0));
        let mut element: Element<'_, EventMsg> = combobox(
            "Font",
            "System monospace",
            "Fira Code",
            font_options(),
            EventMsg::Input,
            EventMsg::Select,
        )
        .into();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        // Click input -> opens unfiltered with highlighted = None, selected = Some(2).
        let input_center = node.children()[0].bounds().center();
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Layout::new(&node),
            mouse::Cursor::Available(input_center),
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut Shell::new(&mut Vec::new()),
            &viewport,
        );
        assert_eq!(tree.state.downcast_ref::<State>().highlighted, None);

        let mut messages = Vec::new();
        {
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
            overlay.as_overlay_mut().update(
                &key_press(keyboard::Key::Named(keyboard::key::Named::ArrowDown)),
                Layout::new(&menu_node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
            );
            overlay.as_overlay_mut().update(
                &key_press(keyboard::Key::Named(keyboard::key::Named::Enter)),
                Layout::new(&menu_node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
            );
        }
        assert_eq!(messages, vec![EventMsg::Select("JetBrains Mono".into())]);
    }
}
