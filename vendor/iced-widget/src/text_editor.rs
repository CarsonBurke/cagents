//! Text editors display a multi-line text input for text editing.
//!
//! # Example
//! ```no_run
//! # mod iced { pub mod widget { pub use iced_widget::*; } pub use iced_widget::Renderer; pub use iced_widget::core::*; }
//! # pub type Element<'a, Message> = iced_widget::core::Element<'a, Message, iced_widget::Theme, iced_widget::Renderer>;
//! #
//! use iced::widget::text_editor;
//!
//! struct State {
//!    content: text_editor::Content,
//! }
//!
//! #[derive(Debug, Clone)]
//! enum Message {
//!     Edit(text_editor::Action)
//! }
//!
//! fn view(state: &State) -> Element<'_, Message> {
//!     text_editor(&state.content)
//!         .placeholder("Type something here...")
//!         .on_action(Message::Edit)
//!         .into()
//! }
//!
//! fn update(state: &mut State, message: Message) {
//!     match message {
//!         Message::Edit(action) => {
//!             state.content.perform(action);
//!         }
//!     }
//! }
//! ```
use crate::core::alignment;
use crate::core::clipboard::{self, Clipboard};
use crate::core::input_method;
use crate::core::keyboard;
use crate::core::keyboard::key;
use crate::core::layout::{self, Layout};
use crate::core::mouse;
use crate::core::renderer;
use crate::core::text::editor::Editor as _;
use crate::core::text::highlighter::{self, Highlighter};
use crate::core::text::{self, Ellipsize, LineHeight, Text, Wrapping};
use crate::core::theme;
use crate::core::time::Instant;
use crate::core::widget::operation;
use crate::core::widget::{self, Widget};
use crate::core::window;
use crate::core::{
    Background, Border, Color, Element, Event, InputMethod, Length, Padding,
    Pixels, Point, Rectangle, Shell, Size, SmolStr, Theme, Vector,
};

use std::borrow::Cow;
use std::cell::RefCell;
use std::fmt;
use std::ops;
use std::ops::DerefMut;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

pub use text::editor::{
    Action, Cursor, Edit, EditChange, Line, LineEnding, Motion, Position, Selection,
};

/// cagents: where a [`TextEditor`] with this `padding` and `overscan` draws
/// text: `text_bounds` extended by the overscan, which is limited to the
/// padding inside the editor's own `border` width. An extended edge is moved
/// inward onto a whole device pixel at `scale_factor`, so the band never
/// shares a device row with what lies just outside it, such as an
/// antialiased border. The renderer rounds clip rectangles to device pixels,
/// so a fractional edge could otherwise take in part of that row and paint
/// over it. An edge with no overscan is the text area's own, as upstream.
pub fn overscan_bounds(
    text_bounds: Rectangle,
    padding: Padding,
    overscan: (f32, f32),
    border: f32,
    scale_factor: f32,
) -> Rectangle {
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let border = if border.is_finite() { border.max(0.0) } else { 0.0 };
    let above = overscan.0.clamp(0.0, (padding.top - border).max(0.0));
    let below = overscan.1.clamp(0.0, (padding.bottom - border).max(0.0));
    let text_top = text_bounds.y;
    let text_bottom = text_bounds.y + text_bounds.height;

    let top = if above > 0.0 {
        (((text_top - above) * scale).ceil() / scale).min(text_top)
    } else {
        text_top
    };
    let bottom = if below > 0.0 {
        (((text_bottom + below) * scale).floor() / scale).max(text_bottom)
    } else {
        text_bottom
    };

    Rectangle {
        y: top,
        height: bottom - top,
        ..text_bounds
    }
}

/// The identifier of a [`TextEditor`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Id(widget::Id);

impl From<widget::Id> for Id {
    fn from(value: widget::Id) -> Self {
        Id(value)
    }
}

/// A multi-line text input.
///
/// # Example
/// ```no_run
/// # mod iced { pub mod widget { pub use iced_widget::*; } pub use iced_widget::Renderer; pub use iced_widget::core::*; }
/// # pub type Element<'a, Message> = iced_widget::core::Element<'a, Message, iced_widget::Theme, iced_widget::Renderer>;
/// #
/// use iced::widget::text_editor;
///
/// struct State {
///    content: text_editor::Content,
/// }
///
/// #[derive(Debug, Clone)]
/// enum Message {
///     Edit(text_editor::Action)
/// }
///
/// fn view(state: &State) -> Element<'_, Message> {
///     text_editor(&state.content)
///         .placeholder("Type something here...")
///         .on_action(Message::Edit)
///         .into()
/// }
///
/// fn update(state: &mut State, message: Message) {
///     match message {
///         Message::Edit(action) => {
///             state.content.perform(action);
///         }
///     }
/// }
/// ```
pub struct TextEditor<
    'a,
    Highlighter,
    Message,
    Theme = crate::Theme,
    Renderer = crate::Renderer,
> where
    Highlighter: text::Highlighter,
    Theme: Catalog,
    Renderer: text::Renderer,
{
    id: Option<widget::Id>,
    content: &'a Content<Renderer>,
    placeholder: Option<text::Fragment<'a>>,
    font: Option<Renderer::Font>,
    text_size: Option<Pixels>,
    line_height: LineHeight,
    width: Length,
    height: Length,
    min_height: f32,
    max_height: f32,
    padding: Padding,
    overscan: (f32, f32),
    inline_boxes: Option<text::editor::InlineTokens>,
    wrapping: Wrapping,
    ellipsize: text::Ellipsize,
    class: Theme::Class<'a>,
    key_binding: Option<Box<dyn Fn(KeyPress) -> Option<Binding<Message>> + 'a>>,
    on_edit: Option<Box<dyn Fn(Action) -> Message + 'a>>,
    highlighter_settings: Highlighter::Settings,
    highlighter_format: fn(
        &Highlighter::Highlight,
        &Theme,
    ) -> highlighter::Format<Renderer::Font>,
    last_status: Option<Status>,
}

impl<'a, Message, Theme, Renderer>
    TextEditor<'a, highlighter::PlainText, Message, Theme, Renderer>
where
    Theme: Catalog,
    Renderer: text::Renderer,
{
    /// Creates new [`TextEditor`] with the given [`Content`].
    pub fn new(content: &'a Content<Renderer>) -> Self {
        Self {
            id: None,
            content,
            placeholder: None,
            font: None,
            text_size: None,
            line_height: LineHeight::default(),
            width: Length::Fill,
            height: Length::Shrink,
            min_height: 0.0,
            max_height: f32::INFINITY,
            padding: Padding::new(5.0),
            overscan: (0.0, 0.0),
            inline_boxes: None,
            wrapping: Wrapping::default(),
            class: <Theme as Catalog>::default(),
            ellipsize: Ellipsize::default(),
            key_binding: None,
            on_edit: None,
            highlighter_settings: (),
            highlighter_format: |_highlight, _theme| {
                highlighter::Format::default()
            },
            last_status: None,
        }
    }

    /// Sets the [`Id`](widget::Id) of the [`TextEditor`].
    pub fn id(mut self, id: impl Into<widget::Id>) -> Self {
        self.id = Some(id.into());
        self
    }
}

impl<'a, Highlighter, Message, Theme, Renderer>
    TextEditor<'a, Highlighter, Message, Theme, Renderer>
where
    Highlighter: text::Highlighter,
    Theme: Catalog,
    Renderer: text::Renderer,
{
    /// Sets the placeholder of the [`TextEditor`].
    pub fn placeholder(
        mut self,
        placeholder: impl text::IntoFragment<'a>,
    ) -> Self {
        self.placeholder = Some(placeholder.into_fragment());
        self
    }

    /// Sets the width of the [`TextEditor`].
    pub fn width(mut self, width: impl Into<Pixels>) -> Self {
        self.width = Length::from(width.into());
        self
    }

    /// Sets the height of the [`TextEditor`].
    pub fn height(mut self, height: impl Into<Length>) -> Self {
        self.height = height.into();
        self
    }

    /// Sets the minimum height of the [`TextEditor`].
    pub fn min_height(mut self, min_height: impl Into<Pixels>) -> Self {
        self.min_height = min_height.into().0;
        self
    }

    /// Sets the maximum height of the [`TextEditor`].
    pub fn max_height(mut self, max_height: impl Into<Pixels>) -> Self {
        self.max_height = max_height.into().0;
        self
    }

    /// Sets the message that should be produced when some action is performed in
    /// the [`TextEditor`].
    ///
    /// If this method is not called, the [`TextEditor`] will be disabled.
    pub fn on_action(
        mut self,
        on_edit: impl Fn(Action) -> Message + 'a,
    ) -> Self {
        self.on_edit = Some(Box::new(on_edit));
        self
    }

    /// Sets the [`Font`] of the [`TextEditor`].
    ///
    /// [`Font`]: text::Renderer::Font
    pub fn font(mut self, font: impl Into<Renderer::Font>) -> Self {
        self.font = Some(font.into());
        self
    }

    /// Sets the text size of the [`TextEditor`].
    pub fn size(mut self, size: impl Into<Pixels>) -> Self {
        self.text_size = Some(size.into());
        self
    }

    /// Sets the [`text::LineHeight`] of the [`TextEditor`].
    pub fn line_height(
        mut self,
        line_height: impl Into<text::LineHeight>,
    ) -> Self {
        self.line_height = line_height.into();
        self
    }

    /// Sets the [`Padding`] of the [`TextEditor`].
    pub fn padding(mut self, padding: impl Into<Padding>) -> Self {
        self.padding = padding.into();
        self
    }

    /// cagents: lets text scrolled past the top or the bottom of the text
    /// area carry on up to `above` and `below` into the vertical padding,
    /// rather than stop at the padding's inner edge. The editor lays out
    /// that far into the padding, and draws its text, caret and selection
    /// there only inside its own border (see [`overscan_bounds`]). It still
    /// scrolls, and reveals its cursor, within the text area.
    /// [`Content::overflow`] tells how far the text continues past each
    /// end, for instance to fade it out.
    pub fn overscan(mut self, above: f32, below: f32) -> Self {
        self.overscan = (above.max(0.0), below.max(0.0));
        self
    }

    /// cagents: lays each of `tokens`' texts out as an atomic box of its
    /// width in EM, for the caller to draw over; see
    /// [`Content::inline_boxes`]. An editor that never sets any leaves its
    /// content's boxes as they are.
    pub fn inline_boxes(mut self, tokens: text::editor::InlineTokens) -> Self {
        self.inline_boxes = Some(tokens);
        self
    }

    /// The text area extended by the overscan: where text is drawn.
    fn drawn_bounds(
        &self,
        text_bounds: Rectangle,
        border: f32,
        scale_factor: f64,
    ) -> Rectangle {
        overscan_bounds(
            text_bounds,
            self.padding,
            self.overscan,
            border,
            scale_factor as f32,
        )
    }

    /// cagents: the style the [`TextEditor`] is drawn with in `theme`, for
    /// the status it was last drawn in, such as to fade its overscan into
    /// its own background.
    pub fn current_style(&self, theme: &Theme) -> Style {
        theme.style(&self.class, self.last_status.unwrap_or(Status::Active))
    }

    fn clamped_overscan(&self) -> (f32, f32) {
        (
            self.overscan.0.min(self.padding.top),
            self.overscan.1.min(self.padding.bottom),
        )
    }

    /// Sets the [`Wrapping`] strategy of the [`TextEditor`].
    pub fn wrapping(mut self, wrapping: Wrapping) -> Self {
        self.wrapping = wrapping;
        self
    }

    /// Highlights the [`TextEditor`] using the given syntax and theme.
    #[cfg(feature = "highlighter")]
    pub fn highlight(
        self,
        syntax: &str,
        theme: iced_highlighter::Theme,
    ) -> TextEditor<'a, iced_highlighter::Highlighter, Message, Theme, Renderer>
    where
        Renderer: text::Renderer<Font = crate::core::Font>,
    {
        self.highlight_with::<iced_highlighter::Highlighter>(
            iced_highlighter::Settings {
                theme,
                token: syntax.to_owned(),
            },
            |highlight, _theme| highlight.to_format(),
        )
    }

    /// Highlights the [`TextEditor`] with the given [`Highlighter`] and
    /// a strategy to turn its highlights into some text format.
    pub fn highlight_with<H: text::Highlighter>(
        self,
        settings: H::Settings,
        to_format: fn(
            &H::Highlight,
            &Theme,
        ) -> highlighter::Format<Renderer::Font>,
    ) -> TextEditor<'a, H, Message, Theme, Renderer> {
        TextEditor {
            id: self.id,
            content: self.content,
            placeholder: self.placeholder,
            font: self.font,
            text_size: self.text_size,
            line_height: self.line_height,
            width: self.width,
            height: self.height,
            min_height: self.min_height,
            max_height: self.max_height,
            padding: self.padding,
            overscan: self.overscan,
            inline_boxes: self.inline_boxes,
            wrapping: self.wrapping,
            ellipsize: self.ellipsize,
            class: self.class,
            key_binding: self.key_binding,
            on_edit: self.on_edit,
            highlighter_settings: settings,
            highlighter_format: to_format,
            last_status: self.last_status,
        }
    }

    /// Sets the closure to produce key bindings on key presses.
    ///
    /// See [`Binding`] for the list of available bindings.
    pub fn key_binding(
        mut self,
        key_binding: impl Fn(KeyPress) -> Option<Binding<Message>> + 'a,
    ) -> Self {
        self.key_binding = Some(Box::new(key_binding));
        self
    }

    /// Sets the style of the [`TextEditor`].
    #[must_use]
    pub fn style(mut self, style: impl Fn(&Theme, Status) -> Style + 'a) -> Self
    where
        Theme::Class<'a>: From<StyleFn<'a, Theme>>,
    {
        self.class = (Box::new(style) as StyleFn<'a, Theme>).into();
        self
    }

    /// Sets the style class of the [`TextEditor`].
    #[cfg(feature = "advanced")]
    #[must_use]
    pub fn class(mut self, class: impl Into<Theme::Class<'a>>) -> Self {
        self.class = class.into();
        self
    }

    fn input_method<'b>(
        &self,
        state: &'b State<Highlighter>,
        renderer: &Renderer,
        layout: Layout<'_>,
    ) -> InputMethod<&'b str> {
        let Some(Focus {
            is_window_focused: true,
            ..
        }) = &state.focus
        else {
            return InputMethod::Disabled;
        };

        let bounds = layout.bounds();
        let internal = self.content.inner.borrow_mut();

        let text_bounds = bounds.shrink(self.padding);
        let translation = text_bounds.position() - Point::ORIGIN;

        let cursor = match internal.editor.selection() {
            Selection::Caret(position) => position,
            Selection::Range(ranges) => {
                ranges.first().cloned().unwrap_or_default().position()
            }
        };

        let line_height = self.line_height.to_absolute(
            self.text_size.unwrap_or_else(|| renderer.default_size()),
        );

        let position = cursor + translation;

        InputMethod::Enabled {
            cursor: Rectangle::new(
                position,
                Size::new(1.0, f32::from(line_height)),
            ),
            purpose: input_method::Purpose::Normal,
            preedit: state.preedit.as_ref().map(input_method::Preedit::as_ref),
        }
    }
}

/// The content of a [`TextEditor`].
pub struct Content<R = crate::Renderer>
where
    R: text::Renderer,
{
    inner: RefCell<Internal<R>>,
    id: usize,
}

struct Internal<R>
where
    R: text::Renderer,
{
    editor: R::Editor,
}

impl<R> Content<R>
where
    R: text::Renderer,
{
    /// Creates an empty [`Content`].
    pub fn new() -> Self {
        Self::with_text("")
    }

    /// Creates a [`Content`] with the given text.
    pub fn with_text(text: &str) -> Self {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        Self {
            inner: RefCell::new(Internal {
                editor: R::Editor::with_text(text),
            }),
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        }
    }

    /// Performs an [`Action`] on the [`Content`].
    pub fn perform(&mut self, action: Action) {
        let internal = self.inner.get_mut();

        internal.editor.perform(action);
    }

    /// Performs an edit and returns the native text operations, if supported.
    pub fn perform_edit(&mut self, edit: Edit) -> Option<Vec<EditChange>> {
        self.inner.get_mut().editor.perform_edit(edit)
    }

    /// Moves the current cursor to reflect the given one.
    pub fn move_to(&mut self, cursor: Cursor) {
        let internal = self.inner.get_mut();

        internal.editor.move_to(cursor);
    }

    /// Returns the current cursor position of the [`Content`].
    pub fn cursor(&self) -> Cursor {
        self.inner.borrow().editor.cursor()
    }

    /// Returns the span the current selection of the [`Content`] covers;
    /// see [`text::Editor::selection_span`].
    pub fn selection_span(&self) -> Cursor {
        self.inner.borrow().editor.selection_span()
    }

    /// Returns the amount of lines of the [`Content`].
    pub fn line_count(&self) -> usize {
        self.inner.borrow().editor.line_count()
    }

    /// Returns the text of the line at the given index, if it exists.
    pub fn line(&self, index: usize) -> Option<Line<'_>> {
        self.with_line(index, |line| Line {
            text: Cow::Owned(line.text.into_owned()),
            ending: line.ending,
        })
    }

    /// Inspects one line without allocating a copy of its text.
    pub fn with_line<T>(&self, index: usize, read: impl FnOnce(Line<'_>) -> T) -> Option<T> {
        self.inner.borrow().editor.line(index).map(read)
    }

    /// Returns an iterator of the text of the lines in the [`Content`].
    pub fn lines(&self) -> impl Iterator<Item = Line<'_>> {
        (0..)
            .map(|i| self.line(i))
            .take_while(Option::is_some)
            .flatten()
    }

    /// Returns the text of the [`Content`].
    pub fn text(&self) -> String {
        let internal = self.inner.borrow();
        let editor = &internal.editor;
        let mut lines = (0..).map_while(|index| editor.line(index)).peekable();
        let mut contents = String::new();

        while let Some(line) = lines.next() {
            contents.push_str(&line.text);

            if lines.peek().is_some() {
                contents.push_str(if line.ending == LineEnding::None {
                    LineEnding::default().as_str()
                } else {
                    line.ending.as_str()
                });
            }
        }

        contents
    }

    /// Returns the selected text of the [`Content`].
    pub fn selection(&self) -> Option<String> {
        self.inner.borrow().editor.copy()
    }

    /// Returns the kind of [`LineEnding`] used for separating lines in the [`Content`].
    pub fn line_ending(&self) -> Option<LineEnding> {
        Some(self.line(0)?.ending)
    }

    /// Returns whether or not the the [`Content`] is empty.
    pub fn is_empty(&self) -> bool {
        self.inner.borrow().editor.is_empty()
    }

    /// cagents: how far the text continues past the top and the bottom of
    /// the text area of the [`TextEditor`] that last laid it out, up to one
    /// line height at each end, whether or not its overscan draws any of it.
    pub fn overflow(&self) -> (f32, f32) {
        self.inner.borrow().editor.overflow()
    }

    /// cagents: the line the caret is on, relative to the text area of the
    /// [`TextEditor`] that last laid it out, while nothing is selected and
    /// that line is drawn.
    pub fn caret(&self) -> Option<Rectangle> {
        self.inner.borrow().editor.caret()
    }

    /// cagents: the inline boxes the [`TextEditor`] that last laid it out
    /// drew, relative to its text area; see [`TextEditor::inline_boxes`].
    pub fn inline_boxes(&self) -> Vec<text::editor::InlineBox> {
        self.inner.borrow().editor.inline_boxes()
    }
}

impl<Renderer> Clone for Content<Renderer>
where
    Renderer: text::Renderer,
{
    fn clone(&self) -> Self {
        Self::with_text(&self.text())
    }
}

impl<Renderer> Default for Content<Renderer>
where
    Renderer: text::Renderer,
{
    fn default() -> Self {
        Self::new()
    }
}

impl<Renderer> fmt::Debug for Content<Renderer>
where
    Renderer: text::Renderer,
    Renderer::Editor: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let internal = self.inner.borrow();

        f.debug_struct("Content")
            .field("editor", &internal.editor)
            .finish()
    }
}

/// The state of a [`TextEditor`].
#[derive(Debug)]
pub struct State<Highlighter: text::Highlighter> {
    focus: Option<Focus>,
    preedit: Option<input_method::Preedit>,
    last_click: Option<mouse::Click>,
    drag_click: Option<mouse::click::Kind>,
    modifiers: keyboard::Modifiers,
    partial_scroll: f32,
    last_theme: RefCell<Option<String>>,
    highlighter: RefCell<Highlighter>,
    highlighter_settings: Highlighter::Settings,
    highlighter_format_address: usize,
    context_menu_position: Option<Point>,
    pending_edit: Option<Action>,
    pending_paste: clipboard::PendingText,
    content_id: usize,
    held: keyboard::Held,
}

#[derive(Debug, Clone)]
struct Focus {
    updated_at: Instant,
    now: Instant,
    is_window_focused: bool,
}

impl Focus {
    fn now() -> Self {
        let now = Instant::now();

        Self {
            updated_at: now,
            now,
            is_window_focused: true,
        }
    }

    fn is_cursor_visible(&self) -> bool {
        self.is_window_focused
            && text::Blink::current().visible(self.now - self.updated_at)
    }
}

impl<Highlighter: text::Highlighter> State<Highlighter> {
    /// Returns whether the [`TextEditor`] is currently focused or not.
    pub fn is_focused(&self) -> bool {
        self.focus.is_some()
    }

    /// Clears focus, selection, and all interaction state.
    pub fn clear_focus(&mut self) {
        self.focus = None;
        self.drag_click = None;
        self.context_menu_position = None;
        self.pending_edit = Some(Action::ClearSelection);
        self.pending_paste.clear();
    }
}

impl<Highlighter: text::Highlighter> operation::Focusable
    for State<Highlighter>
{
    fn is_focused(&self) -> bool {
        self.focus.is_some()
    }

    fn focus(&mut self) {
        self.focus = Some(Focus::now());
    }

    fn unfocus(&mut self) {
        self.clear_focus();
    }
}

impl<Highlighter, Message, Theme, Renderer> Widget<Message, Theme, Renderer>
    for TextEditor<'_, Highlighter, Message, Theme, Renderer>
where
    Highlighter: text::Highlighter,
    Theme: Catalog,
    Renderer: text::Renderer,
{
    fn tag(&self) -> widget::tree::Tag {
        widget::tree::Tag::of::<State<Highlighter>>()
    }

    fn state(&self) -> widget::tree::State {
        widget::tree::State::new(State {
            focus: None,
            preedit: None,
            last_click: None,
            drag_click: None,
            modifiers: keyboard::Modifiers::default(),
            partial_scroll: 0.0,
            last_theme: RefCell::default(),
            highlighter: RefCell::new(Highlighter::new(
                &self.highlighter_settings,
            )),
            highlighter_settings: self.highlighter_settings.clone(),
            highlighter_format_address: self.highlighter_format as usize,
            context_menu_position: None,
            pending_edit: None,
            pending_paste: clipboard::PendingText::default(),
            content_id: self.content.id,
            held: keyboard::Held::default(),
        })
    }

    fn diff(&mut self, tree: &mut widget::Tree) {
        let state = tree.state.downcast_mut::<State<Highlighter>>();
        if self.on_edit.is_none() || state.content_id != self.content.id {
            state.pending_paste.clear();
            state.content_id = self.content.id;
        }
    }

    fn size(&self) -> Size<Length> {
        Size {
            width: self.width,
            height: self.height,
        }
    }

    fn layout(
        &mut self,
        tree: &mut widget::Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> iced_renderer::core::layout::Node {
        let mut internal = self.content.inner.borrow_mut();
        let state = tree.state.downcast_mut::<State<Highlighter>>();

        if state.highlighter_format_address != self.highlighter_format as usize
        {
            state.highlighter.borrow_mut().change_line(0);

            state.highlighter_format_address = self.highlighter_format as usize;
        }

        if state.highlighter_settings != self.highlighter_settings {
            state
                .highlighter
                .borrow_mut()
                .update(&self.highlighter_settings);

            state.highlighter_settings = self.highlighter_settings.clone();
        }

        let limits = limits
            .width(self.width)
            .height(self.height)
            .min_height(self.min_height)
            .max_height(self.max_height);

        let (above, below) = self.clamped_overscan();
        internal.editor.set_overscan(above, below);
        if let Some(tokens) = &self.inline_boxes {
            internal.editor.set_inline_boxes(tokens);
        }

        internal.editor.update(
            limits.shrink(self.padding).max(),
            self.font.unwrap_or_else(|| renderer.default_font()),
            self.text_size.unwrap_or_else(|| renderer.default_size()),
            self.line_height,
            self.wrapping,
            state.highlighter.borrow_mut().deref_mut(),
        );

        match self.height {
            Length::Fill | Length::FillPortion(_) | Length::Fixed(_) => {
                layout::Node::new(limits.max())
            }
            Length::Shrink => {
                let min_bounds = internal.editor.min_bounds();

                layout::Node::new(
                    limits
                        .height(min_bounds.height)
                        .max()
                        .expand(Size::new(0.0, self.padding.y())),
                )
            }
        }
    }

    fn update(
        &mut self,
        tree: &mut widget::Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        // Handle context menu and focus-loss on clicks outside.
        {
            let state = tree.state.downcast_mut::<State<Highlighter>>();

            match event {
                Event::Keyboard(keyboard::Event::ModifiersChanged(
                    modifiers,
                )) => state.modifiers = *modifiers,
                // The window does not hear Shift come up without focus.
                Event::Window(window::Event::Unfocused) => {
                    state.modifiers = keyboard::Modifiers::default();
                }
                _ => {}
            }

            let text_bounds = layout.bounds();

            if matches!(
                event,
                Event::Mouse(mouse::Event::ButtonPressed(_))
                    | Event::Touch(
                        crate::core::touch::Event::FingerPressed { .. }
                    )
            ) && cursor.position_over(text_bounds).is_none()
            {
                state.clear_focus();
            }

            match event {
                Event::Mouse(mouse::Event::ButtonPressed(
                    mouse::Button::Right,
                )) => {
                    if let Some(pos) = cursor.position_over(text_bounds) {
                        if state.focus.is_none() {
                            state.focus = Some(Focus::now());
                        }
                        state.context_menu_position = Some(pos);
                        shell.capture_event();
                        return;
                    }
                }
                Event::Mouse(mouse::Event::ButtonPressed(
                    mouse::Button::Left,
                )) => {
                    // cagents: this press closes a menu shown there, and
                    // still places the caret.
                    state.context_menu_position = None;
                }
                _ => {}
            }
        }

        // Process pending edits from context menu
        // publishes via on_edit so the app calls content.perform().
        {
            let state = tree.state.downcast_mut::<State<Highlighter>>();
            if let Some(action) = state.pending_edit.take() {
                if let Some(on_edit) = self.on_edit.as_ref() {
                    shell.publish((on_edit)(action));
                }
            }
        }

        let Some(on_edit) = self.on_edit.as_ref() else {
            return;
        };

        let state = tree.state.downcast_mut::<State<Highlighter>>();
        let is_redraw = matches!(
            event,
            Event::Window(window::Event::RedrawRequested(_now)),
        );

        match event {
            Event::Window(window::Event::Unfocused) => {
                if let Some(focus) = &mut state.focus {
                    focus.is_window_focused = false;
                }
                state.pending_paste.clear();
            }
            Event::Window(window::Event::Focused) => {
                if let Some(focus) = &mut state.focus {
                    focus.is_window_focused = true;
                    focus.updated_at = Instant::now();

                    shell.request_redraw();
                }
            }
            Event::Window(window::Event::RedrawRequested(now)) => {
                if state.focus.is_some() {
                    for text in state.pending_paste.drain_ready() {
                        shell.publish(on_edit(Action::Edit(Edit::Paste(
                            Arc::new(text),
                        ))));
                    }
                }
                if let Some(focus) = &mut state.focus
                    && focus.is_window_focused
                {
                    focus.now = *now;

                    if let Some(next) = text::Blink::current()
                        .next_frame(focus.now - focus.updated_at)
                    {
                        shell.request_redraw_at(focus.now + next);
                    }
                }
            }
            _ => {}
        }

        // A key held down on the control that gave this editor focus keeps
        // repeating here: a held Enter would send or break lines in a draft
        // its press never reached.
        let refused = matches!(
            event,
            Event::Keyboard(key) if !state.held.admits(key, state.focus.is_some())
        );

        if let Some(update) = Update::from_event(
            event,
            state,
            layout.bounds(),
            self.padding,
            cursor,
            self.key_binding.as_deref(),
        ) {
            // Taken but not acted on; a key the editor leaves alone, such
            // as a held Tab moving on through the window, still passes.
            if refused {
                shell.capture_event();
                return;
            }
            match update {
                Update::Click(click) => {
                    // With Shift every press moves the selection's end, as a
                    // drag does, and none is the first of a double click.
                    let extends = state.modifiers.shift();
                    let action = match click.kind() {
                        _ if extends => Action::Drag(click.position()),
                        mouse::click::Kind::Single => {
                            Action::Click(click.position())
                        }
                        mouse::click::Kind::Double => Action::SelectWord,
                        mouse::click::Kind::Triple => Action::SelectLine,
                    };

                    state.focus = Some(Focus::now());
                    state.last_click = (!extends).then_some(click);
                    state.drag_click = Some(if extends {
                        mouse::click::Kind::Single
                    } else {
                        click.kind()
                    });

                    shell.publish(on_edit(action));
                    shell.capture_event();
                }
                Update::Drag(position) => {
                    shell.publish(on_edit(Action::Drag(position)));
                }
                Update::Release => {
                    // A finished selection becomes the primary selection.
                    // Every editor hears the release; only the one the press
                    // was in may publish.
                    if state.drag_click.take().is_some()
                        && let Some(selection) = self
                            .content
                            .selection()
                            .filter(|selection| !selection.is_empty())
                    {
                        clipboard.write(clipboard::Kind::Primary, selection);
                    }
                }
                Update::PastePrimary(position) => {
                    shell.publish(on_edit(Action::Click(position)));
                    state
                        .pending_paste
                        .request(clipboard, clipboard::Kind::Primary);
                    state.focus = Some(Focus::now());
                    shell.capture_event();
                }
                Update::Scroll(lines) => {
                    let bounds = self.content.inner.borrow().editor.bounds();

                    if bounds.height >= i32::MAX as f32 {
                        return;
                    }

                    let lines = lines + state.partial_scroll;
                    state.partial_scroll = lines.fract();

                    shell.publish(on_edit(Action::Scroll {
                        lines: lines as i32,
                    }));
                    shell.capture_event();
                }
                Update::InputMethod(update) => match update {
                    Ime::Toggle(is_open) => {
                        state.preedit =
                            is_open.then(input_method::Preedit::new);

                        shell.request_redraw();
                    }
                    Ime::Preedit { content, selection } => {
                        state.preedit = Some(input_method::Preedit {
                            content,
                            selection,
                            text_size: self.text_size,
                        });

                        shell.request_redraw();
                    }
                    Ime::Commit(text) => {
                        shell.publish(on_edit(Action::Edit(Edit::Paste(
                            Arc::new(text),
                        ))));

                        if let Some(focus) = &mut state.focus {
                            focus.updated_at = Instant::now();
                        }
                    }
                },
                Update::Binding(binding) => {
                    fn apply_binding<
                        H: text::Highlighter,
                        R: text::Renderer,
                        Message,
                    >(
                        binding: Binding<Message>,
                        content: &Content<R>,
                        state: &mut State<H>,
                        on_edit: &dyn Fn(Action) -> Message,
                        clipboard: &mut dyn Clipboard,
                        shell: &mut Shell<'_, Message>,
                    ) {
                        let mut publish =
                            |action| shell.publish(on_edit(action));

                        match binding {
                            Binding::Unfocus => {
                                state.focus = None;
                                state.drag_click = None;
                                state.pending_paste.clear();
                            }
                            Binding::Copy => {
                                if let Some(selection) = content.selection() {
                                    clipboard.write(
                                        clipboard::Kind::Standard,
                                        selection,
                                    );
                                }
                            }
                            Binding::Cut => {
                                if let Some(selection) = content.selection() {
                                    clipboard.write(
                                        clipboard::Kind::Standard,
                                        selection,
                                    );

                                    publish(Action::Edit(Edit::Delete));
                                }
                            }
                            Binding::Paste => {
                                state.pending_paste.request(
                                    clipboard,
                                    clipboard::Kind::Standard,
                                );
                            }
                            Binding::Move(motion) => {
                                publish(Action::Move(motion));
                            }
                            Binding::Select(motion) => {
                                publish(Action::Select(motion));
                            }
                            Binding::SelectWord => {
                                publish(Action::SelectWord);
                            }
                            Binding::SelectLine => {
                                publish(Action::SelectLine);
                            }
                            Binding::SelectAll => {
                                publish(Action::SelectAll);
                            }
                            Binding::Insert(c) => {
                                publish(Action::Edit(Edit::Insert(c)));
                            }
                            Binding::Enter => {
                                publish(Action::Edit(Edit::Enter));
                            }
                            Binding::Backspace => {
                                publish(Action::Edit(Edit::Backspace));
                            }
                            Binding::Delete => {
                                publish(Action::Edit(Edit::Delete));
                            }
                            Binding::DeleteWordBackward => {
                                if content.selection().is_none() {
                                    publish(Action::Select(
                                        Motion::PreviousWord,
                                    ));
                                }
                                publish(Action::Edit(Edit::Backspace));
                            }
                            Binding::DeleteWordForward => {
                                if content.selection().is_none() {
                                    publish(Action::Select(Motion::NextWord));
                                }
                                publish(Action::Edit(Edit::Delete));
                            }
                            Binding::DeleteLineBackward => {
                                if content.selection().is_none() {
                                    publish(Action::Select(Motion::Home));
                                }
                                publish(Action::Edit(Edit::Backspace));
                            }
                            Binding::DeleteLineForward => {
                                if content.selection().is_none() {
                                    publish(Action::Select(Motion::End));
                                }
                                publish(Action::Edit(Edit::Delete));
                            }
                            Binding::Sequence(sequence) => {
                                for binding in sequence {
                                    apply_binding(
                                        binding, content, state, on_edit,
                                        clipboard, shell,
                                    );
                                }
                            }
                            Binding::Custom(message) => {
                                shell.publish(message);
                            }
                        }
                    }

                    if !matches!(binding, Binding::Unfocus) {
                        shell.capture_event();
                    }

                    apply_binding(
                        binding,
                        self.content,
                        state,
                        on_edit,
                        clipboard,
                        shell,
                    );

                    if let Some(focus) = &mut state.focus {
                        focus.updated_at = Instant::now();
                    }
                }
            }
        }

        let status = {
            let is_disabled = self.on_edit.is_none();
            let is_hovered = cursor.is_over(layout.bounds());

            if is_disabled {
                Status::Disabled
            } else if state.focus.is_some() {
                Status::Focused { is_hovered }
            } else if is_hovered {
                Status::Hovered
            } else {
                Status::Active
            }
        };

        if is_redraw {
            self.last_status = Some(status);

            shell.request_input_method(
                &self.input_method(state, renderer, layout),
            );
        } else if self
            .last_status
            .is_some_and(|last_status| status != last_status)
        {
            shell.request_redraw();
        }
    }

    fn draw(
        &self,
        tree: &widget::Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        defaults: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();

        let mut internal = self.content.inner.borrow_mut();
        let state = tree.state.downcast_ref::<State<Highlighter>>();

        let font = self.font.unwrap_or_else(|| renderer.default_font());

        let theme_name = theme.name();

        if state
            .last_theme
            .borrow()
            .as_ref()
            .is_none_or(|last_theme| last_theme != theme_name)
        {
            state.highlighter.borrow_mut().change_line(0);
            let _ =
                state.last_theme.borrow_mut().replace(theme_name.to_owned());
        }

        internal.editor.highlight(
            font,
            state.highlighter.borrow_mut().deref_mut(),
            |highlight| (self.highlighter_format)(highlight, theme),
        );

        let style = self.current_style(theme);
        let drawn_bounds = self.drawn_bounds(
            bounds.shrink(self.padding),
            style.border.width,
            defaults.scale_factor,
        );

        renderer.fill_quad(
            renderer::Quad {
                bounds,
                border: style.border,
                ..renderer::Quad::default()
            },
            style.background,
        );

        let text_bounds = bounds.shrink(self.padding);

        if internal.editor.is_empty() {
            if let Some(placeholder) = self.placeholder.clone() {
                renderer.fill_text(
                    Text {
                        content: placeholder.into_owned(),
                        bounds: text_bounds.size(),
                        size: self
                            .text_size
                            .unwrap_or_else(|| renderer.default_size()),
                        line_height: self.line_height,
                        font,
                        align_x: text::Alignment::Default,
                        align_y: alignment::Vertical::Top,
                        shaping: text::Shaping::Advanced,
                        wrapping: self.wrapping,
                        ellipsize: self.ellipsize,
                    },
                    text_bounds.position(),
                    style.placeholder,
                    text_bounds,
                );
            }
        } else {
            renderer.fill_editor(
                &internal.editor,
                text_bounds.position(),
                style.value,
                drawn_bounds,
            );
        }

        let translation = text_bounds.position() - Point::ORIGIN;

        if let Some(focus) = state.focus.as_ref() {
            match internal.editor.selection() {
                Selection::Caret(position) if focus.is_cursor_visible() => {
                    let cursor =
                        Rectangle::new(
                            position + translation,
                            Size::new(
                                1.0,
                                self.line_height
                                    .to_absolute(self.text_size.unwrap_or_else(
                                        || renderer.default_size(),
                                    ))
                                    .into(),
                            ),
                        );

                    if let Some(clipped_cursor) =
                        drawn_bounds.intersection(&cursor)
                    {
                        renderer.fill_quad(
                            renderer::Quad {
                                bounds: clipped_cursor,
                                ..renderer::Quad::default()
                            },
                            style.value,
                        );
                    }
                }
                Selection::Range(ranges) => {
                    for range in ranges.into_iter().filter_map(|range| {
                        drawn_bounds.intersection(&(range + translation))
                    }) {
                        renderer.fill_quad(
                            renderer::Quad {
                                bounds: range,
                                ..renderer::Quad::default()
                            },
                            style.selection,
                        );
                    }
                }
                Selection::Caret(_) => {}
            }
        }
    }

    fn mouse_interaction(
        &self,
        _tree: &widget::Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        let is_disabled = self.on_edit.is_none();

        if cursor.is_over(layout.bounds()) {
            if is_disabled {
                mouse::Interaction::NotAllowed
            } else {
                mouse::Interaction::Text
            }
        } else {
            mouse::Interaction::default()
        }
    }

    fn operate(
        &mut self,
        tree: &mut widget::Tree,
        layout: Layout<'_>,
        _renderer: &Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        let state = tree.state.downcast_mut::<State<Highlighter>>();

        operation.focusable(self.id.as_ref(), layout.bounds(), state);
    }

    fn id(&self) -> Option<widget::Id> {
        self.id.clone()
    }
    fn set_id(&mut self, id: widget::Id) {
        self.id = Some(id);
    }
}

impl<'a, Highlighter, Message, Theme, Renderer>
    From<TextEditor<'a, Highlighter, Message, Theme, Renderer>>
    for Element<'a, Message, Theme, Renderer>
where
    Highlighter: text::Highlighter,
    Message: 'a,
    Theme: Catalog + 'a,
    Renderer: text::Renderer,
{
    fn from(
        text_editor: TextEditor<'a, Highlighter, Message, Theme, Renderer>,
    ) -> Self {
        Self::new(text_editor)
    }
}

/// A binding to an action in the [`TextEditor`].
#[derive(Debug, Clone, PartialEq)]
pub enum Binding<Message> {
    /// Unfocus the [`TextEditor`].
    Unfocus,
    /// Copy the selection of the [`TextEditor`].
    Copy,
    /// Cut the selection of the [`TextEditor`].
    Cut,
    /// Paste the clipboard contents in the [`TextEditor`].
    Paste,
    /// Apply a [`Motion`].
    Move(Motion),
    /// Select text with a given [`Motion`].
    Select(Motion),
    /// Select the word at the current cursor.
    SelectWord,
    /// Select the line at the current cursor.
    SelectLine,
    /// Select the entire buffer.
    SelectAll,
    /// Insert the given character.
    Insert(char),
    /// Break the current line.
    Enter,
    /// Delete the previous character.
    Backspace,
    /// Delete the next character.
    Delete,
    /// Delete the selection, or otherwise the previous word.
    DeleteWordBackward,
    /// Delete the selection, or otherwise the next word.
    DeleteWordForward,
    /// Delete the selection, or otherwise to the start of the line.
    DeleteLineBackward,
    /// Delete the selection, or otherwise to the end of the line.
    DeleteLineForward,
    /// A sequence of bindings to execute.
    Sequence(Vec<Self>),
    /// Produce the given message.
    Custom(Message),
}

/// A key press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyPress {
    /// The original key pressed without modifiers applied to it.
    ///
    /// You should use this key for combinations (e.g. Ctrl+C).
    pub key: keyboard::Key,
    /// The key pressed with modifiers applied to it.
    ///
    /// You should use this key for any single key bindings (e.g. motions).
    pub modified_key: keyboard::Key,
    /// The physical key pressed.
    ///
    /// You should use this key for layout-independent bindings.
    pub physical_key: keyboard::key::Physical,
    /// The state of the keyboard modifiers.
    pub modifiers: keyboard::Modifiers,
    /// The text produced by the key press.
    pub text: Option<SmolStr>,
    /// The current [`Status`] of the [`TextEditor`].
    pub status: Status,
    /// Whether the press repeats a key that is still held down.
    pub repeat: bool,
    /// Whether an input method has text under way that it hasn't given to the
    /// [`TextEditor`] yet.
    pub composing: bool,
}

impl<Message> Binding<Message> {
    /// Whether this binding would change the editor's text.
    pub fn is_edit(&self) -> bool {
        match self {
            Self::Cut
            | Self::Paste
            | Self::Insert(_)
            | Self::Enter
            | Self::Backspace
            | Self::Delete
            | Self::DeleteWordBackward
            | Self::DeleteWordForward
            | Self::DeleteLineBackward
            | Self::DeleteLineForward => true,
            Self::Sequence(sequence) => sequence.iter().any(Self::is_edit),
            Self::Unfocus
            | Self::Copy
            | Self::Move(_)
            | Self::Select(_)
            | Self::SelectWord
            | Self::SelectLine
            | Self::SelectAll
            | Self::Custom(_) => false,
        }
    }

    /// Returns the default [`Binding`] for the given key press.
    pub fn from_key_press(event: KeyPress) -> Option<Self> {
        let KeyPress {
            key,
            modified_key,
            physical_key,
            modifiers,
            text,
            status,
            ..
        } = event;

        if !matches!(status, Status::Focused { .. }) {
            return None;
        }

        let held = modifiers.difference(keyboard::Modifiers::CAPS_LOCK);

        let combination = match key.to_latin(physical_key) {
            Some('c') if command_only(modifiers) => Some(Self::Copy),
            Some('x') if command_only(modifiers) => Some(Self::Cut),
            Some('v') if paste_modifiers(modifiers) => Some(Self::Paste),
            Some('a') if command_only(modifiers) => Some(Self::SelectAll),
            _ => None,
        };

        if let Some(binding) = combination {
            return Some(binding);
        }

        let alt_clipboard = match key.as_ref() {
            keyboard::Key::Named(key::Named::Insert)
                if held == keyboard::Modifiers::SHIFT =>
            {
                Some(Self::Paste)
            }
            keyboard::Key::Named(key::Named::Insert)
                if command_only(modifiers) =>
            {
                Some(Self::Copy)
            }
            keyboard::Key::Named(key::Named::Delete)
                if held == keyboard::Modifiers::SHIFT =>
            {
                Some(Self::Cut)
            }
            _ => None,
        };

        if let Some(binding) = alt_clipboard {
            return Some(binding);
        }

        #[cfg(target_os = "macos")]
        let macos_shortcut = convert_macos_shortcut(&key, modifiers);
        #[cfg(not(target_os = "macos"))]
        let macos_shortcut: Option<keyboard::Key> = None;

        let is_macos_shortcut = macos_shortcut.is_some();
        let modified_key = macos_shortcut.unwrap_or(modified_key);

        match modified_key.as_ref() {
            keyboard::Key::Named(key::Named::Enter) => {
                if held.is_empty() || held == keyboard::Modifiers::SHIFT {
                    Some(Self::Enter)
                } else {
                    None
                }
            }
            keyboard::Key::Named(key::Named::Backspace) => {
                if is_macos_shortcut
                    || held.is_empty()
                    || held == keyboard::Modifiers::SHIFT
                {
                    Some(Self::Backspace)
                } else if word_delete_modifiers(modifiers) {
                    Some(Self::DeleteWordBackward)
                } else if line_delete_modifiers(modifiers) {
                    Some(Self::DeleteLineBackward)
                } else {
                    None
                }
            }
            keyboard::Key::Named(key::Named::Delete)
                if text.is_none() || text.as_deref() == Some("\u{7f}") =>
            {
                if is_macos_shortcut || held.is_empty() {
                    Some(Self::Delete)
                } else if word_delete_modifiers(modifiers) {
                    Some(Self::DeleteWordForward)
                } else if line_delete_modifiers(modifiers) {
                    Some(Self::DeleteLineForward)
                } else {
                    None
                }
            }
            keyboard::Key::Named(key::Named::Escape) => {
                if held.is_empty() {
                    Some(Self::Unfocus)
                } else {
                    None
                }
            }
            _ => {
                if !modifiers.control()
                    && !modifiers.logo()
                    && let Some(text) = text
                {
                    // cagents: a compose sequence, a dead key that doesn't
                    // combine or a ligature key types several characters.
                    let mut typed: Vec<Self> = text
                        .chars()
                        .filter(|c| !c.is_control())
                        .map(Self::Insert)
                        .collect();

                    if typed.len() > 1 {
                        Some(Self::Sequence(typed))
                    } else {
                        typed.pop()
                    }
                } else if let keyboard::Key::Named(named_key) =
                    modified_key.as_ref()
                {
                    let motion = motion(named_key)?;

                    let motion = if modifiers.macos_command() {
                        match motion {
                            Motion::Left => Motion::Home,
                            Motion::Right => Motion::End,
                            Motion::Up => Motion::DocumentStart,
                            Motion::Down => Motion::DocumentEnd,
                            _ => motion,
                        }
                    } else {
                        motion
                    };

                    let motion = if modifiers.jump() {
                        motion.widen()
                    } else {
                        motion
                    };

                    Some(if modifiers.shift() {
                        Self::Select(motion)
                    } else {
                        Self::Move(motion)
                    })
                } else {
                    None
                }
            }
        }
    }
}

enum Update<Message> {
    Click(mouse::Click),
    Drag(Point),
    Release,
    /// A middle click: the caret goes there, then the primary selection in.
    PastePrimary(Point),
    Scroll(f32),
    InputMethod(Ime),
    Binding(Binding<Message>),
}

enum Ime {
    Toggle(bool),
    Preedit {
        content: String,
        selection: Option<ops::Range<usize>>,
    },
    Commit(String),
}

impl<Message> Update<Message> {
    fn from_event<H: Highlighter>(
        event: &Event,
        state: &State<H>,
        bounds: Rectangle,
        padding: Padding,
        cursor: mouse::Cursor,
        key_binding: Option<&dyn Fn(KeyPress) -> Option<Binding<Message>>>,
    ) -> Option<Self> {
        let binding = |binding| Some(Update::Binding(binding));

        match event {
            Event::Mouse(event) => match event {
                mouse::Event::ButtonPressed(mouse::Button::Left) => {
                    if let Some(cursor_position) = cursor.position_in(bounds) {
                        let cursor_position = cursor_position
                            - Vector::new(padding.left, padding.top);

                        let click = mouse::Click::new(
                            cursor_position,
                            mouse::Button::Left,
                            state.last_click,
                        );

                        Some(Update::Click(click))
                    } else if state.focus.is_some() {
                        binding(Binding::Unfocus)
                    } else {
                        None
                    }
                }
                mouse::Event::ButtonReleased(mouse::Button::Left) => {
                    Some(Update::Release)
                }
                mouse::Event::ButtonPressed(mouse::Button::Middle) => {
                    cursor.position_in(bounds).map(|position| {
                        Update::PastePrimary(
                            position - Vector::new(padding.left, padding.top),
                        )
                    })
                }
                mouse::Event::CursorMoved { .. } => match state.drag_click {
                    Some(mouse::click::Kind::Single) => {
                        let cursor_position = cursor.position_in(bounds)?
                            - Vector::new(padding.left, padding.top);

                        Some(Update::Drag(cursor_position))
                    }
                    _ => None,
                },
                mouse::Event::WheelScrolled { delta }
                    if cursor.is_over(bounds) =>
                {
                    Some(Update::Scroll(match delta {
                        mouse::ScrollDelta::Lines { y, .. } => {
                            if y.abs() > 0.0 {
                                y.signum() * -(y.abs() * 4.0).max(1.0)
                            } else {
                                0.0
                            }
                        }
                        mouse::ScrollDelta::Pixels { y, .. } => -y / 4.0,
                    }))
                }
                _ => None,
            },
            Event::InputMethod(event) => match event {
                input_method::Event::Opened | input_method::Event::Closed => {
                    Some(Update::InputMethod(Ime::Toggle(matches!(
                        event,
                        input_method::Event::Opened
                    ))))
                }
                input_method::Event::Preedit(content, selection)
                    if state.focus.is_some() =>
                {
                    Some(Update::InputMethod(Ime::Preedit {
                        content: content.clone(),
                        selection: selection.clone(),
                    }))
                }
                input_method::Event::Commit(content)
                    if state.focus.is_some() =>
                {
                    Some(Update::InputMethod(Ime::Commit(content.clone())))
                }
                _ => None,
            },
            Event::Keyboard(keyboard::Event::KeyPressed {
                key,
                modified_key,
                physical_key,
                modifiers,
                text,
                repeat,
                ..
            }) => {
                let status = if state.focus.is_some() {
                    Status::Focused {
                        is_hovered: cursor.is_over(bounds),
                    }
                } else {
                    Status::Active
                };

                let key_press = KeyPress {
                    key: key.clone(),
                    modified_key: modified_key.clone(),
                    physical_key: *physical_key,
                    modifiers: *modifiers,
                    text: text.clone(),
                    status,
                    repeat: *repeat,
                    composing: state
                        .preedit
                        .as_ref()
                        .is_some_and(|preedit| !preedit.content.is_empty()),
                };

                if let Some(key_binding) = key_binding {
                    key_binding(key_press)
                } else {
                    Binding::from_key_press(key_press)
                }
                .map(Self::Binding)
            }
            _ => None,
        }
    }
}

fn motion(key: key::Named) -> Option<Motion> {
    match key {
        key::Named::ArrowLeft => Some(Motion::Left),
        key::Named::ArrowRight => Some(Motion::Right),
        key::Named::ArrowUp => Some(Motion::Up),
        key::Named::ArrowDown => Some(Motion::Down),
        key::Named::Home => Some(Motion::Home),
        key::Named::End => Some(Motion::End),
        key::Named::PageUp => Some(Motion::PageUp),
        key::Named::PageDown => Some(Motion::PageDown),
        _ => None,
    }
}

/// The possible status of a [`TextEditor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// The [`TextEditor`] can be interacted with.
    Active,
    /// The [`TextEditor`] is being hovered.
    Hovered,
    /// The [`TextEditor`] is focused.
    Focused {
        /// Whether the [`TextEditor`] is hovered, while focused.
        is_hovered: bool,
    },
    /// The [`TextEditor`] cannot be interacted with.
    Disabled,
}

/// The appearance of a text input.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Style {
    /// The [`Background`] of the text input.
    pub background: Background,
    /// The [`Border`] of the text input.
    pub border: Border,
    /// The [`Color`] of the placeholder of the text input.
    pub placeholder: Color,
    /// The [`Color`] of the value of the text input.
    pub value: Color,
    /// The [`Color`] of the selection of the text input.
    pub selection: Color,
}

/// The theme catalog of a [`TextEditor`].
pub trait Catalog: theme::Base {
    /// The item class of the [`Catalog`].
    type Class<'a>;

    /// The default class produced by the [`Catalog`].
    fn default<'a>() -> Self::Class<'a>;

    /// The [`Style`] of a class with the given status.
    fn style(&self, class: &Self::Class<'_>, status: Status) -> Style;
}

/// A styling function for a [`TextEditor`].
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

/// The default style of a [`TextEditor`].
pub fn default(theme: &Theme, status: Status) -> Style {
    let palette = theme.extended_palette();

    let active = Style {
        background: Background::Color(palette.background.base.color),
        border: Border {
            radius: 2.0.into(),
            width: 1.0,
            color: palette.background.strong.color,
        },
        placeholder: palette.secondary.base.color,
        value: palette.background.base.text,
        selection: palette.primary.weak.color,
    };

    match status {
        Status::Active => active,
        Status::Hovered => Style {
            border: Border {
                color: palette.background.base.text,
                ..active.border
            },
            ..active
        },
        Status::Focused { .. } => Style {
            border: Border {
                color: palette.primary.strong.color,
                ..active.border
            },
            ..active
        },
        Status::Disabled => Style {
            background: Background::Color(palette.background.weak.color),
            value: active.placeholder,
            placeholder: palette.background.strongest.color,
            ..active
        },
    }
}

pub(crate) fn command_only(modifiers: keyboard::Modifiers) -> bool {
    modifiers.difference(keyboard::Modifiers::CAPS_LOCK)
        == keyboard::Modifiers::COMMAND
}

pub(crate) fn paste_modifiers(modifiers: keyboard::Modifiers) -> bool {
    modifiers
        .difference(keyboard::Modifiers::CAPS_LOCK | keyboard::Modifiers::SHIFT)
        == keyboard::Modifiers::COMMAND
}

pub(crate) fn word_delete_modifiers(modifiers: keyboard::Modifiers) -> bool {
    let held = modifiers.difference(keyboard::Modifiers::CAPS_LOCK);
    if cfg!(target_os = "macos") {
        held == keyboard::Modifiers::ALT
    } else {
        held == keyboard::Modifiers::CTRL
    }
}

pub(crate) fn line_delete_modifiers(modifiers: keyboard::Modifiers) -> bool {
    cfg!(target_os = "macos")
        && modifiers.difference(keyboard::Modifiers::CAPS_LOCK)
            == keyboard::Modifiers::LOGO
}

#[cfg(target_os = "macos")]
pub(crate) fn convert_macos_shortcut(
    key: &keyboard::Key,
    modifiers: keyboard::Modifiers,
) -> Option<keyboard::Key> {
    if modifiers != keyboard::Modifiers::CTRL {
        return None;
    }

    let key = match key.as_ref() {
        keyboard::Key::Character("b") => key::Named::ArrowLeft,
        keyboard::Key::Character("f") => key::Named::ArrowRight,
        keyboard::Key::Character("a") => key::Named::Home,
        keyboard::Key::Character("e") => key::Named::End,
        keyboard::Key::Character("h") => key::Named::Backspace,
        keyboard::Key::Character("d") => key::Named::Delete,
        _ => return None,
    };

    Some(keyboard::Key::Named(key))
}

use crate::core::widget::text::HasSelectableText;

impl<Highlighter, Message, Theme, Renderer> HasSelectableText
    for TextEditor<'_, Highlighter, Message, Theme, Renderer>
where
    Highlighter: text::Highlighter,
    Theme: Catalog,
    Renderer: text::Renderer,
{
    fn selected_text(&self, _tree: &widget::Tree) -> Option<String> {
        self.content.selection()
    }

    fn select_all(&self, tree: &mut widget::Tree) {
        let state = tree.state.downcast_mut::<State<Highlighter>>();
        state.pending_edit = Some(Action::SelectAll);
    }

    fn is_editable(&self) -> bool {
        self.on_edit.is_some()
    }

    fn is_focused(&self, tree: &widget::Tree) -> bool {
        tree.state.downcast_ref::<State<Highlighter>>().is_focused()
    }

    fn context_menu_position(&self, tree: &widget::Tree) -> Option<Point> {
        tree.state
            .downcast_ref::<State<Highlighter>>()
            .context_menu_position
    }

    fn set_context_menu_position(
        &self,
        tree: &mut widget::Tree,
        pos: Option<Point>,
    ) {
        tree.state
            .downcast_mut::<State<Highlighter>>()
            .context_menu_position = pos;
    }

    fn delete_selection(&self, tree: &mut widget::Tree) -> Option<String> {
        let state = tree.state.downcast_mut::<State<Highlighter>>();
        state.pending_edit = Some(Action::Edit(Edit::Delete));
        Some(String::new())
    }

    fn request_paste(
        &self,
        tree: &mut widget::Tree,
        clipboard: &dyn Clipboard,
    ) {
        if self.on_edit.is_some() {
            tree.state
                .downcast_mut::<State<Highlighter>>()
                .pending_paste
                .request(clipboard, clipboard::Kind::Standard);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn focused_press(
        letter: &'static str,
        code: key::Code,
        modifiers: keyboard::Modifiers,
    ) -> KeyPress {
        KeyPress {
            key: keyboard::Key::Character(letter.into()),
            modified_key: keyboard::Key::Character(letter.into()),
            physical_key: key::Physical::Code(code),
            modifiers,
            text: None,
            status: Status::Focused { is_hovered: false },
            repeat: false,
            composing: false,
        }
    }

    #[test]
    fn clipboard_and_select_all_require_exact_command_modifier() {
        use keyboard::Modifiers;

        let command = Modifiers::COMMAND;
        let other = if cfg!(target_os = "macos") {
            Modifiers::CTRL
        } else {
            Modifiers::LOGO
        };

        for (letter, code, expected) in [
            ("a", key::Code::KeyA, Binding::<()>::SelectAll),
            ("c", key::Code::KeyC, Binding::Copy),
            ("x", key::Code::KeyX, Binding::Cut),
        ] {
            assert_eq!(
                Binding::from_key_press(focused_press(letter, code, command)),
                Some(expected.clone()),
            );
            assert_eq!(
                Binding::from_key_press(focused_press(
                    letter,
                    code,
                    command | Modifiers::CAPS_LOCK,
                )),
                Some(expected),
            );
            for extra in [Modifiers::SHIFT, Modifiers::ALT, other] {
                assert_eq!(
                    Binding::<()>::from_key_press(focused_press(
                        letter,
                        code,
                        command | extra,
                    )),
                    None,
                );
            }
        }

        assert_eq!(
            Binding::<()>::from_key_press(focused_press(
                "v",
                key::Code::KeyV,
                command,
            )),
            Some(Binding::Paste),
        );
        assert_eq!(
            Binding::<()>::from_key_press(focused_press(
                "v",
                key::Code::KeyV,
                command | Modifiers::SHIFT,
            )),
            Some(Binding::Paste),
        );
        assert_eq!(
            Binding::<()>::from_key_press(focused_press(
                "v",
                key::Code::KeyV,
                command | Modifiers::ALT,
            )),
            None,
        );
        assert_eq!(
            Binding::<()>::from_key_press(focused_press(
                "v",
                key::Code::KeyV,
                command | other,
            )),
            None,
        );
    }

    #[test]
    fn word_and_line_deletions_and_exact_modifiers_work_by_default() {
        use keyboard::Modifiers;

        let named = |key: key::Named, modifiers: Modifiers| KeyPress {
            key: keyboard::Key::Named(key),
            modified_key: keyboard::Key::Named(key),
            physical_key: key::Physical::Unidentified(
                key::NativeCode::Unidentified,
            ),
            modifiers,
            text: None,
            status: Status::Focused { is_hovered: false },
            repeat: false,
            composing: false,
        };

        let word = if cfg!(target_os = "macos") {
            Modifiers::ALT
        } else {
            Modifiers::CTRL
        };
        assert_eq!(
            Binding::<()>::from_key_press(named(key::Named::Backspace, word)),
            Some(Binding::DeleteWordBackward),
        );
        assert_eq!(
            Binding::<()>::from_key_press(named(
                key::Named::Backspace,
                word | Modifiers::CAPS_LOCK,
            )),
            Some(Binding::DeleteWordBackward),
        );
        assert_eq!(
            Binding::<()>::from_key_press(named(key::Named::Delete, word)),
            Some(Binding::DeleteWordForward),
        );
        assert_eq!(
            Binding::<()>::from_key_press(named(
                key::Named::Backspace,
                word | Modifiers::SHIFT,
            )),
            None,
        );
        assert_eq!(
            Binding::<()>::from_key_press(named(
                key::Named::Backspace,
                Modifiers::empty(),
            )),
            Some(Binding::Backspace),
        );
        assert_eq!(
            Binding::<()>::from_key_press(named(
                key::Named::Delete,
                Modifiers::SHIFT,
            )),
            Some(Binding::Cut),
        );
        assert_eq!(
            Binding::<()>::from_key_press(named(
                key::Named::Delete,
                Modifiers::CTRL | Modifiers::SHIFT,
            )),
            None,
        );
        assert_eq!(
            Binding::<()>::from_key_press(named(
                key::Named::Enter,
                Modifiers::CTRL,
            )),
            None,
        );
        assert_eq!(
            Binding::<()>::from_key_press(named(
                key::Named::Enter,
                Modifiers::SHIFT,
            )),
            Some(Binding::Enter),
        );
        assert_eq!(
            Binding::<()>::from_key_press(named(
                key::Named::Escape,
                Modifiers::CTRL,
            )),
            None,
        );
        assert!(Binding::<()>::DeleteWordBackward.is_edit());
        assert!(Binding::<()>::DeleteWordForward.is_edit());
        assert!(!Binding::<()>::Copy.is_edit());
    }
}
