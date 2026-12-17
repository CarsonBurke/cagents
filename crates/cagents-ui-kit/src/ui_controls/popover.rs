//! The anchored popup surface and its menu rows.

use std::borrow::Cow;

use cosmic::{
    Element,
    iced::{self, Length},
    widget,
};

use crate::design::{self, space};

/// How an open popover closes, and where the keyboard goes when it does.
///
/// Escape, or a Close control in the popover, *dismisses* it with the
/// message built from its opener: wherever keyboard focus was when it
/// opened, usually the control that opened it. Its handler hands focus back
/// there with [`return_focus`], so a keyboard reader keeps their place. A
/// Close clicked with the pointer leaves focus where the click put it, as a
/// press outside does.
///
/// A press outside *closes* it with `outside`, and focus stays wherever that
/// press put it: moving it to the opener would take the keyboard from a
/// field the press had just focused. A press on the popover's anchor is not
/// outside, since the anchor is usually the control that toggles it; a
/// [`popover_menu`] and [`Close::placed_by_anchor`] are the exceptions.
#[derive(Clone, Debug)]
pub struct Close<Message> {
    outside: Message,
    dismiss: Message,
    /// Where Escape returns the keyboard.
    opener: widget::Id,
    /// Whether Escape dismisses it wherever the keyboard is, rather than
    /// only from inside it.
    from_anywhere: bool,
    closes: Outside,
}

/// What closes a popover from outside its surface.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Outside {
    /// A press beyond the anchor too, which toggles it: COSMIC's own test.
    BeyondAnchor,
    /// A press anywhere outside it but on these controls in its anchor,
    /// which toggle it, so a press there must not close it first.
    BesideToggles(Vec<widget::Id>),
    /// As a native menu closes: any press outside it, the wheel over the
    /// surface it was opened on, and the window losing focus.
    Menu,
}

impl<Message> Close<Message> {
    /// Closes with `outside` on a press outside, and with `dismiss`, told
    /// the `opener` to return focus to, on Escape.
    pub fn new(
        outside: Message,
        opener: widget::Id,
        dismiss: impl FnOnce(widget::Id) -> Message,
    ) -> Self {
        Self {
            outside,
            dismiss: dismiss(opener.clone()),
            opener,
            from_anywhere: true,
            closes: Outside::BeyondAnchor,
        }
    }

    /// Closes on a press on the anchor too, but for one on `toggles`, the
    /// controls in it that open and close the popover: for an anchor that
    /// only places it, such as a composer footer that a picker opens above.
    /// A press elsewhere on the anchor still does what it would.
    #[must_use]
    pub fn placed_by_anchor(mut self, toggles: impl IntoIterator<Item = widget::Id>) -> Self {
        self.closes = Outside::BesideToggles(toggles.into_iter().collect());
        self
    }

    /// Answers Escape only while the keyboard is inside the popover, as
    /// one that opened by itself must: the keyboard is still wherever the
    /// reader was, such as a terminal whose program reads Escape.
    #[must_use]
    pub fn only_from_inside(mut self) -> Self {
        self.from_anywhere = false;
        self
    }

    /// The message a Close control in the popover sends: the one Escape
    /// sends.
    pub fn dismiss(&self) -> Message
    where
        Message: Clone,
    {
        self.dismiss.clone()
    }
}

/// Focus `opener` again, as a dismissed popover's handler does, unless the
/// reader closed it with the pointer: see [`Close`]. Focus returned after a
/// click would ring the opener for a reader who isn't on the keyboard, so
/// then a later Tab only continues from it, as it would from focus there.
///
/// Nor is focus returned to the opener of a popover that a surface such as
/// the command palette closed as it took the keyboard over the window, while
/// it holds it: the popover closed because the surface took its place, and
/// the keyboard is the surface's. Any other popover's opener takes it back.
pub fn return_focus<T>(opener: widget::Id) -> iced::Task<T> {
    if crate::interaction::closed_beneath_front(&opener) {
        return iced::Task::none();
    }
    if crate::interaction::pointer_pressed_last() {
        crate::interaction::continue_tab_from(opener);
        return iced::Task::none();
    }
    iced::widget::operation::focus(opener)
}

/// `content` answering Escape with `dismiss`, as a popover's surface does:
/// first when the keyboard is inside it, before a focused field can take
/// the key to blur itself, and otherwise when nothing in it claims the key.
///
/// A popover's surface is an overlay, so it sees the key before the window
/// beneath, such as a terminal whose program reads Escape. While a dialog
/// is open over it, the surface is not drawn, and the dialog answers.
pub fn escape_dismisses<'a, Message: Clone + 'a>(
    content: impl Into<Element<'a, Message>>,
    dismiss: Message,
) -> Element<'a, Message> {
    let unclaimed = dismiss.clone();
    crate::interaction::focused_escape(
        crate::interaction::unclaimed_key(content, move |event| {
            is_escape(event).then(|| unclaimed.clone())
        }),
        move || dismiss.clone(),
    )
}

fn is_escape(event: &cosmic::iced::keyboard::Event) -> bool {
    matches!(
        event,
        cosmic::iced::keyboard::Event::KeyPressed {
            key: cosmic::iced::keyboard::Key::Named(cosmic::iced::keyboard::key::Named::Escape),
            ..
        }
    )
}

/// Shared anchored popup surface. COSMIC owns placement, outside-click dismissal
/// and overlay hit testing; all application popovers share the same frame.
///
/// A press on `anchor` does not close it: the anchor is the control that
/// toggles it. A menu opened at a point on a surface is [`popover_menu`].
pub fn popover<'a, Message: Clone + 'static>(
    anchor: impl Into<Element<'a, Message>>,
    content: Option<Element<'a, Message>>,
    position: widget::popover::Position,
    close: Close<Message>,
) -> Element<'a, Message> {
    framed(
        anchor,
        content,
        position,
        close,
        iced::Padding::new(space::XS),
        design::elevated(),
    )
}

/// A context menu that the application opens itself, at `position`, drawn as
/// COSMIC draws its native context menu: rows the menu's width that highlight
/// whole, in the menu's text colour, with a dimmed row for an action that is
/// unavailable. Build its rows with [`menu_item`].
///
/// Prefer [`crate::interaction::context_menu`], which opens the native menu
/// on a right click by itself. This is for a surface that decides whether a
/// right click is its own first, such as a terminal whose program may be
/// reading the mouse.
///
/// It closes as the native menu does: a press anywhere outside it closes it
/// with the [`Close`]'s `outside` message, including one on `anchor`, which
/// is the surface it was opened on rather than a control that toggles it.
/// That press closes the menu and nothing more, so it neither drops the
/// selection the menu was opened on nor reaches a program reading the mouse;
/// a press elsewhere in the window still does what it would. It also closes
/// when the wheel moves the content beneath it, since its point no longer
/// marks what the reader clicked, and when the window loses focus, so the
/// reader does not come back to a menu left open.
pub fn popover_menu<'a, Message: Clone + 'static>(
    anchor: impl Into<Element<'a, Message>>,
    items: Option<Vec<MenuItem<'a, Message>>>,
    position: widget::popover::Position,
    close: Close<Message>,
) -> Element<'a, Message> {
    framed(
        anchor,
        items.map(menu_rows),
        position,
        Close {
            closes: Outside::Menu,
            ..close
        },
        iced::Padding::new(design::BORDER_WIDTH),
        cosmic::theme::Container::custom(menu_surface),
    )
}

/// The surface a menu drawn as its own window, such as an xdg popup, was
/// opened on. While the menu is open, `close` is set, and it closes the menu
/// as [`popover_menu`] closes its own: a press anywhere in this window, which
/// on `anchor` does nothing more unless it is a right press, which goes on
/// to ask `anchor` for a menu at its point; the wheel over `anchor`; the
/// window losing focus; or `anchor` moving, laid out anywhere other than
/// where it was when the menu opened. Key presses stop here meanwhile, so the
/// application's keyboard subscription can steer the menu without `anchor`
/// also taking them; their releases stop with them, and every other release
/// goes on to `anchor`.
///
/// The widget tree is the same open or closed, so `anchor` keeps its state.
pub fn menu_anchor<'a, Message: Clone + 'a>(
    anchor: impl Into<Element<'a, Message>>,
    close: Option<Message>,
) -> Element<'a, Message> {
    Element::new(Dismissal {
        content: anchor.into(),
        outside: close,
        opener: None,
        closes: Outside::Menu,
        holds_keys: true,
        placed: None,
    })
}

/// A menu's rows framed as [`popover_menu`] frames them, for a menu drawn as
/// its own surface, which the interface scale `scale` enlarges: see
/// [`menu_anchor`]. The surface takes the size the rows lay out at, whatever
/// the theme's density and fonts make them; the surface is opened at
/// [`menu_frame_size`]'s estimate of it.
///
/// A reader hears it as a menu of its rows. Its window keeps the keyboard
/// and steers it, so when any row is [`Steer`]ed the menu holds the reader's
/// focus and names the highlighted row: see
/// [`held_menu`](super::listbox::held_menu).
pub fn menu_frame<'a, Message: 'static>(
    items: Vec<MenuItem<'a, Message>>,
    scale: f32,
) -> Element<'a, Message> {
    static AUTOSIZE: std::sync::LazyLock<widget::Id> =
        std::sync::LazyLock::new(|| widget::Id::new("cagents-menu-surface"));
    static MENU: std::sync::LazyLock<widget::Id> =
        std::sync::LazyLock::new(|| super::listbox::option_id("cagents-menu-surface.menu"));
    let width = menu_frame_width(&items, scale) - 2.0 * design::BORDER_WIDTH;
    let steered = items.iter().any(|item| item.steer.is_some());
    let active = items
        .iter()
        .find_map(|item| item.steer.as_ref().filter(|(_, lit)| *lit))
        .map(|(id, _)| id.clone());
    let items = items
        .into_iter()
        .map(|item| match item.divider {
            true => item,
            false => MenuItem {
                element: super::listbox::menu_item(item.element),
                ..item
            },
        })
        .collect();
    let column = menu_column(items, width);
    let column = if steered {
        super::listbox::held_menu(column, MENU.clone(), "Context menu", active)
    } else {
        super::listbox::menu(column, MENU.clone(), "Context menu")
    };
    cosmic::widget::autosize::autosize(
        widget::container(column)
            .padding(design::BORDER_WIDTH)
            .class(cosmic::theme::Container::custom(menu_surface)),
        AUTOSIZE.clone(),
    )
    .into()
}

/// The width [`menu_frame`] draws `items` at: its rows' and border's, made
/// a whole number of the surface's pixels at `scale`, so the frame's edge
/// is the surface's rather than a blend of the frame and what is under it.
fn menu_frame_width<Message>(items: &[MenuItem<'_, Message>], scale: f32) -> f32 {
    let width = menu_rows_width(items) + 2.0 * design::BORDER_WIDTH;
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    // A hair under a whole pixel is that pixel, not the next; and the
    // frame stops a hair short of it, so the surface the shell rounds up
    // to the frame's width is that pixel too.
    ((width * scale - 1e-3).ceil() - 1e-3) / scale
}

/// The size [`menu_frame`] is likely to draw `items` at, at interface scale
/// `scale`, in the surface's pixels, to open it at: rows the native menu's
/// height, each divider a pixel, and the frame's border.
pub fn menu_frame_size<Message>(items: &[MenuItem<'_, Message>], scale: f32) -> (u32, u32) {
    let height: f32 = items
        .iter()
        .map(|item| if item.divider { 1.0 } else { MENU_ROW_HEIGHT })
        .sum::<f32>()
        + 2.0 * design::BORDER_WIDTH;
    (
        (menu_frame_width(items, scale) * scale).round() as u32,
        (height * scale).ceil() as u32,
    )
}

/// The anchor of a popover drawn as its own surface, such as an xdg popup,
/// which draws above everything the window draws, a browser page's native
/// surface included. Its content is drawn by [`popover_surface`] in that
/// surface's own view.
///
/// While the popover is open, `placed` is set, and it is told where `anchor`
/// is laid out, in the window's coordinates, when the popover opens and
/// whenever the anchor moves after, so the surface can be placed beside it
/// and follow it. It closes as [`popover`] does: a press in the window but
/// beyond the anchor closes it with the [`Close`]'s `outside` and goes on to
/// do what it would, and a press on the anchor is the toggle's own.
///
/// The widget tree is the same open or closed, so `anchor` keeps its state.
pub fn surface_popover<'a, Message: Clone + 'a>(
    anchor: impl Into<Element<'a, Message>>,
    placed: Option<Box<dyn Fn(iced::Rectangle) -> Message + 'a>>,
    close: Close<Message>,
) -> Element<'a, Message> {
    Element::new(Dismissal {
        content: anchor.into(),
        outside: placed.is_some().then_some(close.outside),
        opener: Some(close.opener),
        closes: close.closes,
        holds_keys: false,
        placed,
    })
}

/// A [`surface_popover`]'s content, framed as [`popover`] frames its own,
/// for the view of the surface it is drawn in, which the interface scale
/// `scale` enlarges. The surface takes the size the content lays out at,
/// made a whole number of its pixels so its edge is the frame's; it has no
/// shadow, since a surface draws nothing beyond itself. Escape dismisses it
/// as [`Close`] says, once the surface has the window's keys.
pub fn popover_surface<'a, Message: Clone + 'static>(
    content: impl Into<Element<'a, Message>>,
    close: Close<Message>,
    scale: f32,
) -> Element<'a, Message> {
    framed_surface(content, close, scale, iced::Padding::new(space::XS))
}

/// A [`surface_popover`]'s content framed as [`scrolling_popover`] frames
/// its own, for a [`popover_scroll`] body: see [`popover_surface`].
pub fn scrolling_popover_surface<'a, Message: Clone + 'static>(
    content: impl Into<Element<'a, Message>>,
    close: Close<Message>,
    scale: f32,
) -> Element<'a, Message> {
    framed_surface(content, close, scale, SCROLLING_PADDING)
}

fn framed_surface<'a, Message: Clone + 'static>(
    content: impl Into<Element<'a, Message>>,
    close: Close<Message>,
    scale: f32,
    padding: iced::Padding,
) -> Element<'a, Message> {
    static AUTOSIZE: std::sync::LazyLock<widget::Id> =
        std::sync::LazyLock::new(|| widget::Id::new("cagents-popover-surface"));
    let Close {
        dismiss,
        from_anywhere,
        ..
    } = close;
    let frame = widget::container(content)
        .padding(padding)
        .class(cosmic::theme::Container::custom(popover_surface_style));
    let frame = crate::interaction::notes_input(if from_anywhere {
        escape_dismisses(frame, dismiss)
    } else {
        crate::interaction::focused_escape(frame, move || dismiss.clone())
    });
    cosmic::widget::autosize::autosize(
        Element::new(WholePixels {
            content: frame,
            scale,
        }),
        AUTOSIZE.clone(),
    )
    .into()
}

/// `content`, for the view of a surface of its own that takes the size it
/// lays out at, made a whole number of its pixels at the interface scale
/// `scale`; `autosize` names the sizing within the surface.
pub(crate) fn whole_pixel_surface<'a, Message: 'static>(
    content: impl Into<Element<'a, Message>>,
    scale: f32,
    autosize: widget::Id,
) -> Element<'a, Message> {
    cosmic::widget::autosize::autosize(
        Element::new(WholePixels {
            content: content.into(),
            scale,
        }),
        autosize,
    )
    .into()
}

/// Where an overlay drawn as its own surface goes, such as the command
/// palette: `anchor` takes the place in the window it would be drawn at,
/// and while the overlay is open, `placed` is told where that is, in the
/// window's coordinates, when it opens and whenever it moves after, as
/// [`surface_popover`] tells its own. Unlike a popover, a press beyond it
/// doesn't close it: the overlay ends as it did in the window.
pub fn surface_overlay_anchor<'a, Message: Clone + 'a>(
    anchor: impl Into<Element<'a, Message>>,
    placed: Option<Box<dyn Fn(iced::Rectangle) -> Message + 'a>>,
) -> Element<'a, Message> {
    Element::new(Dismissal {
        content: anchor.into(),
        outside: None,
        opener: None,
        closes: Outside::BeyondAnchor,
        holds_keys: false,
        placed,
    })
}

/// A [`surface_overlay_anchor`]'s overlay, `content` framed as it frames
/// itself, for the view of the surface it is drawn in, which the interface
/// scale `scale` enlarges: the surface takes the size it lays out at, made
/// a whole number of its pixels.
pub fn overlay_surface<'a, Message: 'static>(
    content: impl Into<Element<'a, Message>>,
    scale: f32,
) -> Element<'a, Message> {
    static AUTOSIZE: std::sync::LazyLock<widget::Id> =
        std::sync::LazyLock::new(|| widget::Id::new("cagents-overlay-surface"));
    whole_pixel_surface(content, scale, AUTOSIZE.clone())
}

/// How the window keeps a dialog drawn as a surface of its own: see
/// [`dialog_in_window`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InWindow {
    /// The surface can't be shown: the window draws the dialog as it did.
    Shown,
    /// The surface is opening: the dialog is laid out but not drawn, and
    /// the window is dimmed as the dialog's scrim dims it.
    Opening,
    /// The surface is up: the dialog is laid out but not drawn.
    Hidden,
}

/// A dialog drawn as a surface of its own, as wide and as tall as the
/// window, for the window to keep in its place. While it isn't
/// [`InWindow::Shown`], it takes the window's keys and the focus its opening
/// gives one of its controls, and none of its presses or reading. The
/// widget tree is the same whichever way it is kept, so a control focused
/// while hidden keeps its focus once shown.
pub fn dialog_in_window<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    kept: InWindow,
) -> Element<'a, Message> {
    Element::new(WindowDialog {
        content: content.into(),
        hidden: kept != InWindow::Shown,
        scrim: kept == InWindow::Opening,
    })
}

/// Which control has the keyboard focus in any of the application's
/// surfaces, if one with an identity does.
pub fn focused_control() -> iced::Task<Option<widget::Id>> {
    use iced::advanced::widget::{Operation, operation};
    struct Focused(Option<widget::Id>);
    impl Operation<Option<widget::Id>> for Focused {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<Option<widget::Id>>)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            _bounds: iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if state.is_focused()
                && let Some(id) = id
            {
                self.0 = Some(id.clone());
            }
        }
        // Unlike `find_focused`, this always answers.
        fn finish(&self) -> operation::Outcome<Option<widget::Id>> {
            operation::Outcome::Some(self.0.clone())
        }
    }
    iced::advanced::widget::operate(Focused(None))
}

/// Where [`focus_within`] moves the keyboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusStep {
    /// To the first stop, as a popover opens.
    First,
    /// As Tab does: on from the focused stop, round to the first.
    Next,
    /// As Shift+Tab does: back from the focused stop, round to the last.
    Previous,
}

/// Moves the keyboard to a stop inside the container `scope`, as Tab
/// would within it alone, and off every other control in any of the
/// application's surfaces: for a popover drawn as a surface of its own,
/// whose controls the window's own traversal would run on from.
///
/// With no stop inside `scope`, the focus stays where it is; from outside
/// it, `Next` goes to its first stop and `Previous` to its last.
pub fn focus_within<T: Send + 'static>(scope: widget::Id, step: FocusStep) -> iced::Task<T> {
    use iced::advanced::widget::{Operation, operation};

    /// Whether an operation's walk is inside `scope`: a container calls
    /// `container` with its identity, then `traverse` for its children.
    struct Scope {
        scope: widget::Id,
        entering: bool,
        inside: bool,
    }
    impl Scope {
        fn new(scope: widget::Id) -> Self {
            Self {
                scope,
                entering: false,
                inside: false,
            }
        }
        fn container(&mut self, id: Option<&widget::Id>) {
            self.entering = !self.inside && id == Some(&self.scope);
        }
        /// Before a container's children are walked: whether the walk
        /// enters the scope with them.
        fn enter(&mut self) -> bool {
            let entered = std::mem::take(&mut self.entering);
            self.inside |= entered;
            entered
        }
        /// After they were, `entered` as [`Self::enter`] answered.
        fn leave(&mut self, entered: bool) {
            if entered {
                self.inside = false;
            }
        }
    }
    fn is_stop(state: &dyn operation::Focusable) -> bool {
        state.is_focus_stop() || state.is_focused()
    }

    struct Count {
        scope: Scope,
        step: FocusStep,
        total: usize,
        focused: Option<usize>,
    }
    impl<T: 'static> Operation<T> for Count {
        fn container(&mut self, id: Option<&widget::Id>, _bounds: iced::Rectangle) {
            self.scope.container(id);
        }
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<T>)) {
            let entered = self.scope.enter();
            visit(self);
            self.scope.leave(entered);
        }
        fn focusable(
            &mut self,
            _id: Option<&widget::Id>,
            _bounds: iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if !self.scope.inside || !is_stop(state) {
                return;
            }
            if state.is_focused() {
                self.focused = Some(self.total);
            }
            self.total += 1;
        }
        fn finish(&self) -> operation::Outcome<T> {
            let Some(last) = self.total.checked_sub(1) else {
                return operation::Outcome::None;
            };
            let target = match (self.step, self.focused) {
                (FocusStep::First, _) | (FocusStep::Next, None) => 0,
                (FocusStep::Previous, None) => last,
                (FocusStep::Next, Some(focused)) => (focused + 1) % self.total,
                (FocusStep::Previous, Some(focused)) => (focused + last) % self.total,
            };
            operation::Outcome::Chain(Box::new(Focus {
                scope: Scope::new(self.scope.scope.clone()),
                target,
                current: 0,
            }))
        }
    }

    struct Focus {
        scope: Scope,
        target: usize,
        current: usize,
    }
    impl<T: 'static> Operation<T> for Focus {
        fn container(&mut self, id: Option<&widget::Id>, _bounds: iced::Rectangle) {
            self.scope.container(id);
        }
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<T>)) {
            let entered = self.scope.enter();
            visit(self);
            self.scope.leave(entered);
        }
        fn focusable(
            &mut self,
            _id: Option<&widget::Id>,
            _bounds: iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if self.scope.inside && is_stop(state) {
                if self.current == self.target {
                    state.focus();
                } else {
                    state.unfocus();
                }
                self.current += 1;
            } else {
                state.unfocus();
            }
        }
    }

    iced::advanced::widget::operate(Count {
        scope: Scope::new(scope),
        step,
        total: 0,
        focused: None,
    })
}

struct WindowDialog<'a, Message> {
    content: Element<'a, Message>,
    hidden: bool,
    scrim: bool,
}

impl<Message> iced::advanced::Widget<Message, cosmic::Theme, cosmic::Renderer>
    for WindowDialog<'_, Message>
{
    fn children(&self) -> Vec<iced::advanced::widget::Tree> {
        vec![iced::advanced::widget::Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut iced::advanced::widget::Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }

    fn size(&self) -> iced::Size<Length> {
        self.content.as_widget().size()
    }

    fn size_hint(&self) -> iced::Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        renderer: &cosmic::Renderer,
        limits: &iced::advanced::layout::Limits,
    ) -> iced::advanced::layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn iced::advanced::widget::Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        event: &iced::Event,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn iced::advanced::Clipboard,
        shell: &mut iced::advanced::Shell<'_, Message>,
        viewport: &iced::Rectangle,
    ) {
        if self.hidden {
            match event {
                // Its presses are the surface's, which is above it.
                iced::Event::Mouse(_) | iced::Event::Touch(_) => {
                    shell.capture_event();
                    return;
                }
                iced::Event::A11y(..) => {
                    shell.capture_event();
                    return;
                }
                _ => {}
            }
        }
        let cursor = if self.hidden {
            iced::mouse::Cursor::Unavailable
        } else {
            cursor
        };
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

    fn mouse_interaction(
        &self,
        tree: &iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
        renderer: &cosmic::Renderer,
    ) -> iced::mouse::Interaction {
        if self.hidden {
            return iced::mouse::Interaction::None;
        }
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
        tree: &iced::advanced::widget::Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &iced::advanced::renderer::Style,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
    ) {
        if self.hidden {
            if self.scrim {
                use iced::advanced::Renderer as _;
                renderer.fill_quad(
                    iced::advanced::renderer::Quad {
                        bounds: layout.bounds(),
                        ..Default::default()
                    },
                    design::modal_scrim(theme),
                );
            }
            return;
        }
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
        tree: &'b mut iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'b>,
        renderer: &cosmic::Renderer,
        viewport: &iced::Rectangle,
        translation: iced::Vector,
    ) -> Option<iced::advanced::overlay::Element<'b, Message, cosmic::Theme, cosmic::Renderer>>
    {
        // Nothing it would open over the window is shown while it is hidden.
        if self.hidden {
            return None;
        }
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
        layout: iced::advanced::Layout<'_>,
        tree: &iced::advanced::widget::Tree,
        cursor: iced::mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        // The surface's copy is the one read.
        if self.hidden {
            return iced_accessibility::A11yTree::default();
        }
        self.content
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor)
    }

    fn id(&self) -> Option<widget::Id> {
        self.content.as_widget().id()
    }

    fn set_id(&mut self, id: widget::Id) {
        self.content.as_widget_mut().set_id(id);
    }

    // Drops land on the surface's copy while it is up.
    fn drag_destinations(
        &self,
        tree: &iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        renderer: &cosmic::Renderer,
        destinations: &mut iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        if !self.hidden {
            self.content.as_widget().drag_destinations(
                &tree.children[0],
                layout,
                renderer,
                destinations,
            );
        }
    }
}

/// [`design::elevated`] without its shadow, which a surface of its own
/// can't draw beyond its edge.
fn popover_surface_style(theme: &cosmic::Theme) -> widget::container::Style {
    let component = &theme.current_container().component;
    widget::container::Style {
        background: Some(iced::Background::Color(design::floating_fill(theme))),
        text_color: Some(component.on.into()),
        icon_color: Some(component.on.into()),
        border: iced::Border {
            color: design::component_rule(theme),
            width: design::BORDER_WIDTH,
            radius: design::RADIUS_M.into(),
        },
        ..Default::default()
    }
}

/// `size` grown to a whole number of pixels at `scale`: a hair over a
/// whole pixel is that pixel, not the next.
fn whole_pixels(size: iced::Size, scale: f32) -> iced::Size {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let whole = |length: f32| ((length * scale - 1e-3).ceil().max(0.0)) / scale;
    iced::Size::new(whole(size.width), whole(size.height))
}

/// Lays `content` out at the size it takes, grown to a whole number of the
/// surface's pixels at `scale`, so a surface sized to it ends where it does.
struct WholePixels<'a, Message> {
    content: Element<'a, Message>,
    scale: f32,
}

impl<Message> iced::advanced::Widget<Message, cosmic::Theme, cosmic::Renderer>
    for WholePixels<'_, Message>
{
    fn children(&self) -> Vec<iced::advanced::widget::Tree> {
        vec![iced::advanced::widget::Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut iced::advanced::widget::Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }

    fn size(&self) -> iced::Size<Length> {
        iced::Size::new(Length::Shrink, Length::Shrink)
    }

    fn layout(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        renderer: &cosmic::Renderer,
        limits: &iced::advanced::layout::Limits,
    ) -> iced::advanced::layout::Node {
        let content = self.content.as_widget_mut();
        let node = content.layout(&mut tree.children[0], renderer, limits);
        let size = whole_pixels(node.size(), self.scale);
        let node = if size == node.size() {
            node
        } else {
            content.layout(
                &mut tree.children[0],
                renderer,
                &iced::advanced::layout::Limits::new(size, size),
            )
        };
        iced::advanced::layout::Node::with_children(node.size(), vec![node])
    }

    fn operate(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn iced::advanced::widget::Operation,
    ) {
        self.content.as_widget_mut().operate(
            &mut tree.children[0],
            only_child(layout),
            renderer,
            operation,
        );
    }

    fn update(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        event: &iced::Event,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn iced::advanced::Clipboard,
        shell: &mut iced::advanced::Shell<'_, Message>,
        viewport: &iced::Rectangle,
    ) {
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            only_child(layout),
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
        renderer: &cosmic::Renderer,
    ) -> iced::mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            only_child(layout),
            cursor,
            viewport,
            renderer,
        )
    }

    fn draw(
        &self,
        tree: &iced::advanced::widget::Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &iced::advanced::renderer::Style,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            only_child(layout),
            cursor,
            viewport,
        );
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'b>,
        renderer: &cosmic::Renderer,
        viewport: &iced::Rectangle,
        translation: iced::Vector,
    ) -> Option<iced::advanced::overlay::Element<'b, Message, cosmic::Theme, cosmic::Renderer>>
    {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            only_child(layout),
            renderer,
            viewport,
            translation,
        )
    }

    fn a11y_nodes(
        &self,
        layout: iced::advanced::Layout<'_>,
        tree: &iced::advanced::widget::Tree,
        cursor: iced::mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.content
            .as_widget()
            .a11y_nodes(only_child(layout), &tree.children[0], cursor)
    }
}

/// The layout of a wrapper's one child.
fn only_child(layout: iced::advanced::Layout<'_>) -> iced::advanced::Layout<'_> {
    layout
        .children()
        .next()
        .expect("a wrapper lays out its child")
}

/// Closes an open popover from outside its surface, including from its
/// anchor, as [`Outside::Menu`] and [`Outside::BesideToggles`] ask.
///
/// It sits in the window's own widget tree, beneath the popover's overlay,
/// so it sees a press only once the surface, which is opaque to presses, has
/// refused it: every press it sees is outside the popover. COSMIC's test
/// spares the whole anchor instead, which for a menu opened at a point on a
/// terminal is the whole terminal, so a click beside the menu left it open.
struct Dismissal<'a, Message> {
    content: Element<'a, Message>,
    /// The message that closes the open popover; `None` while it is closed.
    outside: Option<Message>,
    /// Where Escape returns the keyboard from the popover, if it does.
    opener: Option<widget::Id>,
    closes: Outside,
    /// While it is open, key presses stop here, short of the content: a
    /// menu drawn as its own surface takes no keyboard focus, and the
    /// application's keyboard subscription steers it. So do the releases of
    /// the presses held back, even once it has closed; every other release
    /// goes on, so a key held down when the menu opened, such as a modifier,
    /// is let go of in the content too.
    holds_keys: bool,
    /// For a popover drawn as its own surface, told where the anchor is
    /// laid out, in the window's coordinates, while it is open: see
    /// [`surface_popover`].
    placed: Option<Box<dyn Fn(iced::Rectangle) -> Message + 'a>>,
}

/// What a [`Dismissal`] holding keys keeps: the keys it held the presses of
/// and hasn't seen let go, and where its anchor was laid out while the menu
/// was open.
#[derive(Default)]
struct HeldKeys(
    Vec<iced::keyboard::key::Physical>,
    Option<iced::Rectangle>,
    /// Where a [`surface_popover`]'s anchor was last said to be.
    Option<iced::Rectangle>,
    /// Whether a surface that took the keyboard over it, such as the command
    /// palette, asked the open popover to close.
    crate::interaction::Raised,
);

impl HeldKeys {
    /// Whether the anchor of a menu `open` has moved from where it was laid
    /// out at `bounds`, so a menu placed beside it no longer is.
    fn moved(&mut self, bounds: iced::Rectangle, open: bool) -> bool {
        let before = std::mem::replace(&mut self.1, open.then_some(bounds));
        open && before.is_some_and(|before| before != bounds)
    }

    /// Whether `event`, a key press or release, stops at the dismissal:
    /// every press while it is `open`, and the release of a press it held.
    /// A held key whose release went to another window is forgotten when
    /// this one loses focus, and a key pressed while the menu is closed is
    /// the anchor's, release and all.
    fn hold(&mut self, event: &iced::Event, open: bool) -> bool {
        use iced::keyboard::Event;
        match event {
            iced::Event::Keyboard(Event::KeyPressed { physical_key, .. }) => {
                if !open {
                    self.0.retain(|key| key != physical_key);
                    return false;
                }
                if !self.0.contains(physical_key) {
                    self.0.push(*physical_key);
                }
                true
            }
            iced::Event::Window(iced::window::Event::Unfocused) => {
                self.0.clear();
                false
            }
            iced::Event::Keyboard(Event::KeyReleased { physical_key, .. }) => {
                let held = self.0.len();
                self.0.retain(|key| key != physical_key);
                self.0.len() != held
            }
            _ => false,
        }
    }
}

impl<Message> Dismissal<'_, Message> {
    /// Whether `event` closes a menu.
    fn closes_menu(event: &iced::Event, over_anchor: bool) -> bool {
        use iced::{Event, mouse, touch, window};
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(_))
            | Event::Touch(touch::Event::FingerPressed { .. })
            | Event::Window(window::Event::Unfocused) => true,
            // Over the surface the cursor is masked, so this is the wheel
            // over the anchor alone, which moves what the menu was opened on.
            // A touchpad lifting reports a wheel that moved nothing.
            Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Lines { x, y } | mouse::ScrollDelta::Pixels { x, y },
            }) => over_anchor && (*x != 0.0 || *y != 0.0),
            _ => false,
        }
    }

    fn is_right_press(event: &iced::Event) -> bool {
        matches!(
            event,
            iced::Event::Mouse(iced::mouse::Event::ButtonPressed(
                iced::mouse::Button::Right
            ))
        )
    }

    fn is_press(event: &iced::Event) -> bool {
        use iced::{Event, mouse, touch};
        matches!(
            event,
            Event::Mouse(mouse::Event::ButtonPressed(_))
                | Event::Touch(touch::Event::FingerPressed { .. })
        )
    }
}

/// Whether `point` lies on one of `toggles` in `content`, as they report
/// themselves to the keyboard.
fn on_toggle<Message>(
    content: &mut Element<'_, Message>,
    tree: &mut iced::advanced::widget::Tree,
    layout: iced::advanced::Layout<'_>,
    renderer: &cosmic::Renderer,
    toggles: &[widget::Id],
    point: iced::Point,
) -> bool {
    use iced::advanced::widget::{Operation, operation};
    struct Find<'a> {
        toggles: &'a [widget::Id],
        point: iced::Point,
        found: bool,
    }
    impl Operation for Find<'_> {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            if !self.found {
                visit(self);
            }
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            _state: &mut dyn operation::Focusable,
        ) {
            self.found |=
                bounds.contains(self.point) && id.is_some_and(|id| self.toggles.contains(id));
        }
    }
    let mut find = Find {
        toggles,
        point,
        found: false,
    };
    content
        .as_widget_mut()
        .operate(tree, layout, renderer, &mut find);
    find.found
}

impl<Message: Clone> iced::advanced::Widget<Message, cosmic::Theme, cosmic::Renderer>
    for Dismissal<'_, Message>
{
    fn tag(&self) -> iced::advanced::widget::tree::Tag {
        iced::advanced::widget::tree::Tag::of::<HeldKeys>()
    }

    fn state(&self) -> iced::advanced::widget::tree::State {
        iced::advanced::widget::tree::State::new(HeldKeys::default())
    }

    fn children(&self) -> Vec<iced::advanced::widget::Tree> {
        vec![iced::advanced::widget::Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut iced::advanced::widget::Tree) {
        // A popover that closed is told afresh where its anchor is when it
        // opens again, however soon.
        if self.placed.is_none() {
            tree.state.downcast_mut::<HeldKeys>().2 = None;
        }
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }

    fn size(&self) -> iced::Size<Length> {
        self.content.as_widget().size()
    }

    fn size_hint(&self) -> iced::Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        renderer: &cosmic::Renderer,
        limits: &iced::advanced::layout::Limits,
    ) -> iced::advanced::layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn iced::advanced::widget::Operation,
    ) {
        if self.outside.is_some() {
            tree.state.downcast_mut::<HeldKeys>().3.offer(
                layout.bounds(),
                self.opener.as_ref(),
                operation,
            );
        }
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        event: &iced::Event,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn iced::advanced::Clipboard,
        shell: &mut iced::advanced::Shell<'_, Message>,
        viewport: &iced::Rectangle,
    ) {
        // Asked to close by what took its place, it closes as a press
        // outside closes it; its opener doesn't take the keyboard back from
        // what did.
        if tree.state.downcast_mut::<HeldKeys>().3.take()
            && let Some(outside) = &self.outside
        {
            shell.publish(outside.clone());
        }
        let over_anchor = cursor.is_over(layout.bounds());
        let reported = &mut tree.state.downcast_mut::<HeldKeys>().2;
        match &self.placed {
            Some(placed) => {
                // A scrollable lays its content out where it would be
                // unscrolled, and events and surfaces are in the window's.
                let at = layout.bounds() - layout.virtual_offset();
                if *reported != Some(at) {
                    *reported = Some(at);
                    shell.publish(placed(at));
                }
            }
            // Opened again, it is told afresh.
            None => *reported = None,
        }
        if self.holds_keys {
            let held = tree.state.downcast_mut::<HeldKeys>();
            // A menu drawn as its own surface stays where it was placed:
            // once what it was opened on moves, it closes.
            if held.moved(layout.bounds(), self.outside.is_some())
                && let Some(outside) = &self.outside
            {
                shell.publish(outside.clone());
            }
            if held.hold(event, self.outside.is_some()) {
                shell.capture_event();
                return;
            }
        }
        if let Some(outside) = &self.outside {
            match &self.closes {
                Outside::Menu if Self::closes_menu(event, over_anchor) => {
                    shell.publish(outside.clone());
                    // The press on the surface the menu was opened on only
                    // closes it, as a native menu's dismissing click does.
                    // Over a surface that asks for its own menu, a right
                    // press goes on to ask for one at its point, as a
                    // native menu's does.
                    let asks_again = self.holds_keys && Self::is_right_press(event);
                    if over_anchor && Self::is_press(event) && !asks_again {
                        shell.capture_event();
                        return;
                    }
                }
                // The surface's own presses never reach the window, so
                // every press beyond the anchor is outside it.
                Outside::BeyondAnchor if Self::is_press(event) && !over_anchor => {
                    shell.publish(outside.clone());
                }
                Outside::BesideToggles(toggles) if Self::is_press(event) => {
                    // A toggle's own press closes it as it releases.
                    let on_toggle = over_anchor
                        && cursor.position().is_some_and(|point| {
                            on_toggle(
                                &mut self.content,
                                &mut tree.children[0],
                                layout,
                                renderer,
                                toggles,
                                point,
                            )
                        });
                    if !on_toggle {
                        shell.publish(outside.clone());
                    }
                }
                _ => {}
            }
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
    }

    fn mouse_interaction(
        &self,
        tree: &iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
        renderer: &cosmic::Renderer,
    ) -> iced::mouse::Interaction {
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
        tree: &iced::advanced::widget::Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &iced::advanced::renderer::Style,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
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
        tree: &'b mut iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'b>,
        renderer: &cosmic::Renderer,
        viewport: &iced::Rectangle,
        translation: iced::Vector,
    ) -> Option<iced::advanced::overlay::Element<'b, Message, cosmic::Theme, cosmic::Renderer>>
    {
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
        layout: iced::advanced::Layout<'_>,
        tree: &iced::advanced::widget::Tree,
        cursor: iced::mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.content
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor)
    }

    fn drag_destinations(
        &self,
        tree: &iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        renderer: &cosmic::Renderer,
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

/// A [`popover_menu`]'s rows, sized as the native menu sizes them.
pub fn menu_rows<'a, Message: 'a>(items: Vec<MenuItem<'a, Message>>) -> Element<'a, Message> {
    let width = menu_rows_width(&items);
    menu_column(items, width)
}

/// As wide as the native menu sizes itself for its longest row.
fn menu_rows_width<Message>(items: &[MenuItem<'_, Message>]) -> f32 {
    items
        .iter()
        .map(|item| item.width)
        .fold(MENU_MIN_WIDTH, f32::max)
}

fn menu_column<'a, Message: 'a>(
    items: Vec<MenuItem<'a, Message>>,
    width: f32,
) -> Element<'a, Message> {
    // The native menu's column, which rounds the first and last rows'
    // highlight into the surface's corners.
    super::pointer_moves_focus(
        widget::menu::menu_column::MenuColumn::from_vec(
            items.into_iter().map(|item| item.element).collect(),
        )
        .width(Length::Fixed(width)),
    )
}

/// The narrowest a native menu draws, and the widest it grows for its
/// labels.
const MENU_MIN_WIDTH: f32 = 240.0;
const MENU_MAX_WIDTH: f32 = 480.0;

/// The height of the native menu's rows at the default density.
const MENU_ROW_HEIGHT: f32 = 36.0;

/// A row of a [`popover_menu`].
pub struct MenuItem<'a, Message> {
    element: Element<'a, Message>,
    width: f32,
    divider: bool,
    /// A [`Steer`]ed row's ID, and whether it is the highlighted one.
    steer: Option<(widget::Id, bool)>,
}

impl<'a, Message: 'a> MenuItem<'a, Message> {
    /// Transforms the message when the row is activated.
    pub fn map<Other: 'a>(self, map: impl Fn(Message) -> Other + 'a) -> MenuItem<'a, Other> {
        MenuItem {
            element: self.element.map(map),
            width: self.width,
            divider: self.divider,
            steer: self.steer,
        }
    }
}

/// A [`popover_menu`] row: `label`, with `hint` (such as the gesture or chord
/// that does the same) at its trailing edge, pressed for `on_press`, or
/// dimmed and inert without it. It is the native menu's own row.
pub fn menu_item<'a, Message: Clone + 'a>(
    label: impl Into<Cow<'a, str>>,
    hint: Option<&'a str>,
    on_press: Option<Message>,
) -> MenuItem<'a, Message> {
    menu_choice(label, hint, on_press, None)
}

/// How the application steers a [`menu_choice`]'s highlight: for a menu
/// whose keys it steers, such as one beside a [`menu_anchor`], the pointer
/// and the keyboard share one highlight.
pub struct Steer<Message> {
    /// The row's button, the same node in every snapshot, from
    /// [`option_id`](super::listbox::option_id): the menu names the
    /// highlighted row to a reader by it. Unique within the menu.
    pub id: widget::Id,
    /// Whether the row is the one highlighted.
    pub highlighted: bool,
    /// Sent when the pointer comes over the row.
    pub on_enter: Message,
    /// Sent when the pointer leaves it.
    pub on_exit: Message,
}

/// A [`menu_item`], highlighted as `steer` says rather than wherever the
/// pointer is, when it is given: drawn as the pointer's hover draws a row
/// while it is the highlighted one, and plain otherwise, even under the
/// pointer, so a row the keyboard moved on from no longer looks chosen.
pub fn menu_choice<'a, Message: Clone + 'a>(
    label: impl Into<Cow<'a, str>>,
    hint: Option<&'a str>,
    on_press: Option<Message>,
    steer: Option<Steer<Message>>,
) -> MenuItem<'a, Message> {
    let label = label.into();
    let hint = hint.unwrap_or_default();
    // The native menu's estimate of the row's width, so the two agree.
    let width = ((label.chars().count() + hint.chars().count()) as f32 * 8.5 + 80.0)
        .clamp(MENU_MIN_WIDTH, MENU_MAX_WIDTH)
        .trunc();
    let row = widget::menu::menu_button(vec![
        // The native rows keep an icon's column even without one.
        iced::widget::Space::new().width(14).into(),
        iced::widget::Space::new().width(space::XXS).into(),
        widget::text(label.clone()).into(),
        iced::widget::Space::new().width(Length::Fill).into(),
        widget::text(hint)
            .class(cosmic::theme::Text::Custom(menu_hint))
            .into(),
    ])
    .name(label)
    .on_press_maybe(on_press);
    let mut steered = None;
    let element: Element<'a, Message> = match steer {
        Some(steer) => {
            steered = Some((steer.id.clone(), steer.highlighted));
            widget::mouse_area(row.id(steer.id).class(steered_row(steer.highlighted)))
                .on_enter(steer.on_enter)
                .on_exit(steer.on_exit)
                .into()
        }
        None => row.class(focused_row()).into(),
    };
    MenuItem {
        element,
        width,
        divider: false,
        steer: steered,
    }
}

/// A native menu row drawn as the pointer's hover draws it when it is
/// `highlighted`, and as it rests otherwise, wherever the pointer is.
fn steered_row(highlighted: bool) -> cosmic::theme::Button {
    use cosmic::theme::Button;
    use cosmic::widget::button::Catalog;
    let shown = move |focused, theme: &cosmic::Theme| {
        if highlighted {
            theme.hovered(focused, false, &Button::MenuItem)
        } else {
            theme.active(focused, false, &Button::MenuItem)
        }
    };
    Button::Custom {
        active: Box::new(shown),
        disabled: Box::new(|theme| theme.disabled(&Button::MenuItem)),
        hovered: Box::new(shown),
        pressed: Box::new(|focused, theme| theme.pressed(focused, false, &Button::MenuItem)),
    }
}

/// A native menu row drawn as the pointer's hover draws it while the
/// keyboard is on it, rather than ringed: in a menu the keyboard's row is the
/// current row, as the pointer's is (see [`crate::sidebar::menu_row_style`]).
/// A high-contrast theme rings it as well.
fn focused_row() -> cosmic::theme::Button {
    use cosmic::theme::Button;
    use cosmic::widget::button::Catalog;
    fn ring(theme: &cosmic::Theme) -> bool {
        theme.cosmic().is_high_contrast
    }
    Button::Custom {
        active: Box::new(|focused, theme| {
            if focused {
                theme.hovered(ring(theme), false, &Button::MenuItem)
            } else {
                theme.active(false, false, &Button::MenuItem)
            }
        }),
        disabled: Box::new(|theme| theme.disabled(&Button::MenuItem)),
        hovered: Box::new(|focused, theme| {
            theme.hovered(focused && ring(theme), false, &Button::MenuItem)
        }),
        pressed: Box::new(|focused, theme| {
            theme.pressed(focused && ring(theme), false, &Button::MenuItem)
        }),
    }
}

/// A [`popover_menu`] rule between groups of rows, as the native menu draws
/// one.
pub fn menu_divider<'a, Message: 'a>() -> MenuItem<'a, Message> {
    MenuItem {
        element: widget::divider::horizontal::light().into(),
        width: 0.0,
        divider: true,
        steer: None,
    }
}

/// The native menu's surface: the background's component, its divider for
/// an edge, and small corners. Opaque even under blur, as the native menu
/// is when it draws inside the window rather than as its own surface.
fn menu_surface(theme: &cosmic::Theme) -> widget::container::Style {
    let cosmic = theme.cosmic();
    let component = &cosmic.background(false).component;
    widget::container::Style {
        background: Some(iced::Background::Color(component.base.into())),
        text_color: Some(component.on.into()),
        icon_color: Some(component.on.into()),
        border: iced::Border {
            color: component.divider.into(),
            width: design::BORDER_WIDTH,
            radius: cosmic.corner_radii.radius_s.into(),
        },
        ..Default::default()
    }
}

/// A native menu row's shortcut, in its label's colour at three quarters.
fn menu_hint(theme: &cosmic::Theme) -> iced::widget::text::Style {
    let mut color = theme.cosmic().background(theme.transparent).component.on;
    color.alpha *= 0.75;
    iced::widget::text::Style {
        color: Some(color.into()),
        ..Default::default()
    }
}

/// A [`popover`] framing a [`popover_scroll`]: a body that scrolls as a whole.
///
/// The viewport runs to the frame's border, so content leaves through the
/// popover's edge and fades into it, rather than being cut off a padding's
/// width short of it. The sides keep the frame's inset, which holds the fade
/// and the scrollbar's thumb clear of the rounded corners.
pub fn scrolling_popover<'a, Message: Clone + 'static>(
    anchor: impl Into<Element<'a, Message>>,
    content: Option<Element<'a, Message>>,
    position: widget::popover::Position,
    close: Close<Message>,
) -> Element<'a, Message> {
    framed(
        anchor,
        content,
        position,
        close,
        SCROLLING_PADDING,
        design::elevated(),
    )
}

/// A [`scrolling_popover`]'s frame padding: its scroll region runs to the
/// border above and below, and keeps [`SCROLLING_FRAME`] at the sides.
const SCROLLING_PADDING: iced::Padding = iced::Padding {
    top: design::BORDER_WIDTH,
    bottom: design::BORDER_WIDTH,
    left: SCROLLING_FRAME,
    right: SCROLLING_FRAME,
};

/// The scrolling body of a [`scrolling_popover`], at most `max_height` tall,
/// with its content `inset` from every side of the popover's frame and the
/// scrollbar's rail besides on the trailing side.
///
/// The vertical inset scrolls with the content, so the first and last items
/// sit `inset` from the frame until it scrolls, and what passes an edge fades
/// into the popover. `inset` is at least [`SCROLLING_FRAME`].
pub fn popover_scroll<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    id: widget::Id,
    max_height: f32,
    inset: f32,
) -> Element<'a, Message> {
    let side = (inset - SCROLLING_FRAME).max(0.0);
    let end = inset - design::BORDER_WIDTH;
    widget::container(crate::interaction::overflow_fade_y(
        widget::scrollable(
            widget::container(content).padding(design::with_vertical_rail(iced::Padding {
                top: end,
                bottom: end,
                left: side,
                right: side,
            })),
        )
        .id(id)
        .direction(iced::widget::scrollable::Direction::Vertical(
            design::scrollbar(),
        ))
        .height(Length::Shrink),
        design::component_base,
    ))
    .max_height(max_height)
    .into()
}

/// How far a [`scrolling_popover`]'s scroll region sits from each side of
/// the frame. A fade or a scrollbar thumb this far in stays inside the
/// rounded corners.
pub const SCROLLING_FRAME: f32 = space::S;

/// The width to give a [`scrolling_popover`]'s body so the popover is as
/// wide as a [`popover`] around content `width` wide: its frame is wider by
/// the difference in their side insets.
pub fn scrolling_width(width: f32) -> f32 {
    (width - 2.0 * (SCROLLING_FRAME - space::XS)).max(0.0)
}

fn framed<'a, Message: Clone + 'static>(
    anchor: impl Into<Element<'a, Message>>,
    content: Option<Element<'a, Message>>,
    position: widget::popover::Position,
    close: Close<Message>,
    padding: iced::Padding,
    class: cosmic::theme::Container<'static>,
) -> Element<'a, Message> {
    let Close {
        outside,
        dismiss,
        opener,
        from_anywhere,
        closes,
    } = close;
    let open = content.is_some();
    let mut popup = widget::popover(anchor).position(position);
    if let Some(content) = content {
        // iced masks the cursor beneath an overlay only when its surface
        // reports a mouse interaction. Include the frame's padding and inert
        // content, which otherwise report None and expose controls beneath.
        let surface =
            crate::interaction::opaque(widget::container(content).padding(padding).class(class));
        popup = popup.popup(crate::interaction::notes_input(if from_anywhere {
            escape_dismisses(surface, dismiss)
        } else {
            crate::interaction::focused_escape(surface, move || dismiss.clone())
        }));
    }
    // A `Dismissal` around it answers presses outside it, beyond the anchor
    // as COSMIC's own test does or as `closes` asks otherwise, and closes it
    // when a surface that takes the keyboard takes its place.
    Element::new(Dismissal {
        content: popup.into(),
        outside: open.then_some(outside),
        opener: Some(opener),
        closes,
        holds_keys: false,
        placed: None,
    })
}

/// A full-width menu action with a stable icon column and a secondary
/// description, filled while the keyboard or the pointer is on it. Put a
/// menu's items in a [`super::pointer_moves_focus`].
pub fn popover_item<'a, Message: Clone + 'a>(
    icon: impl Into<widget::icon::Handle>,
    title: impl Into<Cow<'a, str>>,
    description: impl Into<Cow<'a, str>> + 'a,
    on_press: Message,
) -> widget::button::Button<'a, Message> {
    let title = title.into();
    widget::button::custom(item_body(icon.into(), title.clone(), description.into()))
        .name(title)
        .class(crate::sidebar::menu_row_style())
        .padding([space::XS + space::XXS, space::S])
        .width(Length::Fill)
        .on_press(on_press)
}

/// A [`popover_item`]'s icon, title and description.
fn item_body<'a, Message: 'a>(
    icon: widget::icon::Handle,
    title: Cow<'a, str>,
    description: Cow<'a, str>,
) -> Element<'a, Message> {
    widget::row::with_children(vec![
        // As wide as the icon, so the icon starts on the row's inset,
        // where a heading above the items starts its text.
        widget::container(widget::icon(icon).size(design::STATUS_ICON_SIZE))
            .class(design::transparent())
            .center_x(f32::from(design::STATUS_ICON_SIZE))
            .center_y(design::ROW_HEIGHT + space::XS)
            .into(),
        // An empty description leaves no blank line under the title.
        widget::column::with_children(
            [
                Some(design::body(title).into()),
                (!description.is_empty()).then(|| design::caption(description).into()),
            ]
            .into_iter()
            .flatten(),
        )
        .spacing(space::XXS)
        .width(Length::Fill)
        .into(),
    ])
    .spacing(space::S)
    .align_y(iced::Alignment::Center)
    .width(Length::Fill)
    .into()
}

/// The mark at the end of a menu's or a picker's row that says it is the
/// current choice: an accent check, as a dropdown marks its option, or as
/// much room where the row is not, so every row's text ends alike. A row's
/// fill is left to say where the keyboard and the pointer are; see
/// [`crate::sidebar::menu_row_style`].
pub fn choice_mark<'a, Message: 'a>(chosen: bool) -> Element<'a, Message> {
    if chosen {
        widget::icon(super::Icon::Check.handle())
            .size(design::ROW_ICON_SIZE)
            .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(|theme| {
                iced::widget::svg::Style {
                    color: Some(design::accent_color(theme)),
                }
            })))
            .into()
    } else {
        iced::widget::Space::new()
            .width(f32::from(design::ROW_ICON_SIZE))
            .into()
    }
}

/// A [`popover_item`] that is one of a menu's choices, marked with a check
/// at its end while it is the `chosen` one, as a dropdown marks its current
/// option: a menu's fill is where the keyboard and the pointer are.
pub fn popover_choice<'a, Message: Clone + 'a>(
    icon: impl Into<widget::icon::Handle>,
    title: impl Into<Cow<'a, str>>,
    description: impl Into<Cow<'a, str>> + 'a,
    chosen: bool,
    on_press: Message,
) -> widget::button::Button<'a, Message> {
    let title = title.into();
    widget::button::custom(
        widget::row::with_children(vec![
            item_body(icon.into(), title.clone(), description.into()),
            choice_mark(chosen),
        ])
        .spacing(space::S)
        .align_y(iced::Alignment::Center),
    )
    .name(title)
    .selected(chosen)
    .class(crate::sidebar::menu_row_style())
    .padding([space::XS + space::XXS, space::S])
    .width(Length::Fill)
    .on_press(on_press)
}

/// Whether `task` moves the keyboard to `control`, and off every other
/// control, at once.
#[cfg(test)]
pub(crate) fn focuses<T>(task: iced::Task<T>, control: &widget::Id) -> bool {
    use cosmic::iced::advanced::widget::operation::{Focusable, Outcome};
    use cosmic::iced::futures::{FutureExt, StreamExt};

    struct Control(bool);
    impl Focusable for Control {
        fn is_focused(&self) -> bool {
            self.0
        }
        fn focus(&mut self) {
            self.0 = true;
        }
        fn unfocus(&mut self) {
            self.0 = false;
        }
    }

    let Some(mut stream) = cosmic::iced::runtime::task::into_stream(task) else {
        return false;
    };
    let (mut asked, mut other) = (Control(false), Control(true));
    while let Some(Some(action)) = stream.next().now_or_never() {
        let cosmic::iced::runtime::Action::Widget(mut operation) = action else {
            continue;
        };
        loop {
            let bounds = cosmic::iced::Rectangle::default();
            operation.focusable(Some(control), bounds, &mut asked);
            operation.focusable(Some(&widget::Id::new("elsewhere")), bounds, &mut other);
            match operation.finish() {
                Outcome::Chain(next) => operation = next,
                _ => break,
            }
        }
    }
    asked.0 && !other.0
}

/// Focus `control` and scroll the scrollable `list` it sits in by the least
/// that shows it whole, as the arrow keys walking a popover's list do:
/// focusing alone would leave the keyboard on a row scrolled out of sight.
/// Unlike [`crate::interaction::reveal_list_selection`], it measures the
/// focused row, so its rows need not share a height.
pub fn focus_and_reveal<T: Send + 'static>(control: widget::Id, list: widget::Id) -> iced::Task<T> {
    reveal_in(control, list, true, false)
}

/// Scroll the scrollable `list` so `control` heads it, as far as the list
/// scrolls, focusing it too when `focus` says so: for a section of a list
/// opened from elsewhere, whose header leads what it holds.
pub fn reveal_at_top<T: Send + 'static>(
    control: widget::Id,
    list: widget::Id,
    focus: bool,
) -> iced::Task<T> {
    reveal_in(control, list, focus, true)
}

fn reveal_in<T: Send + 'static>(
    control: widget::Id,
    list: widget::Id,
    focus: bool,
    at_top: bool,
) -> iced::Task<T> {
    use iced::advanced::widget::{Operation, operation};
    use iced::{Rectangle, Vector};
    struct Focus {
        control: widget::Id,
        list: widget::Id,
        bounds: Option<Rectangle>,
        focus: bool,
        at_top: bool,
    }
    impl<T: 'static> Operation<T> for Focus {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<T>)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if id == Some(&self.control) {
                if self.focus {
                    state.focus();
                }
                self.bounds = Some(bounds);
            } else if self.focus {
                state.unfocus();
            }
        }
        fn finish(&self) -> operation::Outcome<T> {
            self.bounds.map_or(operation::Outcome::None, |bounds| {
                operation::Outcome::Chain(Box::new(Reveal {
                    list: self.list.clone(),
                    bounds,
                    at_top: self.at_top,
                }))
            })
        }
    }
    struct Reveal {
        list: widget::Id,
        bounds: Rectangle,
        at_top: bool,
    }
    impl<T> Operation<T> for Reveal {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<T>)) {
            visit(self);
        }
        fn scrollable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: Rectangle,
            content: Rectangle,
            translation: Vector,
            state: &mut dyn operation::Scrollable,
        ) {
            if id != Some(&self.list) {
                return;
            }
            // A scrollable lays its children out unshifted, so this is the
            // row's place in the content. A control outside the list, such
            // as a search field above it, leaves the list where it is.
            let top = self.bounds.y - bounds.y;
            if top < 0.0 || top >= content.height {
                return;
            }
            let y = if self.at_top {
                top.min((content.height - bounds.height).max(0.0))
            } else {
                crate::interaction::selection_offset(
                    top,
                    self.bounds.height,
                    bounds.height,
                    content.height,
                    translation.y,
                )
            };
            state.scroll_to(operation::scrollable::AbsoluteOffset {
                x: None,
                y: Some(y),
            });
        }
    }
    iced::advanced::widget::operate(Focus {
        control,
        list,
        bounds: None,
        focus,
        at_top,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_controls::accessibility_probe::headless_renderer;

    /// A menu's row is filled, not ringed, while the keyboard is on it: a
    /// selected control's neutral fill under the accent, while one the
    /// pointer is only over stays neutral and lighter; the pointer over the
    /// keyboard's row adds nothing. In every theme the keyboard's row stands
    /// off the popover, stands further off the pointer's than that does off
    /// a plain row, and keeps the row's text and its accent check legible:
    /// at 4.5:1 and 3:1, or where a theme's own colors gave less on the
    /// neutral fill, most of what they had. A high-contrast theme rings the
    /// row as well.
    #[test]
    fn a_menu_row_fills_where_the_keyboard_is_and_never_rings_it() {
        use crate::settings::AppTheme;
        let cosmic::theme::Button::Custom {
            active, hovered, ..
        } = crate::sidebar::menu_row_style()
        else {
            panic!("a custom style");
        };
        let fill = |style: widget::button::Style| match style.background {
            Some(iced::Background::Color(color)) => color,
            None => iced::Color::TRANSPARENT,
            Some(other) => panic!("a flat fill, not {other:?}"),
        };
        let system = cosmic::Theme::dark();
        for app_theme in AppTheme::ALL {
            let theme = crate::theme::resolve_theme(app_theme, &system);
            let name = app_theme.label();
            let surface = design::floating_fill(&theme);
            let over = |color: iced::Color| design::mix(surface, color, color.a);
            assert_eq!(active(false, &theme).background, None, "{name} at rest");
            let keyboard = active(true, &theme);
            assert_eq!(keyboard.outline_width, 0.0, "{name}: no ring");
            assert_eq!(fill(hovered(true, &theme)), fill(keyboard), "{name}");
            let (keyboard, pointer) = (fill(keyboard), fill(hovered(false, &theme)));
            assert_eq!(keyboard, design::current_row_fill(&theme, 0.0), "{name}");
            let (keyboard, pointer) = (over(keyboard), over(pointer));
            let lift = |color: iced::Color| design::contrast(color, surface);
            assert!(
                lift(keyboard) >= 1.2,
                "{name}: the keyboard's row at {}",
                lift(keyboard)
            );
            assert!(lift(keyboard) > lift(pointer) * 1.05, "{name}");
            // Apart at a glance, in hue as well as strength: over half as
            // far again from the pointer's row as that is from a plain one
            // in the stock themes, and a quarter where the accent is near a
            // theme's surfaces, as in Gruvbox.
            let apart = |one: iced::Color, other: iced::Color| {
                let ([l1, a1, b1], [l2, a2, b2]) = (design::oklab(one), design::oklab(other));
                ((l1 - l2).powi(2) + (a1 - a2).powi(2) + (b1 - b2).powi(2)).sqrt()
            };
            let (from_pointer, from_plain) = (apart(keyboard, pointer), apart(pointer, surface));
            assert!(
                from_pointer >= from_plain * 1.25,
                "{name}: the keyboard's row {from_pointer} off the pointer's, which is {from_plain} off a plain row"
            );
            let ink: iced::Color = theme.current_container().on.into();
            let neutral = design::mix(surface, ink, design::SELECTED_TINT);
            for (mark, least, what) in [
                (ink, 4.5, "text"),
                (design::accent_color(&theme), 3.0, "the check"),
            ] {
                let (now, before) = (
                    design::contrast(mark, keyboard),
                    design::contrast(mark, neutral),
                );
                assert!(
                    now >= least || now >= before * 0.85,
                    "{name}: {what} on the keyboard's row at {now}, {before} on the neutral fill"
                );
            }
        }
        for high_contrast in [cosmic::Theme::dark_hc(), cosmic::Theme::light_hc()] {
            assert!(active(true, &high_contrast).outline_width > 0.0);
        }
    }

    /// The menus COSMIC draws, a context menu's rows, a popover menu's and
    /// a dropdown's, take the accent over their own hover state for the row
    /// the pointer or keyboard is on, as the application's own menu rows
    /// take it over their neutral fill.
    #[test]
    fn cosmic_menus_tint_their_current_row_as_the_applications_do() {
        use crate::settings::AppTheme;
        use cosmic::widget::button::Catalog;
        use cosmic::widget::dropdown::menu::StyleSheet;
        let system = cosmic::Theme::dark();
        for app_theme in AppTheme::ALL {
            let theme = crate::theme::resolve_theme(app_theme, &system);
            let name = app_theme.label();
            let component = &theme.cosmic().background(theme.transparent).component;
            let tinted = |state: cosmic::cosmic_theme::palette::Srgba| {
                let state: iced::Color = state.into();
                iced::Color {
                    a: state.a,
                    ..design::mix(
                        state,
                        design::accent_color(&theme),
                        design::CURRENT_ROW_ACCENT,
                    )
                }
            };
            let close =
                |background: Option<iced::Background>, expected: iced::Color| match background {
                    Some(iced::Background::Color(color)) => {
                        let near = |a: f32, b: f32| (a - b).abs() < 1e-4;
                        near(color.r, expected.r)
                            && near(color.g, expected.g)
                            && near(color.b, expected.b)
                            && near(color.a, expected.a)
                    }
                    _ => false,
                };
            let row = theme.hovered(false, false, &cosmic::theme::Button::MenuItem);
            assert!(
                close(row.background, tinted(component.hover)),
                "{name}: a menu row"
            );
            let pressed = theme.pressed(false, false, &cosmic::theme::Button::MenuItem);
            assert!(
                close(pressed.background, tinted(component.pressed)),
                "{name}: pressed"
            );
            let dropdown = theme.appearance(&());
            assert!(
                close(Some(dropdown.hovered_background), tinted(component.hover)),
                "{name}: a dropdown's highlighted row"
            );
            assert!(
                close(
                    Some(dropdown.selected_background),
                    tinted(component.selected)
                ),
                "{name}: a dropdown's chosen row"
            );
        }
    }

    /// Tab in a popover drawn as a surface of its own walks its controls
    /// alone, round from the last to the first and back, and takes the
    /// keyboard off the control outside it that had it.
    #[test]
    fn focus_within_walks_the_scope_alone() {
        use cosmic::iced::advanced::widget::{Tree, operation::Outcome};
        use cosmic::iced::advanced::{Layout, layout, widget::Operation};
        use cosmic::iced::futures::{FutureExt, StreamExt};
        use std::sync::{Arc, Mutex};

        let renderer = headless_renderer();
        let scope = widget::Id::new("popover");
        let [outside, first, second] = ["outside", "first", "second"].map(widget::Id::new);
        let button = |id: &widget::Id| -> Element<'static, ()> {
            widget::button::custom(design::caption("Action"))
                .id(id.clone())
                .on_press(())
                .into()
        };
        let mut element: Element<'static, ()> = widget::row::with_children(vec![
            button(&outside),
            widget::container(widget::row::with_children(vec![
                button(&first),
                button(&second),
            ]))
            .id(scope.clone())
            .into(),
        ])
        .into();
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 100.0)),
        );
        let mut run = |mut operation: Box<dyn Operation>| loop {
            element.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                operation.as_mut(),
            );
            match operation.finish() {
                Outcome::Chain(next) => operation = next,
                _ => break,
            }
        };
        let step = |run: &mut dyn FnMut(Box<dyn Operation>), task: iced::Task<()>| {
            let mut stream = cosmic::iced::runtime::task::into_stream(task).expect("an operation");
            while let Some(Some(action)) = stream.next().now_or_never() {
                if let cosmic::iced::runtime::Action::Widget(operation) = action {
                    run(operation);
                }
            }
        };
        let focused = |run: &mut dyn FnMut(Box<dyn Operation>)| {
            let found: Arc<Mutex<Vec<widget::Id>>> = Arc::default();
            struct Find(Arc<Mutex<Vec<widget::Id>>>);
            impl Operation for Find {
                fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                    visit(self);
                }
                fn focusable(
                    &mut self,
                    id: Option<&widget::Id>,
                    _bounds: iced::Rectangle,
                    state: &mut dyn cosmic::iced::advanced::widget::operation::Focusable,
                ) {
                    if state.is_focused() {
                        self.0.lock().unwrap().extend(id.cloned());
                    }
                }
            }
            run(Box::new(Find(Arc::clone(&found))));
            Arc::try_unwrap(found).unwrap().into_inner().unwrap()
        };

        step(&mut run, iced::widget::operation::focus(outside.clone()));
        assert_eq!(focused(&mut run), [outside.clone()]);
        step(&mut run, focus_within(scope.clone(), FocusStep::First));
        assert_eq!(
            focused(&mut run),
            [first.clone()],
            "off the control outside"
        );
        step(&mut run, focus_within(scope.clone(), FocusStep::Next));
        assert_eq!(focused(&mut run), [second.clone()]);
        step(&mut run, focus_within(scope.clone(), FocusStep::Next));
        assert_eq!(focused(&mut run), [first.clone()], "round to the first");
        step(&mut run, focus_within(scope.clone(), FocusStep::Previous));
        assert_eq!(
            focused(&mut run),
            [second.clone()],
            "back round to the last"
        );
        step(
            &mut run,
            focus_within(widget::Id::new("nowhere"), FocusStep::Next),
        );
        assert_eq!(focused(&mut run), [second], "no stops leave the focus");
    }

    /// A Work card's actions menu is a popover inside the card's
    /// `button::custom`; it must open beneath its anchor, not displaced by
    /// the card's origin.
    #[test]
    fn popovers_inside_an_offset_button_open_beneath_their_anchor() {
        use cosmic::iced::advanced::{Layout, layout, widget::Tree};
        use cosmic::iced::{Padding, Point, Rectangle, Size, Vector};

        let renderer = headless_renderer();
        let screen = Size::new(600.0, 400.0);
        let anchor = Size::new(24.0, 24.0);
        let mut element: Element<'_, ()> = widget::container(
            widget::button::custom(
                widget::row::with_children(vec![
                    iced::widget::Space::new().width(100).height(24).into(),
                    popover(
                        iced::widget::Space::new()
                            .width(anchor.width)
                            .height(anchor.height),
                        Some(iced::widget::Space::new().width(120).height(60).into()),
                        widget::popover::Position::Bottom,
                        Close::new((), widget::Id::new("opener"), |_| ()),
                    ),
                ])
                .spacing(8),
            )
            .padding(10)
            .on_press(()),
        )
        .padding(Padding {
            left: 140.0,
            top: 90.0,
            ..Padding::ZERO
        })
        .into();
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, screen),
        );
        let anchor = Rectangle::new(Point::new(140.0 + 10.0 + 100.0 + 8.0, 90.0 + 10.0), anchor);
        let viewport = Rectangle::with_size(screen);
        for camera in [Vector::ZERO, Vector::new(-60.0, 35.0)] {
            let mut overlay = element
                .as_widget_mut()
                .overlay(&mut tree, Layout::new(&node), &renderer, &viewport, camera)
                .expect("an open popover raises its surface");
            // An overlay group spans the screen; the surface is its child.
            let surface = overlay
                .as_overlay_mut()
                .layout(&renderer, screen)
                .children()[0]
                .bounds();
            let anchor = anchor + camera;
            assert!(
                (surface.center_x() - anchor.center_x()).abs() <= 1.0
                    && (surface.y - (anchor.y + anchor.height)).abs() <= 1.0,
                "popover {surface:?} is not beneath its anchor {anchor:?}"
            );
        }
    }

    #[test]
    fn queued_overlay_clicks_use_the_position_before_later_motion() {
        use cosmic::iced::advanced::clipboard;
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Event, Point, Size, mouse};

        #[derive(Clone, Debug, PartialEq)]
        enum Action {
            Press,
            Close,
        }

        let mut renderer = headless_renderer();
        let inside = Point::new(60.0, 60.0);
        let outside = Point::new(180.0, 160.0);
        for (start, finish, expected_press) in [(inside, outside, false), (outside, inside, true)] {
            let base = iced::widget::mouse_area(iced::widget::Space::new().width(200).height(200))
                .on_press(Action::Press);
            let element = popover(
                base,
                Some(iced::widget::Space::new().width(100).height(60).into()),
                widget::popover::Position::Point(Point::new(40.0, 40.0)),
                Close::new(Action::Close, widget::Id::new("opener"), |_| Action::Close),
            );
            let mut ui = UserInterface::build(
                element,
                Size::new(200.0, 200.0),
                Cache::new(),
                &mut renderer,
            );
            let mut messages = Vec::new();
            let _ = ui.update(
                &[
                    Event::Mouse(mouse::Event::CursorMoved { position: start }),
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    Event::Mouse(mouse::Event::CursorMoved { position: finish }),
                ],
                mouse::Cursor::Available(finish),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert_eq!(
                messages.contains(&Action::Press),
                expected_press,
                "{start:?} to {finish:?}"
            );
        }
    }

    #[test]
    fn popover_inert_surface_blocks_underlying_hover_and_clicks() {
        use cosmic::iced::advanced::clipboard;
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Event, Point, Size, mouse};

        #[derive(Clone, Debug, PartialEq)]
        enum Action {
            Hover,
            Press,
            Close,
        }

        let mut renderer = headless_renderer();
        // The popup covers x=40..148, y=40..108. Probe its padding,
        // disabled control and empty area, then the exposed background.
        for (point, covered) in [
            (Point::new(42.0, 42.0), true),
            (Point::new(60.0, 55.0), true),
            (Point::new(60.0, 95.0), true),
            (Point::new(180.0, 160.0), false),
        ] {
            let base = iced::widget::mouse_area(iced::widget::Space::new().width(200).height(200))
                .on_enter(Action::Hover)
                .on_press(Action::Press);
            let content = widget::column::with_children(vec![
                widget::button::text("Disabled")
                    .width(100)
                    .height(30)
                    .into(),
                iced::widget::Space::new().width(100).height(30).into(),
            ]);
            let element = popover(
                base,
                Some(content.into()),
                widget::popover::Position::Point(Point::new(40.0, 40.0)),
                Close::new(Action::Close, widget::Id::new("opener"), |_| Action::Close),
            );
            let mut ui = UserInterface::build(
                element,
                Size::new(200.0, 200.0),
                Cache::new(),
                &mut renderer,
            );
            let mut messages = Vec::new();
            let _ = ui.update(
                &[
                    Event::Mouse(mouse::Event::CursorMoved { position: point }),
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                ],
                mouse::Cursor::Available(point),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert_eq!(messages.contains(&Action::Hover), !covered, "{point:?}");
            assert_eq!(messages.contains(&Action::Press), !covered, "{point:?}");
            assert!(!messages.contains(&Action::Close));
        }
    }

    #[test]
    fn popover_dismisses_when_clicking_outside_its_anchor_and_surface() {
        use cosmic::iced::advanced::clipboard;
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Event, Point, Size, mouse};

        let mut renderer = headless_renderer();
        let element = popover(
            iced::widget::Space::new().width(20).height(20),
            Some(iced::widget::Space::new().width(100).height(60).into()),
            widget::popover::Position::Bottom,
            Close::new((), widget::Id::new("opener"), |_| ()),
        );
        let mut ui = UserInterface::build(
            element,
            Size::new(200.0, 200.0),
            Cache::new(),
            &mut renderer,
        );
        let mut messages = Vec::new();
        let _ = ui.update(
            &[Event::Mouse(mouse::Event::ButtonPressed(
                mouse::Button::Left,
            ))],
            mouse::Cursor::Available(Point::new(180.0, 160.0)),
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        assert_eq!(messages, vec![()]);
    }

    /// A surface popover's frame ends on a whole pixel of its surface at any
    /// interface scale, and a hair over one is that pixel.
    #[test]
    fn a_surface_popover_frame_is_whole_surface_pixels() {
        let size = whole_pixels(iced::Size::new(300.0, 123.4), 1.25);
        assert_eq!((size.width * 1.25, size.height * 1.25), (375.0, 155.0));
        let size = whole_pixels(iced::Size::new(100.0004, 20.0), 1.0);
        assert_eq!((size.width, size.height), (100.0, 20.0));
    }

    /// A popover drawn as its own surface is told where its anchor is when
    /// it opens and again only once the anchor moves, and closes on a press
    /// in the window beyond the anchor, which goes on to do what it would,
    /// but not on one on the anchor, whose toggle that press is.
    #[test]
    fn a_surface_popover_reports_its_anchor_and_closes_on_a_press_beyond_it() {
        use cosmic::iced::advanced::clipboard;
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Event, Point, Rectangle, Size, mouse};

        #[derive(Clone, Debug, PartialEq)]
        enum Popover {
            Placed(Rectangle),
            Toggled,
            Beside,
            Closed,
        }

        let view = |inset: f32, open: bool| -> Element<'static, Popover> {
            widget::row::with_children(vec![
                iced::widget::Space::new().width(inset).height(20).into(),
                surface_popover(
                    widget::button::custom(iced::widget::Space::new().width(20).height(20))
                        .padding(0)
                        .on_press(Popover::Toggled),
                    open.then(|| Box::new(Popover::Placed) as Box<dyn Fn(Rectangle) -> Popover>),
                    Close::new(Popover::Closed, widget::Id::new("opener"), |_| {
                        Popover::Closed
                    }),
                ),
                iced::widget::mouse_area(iced::widget::Space::new().width(100).height(20))
                    .on_press(Popover::Beside)
                    .into(),
            ])
            .into()
        };
        let mut renderer = headless_renderer();
        let mut cache = Cache::new();
        let mut step = |inset: f32, open: bool, events: &[Event], at: Point| {
            let mut ui = UserInterface::build(
                view(inset, open),
                Size::new(200.0, 200.0),
                std::mem::take(&mut cache),
                &mut renderer,
            );
            let mut messages = Vec::new();
            let _ = ui.update(
                events,
                mouse::Cursor::Available(at),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            cache = ui.into_cache();
            messages
        };
        let moved = Event::Mouse(mouse::Event::CursorMoved {
            position: Point::new(150.0, 150.0),
        });
        let press = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
        let release = Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
        let anchor = |x| Rectangle::new(Point::new(x, 0.0), Size::new(20.0, 20.0));

        assert!(step(10.0, false, &[moved.clone()], Point::ORIGIN).is_empty());
        assert_eq!(
            step(10.0, true, &[moved.clone()], Point::ORIGIN),
            [Popover::Placed(anchor(10.0))]
        );
        assert!(step(10.0, true, &[moved.clone()], Point::ORIGIN).is_empty());
        assert_eq!(
            step(30.0, true, &[moved.clone()], Point::ORIGIN),
            [Popover::Placed(anchor(30.0))],
            "the anchor moved"
        );
        assert_eq!(
            step(
                30.0,
                true,
                &[press.clone(), release.clone()],
                Point::new(40.0, 10.0)
            ),
            [Popover::Toggled],
            "a press on the anchor is the toggle's"
        );
        assert_eq!(
            step(30.0, true, &[press.clone()], Point::new(100.0, 10.0)),
            [Popover::Closed, Popover::Beside],
            "a press beyond the anchor closes it and does what it would"
        );
        assert!(step(30.0, false, &[press], Point::new(100.0, 10.0)) == [Popover::Beside]);
        assert_eq!(
            step(30.0, true, &[moved], Point::ORIGIN),
            [Popover::Placed(anchor(30.0))],
            "opened again, it is told afresh"
        );
    }

    /// A menu opened at a point on a surface, as the terminal opens its own,
    /// closes as the native menu does, wherever on that surface the reader
    /// presses: COSMIC's test spares the whole anchor, so a click on the
    /// terminal beside the menu left it open.
    #[test]
    fn a_menu_opened_on_a_surface_closes_on_a_press_anywhere_outside_it() {
        use cosmic::iced::advanced::clipboard;
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Event, Point, Size, mouse, window};

        #[derive(Clone, Debug, PartialEq)]
        enum Menu {
            /// The surface beneath took a press, as a terminal opens its
            /// menu on a right click or starts a selection on a left one.
            Surface,
            Chosen,
            Closed,
            Dismissed,
        }

        let wheel = Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Lines { x: 0.0, y: -1.0 },
        });
        let press = |button| Event::Mouse(mouse::Event::ButtonPressed(button));
        let left = press(mouse::Button::Left);
        let right = press(mouse::Button::Right);
        // The surface fills 300 by 200 of a 400 by 300 window; the menu
        // opens at (40, 40) on it and is at least 240 wide.
        let menu_row = Point::new(60.0, 50.0);
        let on_surface = Point::new(200.0, 180.0);
        let beside = Point::new(360.0, 260.0);
        let unfocused = Event::Window(window::Event::Unfocused);
        let still = Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Pixels { x: 0.0, y: 0.0 },
        });
        let cases: [(&str, Point, &Event, bool, &[Menu]); 9] = [
            // A press on the surface only closes the menu.
            (
                "a click on the surface",
                on_surface,
                &left,
                true,
                &[Menu::Closed],
            ),
            (
                "a second right click",
                on_surface,
                &right,
                true,
                &[Menu::Closed],
            ),
            (
                "a click beside the surface",
                beside,
                &left,
                true,
                &[Menu::Closed],
            ),
            (
                "the wheel over the surface",
                on_surface,
                &wheel,
                true,
                &[Menu::Closed],
            ),
            ("the wheel beside the surface", beside, &wheel, true, &[]),
            (
                "the window losing focus",
                on_surface,
                &unfocused,
                true,
                &[Menu::Closed],
            ),
            ("a closed menu", on_surface, &left, false, &[Menu::Surface]),
            ("the wheel over the menu", menu_row, &wheel, true, &[]),
            (
                "a touchpad lifting over the surface",
                on_surface,
                &still,
                true,
                &[],
            ),
        ];
        let mut renderer = headless_renderer();
        for (case, point, event, open, expected) in cases {
            let surface =
                iced::widget::mouse_area(iced::widget::Space::new().width(300).height(200))
                    .on_press(Menu::Surface)
                    .on_right_press(Menu::Surface);
            let element = widget::container(popover_menu(
                surface,
                open.then(|| {
                    vec![
                        menu_item("Copy", None, Some(Menu::Chosen)),
                        menu_item("Paste", None, Some(Menu::Chosen)),
                    ]
                }),
                widget::popover::Position::Point(Point::new(40.0, 40.0)),
                Close::new(Menu::Closed, widget::Id::new("opener"), |_| Menu::Dismissed),
            ))
            .width(400)
            .height(300);
            let mut ui = UserInterface::build(
                element,
                Size::new(400.0, 300.0),
                Cache::new(),
                &mut renderer,
            );
            let mut messages = Vec::new();
            let _ = ui.update(
                &[
                    Event::Mouse(mouse::Event::CursorMoved { position: point }),
                    event.clone(),
                ],
                mouse::Cursor::Available(point),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert_eq!(messages, expected, "{case}");
        }
    }

    /// Choosing a row runs it and leaves closing to its handler, as every
    /// terminal action does; the press never reaches the surface beneath.
    #[test]
    fn a_menu_row_takes_its_press_without_closing_the_menu_twice() {
        use cosmic::iced::advanced::clipboard;
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Event, Point, Size, mouse};

        #[derive(Clone, Debug, PartialEq)]
        enum Menu {
            Surface,
            Chosen,
            Closed,
        }

        let mut renderer = headless_renderer();
        let row = Point::new(60.0, 50.0);
        let surface = iced::widget::mouse_area(iced::widget::Space::new().width(300).height(200))
            .on_press(Menu::Surface);
        let element = popover_menu(
            surface,
            Some(vec![menu_item("Copy", None, Some(Menu::Chosen))]),
            widget::popover::Position::Point(Point::new(40.0, 40.0)),
            Close::new(Menu::Closed, widget::Id::new("opener"), |_| Menu::Closed),
        );
        let mut ui = UserInterface::build(
            element,
            Size::new(300.0, 200.0),
            Cache::new(),
            &mut renderer,
        );
        let mut messages = Vec::new();
        let _ = ui.update(
            &[
                Event::Mouse(mouse::Event::CursorMoved { position: row }),
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            ],
            mouse::Cursor::Available(row),
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        assert_eq!(messages, [Menu::Chosen]);
    }

    /// A popover its anchor only places closes on a press anywhere outside
    /// it, the anchor included, but for its toggles, whose press and release
    /// close it once; the press still does what it does on the anchor.
    #[test]
    fn a_popover_placed_by_its_anchor_closes_on_a_press_beside_its_toggle() {
        use cosmic::iced::advanced::clipboard;
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Event, Point, Size, mouse};

        #[derive(Clone, Debug, PartialEq)]
        enum Picker {
            Footer,
            Toggled,
            Resolved,
            Chosen,
            Closed,
        }

        let press = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
        let release = Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
        // The footer is 400 by 40 at the foot of a 400 by 300 window, with
        // two 80 wide toggles at its start, the second under a tooltip as
        // the composer's are; the picker opens above its middle.
        let on_toggle = Point::new(40.0, 280.0);
        let on_resolve = Point::new(120.0, 280.0);
        let on_footer = Point::new(300.0, 280.0);
        let above = Point::new(300.0, 40.0);
        let in_picker = Point::new(200.0, 245.0);
        let cases: [(&str, Point, &[Picker]); 5] = [
            (
                "empty footer space",
                on_footer,
                &[Picker::Closed, Picker::Footer],
            ),
            ("the toggle", on_toggle, &[Picker::Toggled]),
            ("a toggle under a tooltip", on_resolve, &[Picker::Resolved]),
            ("above the footer", above, &[Picker::Closed]),
            ("a row in the picker", in_picker, &[Picker::Chosen]),
        ];
        let mut renderer = headless_renderer();
        for (case, point, expected) in cases {
            let toggle = widget::Id::new("toggle");
            let resolve = widget::Id::new("resolve");
            let footer = widget::row::with_children(vec![
                widget::button::custom(iced::widget::Space::new().width(80).height(40))
                    .id(toggle.clone())
                    .on_press(Picker::Toggled)
                    .into(),
                crate::interaction::tooltip_above(
                    widget::button::custom(iced::widget::Space::new().width(80).height(40))
                        .id(resolve.clone())
                        .on_press(Picker::Resolved),
                    "Resolve",
                ),
                iced::widget::mouse_area(iced::widget::Space::new().width(240).height(40))
                    .on_press(Picker::Footer)
                    .into(),
            ]);
            let element = widget::column::with_children(vec![
                iced::widget::Space::new().width(400).height(260).into(),
                scrolling_popover(
                    footer,
                    Some(
                        widget::button::custom(iced::widget::Space::new().width(200).height(30))
                            .on_press(Picker::Chosen)
                            .into(),
                    ),
                    widget::popover::Position::Top,
                    Close::new(Picker::Closed, widget::Id::new("opener"), |_| {
                        Picker::Closed
                    })
                    .placed_by_anchor([toggle, resolve]),
                ),
            ]);
            let mut ui = UserInterface::build(
                element,
                Size::new(400.0, 300.0),
                Cache::new(),
                &mut renderer,
            );
            let mut messages = Vec::new();
            let _ = ui.update(
                &[
                    Event::Mouse(mouse::Event::CursorMoved { position: point }),
                    press.clone(),
                    release.clone(),
                ],
                mouse::Cursor::Available(point),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert_eq!(messages, expected, "{case}");
        }
    }

    #[derive(Clone, Debug, PartialEq)]
    enum Closed {
        Outside,
        Dismissed(widget::Id),
        Typed,
    }

    fn escape() -> cosmic::iced::Event {
        use cosmic::iced::keyboard;
        let key = keyboard::Key::Named(keyboard::key::Named::Escape);
        cosmic::iced::Event::Keyboard(keyboard::Event::KeyPressed {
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

    /// The messages `events` raise in an open popover whose surface holds
    /// a search field, focused when `focused`, over a base that takes keys.
    fn closes(events: &[cosmic::iced::Event], focused: bool) -> Vec<Closed> {
        closes_with(events, focused, true)
    }

    fn closes_with(
        events: &[cosmic::iced::Event],
        focused: bool,
        from_anywhere: bool,
    ) -> Vec<Closed> {
        use cosmic::iced::advanced::clipboard;
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Point, Size, mouse};

        let mut renderer = headless_renderer();
        let field = widget::Id::new("popover.search");
        // The opener, which, like a terminal beneath, reads every key.
        let base = crate::interaction::unclaimed_key(
            iced::widget::Space::new().width(20).height(20),
            |_| Some(Closed::Typed),
        );
        let close = Close::new(
            Closed::Outside,
            widget::Id::new("opener"),
            Closed::Dismissed,
        );
        let element = popover(
            base,
            Some(
                widget::text_input("Search", "")
                    .id(field.clone())
                    .on_input(|_| Closed::Typed)
                    .width(100)
                    .into(),
            ),
            widget::popover::Position::Point(Point::new(40.0, 40.0)),
            if from_anywhere {
                close
            } else {
                close.only_from_inside()
            },
        );
        let mut ui = UserInterface::build(
            element,
            Size::new(200.0, 200.0),
            Cache::new(),
            &mut renderer,
        );
        if focused {
            let mut focus = cosmic::iced::advanced::widget::operation::focusable::focus(field);
            ui.operate(&renderer, &mut focus);
        }
        let mut messages = Vec::new();
        let _ = ui.update(
            events,
            mouse::Cursor::Available(Point::new(180.0, 160.0)),
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        messages
    }

    /// Escape dismisses the popover, naming the opener to return to, from
    /// wherever the keyboard is: before a focused field in it can take the
    /// key to blur itself, and before the window beneath can read it.
    #[test]
    fn escape_dismisses_back_to_the_opener_before_the_field_or_window_takes_it() {
        let dismissed = vec![Closed::Dismissed(widget::Id::new("opener"))];
        assert_eq!(closes(&[escape()], false), dismissed, "nothing focused");
        assert_eq!(closes(&[escape()], true), dismissed, "its field focused");
    }

    /// A popover that opened by itself answers Escape only from inside it,
    /// leaving the key to the window the reader is still in.
    #[test]
    fn a_popover_open_by_itself_leaves_escape_outside_it_to_the_window() {
        assert_eq!(
            closes_with(&[escape()], false, false),
            vec![Closed::Typed],
            "the window beneath reads it"
        );
        assert_eq!(
            closes_with(&[escape()], true, false),
            vec![Closed::Dismissed(widget::Id::new("opener"))],
            "from inside, it dismisses"
        );
    }

    /// A press outside closes the popover without naming anywhere to
    /// return to: focus stays where the press put it.
    #[test]
    fn a_press_outside_closes_without_returning_focus() {
        use cosmic::iced::{Event, mouse};
        assert_eq!(
            closes(
                &[Event::Mouse(mouse::Event::ButtonPressed(
                    mouse::Button::Left
                ))],
                false
            ),
            vec![Closed::Outside]
        );
    }

    /// The task a dismissal's handler returns focuses the opener.
    #[test]
    fn return_focus_focuses_the_opener() {
        let opener = widget::Id::new("opener");
        assert!(focuses(return_focus::<()>(opener.clone()), &opener));
        assert!(!focuses(iced::Task::<()>::none(), &opener));
    }

    /// A Close control pressed from the keyboard hands focus back to the
    /// opener, and so does Escape. Clicked with the pointer, it leaves focus
    /// where the click put it, so the opener doesn't wear the focus ring for
    /// a reader using the mouse.
    #[test]
    fn only_a_keyboard_dismissal_returns_focus_to_the_opener() {
        use cosmic::iced::{Event, keyboard, mouse};

        let opener = widget::Id::new("opener");
        let dismissed = vec![Closed::Dismissed(opener.clone())];
        let enter = {
            let key = keyboard::Key::Named(keyboard::key::Named::Enter);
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
        };
        let click = [
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ];

        assert_eq!(close_control(&click, false), dismissed, "clicked");
        assert!(
            !focuses(return_focus::<()>(opener.clone()), &opener),
            "a click leaves focus where it put it"
        );
        assert_eq!(close_control(&[enter], true), dismissed, "Enter");
        assert!(focuses(return_focus::<()>(opener.clone()), &opener));
        assert_eq!(close_control(&click, false), dismissed, "clicked again");
        assert_eq!(close_control(&[escape()], false), dismissed, "Escape");
        assert!(focuses(return_focus::<()>(opener.clone()), &opener));
    }

    /// The messages `events` raise in an open popover holding a Close
    /// control, focused when `focused`, under a pointer over that control.
    fn close_control(events: &[cosmic::iced::Event], focused: bool) -> Vec<Closed> {
        use cosmic::iced::advanced::clipboard;
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Point, Size, mouse};

        let mut renderer = headless_renderer();
        let control = widget::Id::new("popover.close");
        let close = Close::new(
            Closed::Outside,
            widget::Id::new("opener"),
            Closed::Dismissed,
        );
        let element = popover(
            iced::widget::Space::new().width(20).height(20),
            Some(
                widget::button::text("Close")
                    .id(control.clone())
                    .on_press(close.dismiss())
                    .width(120)
                    .height(80)
                    .into(),
            ),
            widget::popover::Position::Point(Point::new(40.0, 40.0)),
            close,
        );
        let mut ui = UserInterface::build(
            element,
            Size::new(200.0, 200.0),
            Cache::new(),
            &mut renderer,
        );
        if focused {
            let mut focus = cosmic::iced::advanced::widget::operation::focusable::focus(control);
            ui.operate(&renderer, &mut focus);
        }
        let mut messages = Vec::new();
        let _ = ui.update(
            events,
            mouse::Cursor::Available(Point::new(90.0, 80.0)),
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        messages
    }

    /// A page beneath a menu drawn as its own surface: what reaches it.
    mod menu_anchor_page {
        use super::*;
        use cosmic::iced::advanced::{Shell, layout, renderer, widget::Tree};
        use cosmic::iced::{Event, Rectangle, Size, keyboard, mouse};

        #[derive(Clone, Debug, PartialEq)]
        pub(super) enum Seen {
            Close,
            Pressed(keyboard::key::Code),
            Released(keyboard::key::Code),
            Button(mouse::Button),
        }

        /// Answers every key and press it is given with what it saw.
        pub(super) struct Page;

        impl iced::advanced::Widget<Seen, cosmic::Theme, cosmic::Renderer> for Page {
            fn size(&self) -> Size<Length> {
                Size::new(Length::Fixed(200.0), Length::Fixed(200.0))
            }

            fn layout(
                &mut self,
                _tree: &mut Tree,
                _renderer: &cosmic::Renderer,
                _limits: &layout::Limits,
            ) -> layout::Node {
                layout::Node::new(Size::new(200.0, 200.0))
            }

            fn draw(
                &self,
                _tree: &Tree,
                _renderer: &mut cosmic::Renderer,
                _theme: &cosmic::Theme,
                _style: &renderer::Style,
                _layout: layout::Layout<'_>,
                _cursor: mouse::Cursor,
                _viewport: &Rectangle,
            ) {
            }

            fn update(
                &mut self,
                _tree: &mut Tree,
                event: &Event,
                _layout: layout::Layout<'_>,
                _cursor: mouse::Cursor,
                _renderer: &cosmic::Renderer,
                _clipboard: &mut dyn iced::advanced::Clipboard,
                shell: &mut Shell<'_, Seen>,
                _viewport: &Rectangle,
            ) {
                let code = |key: &keyboard::key::Physical| match key {
                    keyboard::key::Physical::Code(code) => Some(*code),
                    keyboard::key::Physical::Unidentified(_) => None,
                };
                let seen = match event {
                    Event::Keyboard(keyboard::Event::KeyPressed { physical_key, .. }) => {
                        code(physical_key).map(Seen::Pressed)
                    }
                    Event::Keyboard(keyboard::Event::KeyReleased { physical_key, .. }) => {
                        code(physical_key).map(Seen::Released)
                    }
                    Event::Mouse(mouse::Event::ButtonPressed(button)) => {
                        Some(Seen::Button(*button))
                    }
                    _ => None,
                };
                if let Some(seen) = seen {
                    shell.publish(seen);
                }
            }
        }
    }

    /// Keys reach a page beneath a surface menu as they would with no menu,
    /// except those steering the menu: a key held down as the menu opened,
    /// such as the Shift of Shift+F10, is let go of in the page too, so it
    /// isn't left held there.
    #[test]
    fn a_surface_menus_frame_is_a_whole_number_of_its_surfaces_pixels() {
        let items = vec![
            menu_item::<()>("Open link in system browser", None, Some(())),
            menu_divider(),
            menu_item("Copy", Some("Ctrl+C"), Some(())),
        ];
        for scale in [1.0_f32, 1.25, 1.5, 1.75, 2.0] {
            let width = menu_frame_width(&items, scale);
            // The shell sizes the surface as the frame's width rounded up.
            let pixels = (f64::from(width) * f64::from(scale)).ceil();
            assert!(pixels - f64::from(width * scale) < 1e-2, "{scale}: {width}");
            assert!(width > menu_rows_width(&items) + 2.0 * design::BORDER_WIDTH - 1e-2);
            assert_eq!(f64::from(menu_frame_size(&items, scale).0), pixels);
        }
    }

    #[test]
    fn a_surface_menu_keeps_the_keys_that_steer_it_and_only_those() {
        use cosmic::iced::advanced::clipboard;
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Event, Point, Size, keyboard, mouse};
        use keyboard::key::Code;
        use menu_anchor_page::{Page, Seen};

        fn key(code: Code, pressed: bool) -> Event {
            let (key, physical_key) = (
                keyboard::Key::Unidentified,
                keyboard::key::Physical::Code(code),
            );
            Event::Keyboard(if pressed {
                keyboard::Event::KeyPressed {
                    modified_key: key.clone(),
                    key,
                    physical_key,
                    location: keyboard::Location::Standard,
                    modifiers: keyboard::Modifiers::empty(),
                    text: None,
                    repeat: false,
                }
            } else {
                keyboard::Event::KeyReleased {
                    modified_key: key.clone(),
                    key,
                    physical_key,
                    location: keyboard::Location::Standard,
                    modifiers: keyboard::Modifiers::empty(),
                }
            })
        }

        let mut renderer = headless_renderer();
        let mut cache = Cache::new();
        let at = Point::new(100.0, 100.0);
        let mut send_at = |left: f32, open: bool, events: &[Event]| {
            let anchor =
                widget::container(menu_anchor(Element::new(Page), open.then_some(Seen::Close)))
                    .padding(iced::Padding {
                        left,
                        ..iced::Padding::ZERO
                    });
            let mut ui = UserInterface::build(
                anchor,
                Size::new(400.0, 200.0),
                std::mem::take(&mut cache),
                &mut renderer,
            );
            let mut seen = Vec::new();
            let _ = ui.update(
                events,
                mouse::Cursor::Available(at),
                &mut renderer,
                &mut clipboard::Null,
                &mut seen,
            );
            cache = ui.into_cache();
            seen
        };

        // Shift+F10 reaches the page, which asks for its menu.
        assert_eq!(
            send_at(
                0.0,
                false,
                &[key(Code::ShiftLeft, true), key(Code::F10, true)]
            ),
            [Seen::Pressed(Code::ShiftLeft), Seen::Pressed(Code::F10)]
        );
        // With the menu open, the arrows steer it, but Shift and F10 are
        // let go of in the page.
        assert_eq!(
            send_at(
                0.0,
                true,
                &[
                    key(Code::ArrowDown, true),
                    key(Code::F10, false),
                    key(Code::ArrowDown, false),
                    key(Code::ShiftLeft, false),
                ]
            ),
            [Seen::Released(Code::F10), Seen::Released(Code::ShiftLeft)]
        );
        // Enter chooses, closing the menu: its release, after, is the
        // menu's still, and the next key is the page's.
        assert!(send_at(0.0, true, &[key(Code::Enter, true)]).is_empty());
        assert_eq!(
            send_at(
                0.0,
                false,
                &[key(Code::Enter, false), key(Code::KeyA, true)]
            ),
            [Seen::Pressed(Code::KeyA)]
        );
        // A left press on the page only closes the menu; a right press also
        // asks the page for one at its point.
        let left = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
        let right = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right));
        assert_eq!(send_at(0.0, true, &[left]), [Seen::Close]);
        assert_eq!(
            send_at(0.0, true, &[right]),
            [Seen::Close, Seen::Button(mouse::Button::Right)]
        );
        // Alt pressed with the menu open and let go of in another window,
        // after Alt+Tab, is the page's again the next time it is pressed.
        assert!(send_at(0.0, true, &[key(Code::AltLeft, true)]).is_empty());
        assert_eq!(
            send_at(
                0.0,
                false,
                &[key(Code::AltLeft, true), key(Code::AltLeft, false)]
            ),
            [Seen::Pressed(Code::AltLeft), Seen::Released(Code::AltLeft)]
        );
        // The window losing focus forgets the keys held for the menu.
        let unfocused = Event::Window(iced::window::Event::Unfocused);
        assert_eq!(
            send_at(0.0, true, &[key(Code::AltLeft, true), unfocused]),
            [Seen::Close]
        );
        assert_eq!(
            send_at(0.0, false, &[key(Code::AltLeft, false)]),
            [Seen::Released(Code::AltLeft)]
        );
        // The page moving, as a pane does when the panes beside it change,
        // closes the menu once, and nothing else does.
        let redraw = Event::Window(iced::window::Event::RedrawRequested(
            std::time::Instant::now(),
        ));
        assert!(send_at(0.0, true, std::slice::from_ref(&redraw)).is_empty());
        assert_eq!(send_at(40.0, true, &[redraw.clone()]), [Seen::Close]);
        assert!(send_at(40.0, true, &[redraw]).is_empty());
    }

    /// A dialog on a surface of its own leaves its copy in the window to
    /// take the window's keys: the copy, laid out but not drawn, keeps a
    /// keyboard-modal dialog modal there, so no key reaches what it covers,
    /// as it didn't while the window drew the dialog (#5925). Without the
    /// modal, the keys pass through.
    #[test]
    fn a_hidden_dialogs_keyboard_modal_takes_the_windows_keys() {
        use cosmic::iced::advanced::clipboard;
        use cosmic::iced::event::Status;
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Event, Point, Size, keyboard, mouse};

        fn press(key: keyboard::Key) -> Event {
            Event::Keyboard(keyboard::Event::KeyPressed {
                modified_key: key.clone(),
                physical_key: keyboard::key::Physical::Unidentified(
                    keyboard::key::NativeCode::Unidentified,
                ),
                key,
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            })
        }

        let mut renderer = headless_renderer();
        let keys = [
            press(keyboard::Key::Character("w".into())),
            press(keyboard::Key::Named(keyboard::key::Named::Tab)),
            press(keyboard::Key::Named(keyboard::key::Named::Enter)),
        ];
        let mut statuses = |modal: bool, kept: InWindow| {
            let content = cosmic::iced::widget::Space::new()
                .width(Length::Fill)
                .height(Length::Fill);
            let content = if modal {
                crate::interaction::keyboard_modal(content)
            } else {
                content.into()
            };
            let mut ui = UserInterface::build(
                dialog_in_window::<()>(content, kept),
                Size::new(400.0, 300.0),
                Cache::new(),
                &mut renderer,
            );
            let (_, statuses) = ui.update(
                &keys,
                mouse::Cursor::Available(Point::new(200.0, 150.0)),
                &mut renderer,
                &mut clipboard::Null,
                &mut Vec::new(),
            );
            statuses
        };
        for kept in [InWindow::Hidden, InWindow::Opening, InWindow::Shown] {
            assert_eq!(
                statuses(true, kept),
                [Status::Captured; 3],
                "{kept:?}: a key left a modal dialog"
            );
        }
        assert_eq!(statuses(false, InWindow::Hidden), [Status::Ignored; 3]);
    }

    /// A scrolling popover — as the account-usage and phone popovers use in
    /// the window — dismisses on Escape (whether a control inside its
    /// scrollable body holds keyboard focus or not) and closes on a mouse or
    /// touch press outside its anchor and surface, without closing on clicks
    /// inside its body.
    #[test]
    fn scrolling_popover_dismisses_on_escape_and_outside_press() {
        use cosmic::iced::advanced::clipboard;
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Event, Point, Size, mouse, touch};

        let mut renderer = headless_renderer();
        let opener = widget::Id::new("account.chip.codex");
        let refresh = widget::Id::new("account.refresh.codex");
        let build = || {
            let body = widget::container(popover_scroll(
                widget::column::with_children(vec![
                    widget::button::text("Refresh")
                        .id(refresh.clone())
                        .on_press(Closed::Typed)
                        .width(120)
                        .height(30)
                        .into(),
                    iced::widget::Space::new().width(120).height(80).into(),
                ])
                .spacing(space::XS),
                widget::Id::new("account-popover-codex"),
                120.0,
                SCROLLING_FRAME,
            ))
            .width(160);
            scrolling_popover(
                widget::button::custom(iced::widget::Space::new().width(60).height(24))
                    .id(opener.clone())
                    .padding(0)
                    .on_press(Closed::Typed),
                Some(body.into()),
                widget::popover::Position::Top,
                Close::new(Closed::Outside, opener.clone(), Closed::Dismissed),
            )
        };
        let scene = || {
            widget::container(build())
                .width(Length::Fill)
                .height(Length::Fill)
                .align_x(iced::Alignment::Start)
                .align_y(iced::Alignment::End)
        };

        for focused in [false, true] {
            let mut ui = UserInterface::build(
                scene(),
                Size::new(400.0, 300.0),
                Cache::new(),
                &mut renderer,
            );
            if focused {
                let mut op =
                    cosmic::iced::advanced::widget::operation::focusable::focus(refresh.clone());
                ui.operate(&renderer, &mut op);
            }
            let mut messages = Vec::new();
            let _ = ui.update(
                &[escape()],
                mouse::Cursor::Available(Point::new(350.0, 40.0)),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert_eq!(
                messages,
                vec![Closed::Dismissed(opener.clone())],
                "Escape dismisses scrolling_popover (focused={focused})"
            );
        }

        // Outside mouse and touch presses close it; a press inside its surface does not.
        for (label, at, event, expected) in [
            (
                "outside mouse press",
                Point::new(350.0, 40.0),
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                vec![Closed::Outside],
            ),
            (
                "outside touch press",
                Point::new(350.0, 40.0),
                Event::Touch(touch::Event::FingerPressed {
                    id: touch::Finger(1),
                    position: Point::new(350.0, 40.0),
                }),
                vec![Closed::Outside],
            ),
            (
                "inside surface press",
                Point::new(80.0, 220.0),
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                vec![],
            ),
        ] {
            let mut ui = UserInterface::build(
                scene(),
                Size::new(400.0, 300.0),
                Cache::new(),
                &mut renderer,
            );
            let mut messages = Vec::new();
            let _ = ui.update(
                &[
                    Event::Mouse(mouse::Event::CursorMoved { position: at }),
                    event,
                ],
                mouse::Cursor::Available(at),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert_eq!(messages, expected, "{label}");
        }
    }

    /// Both `popover_surface` and `scrolling_popover_surface` — the Wayland
    /// surface frames used by chrome popups such as the account-usage popover
    /// — dismiss on Escape whether a child button holds focus or nothing does.
    #[test]
    fn surface_popover_frames_dismiss_on_escape_with_or_without_focus() {
        use cosmic::iced::advanced::clipboard;
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Point, Size, mouse};

        let mut renderer = headless_renderer();
        let opener = widget::Id::new("account.chip.codex");
        let refresh = widget::Id::new("account.refresh.codex");

        for scrolling in [false, true] {
            for focused in [false, true] {
                let button = widget::button::text("Refresh")
                    .id(refresh.clone())
                    .on_press(Closed::Typed)
                    .width(120)
                    .height(30);
                let close = Close::new(Closed::Outside, opener.clone(), Closed::Dismissed);
                let element = if scrolling {
                    let body = widget::container(popover_scroll(
                        button,
                        widget::Id::new("account-popover-codex"),
                        120.0,
                        SCROLLING_FRAME,
                    ))
                    .width(160);
                    scrolling_popover_surface(body, close, 1.0)
                } else {
                    popover_surface(button, close, 1.0)
                };
                let mut ui = UserInterface::build(
                    element,
                    Size::new(200.0, 200.0),
                    Cache::new(),
                    &mut renderer,
                );
                if focused {
                    let mut op = cosmic::iced::advanced::widget::operation::focusable::focus(
                        refresh.clone(),
                    );
                    ui.operate(&renderer, &mut op);
                }
                let mut messages = Vec::new();
                let _ = ui.update(
                    &[escape()],
                    mouse::Cursor::Available(Point::new(100.0, 100.0)),
                    &mut renderer,
                    &mut clipboard::Null,
                    &mut messages,
                );
                assert_eq!(
                    messages,
                    vec![Closed::Dismissed(opener.clone())],
                    "Escape dismisses surface frame (scrolling={scrolling}, focused={focused})"
                );
            }
        }
    }
}
