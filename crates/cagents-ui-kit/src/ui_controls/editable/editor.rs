//! Form editors use the same native editor for ordinary interaction. Absolute
//! assistive selections go through an explicit app callback, never synthesized
//! key or pointer events.
use super::*;
use cosmic::iced::{advanced::text::highlighter::PlainText, widget::text_editor};
use std::cell::RefCell;
use std::sync::Arc;

pub struct TextEditor<'a, Message> {
    inner: cosmic::iced::widget::TextEditor<'a, PlainText, Message, Theme, Renderer>,
    content: &'a text_editor::Content<Renderer>,
    name: Cow<'a, str>,
    id: Option<Id>,
    on_action: Option<Rc<dyn Fn(text_editor::Action) -> Message + 'a>>,
    on_cursor: Option<Rc<dyn Fn(text_editor::Cursor) -> Message + 'a>>,
    custom_key_binding:
        Option<Rc<dyn Fn(text_editor::KeyPress) -> Option<text_editor::Binding<Message>> + 'a>>,
    read_only: bool,
    padding: Padding,
    padding_fade: Option<PaddingFade<'a>>,
    suggestions: Option<Combobox>,
    text_size: Option<f32>,
    chips: Vec<InlineChip<'a, Message>>,
}
/// Something drawn in the text in place of a token, such as an image's
/// `[Image N]` reference: the token's text is laid out as one atomic box as
/// wide as the chip, and the chip, a widget of its own, stands over it. The
/// text stays as written, to be selected, copied, edited and sent; the chip
/// takes the pointer and its own keyboard stop.
pub struct InlineChip<'a, Message> {
    /// The text the chip stands for.
    pub token: String,
    /// Optional label announced in the editor's accessible line text in place
    /// of `token`, so assistive tools read the chip's label rather than the
    /// raw underlying token.
    pub label: Option<String>,
    /// How wide the chip is, which its box takes in the line.
    pub width: f32,
    /// The chip, laid out within `width` and the line's height, and centred
    /// in its box.
    pub element: Element<'a, Message>,
}
/// Room on each side of a chip, inside its box, so the caret beside it and
/// the glyphs around it never touch it.
const CHIP_MARGIN: f32 = 1.0;
/// Text scrolled into the editor's vertical padding, and the surface it fades
/// into there. See [`TextEditor::fade_into_padding`].
struct PaddingFade<'a> {
    above: f32,
    below: f32,
    /// The surface a transparent editor is drawn on, or `None` for the
    /// editor's own background.
    surface: Option<Box<dyn Fn(&Theme) -> cosmic::iced::Color + 'a>>,
    /// The opaque surface under the editor's own translucent background.
    ground: fn(&Theme) -> cosmic::iced::Color,
}
struct EditorState {
    identity: State,
    lines: RefCell<Vec<Id>>,
    /// The focus this editor let go when it became disabled, which it takes
    /// back once it is enabled again unless the person has moved on since.
    lent_focus: Cell<bool>,
    /// Which chip each child tree after the editor's belongs to: its token
    /// and which occurrence of that token it is, so that a chip keeps its
    /// own hover and focus when another before it goes.
    chips: Vec<(String, usize)>,
}

/// Each chip's token and which occurrence of that token it is.
fn chip_keys<Message>(chips: &[InlineChip<'_, Message>]) -> Vec<(String, usize)> {
    let mut seen: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    chips
        .iter()
        .map(|chip| {
            let occurrence = seen.entry(chip.token.as_str()).or_default();
            *occurrence += 1;
            (chip.token.clone(), *occurrence - 1)
        })
        .collect()
}
impl<'a, Message: Clone + 'static> TextEditor<'a, Message> {
    pub fn new(name: impl Into<Cow<'a, str>>, content: &'a text_editor::Content<Renderer>) -> Self {
        Self {
            // Chips are set with the editor that shows them, so the boxes
            // of chips no longer given go with them.
            inner: cosmic::iced::widget::text_editor(content)
                .font(crate::design::interface_font())
                .inline_boxes(Arc::from([])),
            content,
            name: name.into(),
            id: None,
            on_action: None,
            on_cursor: None,
            custom_key_binding: None,
            read_only: false,
            // The native editor's own default.
            padding: Padding::new(5.0),
            padding_fade: None,
            suggestions: None,
            text_size: None,
            chips: Vec::new(),
        }
    }
    /// An editor that keeps keyboard focus while its keys move a highlight
    /// through the suggestions in `listbox`, as a composer's completions
    /// do: it names `active`, the highlighted suggestion's control, as its
    /// active descendant, so a screen reader announces each suggestion the
    /// highlight moves to. It stays a text field rather than a combo box,
    /// since what it edits is the text, not a choice among the suggestions.
    /// See [`super::listbox`].
    pub fn suggestions(mut self, listbox: Id, active: Option<Id>) -> Self {
        self.suggestions = Some(Combobox {
            listbox,
            active,
            expanded: true,
        });
        self
    }
    pub fn id(mut self, id: Id) -> Self {
        self.inner = self.inner.id(id.clone());
        self.id = Some(id);
        self
    }
    pub fn on_action(mut self, callback: impl Fn(text_editor::Action) -> Message + 'a) -> Self {
        let callback: Rc<dyn Fn(text_editor::Action) -> Message + 'a> = Rc::new(callback);
        let action = callback.clone();
        self.inner = self.inner.on_action(move |value| action(value));
        self.on_action = Some(callback);
        self
    }
    /// Text that can be scrolled, selected and copied but not changed. The
    /// caller's `on_action` still receives the editor's actions, and must
    /// perform only those that are not edits; assistive technology is told
    /// the text is read-only and offered no way to replace it.
    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self.install_key_binding();
        self
    }

    fn install_key_binding(&mut self) {
        let read_only = self.read_only;
        let custom = self.custom_key_binding.clone();
        self.inner = std::mem::replace(
            &mut self.inner,
            cosmic::iced::widget::text_editor(self.content),
        )
        .key_binding(move |press| {
            if !matches!(press.status, text_editor::Status::Focused { .. }) {
                return None;
            }
            let binding = match &custom {
                Some(binding) => binding(press),
                None => text_editor::Binding::from_key_press(press),
            }?;
            if read_only && binding.is_edit() {
                // Capture typing/editing keys without emitting actions or changing selection.
                Some(text_editor::Binding::Sequence(Vec::new()))
            } else {
                Some(binding)
            }
        });
    }
    pub fn on_cursor(mut self, callback: impl Fn(text_editor::Cursor) -> Message + 'a) -> Self {
        self.on_cursor = Some(Rc::new(callback));
        self
    }
    pub fn placeholder(
        mut self,
        placeholder: impl cosmic::iced::advanced::text::IntoFragment<'a>,
    ) -> Self {
        self.inner = self.inner.placeholder(placeholder);
        self
    }
    pub fn height(mut self, height: impl Into<Length>) -> Self {
        self.inner = self.inner.height(height);
        self
    }
    pub fn min_height(mut self, height: impl Into<Pixels>) -> Self {
        self.inner = self.inner.min_height(height);
        self
    }
    pub fn max_height(mut self, height: impl Into<Pixels>) -> Self {
        self.inner = self.inner.max_height(height);
        self
    }
    pub fn font(mut self, font: cosmic::iced::Font) -> Self {
        self.inner = self.inner.font(font);
        self
    }
    pub fn size(mut self, size: impl Into<Pixels>) -> Self {
        let size = size.into();
        self.text_size = Some(size.0);
        self.inner = self.inner.size(size);
        self
    }
    /// Draws `chips` in place of their tokens; see [`InlineChip`]. Each
    /// stands over one occurrence of its token, in order, so a token written
    /// twice takes two chips. An editor given chips has no other highlighter.
    pub fn inline_chips(mut self, chips: Vec<InlineChip<'a, Message>>) -> Self {
        // The box is in EM of the editor's text, which the composer sets;
        // iced's default otherwise.
        let size = self.text_size.unwrap_or(14.0);
        let mut tokens: Vec<(String, f32)> = Vec::new();
        for chip in &chips {
            if !tokens.iter().any(|(token, _)| *token == chip.token) {
                tokens.push((chip.token.clone(), (chip.width + 2.0 * CHIP_MARGIN) / size));
            }
        }
        self.inner = self.inner.inline_boxes(tokens.into());
        self.chips = chips;
        self
    }
    pub fn padding(mut self, padding: impl Into<Padding>) -> Self {
        self.padding = padding.into();
        self.inner = self.inner.padding(self.padding);
        self
    }
    /// Lets text scrolled past the top or the bottom of the text area carry
    /// on through the vertical padding to the editor's border, fading into
    /// the editor's own background there, rather than being cut off at the
    /// padding's inner edge.
    ///
    /// The fade takes the background of the editor's style in its current
    /// status, over the pane or what [`Self::on_surface`] names where it is
    /// translucent; a gradient gets no fade. An end
    /// with text past it fades across the padding and up to a line height
    /// into the text area, so the line at that edge shows that there is more
    /// at every scroll position. An end with nothing past it has no fade.
    /// The fade keeps off the middle half of the text area and, while the
    /// editor is focused, off the line being edited.
    /// The editor still scrolls, and reveals its caret, within the text area.
    ///
    /// The fade covers the text's columns, so it clears the border's
    /// rounded corners while the horizontal padding is at least the corner
    /// radius, as it is in each of the app's form fields.
    pub fn fade_into_padding(self) -> Self {
        self.fade(f32::INFINITY, f32::INFINITY, None)
    }
    /// Like [`Self::fade_into_padding`], for a transparent editor drawn on
    /// another surface: its text carries on `above` and `below` into the
    /// padding, such as to that surface's border, and fades into `fill`,
    /// the surface's opaque color.
    pub fn fade_into_surface(
        self,
        above: f32,
        below: f32,
        fill: impl Fn(&Theme) -> cosmic::iced::Color + 'a,
    ) -> Self {
        self.fade(above, below, Some(Box::new(fill)))
    }
    fn fade(
        mut self,
        above: f32,
        below: f32,
        surface: Option<Box<dyn Fn(&Theme) -> cosmic::iced::Color + 'a>>,
    ) -> Self {
        self.inner = self.inner.overscan(above, below);
        self.padding_fade = Some(PaddingFade {
            above,
            below,
            surface,
            ground: crate::design::base,
        });
        self
    }
    /// Names the opaque surface the editor stands on, such as a card's, for the
    /// fade of an editor whose own background is translucent. The pane's is
    /// taken otherwise.
    pub fn on_surface(mut self, ground: fn(&Theme) -> cosmic::iced::Color) -> Self {
        if let Some(fade) = &mut self.padding_fade {
            fade.ground = ground;
        }
        self
    }
    pub fn wrapping(mut self, wrapping: cosmic::iced::widget::text::Wrapping) -> Self {
        self.inner = self.inner.wrapping(wrapping);
        self
    }
    /// What a key does while this editor has the keyboard.
    ///
    /// The native editor asks for every key pressed in the window, whichever
    /// control has the keyboard, so an answer to one would send or close what
    /// is written here for a key meant elsewhere.
    pub fn key_binding(
        mut self,
        binding: impl Fn(text_editor::KeyPress) -> Option<text_editor::Binding<Message>> + 'a,
    ) -> Self {
        self.custom_key_binding = Some(Rc::new(binding));
        self.install_key_binding();
        self
    }
    pub fn style(
        mut self,
        style: impl Fn(&Theme, text_editor::Status) -> text_editor::Style + 'a,
    ) -> Self {
        self.inner = self.inner.style(style);
        self
    }
    pub fn class(mut self, class: impl Into<<Theme as text_editor::Catalog>::Class<'a>>) -> Self {
        self.inner = self.inner.class(class);
        self
    }
}
#[cfg(test)]
impl<Message: Clone + 'static> TextEditor<'_, Message> {
    /// The padding, the reach of the padding fade and whether it fades into
    /// the editor's own background, and the style the editor is drawn with
    /// in `theme` while active.
    pub(crate) fn padding_fade_for_test(
        &self,
        theme: &Theme,
    ) -> (Padding, Option<(f32, f32, bool)>, text_editor::Style) {
        (
            self.padding,
            self.padding_fade
                .as_ref()
                .map(|fade| (fade.above, fade.below, fade.surface.is_none())),
            self.inner.current_style(theme),
        )
    }
}
/// Where an editor with `padding`, `overscan` and a `border` this wide draws
/// its text, and how deep the fade at each end of that area is when the text
/// continues `overflow` past that end of the text area. The area and its
/// bands are the native editor's own (`overscan_bounds`), so the fade covers
/// what the editor drew there, in the text's columns, and stays off its
/// border; it clears rounded corners no wider than the horizontal padding.
///
/// An end the text continues past fades across its whole band and as far
/// again into the text area as the text continues, which the editor reports
/// up to a line height. So the line at that edge is visibly faded at any
/// scroll position, even when the band holds only the gap between lines,
/// while an end with nothing past it keeps its line crisp. As with a
/// scrolling strip's fades, less than half a pixel past an end counts as
/// nothing, so rounding never fades a line that is wholly in view.
///
/// The fade reaches no further into the text area than a quarter of its
/// height, so a short field keeps its middle crisp, and stops short of
/// `caret`, the line being edited in a focused editor, which stays legible
/// at the edge it was scrolled to. A caret scrolled out of view is ignored.
pub fn padding_fade_geometry(
    bounds: Rectangle,
    padding: Padding,
    overscan: (f32, f32),
    border: f32,
    overflow: (f32, f32),
    caret: Option<Rectangle>,
    scale_factor: f32,
) -> (Rectangle, (f32, f32)) {
    let text = bounds.shrink(padding);
    let drawn = text_editor::overscan_bounds(text, padding, overscan, border, scale_factor);
    let band = (
        text.y - drawn.y,
        (drawn.y + drawn.height) - (text.y + text.height),
    );
    let reach = text.height / 4.0;
    // A caret scrolled out of the text area is not where the user is
    // looking, and leaves the fade alone.
    let clear = caret
        .filter(|caret| caret.y < text.y + text.height && caret.y + caret.height > text.y)
        .map_or((reach, reach), |caret| {
            (
                caret.y - text.y,
                (text.y + text.height) - (caret.y + caret.height),
            )
        });
    let depth = |band: f32, overflow: f32, clear: f32| {
        if overflow > END_SLACK {
            band + overflow.min(reach).min(clear.max(0.0))
        } else {
            0.0
        }
    };
    (
        drawn,
        (
            depth(band.0, overflow.0, clear.0),
            depth(band.1, overflow.1, clear.1),
        ),
    )
}

fn byte_to_character(text: &str, byte: usize) -> usize {
    let mut offset = 0;
    character_lengths(text)
        .into_iter()
        .take_while(|length| {
            offset += usize::from(*length);
            offset <= byte
        })
        .count()
}
impl<Message: Clone + 'static> Widget<Message, Theme, Renderer> for TextEditor<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<EditorState>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(EditorState {
            identity: State::new(self.id.clone(), &self.name),
            lines: RefCell::default(),
            lent_focus: Cell::default(),
            chips: chip_keys(&self.chips),
        })
    }
    fn children(&self) -> Vec<Tree> {
        std::iter::once(Tree::new(
            &self.inner as &dyn Widget<Message, Theme, Renderer>,
        ))
        .chain(self.chips.iter().map(|chip| Tree::new(&chip.element)))
        .collect()
    }
    fn diff(&mut self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<EditorState>();
        let old = state.identity.id.clone();
        state.identity.bind(self.id.clone(), &self.name);
        if old != state.identity.id {
            state.lines.get_mut().clear();
        }
        self.inner.set_id(state.identity.id.clone());
        tree.children[0].diff(&mut self.inner as &mut dyn Widget<Message, Theme, Renderer>);
        let keys = chip_keys(&self.chips);
        let state = tree.state.downcast_mut::<EditorState>();
        if state.chips != keys {
            let old_keys = std::mem::replace(&mut state.chips, keys.clone());
            let mut old: std::collections::HashMap<_, _> =
                old_keys.into_iter().zip(tree.children.drain(1..)).collect();
            for (key, chip) in keys.iter().zip(&self.chips) {
                let child = old.remove(key).unwrap_or_else(|| Tree::new(&chip.element));
                tree.children.push(child);
            }
        }
        for (child, chip) in tree.children[1..].iter_mut().zip(&mut self.chips) {
            child.diff(chip.element.as_widget_mut());
        }
    }
    fn id(&self) -> Option<Id> {
        // Keep the native editor as the sole owner of its named runtime state.
        None
    }
    fn set_id(&mut self, id: Id) {
        self.inner.set_id(id.clone());
        self.id = Some(id);
    }
    fn size(&self) -> Size<Length> {
        Widget::size(&self.inner)
    }
    fn size_hint(&self) -> Size<Length> {
        Widget::size_hint(&self.inner)
    }
    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        rectangles: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.inner.drag_destinations(
            &tree.children[0],
            editor_layout(layout),
            renderer,
            rectangles,
        );
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.inner
            .set_id(tree.state.downcast_ref::<EditorState>().identity.id.clone());
        let editor = self.inner.layout(&mut tree.children[0], renderer, limits);
        let size = editor.size();
        let mut children = vec![editor];
        if !self.chips.is_empty() {
            // Each chip stands over the next drawn box of its token; one
            // whose box is not drawn, scrolled away, takes no room.
            let mut boxes: Vec<Option<(String, Rectangle)>> = self
                .content
                .inline_boxes()
                .into_iter()
                .map(|placed| {
                    let line = self.content.line(placed.line)?;
                    Some((line.text.get(placed.range)?.to_owned(), placed.bounds))
                })
                .collect();
            let origin = Vector::new(self.padding.left, self.padding.top);
            for (chip, tree) in self.chips.iter_mut().zip(&mut tree.children[1..]) {
                let placed = boxes.iter_mut().find_map(|placed| {
                    placed
                        .as_ref()
                        .is_some_and(|(token, _)| *token == chip.token)
                        .then(|| placed.take().map(|(_, bounds)| bounds))
                        .flatten()
                });
                children.push(match placed {
                    Some(bounds) => {
                        let node = chip.element.as_widget_mut().layout(
                            tree,
                            renderer,
                            &layout::Limits::new(Size::ZERO, Size::new(chip.width, bounds.height)),
                        );
                        let chip_size = node.size();
                        node.move_to(cosmic::iced::Point::new(
                            origin.x + bounds.x + (bounds.width - chip_size.width) / 2.0,
                            origin.y + bounds.y + (bounds.height - chip_size.height) / 2.0,
                        ))
                    }
                    None => layout::Node::new(Size::ZERO),
                });
            }
        }
        layout::Node::with_children(size, children)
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
        let editor = editor_layout(layout);
        self.inner.draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            editor,
            cursor,
            viewport,
        );
        if !self.chips.is_empty() {
            // Where the editor draws text: the text area and the overscan
            // bands its fade covers, so a chip scrolled into them goes as the
            // text around it does.
            let own = self.inner.current_style(theme);
            let text = layout.bounds().shrink(self.padding);
            let overscan = self
                .padding_fade
                .as_ref()
                .map_or((0.0, 0.0), |fade| (fade.above, fade.below));
            let drawn = text_editor::overscan_bounds(
                text,
                self.padding,
                overscan,
                own.border.width,
                style.scale_factor as f32,
            );
            if let Some(clip) = drawn.intersection(viewport) {
                // A layer above the editor's: within one layer, the
                // renderer draws text over quads and images.
                cosmic::iced::advanced::Renderer::with_layer(renderer, clip, |renderer| {
                    for ((chip, tree), layout) in self
                        .chips
                        .iter()
                        .zip(&tree.children[1..])
                        .zip(layout.children().skip(1))
                        .filter(|(_, layout)| placed(layout))
                    {
                        chip.element
                            .as_widget()
                            .draw(tree, renderer, theme, style, layout, cursor, &clip);
                    }
                });
            }
        }
        let Some(fade) = &self.padding_fade else {
            return;
        };
        let overflow = self.content.overflow();
        if overflow.0 <= 0.0 && overflow.1 <= 0.0 {
            return;
        }
        // The style the native editor was just drawn with.
        let own = self.inner.current_style(theme);
        let color = match (&fade.surface, own.background) {
            (Some(surface), _) => surface(theme),
            (None, cosmic::iced::Background::Color(color)) => {
                crate::design::mix((fade.ground)(theme), color, color.a)
            }
            (None, cosmic::iced::Background::Gradient(_)) => return,
        };
        let bounds = layout.bounds();
        let text = bounds.shrink(self.padding);
        // The line being edited, where the native editor draws its caret.
        let caret = tree.children[0]
            .state
            .downcast_ref::<text_editor::State<PlainText>>()
            .is_focused()
            .then(|| self.content.caret())
            .flatten()
            .map(|caret| caret + Vector::new(text.x, text.y));
        let (drawn, depth) = padding_fade_geometry(
            bounds,
            self.padding,
            (fade.above, fade.below),
            own.border.width,
            overflow,
            caret,
            style.scale_factor as f32,
        );
        cosmic::iced::advanced::Renderer::with_layer(renderer, drawn, |renderer| {
            crate::interaction::fade_vertical_edges(renderer, drawn, depth.0, depth.1, color);
        });
    }
    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        for ((chip, tree), layout) in self
            .chips
            .iter()
            .zip(&tree.children[1..])
            .zip(layout.children().skip(1))
            .filter(|(_, layout)| placed(layout))
        {
            let interaction = chip
                .element
                .as_widget()
                .mouse_interaction(tree, layout, cursor, viewport, renderer);
            if interaction != mouse::Interaction::None {
                return interaction;
            }
        }
        self.inner.mouse_interaction(
            &tree.children[0],
            editor_layout(layout),
            cursor,
            viewport,
            renderer,
        )
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        if self.on_action.is_some() {
            self.inner.operate(
                &mut tree.children[0],
                editor_layout(layout),
                renderer,
                operation,
            );
        } else {
            operation.focusable(
                self.id.as_ref(),
                editor_layout(layout).bounds(),
                &mut Lender {
                    editor: tree.children[0]
                        .state
                        .downcast_mut::<text_editor::State<PlainText>>(),
                    lent: &tree.state.downcast_ref::<EditorState>().lent_focus,
                },
            );
        }
        if !self.read_only {
            operation.custom(
                self.id.as_ref(),
                layout.bounds(),
                &mut crate::input_trace::EditorMarker,
            );
        }
        // The chips follow the text in the focus order, in the order the
        // caller gives them.
        for ((chip, tree), layout) in self
            .chips
            .iter_mut()
            .zip(&mut tree.children[1..])
            .zip(layout.children().skip(1))
            .filter(|(_, layout)| placed(layout))
        {
            chip.element
                .as_widget_mut()
                .operate(tree, layout, renderer, operation);
        }
        // A focus request reaches a disabled editor as any other; it takes
        // none.
        self.drop_focus_if_disabled(tree);
    }
    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        let mut layouts = layout.children();
        let editor = layouts.next().expect("the editor's layout");
        let (own, chips) = tree.children.split_at_mut(1);
        let mut overlays: Vec<_> = self
            .inner
            .overlay(&mut own[0], editor, renderer, viewport, translation)
            .into_iter()
            .collect();
        for ((chip, tree), layout) in self.chips.iter_mut().zip(chips).zip(layouts) {
            if !placed(&layout) {
                continue;
            }
            overlays.extend(chip.element.as_widget_mut().overlay(
                tree,
                layout,
                renderer,
                viewport,
                translation,
            ));
        }
        match overlays.len() {
            0 => None,
            1 => overlays.pop(),
            _ => Some(overlay::Group::with_children(overlays).overlay()),
        }
    }
    fn a11y_nodes(&self, layout: Layout<'_>, tree: &Tree, pointer: mouse::Cursor) -> A11yTree {
        let state = tree.state.downcast_ref::<EditorState>();
        let mut ids = state.lines.borrow_mut();
        ids.resize_with(self.content.line_count(), Id::unique);
        let mut node = Node::new(Role::MultilineTextInput);
        if let Some(Combobox {
            listbox, active, ..
        }) = &self.suggestions
        {
            node.set_controls(vec![A11yId::from(listbox.clone()).into()]);
            if let Some(active) = active {
                node.set_active_descendant(A11yId::from(active.clone()).into());
            }
        }
        node.set_label(self.name.as_ref());
        node.set_bounds(bounds(layout.bounds() - layout.virtual_offset()));
        if self.on_action.is_none() {
            node.set_read_only();
            node.set_disabled();
        } else if self.read_only {
            node.set_read_only();
            node.add_action(Action::Focus);
        } else {
            node.add_action(Action::Focus);
            node.add_action(Action::SetValue);
            node.add_action(Action::ReplaceSelectedText);
        }
        if self.on_action.is_some() && self.on_cursor.is_some() {
            node.add_action(Action::SetTextSelection);
        }
        let replacements = self.accessible_chip_replacements();
        let cursor = self.content.cursor();
        let convert = |position: text_editor::Position| -> Option<TextPosition> {
            let line = self.content.line(position.line)?;
            Some(TextPosition {
                node: A11yId::from(ids.get(position.line)?.clone()).into(),
                character_index: raw_byte_to_accessible_char(
                    &line.text,
                    position.column,
                    &replacements,
                ),
            })
        };
        if let (Some(anchor), Some(focus)) = (
            convert(cursor.selection.unwrap_or(cursor.position)),
            convert(cursor.position),
        ) {
            node.set_text_selection(TextSelection { anchor, focus });
        }
        let children = self
            .content
            .lines()
            .enumerate()
            .map(|(index, line)| {
                let mut run = Node::new(Role::TextRun);
                let (accessible, _) = accessible_line(&line.text, &replacements);
                let text = format!("{}{}", accessible, line.ending.as_str());
                run.set_character_lengths(character_lengths(&text));
                run.set_value(text);
                run.set_bounds(bounds(layout.bounds() - layout.virtual_offset()));
                A11yTree::leaf(run, ids[index].clone())
            })
            .collect::<Vec<_>>();
        let editor = A11yTree::node_with_child_tree(
            A11yNode::new(node, state.identity.id.clone()),
            A11yTree::join(children.into_iter()),
        );
        if self.chips.is_empty() {
            return editor;
        }
        // The chips follow the editor, in the order the caller gives them.
        let chips = self
            .chips
            .iter()
            .zip(&tree.children[1..])
            .zip(layout.children().skip(1))
            .filter(|(_, layout)| placed(layout))
            .map(|((chip, tree), layout)| {
                chip.element.as_widget().a11y_nodes(layout, tree, pointer)
            })
            .collect::<Vec<_>>();
        A11yTree::join(std::iter::once(editor).chain(chips))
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
        if let Event::A11y(id, request) = event {
            let state = tree.state.downcast_ref::<EditorState>();
            let ids = state.lines.borrow();
            if IdEq::eq(id, &state.identity.id) || ids.iter().any(|own| IdEq::eq(id, own)) {
                if let Some(action) = &self.on_action {
                    match (&request.action, &request.data) {
                        (Action::Focus, _) => {
                            use cosmic::iced::advanced::widget::operation::Focusable;
                            tree.children[0]
                                .state
                                .downcast_mut::<text_editor::State<PlainText>>()
                                .focus();
                        }
                        (
                            Action::SetTextSelection,
                            Some(ActionData::SetTextSelection(selection)),
                        ) => {
                            if let Some(callback) = &self.on_cursor {
                                let replacements = self.accessible_chip_replacements();
                                let convert =
                                    |position: TextPosition| -> Option<text_editor::Position> {
                                        let row = ids.iter().position(|id| {
                                            NodeId::from(A11yId::from(id.clone())) == position.node
                                        })?;
                                        let line = self.content.line(row)?;
                                        let column = accessible_char_to_raw_byte(
                                            &line.text,
                                            line.ending.as_str(),
                                            position.character_index,
                                            &replacements,
                                        )?;
                                        if column <= line.text.len() {
                                            Some(text_editor::Position { line: row, column })
                                        } else if row + 1 < ids.len() {
                                            Some(text_editor::Position {
                                                line: row + 1,
                                                column: 0,
                                            })
                                        } else {
                                            None
                                        }
                                    };
                                if let (Some(anchor), Some(focus)) =
                                    (convert(selection.anchor), convert(selection.focus))
                                {
                                    shell.publish(callback(text_editor::Cursor {
                                        position: focus,
                                        selection: (anchor != focus).then_some(anchor),
                                    }));
                                }
                            }
                        }
                        (Action::SetValue | Action::ReplaceSelectedText, _) if self.read_only => {}
                        (Action::SetValue, Some(ActionData::Value(value))) => {
                            shell.publish(action(text_editor::Action::SelectAll));
                            shell.publish(action(text_editor::Action::Edit(
                                text_editor::Edit::Paste(std::sync::Arc::new(value.to_string())),
                            )));
                            shell.invalidate_layout();
                        }
                        (Action::ReplaceSelectedText, Some(ActionData::Value(value))) => {
                            shell.publish(action(text_editor::Action::Edit(
                                text_editor::Edit::Paste(std::sync::Arc::new(value.to_string())),
                            )));
                            shell.invalidate_layout();
                        }
                        _ => {}
                    }
                }
                shell.capture_event();
                shell.request_redraw();
                return;
            }
        }
        if crate::input_trace::resizes_beside(event, layout.bounds(), cursor) {
            return;
        }
        // An editor that became disabled while focused, such as a message
        // box whose conversation stopped taking messages, lets the focus go:
        // the native editor would go on drawing a caret where typing does
        // nothing. It takes the focus back when it is enabled again, unless
        // the person clicked or tabbed elsewhere in the meantime.
        if self.drop_focus_if_disabled(tree) {
            shell.request_redraw();
        }
        let lent = &tree.state.downcast_ref::<EditorState>().lent_focus;
        if self.on_action.is_none() {
            let moved_on = match event {
                Event::Mouse(mouse::Event::ButtonPressed(_))
                | Event::Touch(cosmic::iced::touch::Event::FingerPressed { .. }) => {
                    !cursor.is_over(layout.bounds())
                }
                Event::Keyboard(cosmic::iced::keyboard::Event::KeyPressed { key, .. }) => {
                    *key == cosmic::iced::keyboard::Key::Named(
                        cosmic::iced::keyboard::key::Named::Tab,
                    )
                }
                _ => false,
            };
            if moved_on {
                lent.set(false);
            }
        } else if lent.replace(false) {
            use cosmic::iced::advanced::widget::operation::Focusable;
            tree.children[0]
                .state
                .downcast_mut::<text_editor::State<PlainText>>()
                .focus();
            shell.request_redraw();
        }
        // A chip takes what is pressed on it, and its own keys, before the
        // text under it would place the caret.
        let captured = shell.is_event_captured();
        for ((chip, tree), layout) in self
            .chips
            .iter_mut()
            .zip(&mut tree.children[1..])
            .zip(layout.children().skip(1))
            .filter(|(_, layout)| placed(layout))
        {
            chip.element.as_widget_mut().update(
                tree, event, layout, cursor, renderer, clipboard, shell, viewport,
            );
        }
        if !captured && shell.is_event_captured() {
            // A press on a chip opens it and leaves the keyboard in the
            // text, even when the keyboard was on that chip.
            let pressed = matches!(
                event,
                Event::Mouse(mouse::Event::ButtonPressed(_))
                    | Event::Touch(cosmic::iced::touch::Event::FingerPressed { .. })
            );
            if pressed && self.on_action.is_some() {
                use cosmic::iced::advanced::widget::operation::Focusable;
                let editor = tree.children[0]
                    .state
                    .downcast_mut::<text_editor::State<PlainText>>();
                if !editor.is_focused() {
                    editor.focus();
                    shell.request_redraw();
                }
            }
            return;
        }
        // The native editor takes every turn of the wheel over it. One it has
        // no more text for belongs to the page the editor is on.
        if let Event::Mouse(mouse::Event::WheelScrolled { delta }) = event {
            let (mouse::ScrollDelta::Lines { y, .. } | mouse::ScrollDelta::Pixels { y, .. }) =
                *delta;
            let (above, below) = self.content.overflow();
            let left = if y > 0.0 { above } else { below };
            if y == 0.0 || left <= END_SLACK {
                return;
            }
        }
        self.inner.update(
            &mut tree.children[0],
            event,
            editor_layout(layout),
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }
}

/// How far text may continue past an end and still count as wholly in view.
const END_SLACK: f32 = 0.5;

/// The native editor's layout, the first of the wrapper's.
fn editor_layout(layout: Layout<'_>) -> Layout<'_> {
    layout.children().next().expect("the editor's layout")
}

/// Whether a chip stands over a drawn box, rather than waiting, unplaced,
/// for its token to be scrolled into view.
fn placed(layout: &Layout<'_>) -> bool {
    let size = layout.bounds().size();
    size.width > 0.0 && size.height > 0.0
}

impl<Message> TextEditor<'_, Message> {
    fn accessible_chip_replacements(&self) -> Vec<(&str, &str)> {
        let mut replacements: Vec<(&str, &str)> = Vec::new();
        for chip in &self.chips {
            let Some(label) = chip.label.as_deref() else {
                continue;
            };
            if !chip.token.is_empty() && !replacements.iter().any(|(token, _)| *token == chip.token)
            {
                replacements.push((chip.token.as_str(), label));
            }
        }
        replacements
    }
}

/// Replaces inline chip tokens in `raw` with their accessible labels and
/// records the starting byte offset in `raw` for each accessible character
/// (plus a trailing `raw.len()` sentinel).
fn accessible_line(raw: &str, replacements: &[(&str, &str)]) -> (String, Vec<usize>) {
    if replacements.is_empty() || !replacements.iter().any(|(token, _)| raw.contains(token)) {
        return (raw.to_owned(), Vec::new());
    }
    let mut out = String::with_capacity(raw.len());
    let mut char_to_byte = Vec::with_capacity(raw.len() + 1);
    let mut byte = 0;
    while byte < raw.len() {
        let rest = &raw[byte..];
        if let Some((token, label)) = replacements
            .iter()
            .find(|(token, _)| rest.starts_with(*token))
        {
            for ch in label.chars() {
                out.push(ch);
                char_to_byte.push(byte);
            }
            byte += token.len();
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            char_to_byte.push(byte);
            byte += ch.len_utf8();
        } else {
            break;
        }
    }
    char_to_byte.push(raw.len());
    (out, char_to_byte)
}

fn raw_byte_to_accessible_char(
    raw: &str,
    byte_column: usize,
    replacements: &[(&str, &str)],
) -> usize {
    if replacements.is_empty() || !replacements.iter().any(|(token, _)| raw.contains(token)) {
        return byte_to_character(raw, byte_column);
    }
    let clamped = byte_column.min(raw.len());
    let mut byte = 0;
    let mut chars = 0;
    while byte < clamped {
        let rest = &raw[byte..];
        if let Some((token, label)) = replacements
            .iter()
            .find(|(token, _)| rest.starts_with(*token))
        {
            if clamped < byte + token.len() {
                return chars;
            }
            chars += label.chars().count();
            byte += token.len();
        } else if let Some(ch) = rest.chars().next() {
            chars += 1;
            byte += ch.len_utf8();
        } else {
            break;
        }
    }
    chars
}

fn accessible_char_to_raw_byte(
    raw: &str,
    ending: &str,
    character_index: usize,
    replacements: &[(&str, &str)],
) -> Option<usize> {
    if replacements.is_empty() || !replacements.iter().any(|(token, _)| raw.contains(token)) {
        let text = format!("{raw}{ending}");
        return position_to_byte(&text, character_index);
    }
    let (_, char_to_byte) = accessible_line(raw, replacements);
    let body_chars = char_to_byte.len().saturating_sub(1);
    if character_index <= body_chars {
        return char_to_byte.get(character_index).copied();
    }
    let extra = character_index - body_chars;
    position_to_byte(ending, extra).map(|offset| raw.len() + offset)
}

/// A disabled editor as a focus operation meets it. Keyboard traversal passes
/// it over (`is_focus_stop` is false), while focus aimed at it or another
/// control still reaches it: moving the keyboard to another control, such as a
/// shortcut to another pane, ends the loan of its focus so taking it back
/// would not put the keyboard in two places.
struct Lender<'a> {
    editor: &'a mut text_editor::State<PlainText>,
    lent: &'a Cell<bool>,
}

impl cosmic::iced::advanced::widget::operation::Focusable for Lender<'_> {
    fn is_focused(&self) -> bool {
        self.editor.is_focused()
    }
    fn focus(&mut self) {
        cosmic::iced::advanced::widget::operation::Focusable::focus(self.editor);
    }
    fn unfocus(&mut self) {
        self.editor.clear_focus();
        self.lent.set(false);
    }
    fn is_focus_stop(&self) -> bool {
        false
    }
}

impl<Message> TextEditor<'_, Message> {
    /// Clears the native editor's focus when nothing can be done with it,
    /// remembering it was lent, and returns whether it held any.
    fn drop_focus_if_disabled(&self, tree: &mut Tree) -> bool {
        if self.on_action.is_some() {
            return false;
        }
        let state = tree.children[0]
            .state
            .downcast_mut::<text_editor::State<PlainText>>();
        let focused = state.is_focused();
        if focused {
            state.clear_focus();
            tree.state
                .downcast_ref::<EditorState>()
                .lent_focus
                .set(true);
        }
        focused
    }
}
impl<'a, Message: Clone + 'static> From<TextEditor<'a, Message>> for Element<'a, Message> {
    fn from(editor: TextEditor<'a, Message>) -> Self {
        Element::new(editor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::advanced::clipboard;
    use iced_accessibility::accesskit::{ActionRequest, TreeId};
    #[derive(Clone, Debug)]
    enum Message {
        Edit(text_editor::Action),
        Cursor(text_editor::Cursor),
    }
    /// The text, fade and selection bands of a field with a 1 px border stop
    /// on the first whole device row inside it, whatever fractional position
    /// and scale the field lands on, so the renderer's rounded clip never
    /// takes in a row the antialiased border paints (#2824, #3044). That
    /// holds for a field drawing its own border, which `fade_into_padding`
    /// lets reach the whole padding, and for a borderless editor on a
    /// bordered surface, which `fade_into_surface` gives a reach short of
    /// it. An end the text continues past fades across its band and as far
    /// again into the text area, an end with nothing past it not at all, and
    /// each covers only the text's own columns, clear of the border's sides
    /// and rounded corners (#3077). The composer's own geometry is checked by
    /// `composer_text_reach_stops_inside_its_border`.
    #[test]
    fn padding_fade_stops_on_a_device_pixel_inside_the_border() {
        let border = 1.0;
        let inset = 9.2;
        let padding = Padding::from([inset, 8.0]);
        let device = |logical: f32, scale: f32| logical * scale;
        // (the editor's own border width, the overscan asked for)
        let fields = [
            (border, (f32::INFINITY, f32::INFINITY)),
            (0.0, (inset - border, inset - border)),
        ];
        for (own_border, overscan) in fields {
            for scale in [0.8, 1.0, 1.25, 1.5, 1.75, 2.0, 3.0] {
                for top in [0.0, 573.73, 580.4, 580.5, 611.15, 777.95] {
                    let bounds = Rectangle {
                        x: 326.3,
                        y: top,
                        width: 720.0,
                        height: 12.0 * 19.6 + 2.0 * inset,
                    };
                    let text = bounds.shrink(padding);
                    // The text continues a line past each end.
                    let reach = (19.6, 19.6);
                    let (drawn, depth) = padding_fade_geometry(
                        bounds, padding, overscan, own_border, reach, None, scale,
                    );
                    let context =
                        format!("border {own_border}, scale {scale}, top {top}: {drawn:?}");
                    let drawn_top = device(drawn.y, scale);
                    let drawn_bottom = device(drawn.y + drawn.height, scale);
                    assert!((drawn_top - drawn_top.round()).abs() < 1e-3, "{context}");
                    assert!(
                        (drawn_bottom - drawn_bottom.round()).abs() < 1e-3,
                        "{context}"
                    );
                    // Clear of every device row the border touches.
                    let border_top = device(bounds.y + border, scale).ceil();
                    let border_bottom = device(bounds.y + bounds.height - border, scale).floor();
                    assert!(drawn_top.round() >= border_top, "{context}");
                    assert!(drawn_bottom.round() <= border_bottom, "{context}");
                    // And within a device pixel of it, so the band is not lost.
                    assert!(drawn_top.round() - border_top <= 1.0, "{context}");
                    assert!(border_bottom - drawn_bottom.round() <= 1.0, "{context}");
                    assert!(drawn.y <= text.y && drawn.y + drawn.height >= text.y + text.height);
                    assert_eq!((drawn.x, drawn.width), (text.x, text.width), "{context}");
                    // Each fade crosses its band and carries on a line into
                    // the text area, so the edge line fades too.
                    let band = (
                        text.y - drawn.y,
                        drawn.y + drawn.height - text.y - text.height,
                    );
                    assert!((depth.0 - (band.0 + 19.6)).abs() < 1e-4, "{context}");
                    assert!((depth.1 - (band.1 + 19.6)).abs() < 1e-4, "{context}");
                    // Text continuing only a little way past an end fades only
                    // that far into the text area, and an end with nothing
                    // past it does not fade.
                    let (_, depth) = padding_fade_geometry(
                        bounds,
                        padding,
                        overscan,
                        own_border,
                        (3.0, 0.0),
                        None,
                        scale,
                    );
                    assert!((depth.0 - (band.0 + 3.0)).abs() < 1e-4, "{context}");
                    assert_eq!(depth.1, 0.0, "{context}");
                    // Rounding error past an end is not text past it.
                    let (_, depth) = padding_fade_geometry(
                        bounds,
                        padding,
                        overscan,
                        own_border,
                        (0.4, 1e-4),
                        None,
                        scale,
                    );
                    assert_eq!(depth, (0.0, 0.0), "{context}");
                    // Without an overscan the text area is drawn as upstream,
                    // and the fades lie wholly inside it.
                    let (drawn, depth) = padding_fade_geometry(
                        bounds,
                        padding,
                        (0.0, 0.0),
                        own_border,
                        reach,
                        None,
                        scale,
                    );
                    assert_eq!(drawn, text, "{context}");
                    assert_eq!(depth, reach, "{context}");
                }
            }
        }
        // A border as wide as the padding leaves no band, so the fades lie
        // inside the text area.
        let bounds = Rectangle::new(cosmic::iced::Point::new(0.0, 0.0), Size::new(200.0, 60.0));
        let padding = Padding::new(2.0);
        let (drawn, depth) = padding_fade_geometry(
            bounds,
            padding,
            (f32::INFINITY, f32::INFINITY),
            3.0,
            (2.0, 2.0),
            None,
            1.0,
        );
        assert_eq!(drawn, bounds.shrink(padding));
        assert_eq!(depth, (2.0, 2.0));
        // A short field keeps the middle half of its text area crisp: each
        // fade reaches a quarter of it past the band, not a whole line.
        let bounds = Rectangle::new(cosmic::iced::Point::new(0.0, 0.0), Size::new(200.0, 30.0));
        let padding = Padding::new(5.0);
        let text = bounds.shrink(padding);
        let fade = |caret| {
            padding_fade_geometry(
                bounds,
                padding,
                (f32::INFINITY, f32::INFINITY),
                1.0,
                (19.6, 19.6),
                caret,
                1.0,
            )
        };
        let (drawn, depth) = fade(None);
        let band = text.y - drawn.y;
        assert_eq!(depth, (band + text.height / 4.0, band + text.height / 4.0));

        // In a focused editor the fade stops short of the line being
        // edited, whichever edge it was scrolled to, and fades only the
        // band there; an edge away from it fades as usual.
        let bounds = Rectangle::new(cosmic::iced::Point::new(0.0, 0.0), Size::new(400.0, 110.0));
        let text = bounds.shrink(padding);
        let line = |y: f32| {
            Some(Rectangle::new(
                cosmic::iced::Point::new(text.x + 30.0, y),
                Size::new(1.0, 20.0),
            ))
        };
        let fade = |caret| {
            padding_fade_geometry(
                bounds,
                padding,
                (f32::INFINITY, f32::INFINITY),
                1.0,
                (20.0, 20.0),
                caret,
                1.0,
            )
        };
        let (drawn, full) = fade(None);
        let band = (
            text.y - drawn.y,
            drawn.y + drawn.height - text.y - text.height,
        );
        assert_eq!(full, (band.0 + 20.0, band.1 + 20.0));
        assert_eq!(fade(line(text.y)).1, (band.0, full.1));
        assert_eq!(fade(line(text.y + text.height - 20.0)).1, (full.0, band.1));
        // A caret line part way into the reach leaves the fade above it.
        assert_eq!(fade(line(text.y + 8.0)).1, (band.0 + 8.0, full.1));
        assert_eq!(fade(line(text.y + 40.0)).1, full);
        // A caret scrolled out of view past either end leaves both fades,
        // while one only partly scrolled out still keeps its edge clear.
        assert_eq!(fade(line(text.y + text.height + 30.0)).1, full);
        assert_eq!(fade(line(text.y - 50.0)).1, full);
        assert_eq!(fade(line(text.y + text.height)).1, full);
        assert_eq!(fade(line(text.y - 20.0)).1, full);
        assert_eq!(fade(line(text.y - 5.0)).1, (band.0, full.1));
        assert_eq!(fade(line(text.y + text.height - 5.0)).1, (full.0, band.1));
    }
    #[test]
    fn multiline_selection_maps_unicode_bytes_and_replacement_uses_existing_edit_action() {
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut content = text_editor::Content::with_text("éclair\n👩‍💻 end");
        let id = Id::new("test.form.editor");
        let mut tree;
        let mut messages = Vec::new();
        {
            let mut editor = TextEditor::new("Instructions", &content)
                .id(id.clone())
                .on_action(Message::Edit)
                .on_cursor(Message::Cursor);
            tree = Tree::new(&editor as &dyn Widget<Message, Theme, Renderer>);
            assert!(
                tree.id.is_none(),
                "decorator must not duplicate native state ownership"
            );
            assert!(IdEq::eq(tree.children[0].id.as_ref().unwrap(), &id));
            let node = editor.layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(400.0, 180.0)),
            );
            let layout = Layout::new(&node);
            let accessible = editor.a11y_nodes(layout, &tree, mouse::Cursor::Unavailable);
            let shifted = editor.a11y_nodes(
                layout.with_virtual_offset(cosmic::iced::Vector::new(11.0, 37.0)),
                &tree,
                mouse::Cursor::Unavailable,
            );
            for (normal, shifted) in accessible
                .root()
                .iter()
                .chain(accessible.children())
                .zip(shifted.root().iter().chain(shifted.children()))
            {
                assert_eq!(normal.id(), shifted.id());
                if let Some(bounds) = normal.node().bounds() {
                    let moved = shifted.node().bounds().unwrap();
                    assert_eq!(moved.x0, bounds.x0 - 11.0);
                    assert_eq!(moved.x1, bounds.x1 - 11.0);
                    assert_eq!(moved.y0, bounds.y0 - 37.0);
                    assert_eq!(moved.y1, bounds.y1 - 37.0);
                }
            }

            assert!(IdEq::eq(
                accessible.root()[0].id(),
                &A11yId::from(id.clone())
            ));
            assert_eq!(accessible.root()[0].node().role(), Role::MultilineTextInput);
            assert_eq!(accessible.children()[0].node().value(), Some("éclair\n"));
            assert_eq!(accessible.children()[1].node().value(), Some("👩‍💻 end"));
            let selection = TextSelection {
                anchor: TextPosition {
                    node: accessible.children()[0].id().clone().into(),
                    character_index: 1,
                },
                focus: TextPosition {
                    node: accessible.children()[1].id().clone().into(),
                    character_index: 1,
                },
            };
            editor.update(
                &mut tree,
                &Event::A11y(
                    id.clone(),
                    ActionRequest {
                        action: Action::SetTextSelection,
                        target_tree: TreeId::ROOT,
                        target_node: A11yId::from(id.clone()).into(),
                        data: Some(ActionData::SetTextSelection(selection)),
                    },
                ),
                layout,
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &layout.bounds(),
            );
        }
        assert!(
            matches!(messages.as_slice(), [Message::Cursor(cursor)] if cursor.position == text_editor::Position { line: 1, column: 11 } && cursor.selection == Some(text_editor::Position { line: 0, column: 2 }))
        );
        for message in messages.drain(..) {
            if let Message::Cursor(cursor) = message {
                content.move_to(cursor);
            }
        }
        assert_eq!(content.selection().as_deref(), Some("clair\n👩‍💻"));
        {
            let mut editor = TextEditor::new("Instructions", &content)
                .id(id.clone())
                .on_action(Message::Edit)
                .on_cursor(Message::Cursor);
            editor.diff(&mut tree);
            let node = editor.layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(400.0, 180.0)),
            );
            let layout = Layout::new(&node);
            editor.update(
                &mut tree,
                &Event::A11y(
                    id.clone(),
                    ActionRequest {
                        action: Action::ReplaceSelectedText,
                        target_tree: TreeId::ROOT,
                        target_node: A11yId::from(id).into(),
                        data: Some(ActionData::Value("X".into())),
                    },
                ),
                layout,
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &layout.bounds(),
            );
        }
        for message in messages {
            if let Message::Edit(action) = message {
                content.perform(action);
            }
        }
        assert_eq!(content.text(), "éX end");
    }

    #[test]
    fn read_only_text_is_announced_read_only_and_refuses_replacement() {
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let content = text_editor::Content::with_text("kept draft");
        let id = Id::new("test.form.read-only");
        let mut messages = Vec::new();
        let mut editor = TextEditor::new("Message", &content)
            .id(id.clone())
            .read_only()
            .on_action(Message::Edit);
        let mut tree = Tree::new(&editor as &dyn Widget<Message, Theme, Renderer>);
        let node = editor.layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(400.0, 180.0)),
        );
        let layout = Layout::new(&node);
        let accessible = editor.a11y_nodes(layout, &tree, mouse::Cursor::Unavailable);
        let field = accessible.root()[0].node();
        assert!(field.is_read_only());
        assert!(!field.is_disabled(), "it can still be read and selected");
        assert!(field.supports_action(Action::Focus));
        assert!(!field.supports_action(Action::SetValue));
        assert!(!field.supports_action(Action::ReplaceSelectedText));
        for action in [Action::SetValue, Action::ReplaceSelectedText] {
            editor.update(
                &mut tree,
                &Event::A11y(
                    id.clone(),
                    ActionRequest {
                        action,
                        target_tree: TreeId::ROOT,
                        target_node: A11yId::from(id.clone()).into(),
                        data: Some(ActionData::Value("replaced".into())),
                    },
                ),
                layout,
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &layout.bounds(),
            );
        }
        assert!(messages.is_empty(), "{messages:?}");
    }
    /// A key pressed while the keyboard is elsewhere does nothing here.
    #[test]
    fn only_the_editor_with_the_keyboard_answers_a_key() {
        use cosmic::iced::advanced::widget::operation::Focusable;
        use cosmic::iced::keyboard;
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let content = text_editor::Content::with_text("Rename the flag");
        let mut editor = TextEditor::new("Feedback", &content)
            .on_action(|_| "edited")
            .key_binding(|_| Some(text_editor::Binding::Custom("sent")));
        let mut tree = Tree::new(&editor as &dyn Widget<&str, Theme, Renderer>);
        let node = editor.layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(400.0, 180.0)),
        );
        let key = keyboard::Key::Named(keyboard::key::Named::Enter);
        let press = Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Enter),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::CTRL,
            text: None,
            repeat: false,
        });
        for (focused, answered) in [(false, &[] as &[&str]), (true, &["sent"])] {
            if focused {
                tree.children[0]
                    .state
                    .downcast_mut::<text_editor::State<PlainText>>()
                    .focus();
            }
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            editor.update(
                &mut tree,
                &press,
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut shell,
                &Layout::new(&node).bounds(),
            );
            assert_eq!(shell.is_event_captured(), focused);
            assert_eq!(messages, answered);
        }
    }

    /// A focused editor that stops taking any action, such as a message box
    /// whose conversation stops taking messages, lets its focus go at the
    /// next event or focus request, so the native editor draws no caret
    /// where typing does nothing.
    #[test]
    fn a_focused_editor_that_becomes_disabled_lets_its_focus_go() {
        use cosmic::iced::advanced::widget::operation::{Focusable, focusable};
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let content = text_editor::Content::new();
        let id = Id::new("test.form.disabled");
        let mut messages = Vec::new();
        let focused = |tree: &Tree| {
            tree.children[0]
                .state
                .downcast_ref::<text_editor::State<PlainText>>()
                .is_focused()
        };
        let mut editable = TextEditor::new("Message", &content)
            .id(id.clone())
            .on_action(Message::Edit);
        let mut tree = Tree::new(&editable as &dyn Widget<Message, Theme, Renderer>);
        let node = editable.layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(400.0, 180.0)),
        );
        Focusable::focus(
            tree.children[0]
                .state
                .downcast_mut::<text_editor::State<PlainText>>(),
        );
        assert!(focused(&tree));
        // An editor that still takes actions keeps its focus.
        editable.update(
            &mut tree,
            &Event::Window(cosmic::iced::window::Event::RedrawRequested(
                std::time::Instant::now(),
            )),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &Layout::new(&node).bounds(),
        );
        assert!(focused(&tree));

        let mut disabled = TextEditor::new("Message", &content)
            .id(id.clone())
            .read_only();
        disabled.diff(&mut tree);
        disabled.update(
            &mut tree,
            &Event::Window(cosmic::iced::window::Event::RedrawRequested(
                std::time::Instant::now(),
            )),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &Layout::new(&node).bounds(),
        );
        assert!(!focused(&tree), "a disabled editor keeps no caret");

        // Nor does a request to focus it give it one.
        disabled.operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut focusable::focus(id.clone()),
        );
        assert!(!focused(&tree));
        assert!(messages.is_empty(), "{messages:?}");

        // Enabled again, it takes the focus back with its next event, so a
        // message box that was waiting is ready to type into.
        let redraw = Event::Window(cosmic::iced::window::Event::RedrawRequested(
            std::time::Instant::now(),
        ));
        let mut step = |editor: &mut TextEditor<'_, Message>, tree: &mut Tree, event: &Event| {
            editor.diff(tree);
            editor.update(
                tree,
                event,
                Layout::new(&node),
                mouse::Cursor::Available(cosmic::iced::Point::new(600.0, 600.0)),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &Layout::new(&node).bounds(),
            );
        };
        let mut enabled = TextEditor::new("Message", &content)
            .id(id.clone())
            .on_action(Message::Edit);
        step(&mut enabled, &mut tree, &redraw);
        assert!(focused(&tree), "focus comes back once it can be used");

        // A person who clicked elsewhere while it waited has moved on: the
        // editor does not take the focus back from them.
        let mut disabled = TextEditor::new("Message", &content)
            .id(id.clone())
            .read_only();
        step(&mut disabled, &mut tree, &redraw);
        assert!(!focused(&tree));
        step(
            &mut disabled,
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        );
        let mut enabled = TextEditor::new("Message", &content)
            .id(id.clone())
            .on_action(Message::Edit);
        step(&mut enabled, &mut tree, &redraw);
        assert!(
            !focused(&tree),
            "a click elsewhere keeps the focus where it went"
        );

        // So has one whose shortcut took the keyboard to another control.
        for (target, returns) in [(id.clone(), true), (Id::new("test.form.other"), false)] {
            let mut enabled = TextEditor::new("Message", &content)
                .id(id.clone())
                .on_action(Message::Edit);
            enabled.operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &mut focusable::focus(id.clone()),
            );
            let mut disabled = TextEditor::new("Message", &content)
                .id(id.clone())
                .read_only();
            step(&mut disabled, &mut tree, &redraw);
            disabled.operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &mut focusable::focus(target),
            );
            assert!(!focused(&tree));
            let mut enabled = TextEditor::new("Message", &content)
                .id(id.clone())
                .on_action(Message::Edit);
            step(&mut enabled, &mut tree, &redraw);
            assert_eq!(focused(&tree), returns);
        }
    }

    /// Tab and Shift+Tab pass over a disabled editor instead of landing on it,
    /// losing focus and wrapping back to the first control in the window.
    #[test]
    fn disabled_editor_is_passed_over_by_tab_traversal() {
        use cosmic::iced::advanced::widget::operation::{self, Outcome, focusable};
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Debug)]
        enum Step {
            Press,
            Edit,
        }

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let limits = layout::Limits::new(Size::ZERO, Size::new(400.0, 240.0));
        let content = text_editor::Content::new();
        let before = Id::new("test.editor.tab.before");
        let editor_id = Id::new("test.editor.tab.disabled");
        let after = Id::new("test.editor.tab.after");
        let build = |enabled: bool| -> Element<'_, Step> {
            let mut editor = TextEditor::new("Message", &content).id(editor_id.clone());
            if enabled {
                editor = editor.on_action(|_| Step::Edit);
            } else {
                editor = editor.read_only();
            }
            widget::column::with_children(vec![
                widget::button::custom(widget::text("Before"))
                    .id(before.clone())
                    .on_press(Step::Press)
                    .into(),
                editor.into(),
                widget::button::custom(widget::text("After"))
                    .id(after.clone())
                    .on_press(Step::Press)
                    .into(),
            ])
            .into()
        };
        let run = |element: &mut Element<'_, Step>,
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
        let focused = |element: &mut Element<'_, Step>, tree: &mut Tree| {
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

        let mut view = build(false);
        let mut tree = Tree::new(&view);
        for expected in [&before, &after, &before] {
            run(&mut view, &mut tree, Box::new(focusable::focus_next()));
            assert_eq!(focused(&mut view, &mut tree), Some(expected.clone()));
        }
        for expected in [&after, &before] {
            run(&mut view, &mut tree, Box::new(focusable::focus_previous()));
            assert_eq!(focused(&mut view, &mut tree), Some(expected.clone()));
        }

        // Passing over a disabled editor must not record a focus loan that
        // steals focus when the editor is later enabled.
        let mut enabled = build(true);
        tree.diff(enabled.as_widget_mut());
        let node = enabled
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let mut messages = Vec::new();
        enabled.as_widget_mut().update(
            &mut tree,
            &Event::Window(cosmic::iced::window::Event::RedrawRequested(
                std::time::Instant::now(),
            )),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &Layout::new(&node).bounds(),
        );
        assert!(messages.is_empty(), "{messages:?}");
        assert_eq!(focused(&mut enabled, &mut tree), Some(before.clone()));
    }

    /// An editor takes the wheel only while it has text left to show that
    /// way, so it never stops the page it is on from scrolling.
    #[test]
    fn the_wheel_scrolls_the_page_once_the_editor_has_no_more_text() {
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let takes = |content: &mut text_editor::Content<Renderer>, y: f32| {
            let mut messages = Vec::new();
            let captured = {
                let mut editor = TextEditor::new("Notes", content)
                    .on_action(|action| action)
                    .min_height(80.0)
                    .max_height(80.0);
                let mut tree = Tree::new(&editor as &dyn Widget<_, Theme, Renderer>);
                let node = editor.layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(Size::ZERO, Size::new(400.0, 400.0)),
                );
                let mut shell = Shell::new(&mut messages);
                editor.update(
                    &mut tree,
                    &Event::Mouse(mouse::Event::WheelScrolled {
                        delta: mouse::ScrollDelta::Lines { x: 0.0, y },
                    }),
                    Layout::new(&node),
                    mouse::Cursor::Available(cosmic::iced::Point::new(20.0, 20.0)),
                    &renderer,
                    &mut clipboard::Null,
                    &mut shell,
                    &Layout::new(&node).bounds(),
                );
                shell.is_event_captured()
            };
            assert_eq!(captured, !messages.is_empty());
            for action in messages {
                content.perform(action);
            }
            captured
        };

        let mut short = text_editor::Content::with_text("one line");
        assert!(!takes(&mut short, -1.0) && !takes(&mut short, 1.0));

        let mut long = text_editor::Content::with_text(&"line\n".repeat(30));
        assert!(!takes(&mut long, 1.0), "it starts at the top");
        assert!(takes(&mut long, -1.0));
        assert!(takes(&mut long, 1.0), "it can go back up");
        for _ in 0..20 {
            takes(&mut long, -1.0);
        }
        assert!(!takes(&mut long, -1.0), "it ends at the bottom");
    }

    #[test]
    fn plain_multiline_editors_support_word_deletion_punctuation_live_selection_rtl_and_read_only()
    {
        use cosmic::iced::advanced::widget::operation;
        use cosmic::iced::keyboard::{self, Key, Location, Modifiers, key};
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};

        let word_mod = if cfg!(target_os = "macos") {
            Modifiers::ALT
        } else {
            Modifiers::CTRL
        };
        let named_key = |named: key::Named, modifiers: Modifiers| {
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: Key::Named(named),
                modified_key: Key::Named(named),
                physical_key: key::Physical::Unidentified(key::NativeCode::Unidentified),
                location: Location::Standard,
                modifiers,
                text: None,
                repeat: false,
            })
        };

        let run_editor = |initial: &str,
                          read_only: bool,
                          start_at_end: bool,
                          events: Vec<Event>|
         -> (String, Option<String>) {
            let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
            let editor_id = Id::new("plain-form-editor-test");
            let bounds = Size::new(400.0, 200.0);
            let mut content = text_editor::Content::<Renderer>::with_text(initial);
            if start_at_end {
                content.perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
            }

            let mut cache = Cache::new();
            let mut first = true;
            for event in events {
                let mut editor = TextEditor::new("Description", &content)
                    .id(editor_id.clone())
                    .on_action(|action| action);
                if read_only {
                    editor = editor.read_only();
                }
                let mut ui =
                    UserInterface::build(Element::from(editor), bounds, cache, &mut renderer);
                if first {
                    ui.operate(
                        &renderer,
                        &mut operation::focusable::focus::<()>(editor_id.clone()),
                    );
                    first = false;
                }
                let mut messages = Vec::new();
                let _ = ui.update(
                    std::slice::from_ref(&event),
                    mouse::Cursor::Unavailable,
                    &mut renderer,
                    &mut clipboard::Null,
                    &mut messages,
                );
                cache = ui.into_cache();
                for action in messages {
                    content.perform(action);
                }
            }
            (content.text(), content.selection())
        };

        // 1. Plain form TextEditor (no custom key_binding): Ctrl+Backspace after punctuation & spaces.
        let (text, _) = run_editor(
            "hello,   world!",
            false,
            true,
            vec![
                named_key(key::Named::Backspace, word_mod), // removes "!"
                named_key(key::Named::Backspace, word_mod), // removes "world"
                named_key(key::Named::Backspace, word_mod), // removes ",   "
            ],
        );
        assert_eq!(text.trim_end_matches('\n'), "hello");

        // 2. Ctrl+Delete from start, edges, and existing selection deleted without expanding.
        let (text, _) = run_editor(
            "   foo(bar) baz",
            false,
            false,
            vec![
                named_key(key::Named::Backspace, word_mod), // at start: no-op
                named_key(key::Named::Delete, word_mod),    // removes "   foo"
                named_key(key::Named::Delete, word_mod),    // removes "("
                named_key(key::Named::End, Modifiers::empty()),
                named_key(key::Named::Delete, word_mod), // at end: no-op
                named_key(key::Named::ArrowLeft, Modifiers::SHIFT), // select "z"
                named_key(key::Named::Backspace, word_mod), // deletes only "z"
            ],
        );
        assert_eq!(text.trim_end_matches('\n'), "bar) ba");

        // 3. RTL line: Ctrl+Backspace deletes logical previous word ("שלוש"),
        //    Ctrl+Delete from start deletes logical first word ("אחת").
        let (text, _) = run_editor(
            "אחת שתים שלוש",
            false,
            true,
            vec![named_key(key::Named::Backspace, word_mod)],
        );
        assert_eq!(text.trim_end_matches('\n'), "אחת שתים ");

        let (text, _) = run_editor(
            "אחת שתים שלוש",
            false,
            false,
            vec![named_key(key::Named::Delete, word_mod)],
        );
        assert_eq!(text.trim_end_matches('\n'), " שתים שלוש");

        // 4. Read-only editor: Ctrl+Backspace neither edits nor selects a word.
        let (text, selection) = run_editor(
            "hello world",
            true,
            true,
            vec![named_key(key::Named::Backspace, word_mod)],
        );
        assert_eq!(text.trim_end_matches('\n'), "hello world");
        assert_eq!(selection, None);
    }

    /// A compose sequence, or a ligature key of some layouts, types several
    /// characters with one press.
    #[test]
    fn a_key_that_types_several_characters_types_them_all() {
        use crate::repository_widget::text_editor as editor_widget;
        use cosmic::iced::advanced::widget::operation;
        use cosmic::iced::keyboard::{self, Key, Location, Modifiers, key};
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use text_editor::Action;

        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        macro_rules! after_typing {
            ($content:ty, $editor:expr) => {{
                let mut content = <$content>::with_text("ab");
                content.move_to(text_editor::Cursor {
                    position: text_editor::Position { line: 0, column: 1 },
                    selection: None,
                });
                let id = Id::new("several-characters");
                let mut ui = UserInterface::build(
                    $editor(&content, id.clone()),
                    Size::new(400.0, 200.0),
                    Cache::new(),
                    &mut renderer,
                );
                ui.operate(&renderer, &mut operation::focusable::focus::<()>(id));
                let mut actions = Vec::new();
                let _ = ui.update(
                    &[Event::Keyboard(keyboard::Event::KeyPressed {
                        key: Key::Character("g".into()),
                        modified_key: Key::Character("g".into()),
                        physical_key: key::Physical::Code(key::Code::KeyG),
                        location: Location::Standard,
                        modifiers: Modifiers::empty(),
                        text: Some("\u{644}\u{627}".into()),
                        repeat: false,
                    })],
                    mouse::Cursor::Unavailable,
                    &mut renderer,
                    &mut clipboard::Null,
                    &mut actions,
                );
                drop(ui);
                for action in actions {
                    content.perform(action);
                }
                content.text().trim_end_matches('\n').to_owned()
            }};
        }
        fn form(content: &text_editor::Content<Renderer>, id: Id) -> Element<'_, Action> {
            TextEditor::new("Description", content)
                .id(id)
                .on_action(|action| action)
                .into()
        }
        fn native(content: &editor_widget::Content<Renderer>, id: Id) -> Element<'_, Action> {
            editor_widget::TextEditor::new(content)
                .id(id)
                .on_action(|action| action)
                .key_binding(|press| editor_widget::default_bindings(press, false))
                .into()
        }
        let expected = "a\u{644}\u{627}b";
        assert_eq!(
            after_typing!(text_editor::Content<Renderer>, form),
            expected
        );
        assert_eq!(
            after_typing!(editor_widget::Content<Renderer>, native),
            expected
        );
    }

    /// A double or triple click on an empty line selects nothing, so the next
    /// deletion still reaches across the line's edge, in form editors and in
    /// the composer's and ceditor's alike.
    #[test]
    fn deletions_at_line_edges_also_work_after_a_click_that_selects_nothing() {
        use crate::repository_widget::text_editor as editor_widget;
        use cosmic::iced::advanced::widget::operation;
        use cosmic::iced::keyboard::{self, Key, Location, Modifiers, key, key::Named};
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use text_editor::Action;

        const TEXT: &str = "one\n\ntwo";
        const JOINED: &str = "one\ntwo";
        let word = if cfg!(target_os = "macos") {
            Modifiers::ALT
        } else {
            Modifiers::CTRL
        };
        let plain = Modifiers::empty();
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();

        macro_rules! after {
            ($content:ty, $editor:expr, $at:expr, $click:expr, $named:expr, $modifiers:expr) => {{
                let mut content = <$content>::with_text(TEXT);
                content.move_to(text_editor::Cursor {
                    position: text_editor::Position {
                        line: $at.0,
                        column: $at.1,
                    },
                    selection: None,
                });
                if let Some(click) = $click.clone() {
                    content.perform(click);
                }
                let id = Id::new("line-edge-deletion");
                let mut ui = UserInterface::build(
                    $editor(&content, id.clone()),
                    Size::new(400.0, 200.0),
                    Cache::new(),
                    &mut renderer,
                );
                ui.operate(&renderer, &mut operation::focusable::focus::<()>(id));
                let mut actions = Vec::new();
                let _ = ui.update(
                    &[Event::Keyboard(keyboard::Event::KeyPressed {
                        key: Key::Named($named),
                        modified_key: Key::Named($named),
                        physical_key: key::Physical::Unidentified(key::NativeCode::Unidentified),
                        location: Location::Standard,
                        modifiers: $modifiers,
                        text: None,
                        repeat: false,
                    })],
                    mouse::Cursor::Unavailable,
                    &mut renderer,
                    &mut clipboard::Null,
                    &mut actions,
                );
                drop(ui);
                for action in actions {
                    content.perform(action);
                }
                content.text().trim_end_matches('\n').to_owned()
            }};
        }
        fn form(content: &text_editor::Content<Renderer>, id: Id) -> Element<'_, Action> {
            TextEditor::new("Description", content)
                .id(id)
                .on_action(|action| action)
                .into()
        }
        fn native(content: &editor_widget::Content<Renderer>, id: Id) -> Element<'_, Action> {
            editor_widget::TextEditor::new(content)
                .id(id)
                .on_action(|action| action)
                .key_binding(|press| editor_widget::default_bindings(press, false))
                .into()
        }

        let clicks = [None, Some(Action::SelectWord), Some(Action::SelectLine)];
        for (at, clicks, named, modifiers, expected) in [
            // The empty line, which a click of any kind leaves unselected.
            ((1, 0), &clicks[..], Named::Backspace, word, JOINED),
            ((1, 0), &clicks[..], Named::Delete, word, JOINED),
            ((1, 0), &clicks[..], Named::Backspace, plain, JOINED),
            ((1, 0), &clicks[..], Named::Delete, plain, JOINED),
            // The start and the end of a line with text.
            ((2, 0), &clicks[..1], Named::Backspace, word, JOINED),
            ((0, 3), &clicks[..1], Named::Delete, word, JOINED),
            ((2, 0), &clicks[1..], Named::Backspace, word, "one"),
            ((0, 3), &clicks[1..], Named::Delete, word, "\n\ntwo"),
            // The edges of the text.
            ((0, 0), &clicks[..1], Named::Backspace, word, TEXT),
            ((2, 3), &clicks[..1], Named::Delete, word, TEXT),
        ] {
            for click in clicks {
                let what = format!("{modifiers:?} {named:?} at {at:?} after {click:?}");
                assert_eq!(
                    after!(
                        text_editor::Content<Renderer>,
                        form,
                        at,
                        click,
                        named,
                        modifiers
                    ),
                    expected,
                    "form editor: {what}"
                );
                assert_eq!(
                    after!(
                        editor_widget::Content<Renderer>,
                        native,
                        at,
                        click,
                        named,
                        modifiers
                    ),
                    expected,
                    "native editor: {what}"
                );
            }
        }
    }
}
