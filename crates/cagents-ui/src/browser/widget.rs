use std::{
    collections::{BTreeSet, HashSet},
    marker::PhantomData,
    sync::{Arc, Weak},
};

use cosmic::iced::{
    Event, Length, Point, Rectangle, Size,
    advanced::{
        Clipboard, Layout, Shell, Widget,
        clipboard::DndDestinationRectangles,
        input_method::{self, InputMethod, Preedit, Purpose},
        layout, mouse, renderer,
        widget::{Tree, tree},
    },
    clipboard::dnd::{self, DndAction, DndDestinationRectangle, DndEvent, OfferEvent},
    keyboard,
    mouse::{Button, ScrollDelta},
    touch, window,
};
use cosmic::{Element, Renderer, Theme};

use super::{
    BrowserError, BrowserHandle, BrowserInput, ButtonState, CornerStyle, ImeInput,
    InputMethodState, PageCorners, PhysicalViewport, SurfacePlacement, TouchState, WheelUnit,
    handle::CommandMailbox,
    input::{iced_key, iced_mouse_button, local_device_point, wheel_pixels},
};

#[derive(Default)]
struct WidgetState {
    /// The page the rest is about. A pane that opens its page again gives the
    /// widget another, which has heard none of it.
    page: Weak<CommandMailbox>,
    focused: bool,
    focus_requested: bool,
    cursor_inside: bool,
    pointer_capture: HashSet<Button>,
    touch_capture: BTreeSet<u64>,
    /// Keys whose press [`BrowserWidget::holds_input`] kept from the page,
    /// which hears nothing more of them until they are let go of.
    held_keys: HashSet<keyboard::key::Physical>,
    last_cursor: Option<Point>,
    last_geometry: Option<(PhysicalViewport, SurfacePlacement)>,
    last_scale_factor: Option<f32>,
    last_presented: Option<bool>,
    geometry_presented: bool,
    preedit: Option<Preedit>,
    /// The page shows text the input method is still composing.
    page_composes: bool,
    file_drag: Option<FileDrag>,
}

/// Files dragged over the page from another application.
struct FileDrag {
    at: Point,
    /// They were let go of there, and what they are is on its way.
    dropped: bool,
}

/// Native geometry for one frame: the full buffer the browser renders, the
/// clipped region actually presented, and whether anything is presented at all.
#[derive(Debug, Clone, Copy, PartialEq)]
struct NativePlacement {
    /// Full physical size of the widget rectangle. The browser lays the page
    /// out at this size regardless of clipping.
    buffer: PhysicalViewport,
    placement: SurfacePlacement,
    /// False only when the widget rectangle and the clip rectangle do not
    /// overlap at all.
    presented: bool,
}

/// Intersects the widget rectangle with iced's clip rectangle.
///
/// Partial clipping is expressed as a `wp_viewport` source rectangle, not as
/// visibility: blanking the whole card the moment one pixel left the clip made
/// a workspace pan flicker every card fully off and on, and each flip cost a
/// browser show/hide plus a forced repaint. Only a card with no overlap at all
/// is unmapped.
fn native_placement(
    bounds: Rectangle,
    clip: Rectangle,
    virtual_offset: f32,
    scale_factor: f32,
    ui_scale: f32,
) -> NativePlacement {
    let virtual_offset = if virtual_offset.is_finite() {
        virtual_offset.max(0.0)
    } else {
        0.0
    };
    let scale = if scale_factor.is_finite() {
        scale_factor.max(0.01)
    } else {
        1.0
    };
    let buffer = PhysicalViewport::from_logical(bounds.width, bounds.height, scale);

    let left = bounds.x.max(clip.x);
    let top = bounds.y.max(clip.y);
    let right = (bounds.x + bounds.width).min(clip.x + clip.width);
    let bottom = (bounds.y + bounds.height).min(clip.y + clip.height);
    let presented = right > left && bottom > top;
    // A card with no overlap is unmapped, so its placement is never committed;
    // collapse it to the buffer origin rather than to negative extents.
    let (width, height) = if presented {
        (right - left, bottom - top)
    } else {
        (0.0, 0.0)
    };

    // The source rectangle lives in the browser's buffer, whose origin is the
    // widget rectangle's origin, and may never leave it.
    let source_x = (((left - bounds.x).max(0.0) * scale).round() as u32).min(buffer.width - 1);
    let source_y = (((top - bounds.y).max(0.0) * scale).round() as u32).min(buffer.height - 1);
    let source = PhysicalViewport::from_logical(width, height, scale);

    NativePlacement {
        buffer,
        placement: SurfacePlacement {
            // iced units include the user's UI multiplier; Wayland parent
            // surface coordinates include only the compositor's display scale.
            logical_x: ((left - virtual_offset) * ui_scale).round() as i32,
            logical_y: (top * ui_scale).round() as i32,
            logical_width: ((width * ui_scale).round() as i32).max(1),
            logical_height: ((height * ui_scale).round() as i32).max(1),
            source_x,
            source_y,
            source_width: source.width.min(buffer.width - source_x),
            source_height: source.height.min(buffer.height - source_y),
            scrolled_by: (virtual_offset * ui_scale).round() as i32,
            corners: None,
        },
        presented,
    }
}

/// Which bottom corners of a page at `bounds` are the corners of the pane
/// seen in `clip`, the left and the right. One beside an open inspector is
/// not, nor is one above the pane's foot.
fn pane_corners(bounds: Rectangle, clip: Rectangle) -> (bool, bool) {
    // Layout sums fractions of pixels.
    const NEAR: f32 = 0.5;
    let (right, bottom) = (bounds.x + bounds.width, bounds.y + bounds.height);
    let (clip_right, clip_bottom) = (clip.x + clip.width, clip.y + clip.height);
    let foot = bottom >= clip_bottom - NEAR;
    (
        foot && bounds.x <= clip.x + NEAR,
        foot && right >= clip_right - NEAR,
    )
}

type ErrorMapper<Message> = dyn Fn(BrowserError) -> Message + Send + Sync + 'static;

pub struct BrowserWidget<'a, Message> {
    handle: &'a BrowserHandle,
    ime: Option<InputMethodState>,
    cursor: Option<mouse::Interaction>,
    scale_factor: f32,
    ui_scale: f32,
    model_focused: bool,
    /// The pane has the keyboard but a control beside the page, such as
    /// the address bar, takes the typing: the pane's shortcuts still work.
    shortcuts_focused: bool,
    obscured: bool,
    inert: bool,
    virtual_offset: f32,
    corners: Option<CornerStyle>,
    /// Names the page as where files may be dropped, if they may.
    file_drop: Option<u64>,
    on_focus: Option<Message>,
    on_direct_input: Option<Message>,
    holds_input: bool,
    on_shortcut: Option<Box<dyn Fn(keyboard::Event) -> Option<Message> + 'a>>,
    on_error: Option<Arc<ErrorMapper<Message>>>,
    _message: PhantomData<fn() -> Message>,
}

impl<'a, Message> std::fmt::Debug for BrowserWidget<'a, Message> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BrowserWidget")
            .field("scale_factor", &self.scale_factor)
            .field("virtual_offset", &self.virtual_offset)
            .finish_non_exhaustive()
    }
}

impl<'a, Message> BrowserWidget<'a, Message> {
    pub fn new(handle: &'a BrowserHandle) -> Self {
        Self {
            handle,
            ime: None,
            cursor: None,
            scale_factor: 1.0,
            ui_scale: 1.0,
            virtual_offset: 0.0,
            corners: None,
            model_focused: false,
            shortcuts_focused: false,
            obscured: false,
            inert: false,
            file_drop: None,
            on_focus: None,
            on_direct_input: None,
            holds_input: false,
            on_shortcut: None,
            on_error: None,
            _message: PhantomData,
        }
    }

    pub fn scale_factor(mut self, scale_factor: f32) -> Self {
        self.scale_factor = scale_factor.max(0.01);
        self
    }

    pub fn on_shortcut(
        mut self,
        callback: impl Fn(keyboard::Event) -> Option<Message> + 'a,
    ) -> Self {
        self.on_shortcut = Some(Box::new(callback));
        self
    }

    /// Converts iced geometry to the parent Wayland surface's logical units.
    /// `scale_factor` separately includes both display and interface scaling.
    pub fn ui_scale(mut self, ui_scale: f32) -> Self {
        self.ui_scale = ui_scale.max(0.01);
        self
    }

    pub fn virtual_offset(mut self, virtual_offset: f32) -> Self {
        self.virtual_offset = if virtual_offset.is_finite() {
            virtual_offset.max(0.0)
        } else {
            0.0
        };
        self
    }

    /// How the corners look of the pane whose foot the page reaches, if they
    /// are round.
    pub fn corners(mut self, corners: Option<CornerStyle>) -> Self {
        self.corners = corners;
        self
    }

    pub fn input_method(mut self, ime: Option<InputMethodState>) -> Self {
        self.ime = ime;
        self
    }

    /// The pointer's shape over the page, if the engine reports one.
    pub fn cursor(mut self, cursor: Option<mouse::Interaction>) -> Self {
        self.cursor = cursor;
        self
    }

    pub fn model_focused(mut self, focused: bool) -> Self {
        self.model_focused = focused;
        self
    }

    /// Whether the pane's shortcuts answer even while the page doesn't
    /// take the typing.
    pub fn shortcuts_focused(mut self, focused: bool) -> Self {
        self.shortcuts_focused = focused;
        self
    }

    /// Native child surfaces stack above the application's rendered overlays.
    /// Hide their pixels while an overlay owns the workspace, retaining the
    /// browser's layout and residency so dismissal restores the same page.
    pub fn obscured(mut self, obscured: bool) -> Self {
        self.obscured = obscured;
        self
    }

    /// The page stays shown but takes no input, as while a popup drawn
    /// above it as a surface of its own has the window's keys and its
    /// presses close the popup.
    pub fn inert(mut self, inert: bool) -> Self {
        self.inert = inert;
        self
    }

    /// The page takes files dropped from other applications. `key` names it,
    /// and must be the same every time the pane is built, as for
    /// [`crate::file_drop::target`].
    pub fn takes_files(mut self, key: Option<impl std::hash::Hash>) -> Self {
        self.file_drop = key.map(crate::file_drop::drag_id);
        self
    }

    /// Whether the page takes no input now: covered, or inert.
    fn refuses_input(&self) -> bool {
        self.obscured || self.inert
    }

    /// Starts `state` over if it is about another page.
    fn synchronize_page(&self, state: &mut WidgetState) {
        if !std::ptr::eq(state.page.as_ptr(), Arc::as_ptr(&self.handle.mailbox)) {
            *state = self.started();
        }
    }

    /// The state of a page that has heard nothing from its widget yet.
    fn started(&self) -> WidgetState {
        WidgetState {
            page: Arc::downgrade(&self.handle.mailbox),
            ..WidgetState::default()
        }
    }

    fn synchronize_presentation(&self, state: &mut WidgetState) -> Result<(), BrowserError> {
        let presented = state.geometry_presented && !self.obscured;
        if state.last_presented != Some(presented) {
            self.handle.set_presented(presented)?;
            state.last_presented = Some(presented);
        }
        Ok(())
    }

    pub fn on_focus(mut self, message: Message) -> Self {
        self.on_focus = Some(message);
        self
    }

    /// Published when the person presses in the page, touches it, or types
    /// or commits text into it, before the input reaches the page. Moving
    /// the pointer over the page or scrolling it doesn't count.
    pub fn on_direct_input(mut self, message: Option<Message>) -> Self {
        self.on_direct_input = message;
        self
    }

    /// Presses, touches, keys and text are kept from the page. Each still
    /// publishes [`Self::on_direct_input`], whatever the key. The pointer
    /// moves and scrolls, and what the page saw pressed is let go of.
    pub fn holds_input(mut self, holds: bool) -> Self {
        self.holds_input = holds;
        self
    }

    fn publish_direct_input(&self, shell: &mut Shell<'_, Message>)
    where
        Message: Clone,
    {
        if let Some(message) = self.on_direct_input.clone() {
            shell.publish(message);
        }
    }

    pub fn on_error(
        mut self,
        mapper: impl Fn(BrowserError) -> Message + Send + Sync + 'static,
    ) -> Self {
        self.on_error = Some(Arc::new(mapper));
        self
    }

    fn publish_error(&self, error: BrowserError, shell: &mut Shell<'_, Message>) {
        if let Some(mapper) = &self.on_error {
            shell.publish(mapper(error));
        }
    }

    fn send(&self, input: BrowserInput, shell: &mut Shell<'_, Message>) {
        if let Err(error) = self.handle.input(input) {
            self.publish_error(error, shell);
        }
    }

    /// Takes back text the page was shown being composed, whose rest is held.
    fn withdraw_composition(&self, state: &mut WidgetState, shell: &mut Shell<'_, Message>) {
        if std::mem::take(&mut state.page_composes) {
            self.send(BrowserInput::Ime(ImeInput::Closed), shell);
        }
    }

    fn synchronize_focus(&self, state: &mut WidgetState) -> Result<(), BrowserError> {
        let focused = self.model_focused && !self.refuses_input();
        if self.refuses_input() {
            // A pointer press can request model focus one message before the
            // model grants it. Covering that pending request must release its
            // capture even if the browser had not become focused yet.
            if !state.focused
                && (state.focus_requested
                    || !state.pointer_capture.is_empty()
                    || !state.touch_capture.is_empty())
            {
                self.handle.abandon_input();
            }
            state.focus_requested = false;
            state.pointer_capture.clear();
            state.touch_capture.clear();
            state.held_keys.clear();
            state.preedit = None;
            state.page_composes = false;
        }
        if focused {
            state.focus_requested = false;
        }
        if state.focused == focused {
            return Ok(());
        }
        self.handle.set_focused(focused)?;
        state.focused = focused;
        if !focused {
            state.pointer_capture.clear();
            state.touch_capture.clear();
            state.held_keys.clear();
            state.preedit = None;
            state.page_composes = false;
        }
        Ok(())
    }

    fn device_point(&self, bounds: Rectangle, point: Point) -> super::DevicePoint {
        local_device_point(point.x, point.y, bounds.x, bounds.y, self.scale_factor)
    }

    fn request_ime(&self, state: &WidgetState, bounds: Rectangle, shell: &mut Shell<'_, Message>) {
        let Some(ime) = self.ime.as_ref().filter(|_| state.focused) else {
            shell.request_input_method(&InputMethod::<String>::Disabled);
            return;
        };
        let scale = self.scale_factor.max(0.01);
        let (x, y, width, height) = ime.device_rect;
        shell.request_input_method(&InputMethod::Enabled {
            cursor: Rectangle::new(
                Point::new(bounds.x + x as f32 / scale, bounds.y + y as f32 / scale),
                Size::new(
                    (width.max(1) as f32) / scale,
                    (height.max(1) as f32) / scale,
                ),
            ),
            purpose: if ime.secure {
                Purpose::Secure
            } else {
                Purpose::Normal
            },
            preedit: state.preedit.as_ref().map(Preedit::as_ref),
        });
    }
}

/// Whether pressing `key`, as the layout names it without modifiers, at
/// `physical` with `modifiers` held, is direct input in the page: typing,
/// deleting, submitting, pasting, cutting or undoing. Reading it isn't:
/// moving the caret or the view, selecting, copying, finding, a modifier
/// alone, or a function key.
fn edits(
    key: &keyboard::Key,
    physical: keyboard::key::Physical,
    modifiers: keyboard::Modifiers,
) -> bool {
    use keyboard::{
        Key,
        key::{Code, Named, Physical},
    };
    let editing = matches!(
        key,
        Key::Named(
            Named::Enter
                | Named::Backspace
                | Named::Delete
                | Named::Paste
                | Named::Cut
                | Named::Undo
                | Named::Redo
        )
    );
    if modifiers.control() || modifiers.logo() {
        // A shortcut is the letter a Latin layout names; on any other, the
        // one a US layout has at that key, as the page reads it.
        return editing
            || match key {
                Key::Character(character) if character.is_ascii() => {
                    matches!(character.to_lowercase().as_str(), "v" | "x" | "z" | "y")
                }
                _ => matches!(
                    physical,
                    Physical::Code(Code::KeyV | Code::KeyX | Code::KeyZ | Code::KeyY)
                ),
            };
    }
    // Space scrolls a page, so it counts as reading; iced names it as the
    // character.
    editing
        || matches!(key, Key::Character(character) if character.as_str() != " ")
        || (modifiers.shift() && matches!(key, Key::Named(Named::Insert)))
}

impl<Message: Clone> Widget<Message, Theme, Renderer> for BrowserWidget<'_, Message> {
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::atomic(limits, Length::Fill, Length::Fill)
    }

    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<WidgetState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(self.started())
    }

    fn diff(&mut self, tree: &mut Tree) {
        // Overlay widgets may stop forwarding events to their covered content.
        // Reconcile at tree construction, before that overlay is first drawn.
        let state = tree.state.downcast_mut::<WidgetState>();
        self.synchronize_page(state);
        let _ = self.synchronize_presentation(state);
        let _ = self.synchronize_focus(state);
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
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let state = tree.state.downcast_mut::<WidgetState>();
        self.synchronize_page(state);
        let mut native = native_placement(
            bounds,
            *viewport,
            self.virtual_offset,
            self.scale_factor,
            self.ui_scale,
        );
        native.placement.corners = self.corners.and_then(|style| {
            // Of a pane mostly out of view, as its frame draws them.
            let seen = bounds.intersection(viewport)?;
            PageCorners::new(
                CornerStyle {
                    radius: style.radius.min(seen.width / 2.0),
                    ..style
                },
                pane_corners(bounds, *viewport),
                self.scale_factor,
                self.ui_scale,
            )
        });
        if state.last_scale_factor != Some(self.scale_factor) {
            state.last_scale_factor = Some(self.scale_factor);
            if let Err(error) = self.handle.set_scale_factor(self.scale_factor)
                && let Some(mapper) = &self.on_error
            {
                shell.publish(mapper(error));
            }
        }
        let geometry = (native.buffer, native.placement);
        if state.last_geometry != Some(geometry) {
            state.last_geometry = Some(geometry);
            if let Err(error) = self.handle.place(native.buffer, native.placement)
                && let Some(mapper) = &self.on_error
            {
                shell.publish(mapper(error));
            }
        }
        // Presentation is this widget's half of the worker's effective
        // visibility; the application owns the other half through
        // `set_visible`. Partial clipping never lands here - it is carried by
        // the placement's source rectangle instead.
        state.geometry_presented = native.presented;
        if let Err(error) = self.synchronize_presentation(state) {
            self.publish_error(error, shell);
        }
        if let Err(error) = self.synchronize_focus(state) {
            self.publish_error(error, shell);
        }

        if self.refuses_input() {
            // The page hears no more of the pointer, so it must not keep
            // hovering what the pointer was over.
            if state.cursor_inside {
                state.cursor_inside = false;
                self.send(BrowserInput::MouseLeave, shell);
            }
            if state.file_drag.take().is_some() {
                self.send(BrowserInput::DragFiles { at: None }, shell);
            }
            return;
        }

        // A scrollable, such as the workspace strip, translates the cursor it
        // passes down into its content's coordinates, where `bounds` are, but
        // not the points events carry, which stay in the window's.
        let in_layout = |position: Point| position + layout.virtual_offset();
        // The compositor's points are the surface's, to which a scrollable has
        // added its translation, in units that the interface scale enlarges.
        let dragged_to = |x: f64, y: f64| {
            let offset = layout.virtual_offset();
            let point = Point::new(x as f32, y as f32) - offset;
            Point::new(point.x / self.ui_scale, point.y / self.ui_scale) + offset
        };
        let mine = |id: &Option<u128>| id.is_some() && *id == self.file_drop.map(u128::from);
        match event {
            Event::Dnd(DndEvent::Offer(
                id,
                OfferEvent::Enter { x, y, .. } | OfferEvent::Motion { x, y },
            )) if mine(id) => {
                let at = dragged_to(*x, *y);
                state.file_drag = Some(FileDrag { at, dropped: false });
                self.send(
                    BrowserInput::DragFiles {
                        at: Some(self.device_point(bounds, at)),
                    },
                    shell,
                );
                shell.capture_event();
            }
            Event::Dnd(DndEvent::Offer(_, OfferEvent::Leave | OfferEvent::LeaveDestination)) => {
                if state.file_drag.take_if(|drag| !drag.dropped).is_some() {
                    self.send(BrowserInput::DragFiles { at: None }, shell);
                }
            }
            Event::Dnd(DndEvent::Offer(id, OfferEvent::Drop)) if mine(id) => {
                if let Some(drag) = &mut state.file_drag {
                    drag.dropped = true;
                }
                shell.capture_event();
            }
            Event::Dnd(DndEvent::Offer(id, OfferEvent::Data { data, mime_type })) if mine(id) => {
                shell.capture_event();
                let Some(drag) = state.file_drag.take_if(|drag| drag.dropped) else {
                    return;
                };
                let paths = crate::file_drop::Payload::new(mime_type.clone(), data.clone()).files();
                if paths.is_empty() {
                    self.send(BrowserInput::DragFiles { at: None }, shell);
                    return;
                }
                // A drop is aimed the way a click is, so what is typed next
                // is for the page too.
                if !self.model_focused
                    && let Some(message) = self.on_focus.clone()
                {
                    shell.publish(message);
                }
                self.send(
                    BrowserInput::DropFiles {
                        point: self.device_point(bounds, drag.at),
                        paths,
                    },
                    shell,
                );
            }
            Event::Mouse(cosmic::iced::mouse::Event::CursorMoved { position }) => {
                let position = in_layout(*position);
                state.last_cursor = Some(position);
                // The part scrolled out of sight is not under the pointer,
                // whatever else the window draws there.
                let inside = bounds.contains(position) && viewport.contains(position);
                if inside || !state.pointer_capture.is_empty() {
                    self.send(
                        BrowserInput::MouseMove {
                            point: self.device_point(bounds, position),
                        },
                        shell,
                    );
                    state.cursor_inside = inside;
                    shell.capture_event();
                } else if state.cursor_inside {
                    state.cursor_inside = false;
                    self.send(BrowserInput::MouseLeave, shell);
                }
            }
            Event::Mouse(cosmic::iced::mouse::Event::CursorLeft) if state.cursor_inside => {
                state.cursor_inside = false;
                self.send(BrowserInput::MouseLeave, shell);
            }
            Event::Mouse(cosmic::iced::mouse::Event::ButtonPressed(button)) => {
                if let Some(position) = cursor.position_in(bounds) {
                    if !self.model_focused
                        && !state.focus_requested
                        && let Some(message) = self.on_focus.clone()
                    {
                        state.focus_requested = true;
                        shell.publish(message);
                    }
                    self.publish_direct_input(shell);
                    if self.holds_input {
                        shell.capture_event();
                        return;
                    }
                    state.pointer_capture.insert(*button);
                    state.last_cursor =
                        Some(Point::new(bounds.x + position.x, bounds.y + position.y));
                    self.send(
                        BrowserInput::MouseButton {
                            state: ButtonState::Pressed,
                            button: iced_mouse_button(*button),
                            point: self.device_point(
                                bounds,
                                state.last_cursor.expect("cursor was stored"),
                            ),
                        },
                        shell,
                    );
                    shell.capture_event();
                }
            }
            Event::Mouse(cosmic::iced::mouse::Event::ButtonReleased(button))
                if state.pointer_capture.remove(button) =>
            {
                if let Some(position) = state.last_cursor {
                    // Let go of over the part of the page scrolled out of
                    // sight, what the pointer drags must not drop there: it
                    // drops nothing once the pointer has left.
                    if bounds.contains(position) && !viewport.contains(position) {
                        state.cursor_inside = false;
                        self.send(BrowserInput::MouseLeave, shell);
                    }
                    self.send(
                        BrowserInput::MouseButton {
                            state: ButtonState::Released,
                            button: iced_mouse_button(*button),
                            point: self.device_point(bounds, position),
                        },
                        shell,
                    );
                }
                shell.capture_event();
            }
            Event::Mouse(cosmic::iced::mouse::Event::WheelScrolled { delta })
                if cursor.is_over(bounds) && cursor.is_over(*viewport) =>
            {
                let (x, y, unit) = match delta {
                    ScrollDelta::Lines { x, y } => (f64::from(*x), f64::from(*y), WheelUnit::Lines),
                    // iced's pixel deltas are logical; the browser scrolls by device pixels.
                    ScrollDelta::Pixels { x, y } => {
                        let scale = f64::from(self.scale_factor);
                        (
                            f64::from(*x) * scale,
                            f64::from(*y) * scale,
                            WheelUnit::Pixels,
                        )
                    }
                };
                let (x, y) = wheel_pixels(x, y, unit);
                let point = cursor.position().expect("wheel cursor is over the widget");
                self.send(
                    BrowserInput::Wheel {
                        x,
                        y,
                        unit: WheelUnit::Pixels,
                        point: self.device_point(bounds, point),
                    },
                    shell,
                );
                shell.capture_event();
            }
            Event::Touch(event) => {
                let (touch_state, id, position) = match event {
                    touch::Event::FingerPressed { id, position }
                        if bounds.contains(in_layout(*position)) =>
                    {
                        // A tap focuses the page as a click does, so a
                        // field it tapped takes typing.
                        if !self.model_focused
                            && !state.focus_requested
                            && let Some(message) = self.on_focus.clone()
                        {
                            state.focus_requested = true;
                            shell.publish(message);
                        }
                        self.publish_direct_input(shell);
                        if self.holds_input {
                            shell.capture_event();
                            return;
                        }
                        state.touch_capture.insert(id.0);
                        (TouchState::Down, id.0, *position)
                    }
                    touch::Event::FingerMoved { id, position }
                        if state.touch_capture.contains(&id.0) =>
                    {
                        (TouchState::Move, id.0, *position)
                    }
                    touch::Event::FingerLifted { id, position }
                        if state.touch_capture.remove(&id.0) =>
                    {
                        (TouchState::Up, id.0, *position)
                    }
                    touch::Event::FingerLost { id, position }
                        if state.touch_capture.remove(&id.0) =>
                    {
                        (TouchState::Cancel, id.0, *position)
                    }
                    _ => return,
                };
                self.send(
                    BrowserInput::Touch {
                        state: touch_state,
                        // Wayland finger IDs are signed i32 values carried as u64 by iced.
                        id: id as i32,
                        point: self.device_point(bounds, in_layout(position)),
                    },
                    shell,
                );
                shell.capture_event();
            }
            // The page's `key` is what the key means with the modifiers
            // held, such as "A" with Shift; iced's `key` leaves them out.
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: plain_key,
                modified_key: key,
                physical_key,
                location,
                modifiers,
                repeat,
                ..
            }) if self.model_focused || self.shortcuts_focused => {
                if let Some(message) = self.on_shortcut.as_ref().and_then(|callback| {
                    let Event::Keyboard(event) = event else {
                        return None;
                    };
                    callback(event.clone())
                }) {
                    // Only a page that saw the press has a release to hold.
                    if !repeat && self.model_focused {
                        self.handle.shortcut_pressed(*physical_key);
                    }
                    shell.publish(message);
                    shell.capture_event();
                    return;
                }
                if !self.model_focused {
                    return;
                }
                if self.holds_input || (!repeat && edits(plain_key, *physical_key, *modifiers)) {
                    self.publish_direct_input(shell);
                }
                // A key the page saw pressed stays its to let go of, though
                // its repeats are held.
                let held = if *repeat {
                    self.holds_input || state.held_keys.contains(physical_key)
                } else if self.holds_input {
                    state.held_keys.insert(*physical_key);
                    true
                } else {
                    state.held_keys.remove(physical_key);
                    false
                };
                if held {
                    shell.capture_event();
                    return;
                }
                self.send(
                    iced_key(
                        ButtonState::Pressed,
                        key,
                        *physical_key,
                        *location,
                        *modifiers,
                        *repeat,
                        state.preedit.is_some(),
                    ),
                    shell,
                );
                shell.capture_event();
            }
            Event::Keyboard(keyboard::Event::KeyReleased {
                modified_key: key,
                physical_key,
                location,
                modifiers,
                ..
            }) if self.model_focused => {
                if state.held_keys.remove(physical_key) {
                    shell.capture_event();
                    return;
                }
                self.send(
                    iced_key(
                        ButtonState::Released,
                        key,
                        *physical_key,
                        *location,
                        *modifiers,
                        false,
                        state.preedit.is_some(),
                    ),
                    shell,
                );
                shell.capture_event();
            }
            Event::InputMethod(event) if self.model_focused => {
                match event {
                    input_method::Event::Opened => {
                        state.preedit = Some(Preedit::new());
                        self.send(BrowserInput::Ime(ImeInput::Opened), shell);
                    }
                    input_method::Event::Preedit(text, selection) => {
                        state.preedit = Some(Preedit {
                            content: text.clone(),
                            selection: selection.clone(),
                            text_size: None,
                        });
                        if self.holds_input {
                            self.withdraw_composition(state, shell);
                            shell.capture_event();
                            return;
                        }
                        state.page_composes = !text.is_empty();
                        self.send(
                            BrowserInput::Ime(ImeInput::Preedit {
                                text: text.clone(),
                                selection: selection.clone(),
                            }),
                            shell,
                        );
                    }
                    input_method::Event::Commit(text) => {
                        self.publish_direct_input(shell);
                        state.preedit = None;
                        if self.holds_input {
                            self.withdraw_composition(state, shell);
                            shell.capture_event();
                            return;
                        }
                        state.page_composes = false;
                        self.send(BrowserInput::Ime(ImeInput::Commit(text.clone())), shell);
                    }
                    input_method::Event::Closed => {
                        state.preedit = None;
                        state.page_composes = false;
                        self.send(BrowserInput::Ime(ImeInput::Closed), shell);
                    }
                }
                shell.capture_event();
            }
            Event::Window(window::Event::Unfocused) if state.focused => {
                state.focused = false;
                state.pointer_capture.clear();
                state.touch_capture.clear();
                state.held_keys.clear();
                state.preedit = None;
                state.page_composes = false;
                if let Err(error) = self.handle.set_focused(false) {
                    self.publish_error(error, shell);
                }
            }
            Event::Window(window::Event::RedrawRequested(_)) => {
                self.request_ime(state, bounds, shell);
            }
            _ => {}
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        _layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        if tree.state.downcast_ref::<WidgetState>().cursor_inside {
            self.cursor.unwrap_or(mouse::Interaction::Pointer)
        } else {
            mouse::Interaction::default()
        }
    }

    fn drag_destinations(
        &self,
        _tree: &Tree,
        layout: Layout<'_>,
        _renderer: &Renderer,
        destinations: &mut DndDestinationRectangles,
    ) {
        let Some(id) = self.file_drop else {
            return;
        };
        let bounds = layout.bounds();
        destinations.push(DndDestinationRectangle {
            id: id.into(),
            rectangle: dnd::Rectangle {
                x: bounds.x.into(),
                y: bounds.y.into(),
                width: bounds.width.into(),
                height: bounds.height.into(),
            },
            mime_types: vec![crate::file_drop::URI_LIST.into()],
            // Offering nothing shows the person dragging that a drop is
            // refused.
            actions: if self.refuses_input() {
                DndAction::empty()
            } else {
                DndAction::Copy
            },
            preferred: DndAction::Copy,
        });
    }

    fn draw(
        &self,
        _tree: &Tree,
        _renderer: &mut Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        _layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        // The browser renders directly into the positioned Wayland child surface.
    }
}

impl<'a, Message: Clone + 'a> From<BrowserWidget<'a, Message>> for Element<'a, Message> {
    fn from(widget: BrowserWidget<'a, Message>) -> Self {
        Self::new(widget)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::advanced::renderer::Headless;

    #[test]
    fn wheel_uses_current_visible_hit_without_requiring_a_previous_pointer_move() {
        let renderer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(Renderer::new(
                cosmic::iced::Font::default(),
                cosmic::iced::Pixels(14.0),
                Some("tiny-skia"),
            ))
            .unwrap();
        let handle = BrowserHandle::fixture();
        let mut widget = BrowserWidget::<()>::new(&handle).scale_factor(2.0);
        let mut tree = Tree::new(&widget as &dyn Widget<(), Theme, Renderer>);
        let node = layout::Node::new(Size::new(200.0, 200.0));
        let clip = Rectangle::new(Point::new(50.0, 50.0), Size::new(100.0, 100.0));
        let wheel = Event::Mouse(mouse::Event::WheelScrolled {
            delta: ScrollDelta::Lines { x: 0.0, y: -1.0 },
        });
        let mut messages = Vec::new();
        widget.update(
            &mut tree,
            &wheel,
            Layout::new(&node),
            mouse::Cursor::Available(Point::new(60.0, 80.0)),
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &clip,
        );
        assert_eq!(
            handle.mailbox.drain_coalesced().wheel,
            Some(BrowserInput::Wheel {
                x: 0.0,
                y: -76.0,
                unit: WheelUnit::Pixels,
                point: super::super::DevicePoint { x: 120.0, y: 160.0 },
            })
        );
        widget.update(
            &mut tree,
            &Event::Mouse(mouse::Event::WheelScrolled {
                delta: ScrollDelta::Pixels { x: 2.5, y: -14.5 },
            }),
            Layout::new(&node),
            mouse::Cursor::Available(Point::new(60.0, 80.0)),
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &clip,
        );
        // iced's pixel deltas are logical; at a scale factor of 2 the browser
        // receives twice as many device pixels.
        assert_eq!(
            handle.mailbox.drain_coalesced().wheel,
            Some(BrowserInput::Wheel {
                x: 5.0,
                y: -29.0,
                unit: WheelUnit::Pixels,
                point: super::super::DevicePoint { x: 120.0, y: 160.0 },
            })
        );
        // An old hover or pressed mouse button must not send a wheel aimed
        // outside the browser or inside the portion clipped by the workspace.
        let state = tree.state.downcast_mut::<WidgetState>();
        state.cursor_inside = true;
        state.pointer_capture.insert(Button::Left);
        state.last_cursor = Some(Point::new(60.0, 80.0));
        for cursor in [
            mouse::Cursor::Available(Point::new(250.0, 80.0)),
            mouse::Cursor::Available(Point::new(20.0, 20.0)),
            mouse::Cursor::Unavailable,
        ] {
            widget.update(
                &mut tree,
                &wheel,
                Layout::new(&node),
                cursor,
                &renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
                &clip,
            );
            assert!(handle.mailbox.drain_coalesced().wheel.is_none());
        }
        let mut covered = BrowserWidget::<()>::new(&handle)
            .model_focused(true)
            .obscured(true);
        covered.update(
            &mut tree,
            &wheel,
            Layout::new(&node),
            mouse::Cursor::Available(Point::new(60.0, 80.0)),
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &clip,
        );
        let commands = handle.mailbox.drain_coalesced();
        assert_eq!(commands.presented, Some(false));
        assert!(commands.wheel.is_none());
        assert!(
            tree.state
                .downcast_ref::<WidgetState>()
                .pointer_capture
                .is_empty()
        );
    }

    #[test]
    fn a_page_opened_again_in_its_pane_hears_where_it_is() {
        let renderer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(Renderer::new(
                cosmic::iced::Font::default(),
                cosmic::iced::Pixels(14.0),
                Some("tiny-skia"),
            ))
            .unwrap();
        let node = layout::Node::new(Size::new(400.0, 300.0)).move_to(Point::new(300.0, 100.0));
        let clip = Rectangle::new(Point::ORIGIN, Size::new(1000.0, 800.0));
        let first = BrowserHandle::fixture();
        let mut tree =
            Tree::new(&BrowserWidget::<()>::new(&first) as &dyn Widget<(), Theme, Renderer>);
        let again = BrowserHandle::fixture();
        for handle in [&first, &again] {
            let mut widget = BrowserWidget::<()>::new(handle)
                .scale_factor(2.0)
                .model_focused(true);
            widget.diff(&mut tree);
            let mut messages = Vec::new();
            widget.update(
                &mut tree,
                &Event::Mouse(mouse::Event::CursorLeft),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
                &clip,
            );
            let commands = handle.mailbox.drain_coalesced();
            let placement = commands.placement.expect("it hears where it is");
            assert_eq!((placement.logical_x, placement.logical_y), (300, 100));
            assert_eq!(commands.scale_factor, Some(2.0));
            assert_eq!(commands.presented, Some(true));
            assert_eq!(commands.focused, Some(true));
        }
    }

    #[test]
    fn pointer_moves_in_a_scrolled_strip_land_where_the_pointer_is() {
        let renderer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(Renderer::new(
                cosmic::iced::Font::default(),
                cosmic::iced::Pixels(14.0),
                Some("tiny-skia"),
            ))
            .unwrap();
        let handle = BrowserHandle::fixture();
        let mut widget = BrowserWidget::<()>::new(&handle).virtual_offset(600.0);
        let mut tree = Tree::new(&widget as &dyn Widget<(), Theme, Renderer>);
        // The pane sits at 800 in the strip, which is scrolled by 600: on
        // screen it starts at 200.
        let node = layout::Node::new(Size::new(400.0, 300.0)).move_to(Point::new(800.0, 0.0));
        let offset = cosmic::iced::Vector::new(600.0, 0.0);
        let layout = || Layout::new(&node).with_virtual_offset(offset);
        let clip = Rectangle::new(Point::new(600.0, 0.0), Size::new(1000.0, 300.0));
        let mut messages = Vec::new();
        let mut update = |widget: &mut BrowserWidget<'_, ()>, event: Event, window: Point| {
            widget.update(
                &mut tree,
                &event,
                layout(),
                mouse::Cursor::Available(window + offset),
                &renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
                &clip,
            );
        };
        let moved = |x, y| {
            Event::Mouse(mouse::Event::CursorMoved {
                position: Point::new(x, y),
            })
        };
        update(&mut widget, moved(250.0, 40.0), Point::new(250.0, 40.0));
        assert_eq!(
            handle.mailbox.drain_coalesced().pointer_motion,
            Some(BrowserInput::MouseMove {
                point: super::super::DevicePoint { x: 50.0, y: 40.0 },
            })
        );
        // Over what is on screen to the pane's right, it is outside the pane,
        // though that point would be inside it before the strip's scroll.
        update(&mut widget, moved(900.0, 40.0), Point::new(900.0, 40.0));
        assert!(handle.mailbox.drain_coalesced().pointer_motion.is_none());
        let commands: Vec<_> = std::iter::from_fn(|| handle.mailbox.try_recv()).collect();
        assert!(
            commands.iter().any(|command| matches!(
                command,
                super::super::handle::Command::Input(BrowserInput::MouseLeave)
            )),
            "{commands:?}"
        );
    }

    #[test]
    fn a_release_over_the_part_scrolled_out_of_sight_leaves_the_page_first() {
        let renderer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(Renderer::new(
                cosmic::iced::Font::default(),
                cosmic::iced::Pixels(14.0),
                Some("tiny-skia"),
            ))
            .unwrap();
        let handle = BrowserHandle::fixture();
        let mut widget = BrowserWidget::<()>::new(&handle);
        let mut tree = Tree::new(&widget as &dyn Widget<(), Theme, Renderer>);
        let node = layout::Node::new(Size::new(400.0, 300.0));
        // The pane's left half is scrolled under what is beside the strip.
        let clip = Rectangle::new(Point::new(200.0, 0.0), Size::new(1000.0, 300.0));
        let mut messages = Vec::new();
        let mut inputs = |event: mouse::Event, at: Point| {
            widget.update(
                &mut tree,
                &Event::Mouse(event),
                Layout::new(&node),
                mouse::Cursor::Available(at),
                &renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
                &clip,
            );
            std::iter::from_fn(|| handle.mailbox.try_recv())
                .filter_map(|command| match command {
                    super::super::handle::Command::Input(input) => Some(input),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let moved = |position| mouse::Event::CursorMoved { position };
        let released = |inputs: &[BrowserInput]| {
            matches!(
                inputs,
                [BrowserInput::MouseButton {
                    state: ButtonState::Released,
                    ..
                }]
            )
        };
        let (seen, hidden) = (Point::new(300.0, 40.0), Point::new(100.0, 40.0));
        inputs(moved(seen), seen);
        inputs(mouse::Event::ButtonPressed(Button::Left), seen);
        assert!(released(&inputs(
            mouse::Event::ButtonReleased(Button::Left),
            seen
        )));
        inputs(mouse::Event::ButtonPressed(Button::Left), seen);
        inputs(moved(hidden), hidden);
        let last = inputs(mouse::Event::ButtonReleased(Button::Left), hidden);
        assert_eq!(last.first(), Some(&BrowserInput::MouseLeave));
        assert!(released(&last[1..]), "{last:?}");
        // With no button held, the pointer there isn't over the page.
        inputs(moved(seen), seen);
        assert_eq!(inputs(moved(hidden), hidden), [BrowserInput::MouseLeave]);
    }

    #[test]
    fn files_dropped_in_a_scrolled_and_enlarged_strip_land_where_they_were_let_go() {
        let renderer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(Renderer::new(
                cosmic::iced::Font::default(),
                cosmic::iced::Pixels(14.0),
                Some("tiny-skia"),
            ))
            .unwrap();
        let handle = BrowserHandle::fixture();
        // As above, with the interface at twice its size: on the surface the
        // pane starts at 400.
        let node = layout::Node::new(Size::new(400.0, 300.0)).move_to(Point::new(800.0, 0.0));
        let offset = cosmic::iced::Vector::new(600.0, 0.0);
        let clip = Rectangle::new(Point::new(600.0, 0.0), Size::new(1000.0, 300.0));
        let key = Some(("browser", 1));
        let id = Some(u128::from(crate::file_drop::drag_id(("browser", 1))));
        let mut messages = Vec::new();
        let mut drop_on = |covered: bool| {
            let mut widget = BrowserWidget::<&str>::new(&handle)
                .scale_factor(2.0)
                .ui_scale(2.0)
                .virtual_offset(600.0)
                .obscured(covered)
                .takes_files(key)
                .on_focus("focus");
            let mut tree = Tree::new(&widget as &dyn Widget<&str, Theme, Renderer>);
            for event in [
                // The scrollable adds its translation to the surface's point.
                OfferEvent::Motion {
                    x: 500.0 + 600.0,
                    y: 80.0,
                },
                OfferEvent::Drop,
                OfferEvent::Data {
                    data: b"file:///tmp/a%20b.txt\r\nhttps://example.com/\r\n".to_vec(),
                    mime_type: crate::file_drop::URI_LIST.into(),
                },
            ] {
                widget.update(
                    &mut tree,
                    &Event::Dnd(DndEvent::Offer(id, event)),
                    Layout::new(&node).with_virtual_offset(offset),
                    mouse::Cursor::Unavailable,
                    &renderer,
                    &mut cosmic::iced::advanced::clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &clip,
                );
            }
            let sent = std::iter::from_fn(|| handle.mailbox.try_recv())
                .filter_map(|command| match command {
                    super::super::handle::Command::Input(input) => Some(input),
                    _ => None,
                })
                .collect::<Vec<_>>();
            // Only the last of the moves waiting is told, and before the drop.
            let moved = handle.mailbox.drain_coalesced().pointer_motion;
            moved.into_iter().chain(sent).collect::<Vec<_>>()
        };
        assert_eq!(drop_on(true), []);
        let point = super::super::DevicePoint { x: 100.0, y: 80.0 };
        assert_eq!(
            drop_on(false),
            [
                BrowserInput::DragFiles { at: Some(point) },
                BrowserInput::DropFiles {
                    point,
                    paths: vec!["/tmp/a b.txt".into()],
                }
            ]
        );
        assert_eq!(messages, ["focus"]);
    }

    #[test]
    fn only_editing_keys_are_direct_input() {
        use keyboard::{
            Key, Modifiers,
            key::{Named, NativeCode, Physical},
        };
        let character = |c: &str| Key::Character(c.into());
        let none = Modifiers::empty();
        let edits = |key: &Key, modifiers| {
            edits(
                key,
                Physical::Unidentified(NativeCode::Unidentified),
                modifiers,
            )
        };
        for (key, modifiers) in [
            (character("a"), none),
            (character("A"), Modifiers::SHIFT),
            (character("é"), Modifiers::ALT),
            (Key::Named(Named::Enter), none),
            (Key::Named(Named::Backspace), none),
            (Key::Named(Named::Backspace), Modifiers::CTRL),
            (Key::Named(Named::Delete), none),
            (Key::Named(Named::Paste), none),
            (Key::Named(Named::Insert), Modifiers::SHIFT),
            (character("v"), Modifiers::CTRL),
            (character("V"), Modifiers::CTRL | Modifiers::SHIFT),
            (character("x"), Modifiers::CTRL),
            (character("z"), Modifiers::LOGO),
            (character("y"), Modifiers::CTRL),
        ] {
            assert!(edits(&key, modifiers), "{key:?} with {modifiers:?}");
        }
        for (key, modifiers) in [
            (character("c"), Modifiers::CTRL),
            (character("c"), Modifiers::LOGO),
            (character("a"), Modifiers::CTRL),
            (character("f"), Modifiers::CTRL),
            (character("C"), Modifiers::CTRL | Modifiers::SHIFT),
            (Key::Named(Named::Insert), Modifiers::CTRL),
            (Key::Named(Named::Insert), none),
            (character(" "), none),
            (Key::Named(Named::Tab), none),
            (Key::Named(Named::Escape), none),
            (Key::Named(Named::ArrowDown), none),
            (Key::Named(Named::ArrowLeft), Modifiers::SHIFT),
            (Key::Named(Named::PageUp), none),
            (Key::Named(Named::PageDown), none),
            (Key::Named(Named::Home), none),
            (Key::Named(Named::End), Modifiers::CTRL),
            (Key::Named(Named::F5), none),
            (Key::Named(Named::Shift), Modifiers::SHIFT),
            (Key::Named(Named::Control), Modifiers::CTRL),
            (Key::Named(Named::Alt), Modifiers::ALT),
            (Key::Unidentified, none),
        ] {
            assert!(!edits(&key, modifiers), "{key:?} with {modifiers:?}");
        }
    }

    #[test]
    fn a_shortcut_on_a_non_latin_layout_is_the_key_a_us_layout_has_there() {
        use keyboard::{
            Key, Modifiers,
            key::{Code, Physical},
        };
        // Russian: the key that is V on a US layout types "м".
        let ru = |c: &str| Key::Character(c.into());
        assert!(edits(&ru("м"), Physical::Code(Code::KeyV), Modifiers::CTRL));
        assert!(edits(&ru("я"), Physical::Code(Code::KeyZ), Modifiers::CTRL));
        assert!(!edits(
            &ru("с"),
            Physical::Code(Code::KeyC),
            Modifiers::CTRL
        ));
        // Dvorak: a Latin layout's own letter decides, wherever it is.
        assert!(edits(
            &ru("v"),
            Physical::Code(Code::Period),
            Modifiers::CTRL
        ));
        assert!(!edits(
            &ru("j"),
            Physical::Code(Code::KeyC),
            Modifiers::CTRL
        ));
    }

    #[test]
    fn only_edits_and_presses_in_a_page_are_direct_input() {
        let renderer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(Renderer::new(
                cosmic::iced::Font::default(),
                cosmic::iced::Pixels(14.0),
                Some("tiny-skia"),
            ))
            .unwrap();
        let handle = BrowserHandle::fixture();
        let mut widget = BrowserWidget::<&'static str>::new(&handle)
            .model_focused(true)
            .on_direct_input(Some("direct"));
        let mut tree = Tree::new(&widget as &dyn Widget<&'static str, Theme, Renderer>);
        let node = layout::Node::new(Size::new(200.0, 200.0));
        let bounds = Rectangle::new(Point::ORIGIN, Size::new(200.0, 200.0));
        let press = |key: keyboard::Key, modifiers, repeat| {
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: key.clone(),
                modified_key: key,
                physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyC),
                location: keyboard::Location::Standard,
                modifiers,
                text: None,
                repeat,
            })
        };
        let mut update = |widget: &mut BrowserWidget<&'static str>, event: &Event| {
            let mut messages = Vec::new();
            widget.update(
                &mut tree,
                event,
                Layout::new(&node),
                mouse::Cursor::Available(Point::new(20.0, 20.0)),
                &renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
                &bounds,
            );
            messages
        };
        let copy = press(
            keyboard::Key::Character("c".into()),
            keyboard::Modifiers::CTRL,
            false,
        );
        let down = press(
            keyboard::Key::Named(keyboard::key::Named::ArrowDown),
            keyboard::Modifiers::empty(),
            false,
        );
        let typed = press(
            keyboard::Key::Character("c".into()),
            keyboard::Modifiers::empty(),
            false,
        );
        let held = press(
            keyboard::Key::Character("c".into()),
            keyboard::Modifiers::empty(),
            true,
        );
        assert!(update(&mut widget, &copy).is_empty());
        assert!(update(&mut widget, &down).is_empty());
        assert!(update(&mut widget, &held).is_empty());
        assert_eq!(update(&mut widget, &typed), ["direct"]);
        let pressed = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
        assert!(update(&mut widget, &pressed).contains(&"direct"));
    }

    #[test]
    fn held_input_asks_but_reaches_the_page_only_once_it_is_let_through() {
        use keyboard::{
            Key, Location, Modifiers,
            key::{Code, Named, Physical},
        };
        let renderer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(Renderer::new(
                cosmic::iced::Font::default(),
                cosmic::iced::Pixels(14.0),
                Some("tiny-skia"),
            ))
            .unwrap();
        let handle = BrowserHandle::fixture();
        let widget = |holds| {
            BrowserWidget::<&'static str>::new(&handle)
                .model_focused(true)
                .on_direct_input(Some("direct"))
                .holds_input(holds)
        };
        let mut tree = Tree::new(&widget(false) as &dyn Widget<&'static str, Theme, Renderer>);
        let node = layout::Node::new(Size::new(200.0, 200.0));
        let bounds = Rectangle::new(Point::ORIGIN, Size::new(200.0, 200.0));
        // Whether the event asked, and what the page got.
        let mut update = |holds: bool, event: Event| {
            let mut messages = Vec::new();
            widget(holds).update(
                &mut tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Available(Point::new(20.0, 20.0)),
                &renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
                &bounds,
            );
            let page = std::iter::from_fn(|| handle.mailbox.try_recv())
                .flat_map(|command| match command {
                    super::super::handle::Command::Input(input) => vec![input],
                    super::super::handle::Command::Keys(inputs) => inputs,
                    _ => Vec::new(),
                })
                .collect::<Vec<_>>();
            (messages.contains(&"direct"), page)
        };
        let down = |key: Key, code, repeat| {
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: key.clone(),
                modified_key: key,
                physical_key: Physical::Code(code),
                location: Location::Standard,
                modifiers: Modifiers::empty(),
                text: None,
                repeat,
            })
        };
        let up = |key: Key, code| {
            Event::Keyboard(keyboard::Event::KeyReleased {
                key: key.clone(),
                modified_key: key,
                physical_key: Physical::Code(code),
                location: Location::Standard,
                modifiers: Modifiers::empty(),
            })
        };
        let a = || Key::Character("a".into());
        let b = || Key::Character("b".into());
        let button = |pressed| {
            Event::Mouse(if pressed {
                mouse::Event::ButtonPressed(Button::Left)
            } else {
                mouse::Event::ButtonReleased(Button::Left)
            })
        };
        let finger = |id, pressed| {
            let (id, position) = (touch::Finger(id), Point::new(20.0, 20.0));
            Event::Touch(if pressed {
                touch::Event::FingerPressed { id, position }
            } else {
                touch::Event::FingerLifted { id, position }
            })
        };
        let ime = Event::InputMethod;
        let held = (true, Vec::new());
        let nothing = (false, Vec::new());

        // What the page saw pressed before is let go of there.
        assert_eq!(update(false, down(a(), Code::KeyA, false)).1.len(), 1);
        assert_eq!(update(false, button(true)).1.len(), 1);
        assert_eq!(update(false, finger(1, true)).1.len(), 1);
        assert_eq!(update(true, down(a(), Code::KeyA, true)), held);
        assert_eq!(update(true, up(a(), Code::KeyA)).1.len(), 1);
        assert_eq!(update(true, button(false)).1.len(), 1);
        assert_eq!(update(true, finger(1, false)).1.len(), 1);
        let preedit = || ime(input_method::Event::Preedit("に".into(), None));
        assert_eq!(update(false, preedit()).1.len(), 1);
        assert_eq!(
            update(true, ime(input_method::Event::Commit("日".into()))),
            (true, vec![BrowserInput::Ime(ImeInput::Closed)])
        );

        // Nothing new reaches it, and no release without its press.
        for (key, code) in [
            (a(), Code::KeyA),
            (Key::Character(" ".into()), Code::Space),
            (Key::Named(Named::Tab), Code::Tab),
        ] {
            assert_eq!(update(true, down(key.clone(), code, false)), held);
            assert_eq!(update(true, down(key.clone(), code, true)), held);
            assert_eq!(update(true, up(key, code)), nothing);
        }
        assert_eq!(update(true, button(true)), held);
        assert_eq!(update(true, button(false)), nothing);
        assert_eq!(update(true, finger(2, true)), held);
        assert_eq!(update(true, finger(2, false)), nothing);
        assert_eq!(update(true, preedit()), nothing);
        assert_eq!(
            update(true, ime(input_method::Event::Commit("日".into()))),
            held
        );

        // A key held down through the change stays back until let go of.
        assert_eq!(update(true, down(b(), Code::KeyB, false)), held);
        assert_eq!(update(false, down(b(), Code::KeyB, true)), nothing);
        assert_eq!(update(false, up(b(), Code::KeyB)), nothing);
        assert_eq!(update(false, down(b(), Code::KeyB, false)).1.len(), 1);
        assert_eq!(update(false, up(b(), Code::KeyB)).1.len(), 1);
        assert_eq!(update(false, button(true)).1.len(), 1);
        assert_eq!(update(false, finger(3, true)).1.len(), 1);
        assert_eq!(
            update(false, ime(input_method::Event::Commit("日".into()))),
            (true, vec![BrowserInput::Ime(ImeInput::Commit("日".into()))])
        );
    }

    #[test]
    fn a_tap_focuses_the_page_once_as_a_click_does() {
        let renderer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(Renderer::new(
                cosmic::iced::Font::default(),
                cosmic::iced::Pixels(14.0),
                Some("tiny-skia"),
            ))
            .unwrap();
        let handle = BrowserHandle::fixture();
        let mut widget = BrowserWidget::<&'static str>::new(&handle)
            .on_focus("focus")
            .on_direct_input(Some("direct"));
        let mut tree = Tree::new(&widget as &dyn Widget<&'static str, Theme, Renderer>);
        let node = layout::Node::new(Size::new(200.0, 200.0));
        let bounds = Rectangle::new(Point::ORIGIN, Size::new(200.0, 200.0));
        let mut update = |widget: &mut BrowserWidget<&'static str>, event: &Event| {
            let mut messages = Vec::new();
            widget.update(
                &mut tree,
                event,
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
                &bounds,
            );
            messages
        };
        let finger = |id| {
            Event::Touch(touch::Event::FingerPressed {
                id: touch::Finger(id),
                position: Point::new(20.0, 20.0),
            })
        };
        assert_eq!(update(&mut widget, &finger(1)), ["focus", "direct"]);
        // The request is pending: a second finger asks no more.
        assert_eq!(update(&mut widget, &finger(2)), ["direct"]);
        let outside = Event::Touch(touch::Event::FingerPressed {
            id: touch::Finger(3),
            position: Point::new(300.0, 20.0),
        });
        assert!(update(&mut widget, &outside).is_empty());
    }

    #[test]
    fn the_address_bar_keeps_the_typing_but_not_the_pane_shortcuts() {
        let renderer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(Renderer::new(
                cosmic::iced::Font::default(),
                cosmic::iced::Pixels(14.0),
                Some("tiny-skia"),
            ))
            .unwrap();
        let handle = BrowserHandle::fixture();
        // Ctrl+R is the pane's reload; anything else is typing.
        let mut widget = BrowserWidget::<&'static str>::new(&handle)
            .model_focused(false)
            .shortcuts_focused(true)
            .on_shortcut(|event| match event {
                keyboard::Event::KeyPressed { modifiers, .. } if modifiers.control() => {
                    Some("reload")
                }
                _ => None,
            });
        let mut tree = Tree::new(&widget as &dyn Widget<&'static str, Theme, Renderer>);
        let node = layout::Node::new(Size::new(200.0, 200.0));
        let press = |character: &str, modifiers| {
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Character(character.into()),
                modified_key: keyboard::Key::Character(character.into()),
                physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyR),
                location: keyboard::Location::Standard,
                modifiers,
                text: None,
                repeat: false,
            })
        };
        let mut messages = Vec::new();
        for event in [
            press("r", keyboard::Modifiers::CTRL),
            press("r", keyboard::Modifiers::empty()),
        ] {
            widget.update(
                &mut tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
                &Rectangle::new(Point::ORIGIN, Size::new(200.0, 200.0)),
            );
        }
        assert_eq!(messages, ["reload"]);
        while let Some(command) = handle.mailbox.try_recv() {
            assert!(
                !matches!(
                    command,
                    super::super::handle::Command::Input(_)
                        | super::super::handle::Command::Keys(_)
                ),
                "the page got a key"
            );
        }
    }

    #[test]
    fn covering_overlay_hides_native_pixels_without_waiting_for_input() {
        let handle = BrowserHandle::fixture();
        let mut widget = BrowserWidget::<()>::new(&handle);
        let mut tree = Tree::new(&widget as &dyn Widget<(), Theme, Renderer>);
        {
            let state = tree.state.downcast_mut::<WidgetState>();
            state.geometry_presented = true;
            state.last_presented = Some(true);
            state.focused = true;
            state.pointer_capture.insert(Button::Left);
            state.touch_capture.insert(7);
            state.preedit = Some(Preedit::new());
        }
        let mut covered = BrowserWidget::<()>::new(&handle).obscured(true);
        covered.diff(&mut tree);
        let commands = handle.mailbox.drain_coalesced();
        assert_eq!(commands.presented, Some(false));
        assert_eq!(commands.focused, Some(false));
        let state = tree.state.downcast_ref::<WidgetState>();
        assert!(!state.focused);
        assert!(state.pointer_capture.is_empty());
        assert!(state.touch_capture.is_empty());
        assert!(state.preedit.is_none());
        covered.diff(&mut tree);
        assert_eq!(handle.mailbox.drain_coalesced().presented, None);

        widget.diff(&mut tree);
        assert_eq!(handle.mailbox.drain_coalesced().presented, Some(true));
    }

    #[test]
    fn an_inert_page_stays_shown_but_gives_up_the_keyboard() {
        let handle = BrowserHandle::fixture();
        let widget = BrowserWidget::<()>::new(&handle).model_focused(true);
        let mut tree = Tree::new(&widget as &dyn Widget<(), Theme, Renderer>);
        {
            let state = tree.state.downcast_mut::<WidgetState>();
            state.geometry_presented = true;
            state.last_presented = Some(true);
            state.focused = true;
            state.pointer_capture.insert(Button::Left);
        }
        let mut inert = BrowserWidget::<()>::new(&handle)
            .model_focused(true)
            .inert(true);
        inert.diff(&mut tree);
        let commands = handle.mailbox.drain_coalesced();
        assert_eq!(commands.presented, None, "the page stays shown");
        assert_eq!(commands.focused, Some(false));
        let state = tree.state.downcast_ref::<WidgetState>();
        assert!(!state.focused);
        assert!(state.pointer_capture.is_empty());
    }

    #[test]
    fn dismissing_an_overlay_does_not_reveal_a_clipped_browser() {
        let handle = BrowserHandle::fixture();
        let mut widget = BrowserWidget::<()>::new(&handle).obscured(true);
        let mut tree = Tree::new(&widget as &dyn Widget<(), Theme, Renderer>);
        widget.diff(&mut tree);
        assert_eq!(handle.mailbox.drain_coalesced().presented, Some(false));
        BrowserWidget::<()>::new(&handle).diff(&mut tree);
        assert_eq!(handle.mailbox.drain_coalesced().presented, None);
    }

    #[test]
    fn native_placement_tracks_the_horizontal_camera_offset() {
        let native = native_placement(
            Rectangle::new(Point::new(532.4, 44.0), Size::new(480.0, 600.0)),
            Rectangle::new(Point::new(400.0, 0.0), Size::new(800.0, 700.0)),
            300.4,
            1.25,
            1.0,
        );

        assert_eq!(native.placement.logical_x, 232);
        assert_eq!(native.placement.logical_y, 44);
        assert_eq!(
            native.buffer,
            PhysicalViewport {
                width: 600,
                height: 750,
            }
        );
        assert!(native.presented);
        // Nothing is clipped, so the whole buffer is presented at full size.
        assert_eq!(
            (native.placement.source_x, native.placement.source_y),
            (0, 0)
        );
        assert_eq!(
            (
                native.placement.source_width,
                native.placement.source_height
            ),
            (600, 750)
        );
        assert_eq!(
            (
                native.placement.logical_width,
                native.placement.logical_height
            ),
            (480, 600)
        );
    }

    #[test]
    fn a_partially_clipped_card_is_cropped_rather_than_blanked() {
        let body = Rectangle::new(Point::new(500.0, 44.0), Size::new(480.0, 596.0));

        // One logical pixel eaten on the left by the sidebar. The child moves
        // right by one pixel, presents one pixel less, and skips that pixel
        // column of the buffer - it must stay mapped.
        let clipped_left = native_placement(
            body,
            Rectangle::new(Point::new(501.0, 44.0), Size::new(479.0, 596.0)),
            400.0,
            1.0,
            1.0,
        );
        assert!(clipped_left.presented);
        assert_eq!(clipped_left.buffer, PhysicalViewport::new(480, 596));
        assert_eq!(clipped_left.placement.logical_x, 101);
        assert_eq!(clipped_left.placement.source_x, 1);
        assert_eq!(clipped_left.placement.source_width, 479);
        assert_eq!(clipped_left.placement.logical_width, 479);

        // One pixel eaten on the right by a neighbour: same size, same origin.
        let clipped_right = native_placement(
            body,
            Rectangle::new(Point::new(500.0, 44.0), Size::new(479.0, 596.0)),
            400.0,
            1.0,
            1.0,
        );
        assert!(clipped_right.presented);
        assert_eq!(clipped_right.placement.logical_x, 100);
        assert_eq!(clipped_right.placement.source_x, 0);
        assert_eq!(clipped_right.placement.source_width, 479);

        // One pixel eaten by the header above.
        let clipped_top = native_placement(
            body,
            Rectangle::new(Point::new(500.0, 45.0), Size::new(480.0, 595.0)),
            400.0,
            1.0,
            1.0,
        );
        assert!(clipped_top.presented);
        assert_eq!(clipped_top.placement.logical_y, 45);
        assert_eq!(clipped_top.placement.source_y, 1);
        assert_eq!(clipped_top.placement.source_height, 595);
    }

    #[test]
    fn a_clip_that_scales_maps_logical_overlap_to_buffer_pixels() {
        let native = native_placement(
            Rectangle::new(Point::new(100.0, 100.0), Size::new(400.0, 300.0)),
            // Half the card is cut off on the left and a quarter at the bottom.
            Rectangle::new(Point::new(300.0, 0.0), Size::new(400.0, 325.0)),
            0.0,
            2.0,
            1.0,
        );

        assert!(native.presented);
        assert_eq!(native.buffer, PhysicalViewport::new(800, 600));
        assert_eq!(native.placement.logical_x, 300);
        assert_eq!(native.placement.logical_y, 100);
        assert_eq!(
            (native.placement.source_x, native.placement.source_y),
            (400, 0)
        );
        assert_eq!(
            (
                native.placement.source_width,
                native.placement.source_height
            ),
            (400, 450)
        );
        assert_eq!(
            (
                native.placement.logical_width,
                native.placement.logical_height
            ),
            (200, 225)
        );
    }

    #[test]
    fn interface_scale_converts_clipped_placement_without_rescaling_buffer_coordinates() {
        let native = native_placement(
            Rectangle::new(Point::new(200.0, 40.0), Size::new(400.0, 300.0)),
            Rectangle::new(Point::new(240.0, 50.0), Size::new(320.0, 250.0)),
            100.0,
            1.5 * 1.25,
            1.25,
        );
        assert!(native.presented);
        assert_eq!(native.buffer, PhysicalViewport::new(750, 563));
        assert_eq!(
            native.placement,
            SurfacePlacement {
                logical_x: 175,
                logical_y: 63,
                logical_width: 400,
                logical_height: 313,
                source_x: 75,
                source_y: 19,
                source_width: 600,
                source_height: 469,
                scrolled_by: 125,
                corners: None,
            }
        );
    }

    #[test]
    fn a_page_has_the_corners_it_shares_with_its_pane() {
        let pane = Rectangle::new(Point::new(100.0, 40.0), Size::new(400.0, 300.0));
        let page = Rectangle::new(Point::new(100.0, 80.0), Size::new(400.0, 260.0));
        assert_eq!(pane_corners(page, pane), (true, true));
        // An inspector takes the pane's right side.
        let beside = Rectangle {
            width: 250.0,
            ..page
        };
        assert_eq!(pane_corners(beside, pane), (true, false));
        // Something lies under the page.
        let above = Rectangle {
            height: 200.0,
            ..page
        };
        assert_eq!(pane_corners(above, pane), (false, false));
        // A pane cut off by the strip is round where it is cut.
        let cut = Rectangle::new(Point::new(260.0, 40.0), Size::new(240.0, 300.0));
        assert_eq!(pane_corners(page, cut), (true, true));
        assert_eq!(pane_corners(beside, cut), (true, false));
    }

    #[test]
    fn only_a_card_with_no_overlap_at_all_is_unmapped() {
        let body = Rectangle::new(Point::new(500.0, 44.0), Size::new(480.0, 596.0));

        assert!(native_placement(body, body, 400.0, 1.0, 1.0).presented);
        // Scrolled entirely past the right edge of the workspace viewport.
        assert!(
            !native_placement(
                body,
                Rectangle::new(Point::new(0.0, 0.0), Size::new(500.0, 700.0)),
                400.0,
                1.0,
                1.0,
            )
            .presented
        );
        // Entirely above the viewport.
        assert!(
            !native_placement(
                body,
                Rectangle::new(Point::new(500.0, 640.0), Size::new(480.0, 100.0)),
                400.0,
                1.0,
                1.0,
            )
            .presented
        );
    }

    #[test]
    fn an_unmapped_card_still_produces_a_committable_placement() {
        // The placement of an unmapped card is never committed, but it must not
        // be able to raise a Wayland protocol error if it ever were.
        let native = native_placement(
            Rectangle::new(Point::new(500.0, 44.0), Size::new(480.0, 596.0)),
            Rectangle::new(Point::new(0.0, 0.0), Size::new(10.0, 10.0)),
            400.0,
            1.0,
            1.0,
        );

        assert!(!native.presented);
        assert!(native.placement.logical_width >= 1 && native.placement.logical_height >= 1);
        assert!(native.placement.source_width >= 1 && native.placement.source_height >= 1);
        assert!(native.placement.source_x + native.placement.source_width <= native.buffer.width);
        assert!(native.placement.source_y + native.placement.source_height <= native.buffer.height);
    }
}
