//! The anchored popup surface and its menu rows.

use std::borrow::Cow;

use cosmic::{
    Element,
    iced::{
        self, Length,
        advanced::widget::{Operation, operation},
    },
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
    takes_focus_back(opener).map_or_else(iced::Task::none, iced::widget::operation::focus)
}

/// [`return_focus`], to `fallback` where `opener` is no longer drawn: for an
/// opener shown only while its popover was open, which goes with it.
pub fn return_focus_or<T: Send + 'static>(
    opener: widget::Id,
    fallback: widget::Id,
) -> iced::Task<T> {
    takes_focus_back(opener).map_or_else(iced::Task::none, |opener| {
        crate::workspace_widget::focus_or(opener, fallback)
    })
}

/// `opener`, where [`return_focus`] gives it the keyboard.
fn takes_focus_back(opener: widget::Id) -> Option<widget::Id> {
    if crate::interaction::closed_beneath_front(&opener) {
        return None;
    }
    if crate::interaction::pointer_pressed_last() {
        crate::interaction::continue_tab_from(opener);
        return None;
    }
    Some(opener)
}

/// Puts the keyboard on the first control of the popover just opened, whose
/// content is the container `scope`, unless the reader opened it with the
/// pointer: focus given after a click would ring that control for a reader
/// who isn't on the keyboard. The other half of [`return_focus`].
pub fn enter_popover<T: Send + 'static>(scope: widget::Id) -> iced::Task<T> {
    if crate::interaction::pointer_pressed_last() {
        return iced::Task::none();
    }
    focus_within(scope, FocusStep::First)
}

/// The container of the open popover that returns the keyboard to `opener`.
pub fn popover_scope(opener: &widget::Id) -> widget::Id {
    widget::Id::new(format!("{opener}.popover"))
}

/// Keeps the keyboard in reach after a key pressed in a popover, `opener`'s,
/// took away the control it was on: an item that closes its menu, or a step
/// that takes another's place. Whatever still has the keyboard keeps it.
///
/// It goes to the popover's first control while the popover is open, and to
/// `opener` once it has closed, or to `fallback` where that can't be pressed
/// any more. Each of them is looked for as the application draws it by then,
/// so a handler that puts the keyboard somewhere itself, before this or
/// after, has its way.
pub fn keep_keyboard<T: Send + 'static>(opener: widget::Id, fallback: widget::Id) -> iced::Task<T> {
    struct Keep {
        scope: Scope,
        opener: widget::Id,
        fallback: widget::Id,
        held: bool,
        in_scope: bool,
        opener_drawn: bool,
        fallback_drawn: bool,
    }
    impl<T: Send + 'static> Operation<T> for Keep {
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
            id: Option<&widget::Id>,
            _bounds: iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            self.held |= state.is_focused();
            if is_stop(state) {
                self.in_scope |= self.scope.inside;
                self.opener_drawn |= id == Some(&self.opener);
                self.fallback_drawn |= id == Some(&self.fallback);
            }
        }
        fn finish(&self) -> operation::Outcome<T> {
            let target = if self.held {
                return operation::Outcome::None;
            } else if self.in_scope {
                return operation::Outcome::Chain(Box::new(FocusStop {
                    scope: Scope::new(self.scope.scope.clone()),
                    target: 0,
                    current: 0,
                }));
            } else if self.opener_drawn {
                &self.opener
            } else if self.fallback_drawn {
                &self.fallback
            } else {
                return operation::Outcome::None;
            };
            operation::Outcome::Chain(Box::new(operation::focusable::focus(target.clone())))
        }
    }

    iced::advanced::widget::operate(Keep {
        scope: Scope::new(popover_scope(&opener)),
        opener,
        fallback,
        held: false,
        in_scope: false,
        opener_drawn: false,
        fallback_drawn: false,
    })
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

pub fn is_escape(event: &cosmic::iced::keyboard::Event) -> bool {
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
        holds_typing: false,
        in_window: false,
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
        holds_typing: false,
        in_window: false,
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
    framed_surface(content, close, scale, iced::Padding::new(SCROLLING_PADDING))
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
        opener,
        from_anywhere,
        ..
    } = close;
    let frame = widget::container(content)
        .id(popover_scope(&opener))
        .padding(padding)
        .class(cosmic::theme::Container::custom(popover_surface_style));
    let frame = if from_anywhere {
        escape_dismisses(frame, dismiss)
    } else {
        crate::interaction::focused_escape(frame, move || dismiss.clone())
    };
    let frame = crate::interaction::notes_popover_input(frame, opener);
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
        holds_typing: false,
        in_window: false,
        placed,
    })
}

/// A [`surface_overlay_anchor`]'s overlay, `content` framed as it frames
/// itself, for the view of the surface it is drawn in, which the interface
/// scale `scale` enlarges: the surface takes the size it lays out at, made
/// a whole number of its pixels. Input there is noted as the window's is: see
/// [`crate::interaction::notes_input`].
pub fn overlay_surface<'a, Message: 'static>(
    content: impl Into<Element<'a, Message>>,
    scale: f32,
) -> Element<'a, Message> {
    static AUTOSIZE: std::sync::LazyLock<widget::Id> =
        std::sync::LazyLock::new(|| widget::Id::new("cagents-overlay-surface"));
    whole_pixel_surface(
        crate::interaction::notes_input(content),
        scale,
        AUTOSIZE.clone(),
    )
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
    /// The surface is up and has the keyboard: as [`Self::Hidden`], and no
    /// control in the window's copy takes the focus, or keeps it. The
    /// surface has a control of the same identity for each, and a text field
    /// gives up the focus once another takes it.
    HandedOver,
}

/// A dialog drawn as a surface of its own, as wide and as tall as the
/// window, for the window to keep in its place. While it isn't
/// [`InWindow::Shown`], it takes the window's keys and, until it is
/// [`InWindow::HandedOver`], the focus its opening gives one of its controls,
/// and none of its presses or reading. The widget tree is the same whichever
/// way it is kept, so a control focused while hidden keeps its focus once
/// shown.
pub fn dialog_in_window<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    kept: InWindow,
) -> Element<'a, Message> {
    Element::new(WindowDialog {
        content: content.into(),
        hidden: kept != InWindow::Shown,
        scrim: kept == InWindow::Opening,
        handed_over: kept == InWindow::HandedOver,
    })
}

thread_local! {
    /// The control [`focus_from`] took the keyboard from.
    static LEFT: std::cell::RefCell<Option<widget::Id>> = const { std::cell::RefCell::new(None) };
}

/// Focuses `field`, of a surface that opens over the window, noting the
/// control it takes the keyboard from for [`take_left`] to return it to. A
/// menu that opened the surface has gone by now, and with it the item that had
/// the keyboard, so then it is the menu's own opener. Text a click left the
/// keyboard on is no place to return it to: nothing typed there goes anywhere.
pub fn focus_from<T: Send + 'static>(field: widget::Id) -> iced::Task<T> {
    struct Leave {
        field: widget::Id,
    }
    impl<T: Send + 'static> Operation<T> for Leave {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<T>)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            _bounds: iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if state.is_focused()
                && state.is_control()
                && let Some(id) = id
                && *id != self.field
            {
                LEFT.set(Some(id.clone()));
            }
        }
        fn finish(&self) -> operation::Outcome<T> {
            operation::Outcome::Chain(Box::new(operation::focusable::focus(self.field.clone())))
        }
    }
    LEFT.set(
        (!crate::interaction::pointer_pressed_last())
            .then(crate::interaction::key_popover)
            .flatten(),
    );
    iced::advanced::widget::operate(Leave { field })
}

/// The control the last [`focus_from`] took the keyboard from, if one had it.
/// Answers once.
pub fn take_left() -> Option<widget::Id> {
    LEFT.take()
}

/// Which control has the keyboard focus in any of the application's
/// surfaces, if one with an identity does. Selected text isn't a control.
pub fn focused_control() -> iced::Task<Option<widget::Id>> {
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
                && state.is_control()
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
    /// To the last stop.
    Last,
}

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

/// Focuses the stop at `target` within the scope, and unfocuses the rest.
struct FocusStop {
    scope: Scope,
    target: usize,
    current: usize,
}

impl<T: 'static> Operation<T> for FocusStop {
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
    // The stop may be in a list that is scrolled away from it.
    fn finish(&self) -> operation::Outcome<T> {
        operation::Outcome::Chain(Box::new(crate::interaction::revealing_focused::<T>()))
    }
}

/// Moves the keyboard to a stop inside the container `scope`, as Tab
/// would within it alone, and off every other control in any of the
/// application's surfaces: for a popover drawn as a surface of its own,
/// whose controls the window's own traversal would run on from.
///
/// The stop comes into view, as [`crate::interaction::reveal_focused`] has
/// it. With no stop inside `scope`, the focus stays where it is; from outside
/// it, `Next` goes to its first stop and `Previous` to its last.
pub fn focus_within<T: Send + 'static>(scope: widget::Id, step: FocusStep) -> iced::Task<T> {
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
                (FocusStep::Last, _) | (FocusStep::Previous, None) => last,
                (FocusStep::Next, Some(focused)) => (focused + 1) % self.total,
                (FocusStep::Previous, Some(focused)) => (focused + last) % self.total,
            };
            operation::Outcome::Chain(Box::new(FocusStop {
                scope: Scope::new(self.scope.scope.clone()),
                target,
                current: 0,
            }))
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
    handed_over: bool,
}

/// An operation over controls that are out of the keyboard's reach: it passes
/// them by, and what had the focus among them no longer does.
struct Unfocusable<'a, 'b>(&'a mut (dyn iced::advanced::widget::Operation + 'b));

impl iced::advanced::widget::Operation for Unfocusable<'_, '_> {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation)) {
        self.0
            .traverse(&mut |operation| visit(&mut Unfocusable(operation)));
    }

    fn container(&mut self, id: Option<&widget::Id>, bounds: iced::Rectangle) {
        self.0.container(id, bounds);
    }

    fn scrollable(
        &mut self,
        id: Option<&widget::Id>,
        bounds: iced::Rectangle,
        content_bounds: iced::Rectangle,
        translation: iced::Vector,
        state: &mut dyn iced::advanced::widget::operation::Scrollable,
    ) {
        self.0
            .scrollable(id, bounds, content_bounds, translation, state);
    }

    fn focusable(
        &mut self,
        _id: Option<&widget::Id>,
        _bounds: iced::Rectangle,
        state: &mut dyn iced::advanced::widget::operation::Focusable,
    ) {
        if state.is_focused() {
            state.unfocus();
        }
    }

    fn text(&mut self, id: Option<&widget::Id>, bounds: iced::Rectangle, text: &str) {
        self.0.text(id, bounds, text);
    }

    fn custom(
        &mut self,
        id: Option<&widget::Id>,
        bounds: iced::Rectangle,
        state: &mut dyn std::any::Any,
    ) {
        self.0.custom(id, bounds, state);
    }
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
        let content = self.content.as_widget_mut();
        let tree = &mut tree.children[0];
        if self.handed_over {
            content.operate(tree, layout, renderer, &mut Unfocusable(operation));
        } else {
            content.operate(tree, layout, renderer, operation);
        }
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
            color: design::elevated_border(theme),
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

    fn drag_destinations(
        &self,
        tree: &iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        renderer: &cosmic::Renderer,
        destinations: &mut iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.content.as_widget().drag_destinations(
            &tree.children[0],
            only_child(layout),
            renderer,
            destinations,
        );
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
///
/// It does not see every press outside, though: a pane is not passed one that
/// a widget before it, such as the sidebar, took. Its [`OutsidePress`]
/// overlay sees those, and answers all but the presses on the anchor, which
/// only the window's tree can tell from its toggles.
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
    /// Whether what the reader types stops at the open menu when no row of it
    /// takes it, rather than reaching the surface it was opened on.
    holds_typing: bool,
    /// Whether the popover is drawn in this window, as the overlay of
    /// `content`, rather than as a surface of its own.
    in_window: bool,
    /// For a popover drawn as its own surface, told where the anchor is
    /// laid out, in the window's coordinates, while it is open: see
    /// [`surface_popover`].
    placed: Option<Box<dyn Fn(iced::Rectangle) -> Message + 'a>>,
}

/// What a [`Dismissal`] keeps between events.
#[derive(Default)]
struct DismissalState {
    /// The keys it held the presses of and hasn't seen let go.
    held: Vec<iced::keyboard::key::Physical>,
    /// Where the anchor of a menu holding keys was laid out while open.
    menu_at: Option<iced::Rectangle>,
    /// Where a [`surface_popover`]'s anchor was last said to be.
    placed_at: Option<iced::Rectangle>,
    /// Whether a surface that took the keyboard over it, such as the command
    /// palette, asked the open popover to close.
    raised: crate::interaction::Raised,
    /// The presses [`OutsidePress`] closed the popover for that the window's
    /// tree is still to see: the overlay sees a whole batch of events first.
    answered: usize,
    /// The part of the anchor in view, from the anchor's own corner. What is
    /// beyond it, such as the end of a pane scrolled beneath the sidebar, is
    /// covered by something else, whose presses are outside the popover.
    ///
    /// The window's tree notes it because there the anchor and what clips it
    /// are in one space; the viewport an overlay is given in a scrolled pane
    /// may not be in the window's. Empty when none of it is in view, and
    /// `None` until the tree has seen an event.
    visible: Option<iced::Rectangle>,
}

impl DismissalState {
    /// Whether the anchor of a menu `open` has moved from where it was laid
    /// out at `bounds`, so a menu placed beside it no longer is.
    fn moved(&mut self, bounds: iced::Rectangle, open: bool) -> bool {
        let before = std::mem::replace(&mut self.menu_at, open.then_some(bounds));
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
                    self.held.retain(|key| key != physical_key);
                    return false;
                }
                if !self.held.contains(physical_key) {
                    self.held.push(*physical_key);
                }
                true
            }
            iced::Event::Window(iced::window::Event::Unfocused) => {
                self.held.clear();
                false
            }
            iced::Event::Keyboard(Event::KeyReleased { physical_key, .. }) => {
                let held = self.held.len();
                self.held.retain(|key| key != physical_key);
                self.held.len() != held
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

/// Closes an open popover on a press outside it, whatever that press lands
/// on, from over the window: every overlay sees a press before the window's
/// tree does, where a widget that takes it can keep it from the popover's
/// [`Dismissal`]. The press goes on to do what it would.
struct OutsidePress<'a, Message> {
    /// The popover, or, when it is drawn as its own surface, whatever its
    /// anchor raises, such as a tooltip.
    content: Option<iced::advanced::overlay::Element<'a, Message, cosmic::Theme, cosmic::Renderer>>,
    outside: &'a Message,
    /// Whether `content` is the popover, so a press on it is not outside.
    in_window: bool,
    /// The anchor in view in the window, whose presses are left to the [`Dismissal`].
    anchor: Option<iced::Rectangle>,
    answered: &'a mut usize,
    /// Whether typing stops here, as over a menu.
    holds_typing: bool,
}

impl<Message: Clone> iced::advanced::Overlay<Message, cosmic::Theme, cosmic::Renderer>
    for OutsidePress<'_, Message>
{
    fn layout(
        &mut self,
        renderer: &cosmic::Renderer,
        bounds: iced::Size,
    ) -> iced::advanced::layout::Node {
        self.content
            .as_mut()
            .map(|content| content.as_overlay_mut().layout(renderer, bounds))
            .unwrap_or_default()
    }

    fn update(
        &mut self,
        event: &iced::Event,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn iced::advanced::Clipboard,
        shell: &mut iced::advanced::Shell<'_, Message>,
    ) {
        if let Some(content) = &mut self.content {
            content
                .as_overlay_mut()
                .update(event, layout, cursor, renderer, clipboard, shell);
        }
        // No cursor means the press is on an overlay the popover raised.
        let beyond = |at: iced::Point| {
            !(self.in_window && layout.bounds().contains(at))
                && !self.anchor.is_some_and(|anchor| anchor.contains(at))
        };
        if crate::interaction::press_position(event, cursor).is_some_and(beyond) {
            shell.publish(self.outside.clone());
            *self.answered += 1;
        }
        // The menu's own rows have had the key by now. An arrow is theirs to
        // repeat, so only a key that types or closes the menu is noted.
        if self.holds_typing {
            if crate::interaction::types(event) {
                shell.capture_event();
                crate::interaction::note_menu_key(event);
            } else if shell.is_event_captured()
                && matches!(event, iced::Event::Keyboard(key) if is_escape(key))
            {
                crate::interaction::note_menu_key(event);
            }
        }
    }

    fn draw(
        &self,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &iced::advanced::renderer::Style,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
    ) {
        if let Some(content) = &self.content {
            content
                .as_overlay()
                .draw(renderer, theme, style, layout, cursor);
        }
    }

    fn mouse_interaction(
        &self,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        renderer: &cosmic::Renderer,
    ) -> iced::mouse::Interaction {
        self.content
            .as_ref()
            .map_or(iced::mouse::Interaction::None, |content| {
                content
                    .as_overlay()
                    .mouse_interaction(layout, cursor, renderer)
            })
    }

    fn operate(
        &mut self,
        layout: iced::advanced::Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn iced::advanced::widget::Operation,
    ) {
        if let Some(content) = &mut self.content {
            content
                .as_overlay_mut()
                .operate(layout, renderer, operation);
        }
    }

    fn overlay<'b>(
        &'b mut self,
        layout: iced::advanced::Layout<'b>,
        renderer: &cosmic::Renderer,
    ) -> Option<iced::advanced::overlay::Element<'b, Message, cosmic::Theme, cosmic::Renderer>>
    {
        self.content
            .as_mut()?
            .as_overlay_mut()
            .overlay(layout, renderer)
    }

    fn index(&self) -> f32 {
        self.content
            .as_ref()
            .map_or(1.0, |content| content.as_overlay().index())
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
        iced::advanced::widget::tree::Tag::of::<DismissalState>()
    }

    fn state(&self) -> iced::advanced::widget::tree::State {
        iced::advanced::widget::tree::State::new(DismissalState::default())
    }

    fn children(&self) -> Vec<iced::advanced::widget::Tree> {
        vec![iced::advanced::widget::Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut iced::advanced::widget::Tree) {
        if self.outside.is_none() {
            tree.state.downcast_mut::<DismissalState>().answered = 0;
        }
        // A popover that closed is told afresh where its anchor is when it
        // opens again, however soon.
        if self.placed.is_none() {
            tree.state.downcast_mut::<DismissalState>().placed_at = None;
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
            tree.state.downcast_mut::<DismissalState>().raised.offer(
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
        if tree.state.downcast_mut::<DismissalState>().raised.take()
            && let Some(outside) = &self.outside
        {
            shell.publish(outside.clone());
        }
        let bounds = layout.bounds();
        tree.state.downcast_mut::<DismissalState>().visible = Some(
            bounds
                .intersection(viewport)
                .map_or_else(iced::Rectangle::default, |visible| {
                    visible - iced::Vector::new(bounds.x, bounds.y)
                }),
        );
        let over_anchor = cursor.is_over(bounds);
        let answered = Self::is_press(event) && {
            let presses = &mut tree.state.downcast_mut::<DismissalState>().answered;
            let answered = *presses > 0;
            *presses = presses.saturating_sub(1);
            answered
        };
        let reported = &mut tree.state.downcast_mut::<DismissalState>().placed_at;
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
            let held = tree.state.downcast_mut::<DismissalState>();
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
                    if !answered {
                        shell.publish(outside.clone());
                    }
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
                Outside::BeyondAnchor if Self::is_press(event) && !answered && !over_anchor => {
                    shell.publish(outside.clone());
                }
                Outside::BesideToggles(toggles) if Self::is_press(event) && !answered => {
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
        let content = self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        );
        let Some(outside) = &self.outside else {
            return content;
        };
        let state = tree.state.downcast_mut::<DismissalState>();
        let anchor = (self.closes != Outside::Menu).then(|| {
            let bounds = layout.bounds() + translation;
            state.visible.map_or(bounds, |visible| {
                visible + iced::Vector::new(bounds.x, bounds.y)
            })
        });
        Some(iced::advanced::overlay::Element::new(Box::new(
            OutsidePress {
                content,
                outside,
                in_window: self.in_window,
                anchor,
                answered: &mut state.answered,
                holds_typing: self.holds_typing,
            },
        )))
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

/// A [`popover`] framing a [`popover_scroll`], a body that scrolls as a whole,
/// or [`popover_parts`], of which a list scrolls.
///
/// The viewport runs to the frame's border, so content leaves through the
/// popover's edge and fades into it, rather than being cut off a padding's
/// width short of it. The fade follows the frame's rounded corners, and the
/// scrollbar floats in the trailing inset.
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
        iced::Padding::new(SCROLLING_PADDING),
        design::elevated(),
    )
}

/// A [`popover`] whose content runs to its border on every side, for one in
/// parts that rules part from edge to edge. The parts keep their own insets.
pub(super) fn parted_popover<'a, Message: Clone + 'static>(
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
        iced::Padding::new(design::BORDER_WIDTH),
        design::elevated(),
    )
}

/// A [`scrolling_popover`]'s frame padding: its scroll region runs to the
/// border on every side, and [`popover_scroll`] insets what it scrolls.
pub(crate) const SCROLLING_PADDING: f32 = design::BORDER_WIDTH;

/// The scrolling body of a [`scrolling_popover`], at most `max_height` tall,
/// with its content `inset` from every side of the popover's frame. The
/// scrollbar's rail lies within the trailing inset, so what ends at the
/// content's edges is as far from one side as from the other.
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
    let side = list_inset(inset) - SCROLLING_PADDING;
    let end = inset - SCROLLING_PADDING;
    // The rail is left unfaded, so only the leading corners are the frame's.
    let corner = design::RADIUS_M - SCROLLING_PADDING;
    widget::container(crate::interaction::overflow_fade_y_rounded(
        widget::scrollable(widget::container(content).padding(iced::Padding {
            top: end,
            bottom: end,
            left: side,
            right: side,
        }))
        .id(id)
        .direction(iced::widget::scrollable::Direction::Vertical(
            design::scrollbar_in_frame(design::RADIUS_M),
        ))
        .height(Length::Shrink),
        design::floating_fill,
        iced::border::Radius {
            top_left: corner,
            bottom_left: corner,
            ..iced::border::Radius::default()
        },
    ))
    .max_height(max_height)
    .into()
}

/// The body of a [`scrolling_popover`] in which a [`popover_list`] scrolls
/// beside parts that stay, such as the search above it: `parts` in order,
/// with what they draw `width` wide and `inset` from every side of the frame.
///
/// Each part runs to the frame and insets itself by the same `inset`: a list
/// is a [`popover_list`], and anything else is in a [`popover_part`].
pub fn popover_parts<'a, Message: 'a>(
    parts: impl Into<Element<'a, Message>>,
    width: f32,
    inset: f32,
) -> Element<'a, Message> {
    let sides = 2.0 * (list_inset(inset) - SCROLLING_PADDING);
    widget::container(parts)
        .class(design::transparent())
        .padding([inset - SCROLLING_PADDING, 0.0])
        .width(width + sides)
        .into()
}

/// How wide a [`scrolling_popover`] is around [`popover_parts`] that draw
/// `width` wide.
pub fn popover_parts_width(width: f32, inset: f32) -> f32 {
    width + 2.0 * list_inset(inset)
}

/// A part of [`popover_parts`] that doesn't scroll, in line with the rows of
/// the list that does.
pub fn popover_part<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    inset: f32,
) -> Element<'a, Message> {
    widget::container(content)
        .class(design::transparent())
        .padding([0.0, list_inset(inset) - SCROLLING_PADDING])
        .width(Length::Fill)
        .into()
}

/// A list among [`popover_parts`], at most `max_height` tall. As in a
/// [`popover_scroll`], the scrollbar's rail lies within the trailing inset,
/// so the rows end where the parts above and below them do.
pub fn popover_list<'a, Message: 'a>(
    rows: impl Into<Element<'a, Message>>,
    id: widget::Id,
    max_height: f32,
    inset: f32,
) -> Element<'a, Message> {
    widget::container(crate::interaction::overflow_fade_y(
        widget::scrollable(popover_part(rows, inset))
            .id(id)
            .direction(iced::widget::scrollable::Direction::Vertical(
                design::scrollbar(),
            ))
            .height(Length::Shrink),
        design::floating_fill,
    ))
    .max_height(max_height)
    .into()
}

/// How far what a popover's scrollbar stands beside is from the frame, where
/// `inset` is asked for.
fn list_inset(inset: f32) -> f32 {
    const _: () = assert!(SCROLLING_FRAME >= design::SCROLLBAR_GUTTER);
    inset.max(SCROLLING_FRAME)
}

/// The least a [`popover_scroll`]'s content is inset from each side of the
/// frame, which leaves the scrollbar's rail its room.
pub const SCROLLING_FRAME: f32 = space::S;

/// The width to give a [`scrolling_popover`]'s body so the popover is as
/// wide as a [`popover`] around content `width` wide. The body holds its
/// insets itself, but for the frame's border.
pub fn scrolling_width(width: f32) -> f32 {
    (width + 2.0 * (space::XS - SCROLLING_PADDING)).max(0.0)
}

/// How wide a [`scrolling_popover`] is around a body `width` wide.
pub fn scrolling_popover_width(width: f32) -> f32 {
    width + 2.0 * SCROLLING_PADDING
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
        let surface = crate::interaction::opaque(
            widget::container(content)
                .id(popover_scope(&opener))
                .padding(padding)
                .class(class),
        );
        let surface = if from_anywhere {
            escape_dismisses(surface, dismiss)
        } else {
            crate::interaction::focused_escape(surface, move || dismiss.clone())
        };
        popup = popup.popup(crate::interaction::notes_popover_input(
            surface,
            opener.clone(),
        ));
    }
    // A `Dismissal` around it answers presses outside it, beyond the anchor
    // as COSMIC's own test does or as `closes` asks otherwise, and closes it
    // when a surface that takes the keyboard takes its place.
    Element::new(Dismissal {
        content: popup.into(),
        outside: open.then_some(outside),
        opener: Some(opener),
        holds_keys: false,
        holds_typing: closes == Outside::Menu,
        closes,
        in_window: true,
        placed: None,
    })
}

/// A full-width menu action with a stable icon column, filled while the
/// keyboard or the pointer is on it. Its description is for what the title
/// leaves out, such as the path it copies; an empty one leaves a single line,
/// as high as a [`list_row`](super::list_row)'s. Put a menu's items in a
/// [`super::pointer_moves_focus`].
pub fn popover_item<'a, Message: Clone + 'a>(
    icon: impl Into<widget::icon::Handle>,
    title: impl Into<Cow<'a, str>>,
    description: impl Into<Cow<'a, str>> + 'a,
    on_press: Message,
) -> widget::button::Button<'a, Message> {
    let (title, description) = (title.into(), description.into());
    let padding = item_padding(&description);
    widget::button::custom(item_body(icon.into(), title.clone(), description))
        .name(title)
        .class(crate::sidebar::menu_row_style())
        .padding(padding)
        .width(Length::Fill)
        .on_press(on_press)
}

/// A one-line [`popover_item`] that ends in a muted `note`: a word for what
/// pressing it does first, or for what is going on with it.
pub fn popover_item_noted<'a, Message: Clone + 'a>(
    icon: impl Into<widget::icon::Handle>,
    title: impl Into<Cow<'a, str>>,
    note: impl Into<Cow<'a, str>>,
    on_press: Message,
) -> widget::button::Button<'a, Message> {
    let (title, note) = (title.into(), note.into());
    widget::button::custom(
        widget::row::with_children(vec![
            item_body(icon.into(), title.clone(), Cow::Borrowed("")),
            design::caption(note.clone()).into(),
        ])
        .spacing(space::S)
        .align_y(iced::Alignment::Center),
    )
    .name(title)
    .description(note)
    .class(crate::sidebar::menu_row_style())
    .padding(item_padding(""))
    .width(Length::Fill)
    .on_press(on_press)
}

/// A [`popover_item`] that can't be pressed now, with the `reason` in place of
/// its description. The keyboard still stops on it, so a reader who steps
/// through the menu hears what it holds and why this one waits. It takes the
/// focus ring there: a menu's fill marks the row Enter takes.
pub fn popover_item_unavailable<'a, Message: Clone + 'a>(
    icon: impl Into<widget::icon::Handle>,
    title: impl Into<Cow<'a, str>>,
    reason: impl Into<Cow<'a, str>>,
) -> widget::button::Button<'a, Message> {
    let (title, reason) = (title.into(), reason.into());
    let padding = item_padding(&reason);
    widget::button::custom(item_body(icon.into(), title.clone(), reason.clone()))
        .name(title)
        .description(reason)
        .class(crate::sidebar::sidebar_button_style(false))
        .padding(padding)
        .width(Length::Fill)
        .focus_stop(true)
}

/// The room around a [`popover_item`]'s body: a single line is as high as the
/// body itself.
fn item_padding(description: &str) -> [f32; 2] {
    let above = if description.is_empty() {
        0.0
    } else {
        space::XS + space::XXS
    };
    [above, design::list::INSET]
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
        widget::container(widget::icon(icon).size(design::ROW_ICON_SIZE))
            .class(design::transparent())
            .center_x(design::list::ICON)
            .center_y(design::ROW_HEIGHT)
            .into(),
        // An empty description leaves no blank line under the title.
        widget::column::with_children(
            [
                Some(super::row_label(title)),
                (!description.is_empty()).then(|| design::caption(description).into()),
            ]
            .into_iter()
            .flatten(),
        )
        .spacing(space::XXS)
        .width(Length::Fill)
        .into(),
    ])
    .spacing(design::list::GAP)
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
    let (title, description) = (title.into(), description.into());
    let padding = item_padding(&description);
    widget::button::custom(
        widget::row::with_children(vec![
            item_body(icon.into(), title.clone(), description),
            choice_mark(chosen),
        ])
        .spacing(space::S)
        .align_y(iced::Alignment::Center),
    )
    .name(title)
    .selected(chosen)
    .class(crate::sidebar::menu_row_style())
    .padding(padding)
    .width(Length::Fill)
    .on_press(on_press)
}

/// Whether `task` moves the keyboard to `control`, and off every other
/// control, at once.
#[cfg(any(test, feature = "test-support"))]
pub fn focuses<T>(task: iced::Task<T>, control: &widget::Id) -> bool {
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
    reveal_in(control, list, true, None)
}

/// Scroll the scrollable `list` so `control` heads it, as far as the list
/// scrolls, focusing it too when `focus` says so: for a section of a list
/// opened from elsewhere, whose header leads what it holds.
pub fn reveal_at_top<T: Send + 'static>(
    control: widget::Id,
    list: widget::Id,
    focus: bool,
) -> iced::Task<T> {
    reveal_in(control, list, focus, Some(0.0))
}

/// Focus `control` and scroll the scrollable `list` until it is `above` from
/// the top, as far as the list scrolls: for a line that has just unfolded
/// what follows it, which would otherwise stay out of sight, while some of
/// what precedes it still says where the reader is.
pub fn reveal_near_top<T: Send + 'static>(
    control: widget::Id,
    list: widget::Id,
    above: f32,
) -> iced::Task<T> {
    reveal_in(control, list, true, Some(above))
}

/// Scrolls `list` to show `control`: with `above`, until that much of the
/// list is left over it, and otherwise by the least that shows it whole.
fn reveal_in<T: Send + 'static>(
    control: widget::Id,
    list: widget::Id,
    focus: bool,
    above: Option<f32>,
) -> iced::Task<T> {
    use iced::{Rectangle, Vector};
    struct Focus {
        control: widget::Id,
        list: widget::Id,
        bounds: Option<Rectangle>,
        focus: bool,
        above: Option<f32>,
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
                    above: self.above,
                }))
            })
        }
    }
    struct Reveal {
        list: widget::Id,
        bounds: Rectangle,
        above: Option<f32>,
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
            let y = match self.above {
                Some(above) => (top - above).clamp(0.0, (content.height - bounds.height).max(0.0)),
                None => crate::interaction::selection_offset(
                    top,
                    self.bounds.height,
                    bounds.height,
                    content.height,
                    translation.y,
                ),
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
        above,
    })
}

#[cfg(test)]
mod tests;
