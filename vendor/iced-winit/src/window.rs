mod state;

use state::State;
use winit::dpi::PhysicalPosition;

pub use crate::core::window::{
    AnimationRequest, Event, Id, RedrawRequest, Settings,
};

use crate::conversion;
use crate::drag_resize::yields_to_scroller;
use crate::core::alignment;
use crate::core::input_method;
use crate::core::mouse;
use crate::core::renderer;
use crate::core::text;
use crate::core::theme::{self, Base};
use crate::core::time::Instant;
use crate::frame_pacing::{Cause, FramePacing, Start};
use crate::core::{
    Color, Element, InputMethod, Padding, Point, Rectangle, Size, Text, Vector,
};
use crate::graphics::Compositor;
use crate::program::{self, Program};
use crate::runtime::window::raw_window_handle;

use cursor_icon::CursorIcon;
use winit::dpi::{LogicalPosition, LogicalSize};
use winit::monitor::MonitorHandle;

use std::collections::BTreeMap;
use std::sync::Arc;

/// How long after input is handled a frame asked for may still show its
/// answer, such as a terminal's echo of a key, which comes back from the
/// daemon.
const INPUT_REPLY_WAIT: std::time::Duration =
    std::time::Duration::from_millis(100);

pub(crate) type ViewFn<M, T, R> = Arc<
    Box<dyn Fn() -> Option<Element<'static, M, T, R>> + Send + Sync + 'static>,
>;

pub struct WindowManager<P, C>
where
    P: Program,
    C: Compositor<Renderer = P::Renderer>,
    P::Theme: theme::Base,
{
    pub(crate) aliases: BTreeMap<winit::window::WindowId, Id>,
    entries: BTreeMap<Id, Window<P, C>>,
}

impl<P, C> WindowManager<P, C>
where
    P: Program,
    C: Compositor<Renderer = P::Renderer>,
    P::Theme: theme::Base,
{
    pub fn new() -> Self {
        Self {
            aliases: BTreeMap::new(),
            entries: BTreeMap::new(),
        }
    }

    pub fn insert(
        &mut self,
        id: Id,
        window: Arc<dyn winit::window::Window>,
        program: &program::Instance<P>,
        compositor: &mut C,
        exit_on_close_request: bool,
        system_theme: theme::Mode,
        resize_border: u32,
    ) -> &mut Window<P, C> {
        let state = State::new(program, id, system_theme, window.as_ref());
        let surface_size = state.physical_size();
        let surface_version = state.surface_version();
        let surface = compositor.create_surface(
            window.clone(),
            surface_size.width,
            surface_size.height,
        );
        let renderer = compositor.create_renderer();
        let frame_pacing = FramePacing::new(&window, compositor);

        self.aliases.retain(|w, i| *w != window.id() && *i != id);
        let _ = self.aliases.insert(window.id(), id);

        self.entries.retain(|old, _| id != *old);
        let _ = self.entries.insert(
            id,
            Window {
                drag_resize_window_func: super::drag_resize::event_func(
                    window.as_ref(),
                    f64::from(resize_border),
                ),
                frame_pacing,
                raw: window,
                #[cfg(wayland_platform)]
                keyboard_layout: None,
                state,
                exit_on_close_request,
                surface: Some(surface),
                surface_version,
                renderer,
                mouse_interaction: mouse::Interaction::None,
                redraw_at: None,
                needs_draw: true,
                animation: AnimationRequest::None,
                animation_at: None,
                frame_at: None,
                preedit: None,
                ime_state: None,
                #[cfg(target_os = "macos")]
                option_is_alt: false,
                dnd_rectangles_cache: crate::dnd_cache::DndRectanglesCache::new(),
                viewport_version: 0,
                redraw_requested: false,
                pending: Cause::Content,
                replies: None,
                awaits_reply: false,
                pointer_buttons: 0,
                resize_enabled: false,
                visibility: crate::visibility::Visibility::default(),
                maximize_when_shown: false,
                restored_fullscreen: crate::visibility::X11RestoredFullscreen::None,
                on_resize_border: false,
                resize_cursor: CursorIcon::Default,
                cursor_stale: false,
            },
        );

        self.entries
            .get_mut(&id)
            .expect("Get window that was just inserted")
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn is_idle(&self) -> bool {
        self.entries.values().all(|window| {
            window.next_redraw().is_none() && !window.resize_enabled
        })
    }

    pub fn redraw_at(&self) -> Option<Instant> {
        self.entries
            .values()
            .filter_map(Window::next_redraw)
            .min()
    }

    /// Requests the redraws and animation frames that are due at `now`.
    pub fn request_due_redraws(&mut self, now: Instant) {
        for window in self.entries.values_mut() {
            window.request_due_redraw(now);
        }
    }

    /// Notes that every window's input has been handled.
    pub fn input_handled(&mut self) {
        for window in self.entries.values_mut() {
            window.input_handled();
        }
    }

    pub fn first(&self) -> Option<&Window<P, C>> {
        self.entries.first_key_value().map(|(_id, window)| window)
    }

    pub fn iter_mut(
        &mut self,
    ) -> impl Iterator<Item = (Id, &mut Window<P, C>)> {
        self.entries.iter_mut().map(|(k, v)| (*k, v))
    }

    pub fn get(&self, id: Id) -> Option<&Window<P, C>> {
        self.entries.get(&id)
    }

    pub fn get_mut(&mut self, id: Id) -> Option<&mut Window<P, C>> {
        self.entries.get_mut(&id)
    }

    pub fn ids(&self) -> impl Iterator<Item = Id> + '_ {
        self.entries.keys().cloned()
    }

    pub fn get_mut_alias(
        &mut self,
        id: winit::window::WindowId,
    ) -> Option<(Id, &mut Window<P, C>)> {
        let id = self.aliases.get(&id).copied()?;

        Some((id, self.get_mut(id)?))
    }

    pub fn last_monitor(&self) -> Option<MonitorHandle> {
        self.entries.values().last()?.raw.current_monitor()
    }

    pub fn remove(&mut self, id: Id) -> Option<Window<P, C>> {
        let window = self.entries.remove(&id)?;
        let _ = self.aliases.remove(&window.raw.id());

        Some(window)
    }
}

impl<P, C> Default for WindowManager<P, C>
where
    P: Program,
    C: Compositor<Renderer = P::Renderer>,
    P::Theme: theme::Base,
{
    fn default() -> Self {
        Self::new()
    }
}

pub struct Window<P, C>
where
    P: Program,
    C: Compositor<Renderer = P::Renderer>,
    P::Theme: theme::Base,
{
    /// How every-frame animations wait for the display. Declared before
    /// `raw` so that a display link is invalidated while its view exists.
    frame_pacing: FramePacing,
    pub raw: Arc<dyn winit::window::Window>,
    #[cfg(wayland_platform)]
    pub(crate) keyboard_layout: Option<winit_wayland::KeyboardLayout>,
    pub state: State<P>,
    pub viewport_version: u64,
    pub drag_resize_window_func: Option<
        Box<
            dyn FnMut(
                &dyn winit::window::Window,
                &winit::event::WindowEvent,
                bool,
            ) -> super::drag_resize::Border,
        >,
    >,
    /// Whether the pointer is on the resize border, which shows its own
    /// cursor rather than the widgets'. A border that goes away under a
    /// still pointer, as the window is maximized, is left at the pointer's
    /// next motion.
    on_resize_border: bool,
    /// The cursor of the part of the border the pointer was last on.
    resize_cursor: CursorIcon,
    /// Whether the cursor shown is not the widgets' last, as after the
    /// pointer leaves the resize border.
    cursor_stale: bool,
    pub dnd_rectangles_cache: crate::dnd_cache::DndRectanglesCache,
    pub exit_on_close_request: bool,
    pub mouse_interaction: mouse::Interaction,
    /// `None` while its graphics device is being replaced.
    pub surface: Option<C::Surface>,
    pub surface_version: u64,
    pub renderer: P::Renderer,
    pub redraw_at: Option<Instant>,
    /// Whether the next frame must draw the window's widgets, because a
    /// widget or the shell asked for it, rather than only present the
    /// renderer's retained drawing again for an animation.
    pub needs_draw: bool,
    /// The animation frames the widgets asked for when the window was last
    /// drawn.
    pub animation: AnimationRequest,
    animation_at: Option<Instant>,
    /// When a frame the display's pacing holds back is due.
    frame_at: Option<Instant>,
    preedit: Option<Preedit<P::Renderer>>,
    ime_state: Option<(Rectangle, input_method::Purpose)>,
    /// Whether winit takes Option for Alt, and not for a part of the text.
    #[cfg(target_os = "macos")]
    option_is_alt: bool,
    pub(crate) redraw_requested: bool,
    /// The input the window received that has not been handled yet, which a
    /// frame requested meanwhile shows; `Content` without any.
    pending: Cause,
    /// Until when, and for how many more frames, a frame asked for may show
    /// the answer to handled input.
    replies: Option<(Instant, u8)>,
    /// Whether the input not yet handled may be answered later, as a key is
    /// by a terminal's echo.
    awaits_reply: bool,
    /// How many pointer buttons are held, so that a drag counts as motion.
    pointer_buttons: u8,
    pub resize_enabled: bool,
    /// Whether the platform reports that the window can be seen, and whether
    /// it has presented, which together decide whether it draws a frame.
    pub visibility: crate::visibility::Visibility,
    /// Whether a withheld window asks for being maximized again once it is
    /// shown.
    pub maximize_when_shown: bool,
    /// Saved outer position of an X11 window that opened full screen, to
    /// restore once its first full screen ends.
    pub(crate) restored_fullscreen: crate::visibility::X11RestoredFullscreen,
}

impl<P, C> Window<P, C>
where
    P: Program,
    C: Compositor<Renderer = P::Renderer>,
    P::Theme: theme::Base,
{
    pub fn position(&self) -> Option<Point> {
        self.raw
            .outer_position()
            .ok()
            .map(|position: PhysicalPosition<i32>| {
                position.to_logical(self.raw.scale_factor())
            })
            .map(|position: LogicalPosition<f32>| Point {
                x: position.x as f32,
                y: position.y as f32,
            })
    }

    pub fn logical_size(&self) -> Size {
        self.state.logical_size()
    }

    /// Goes on with `compositor`, which replaces one whose device was lost.
    /// The next frame draws the window in full.
    pub(crate) fn replace_graphics(&mut self, compositor: &mut C) {
        crate::recovery::discard(self.surface.take());
        crate::recovery::discard(std::mem::replace(
            &mut self.renderer,
            compositor.create_renderer(),
        ));

        let size = self.state.physical_size();
        self.surface = Some(compositor.create_surface(
            self.raw.clone(),
            size.width,
            size.height,
        ));
        self.frame_pacing = FramePacing::new(&self.raw, compositor);
        self.needs_draw = true;
    }

    pub fn request_redraw(&mut self, redraw_request: RedrawRequest) {
        if self.visibility.skips_frames() {
            if !matches!(redraw_request, RedrawRequest::Wait) {
                self.needs_draw = true;
            }
            self.redraw_at = None;
            self.redraw_requested = false;
            return;
        }
        match redraw_request {
            RedrawRequest::NextFrame => {
                self.needs_draw = true;

                if !self.redraw_requested {
                    self.redraw_requested = self.ask_for_frame(self.cause());
                }
                self.redraw_at = None;
            }
            RedrawRequest::At(at) => {
                self.redraw_at = Some(at);
                self.redraw_requested = false;
            }
            RedrawRequest::Wait => {}
        }
    }

    /// Drops pending timed redraws and animation deadlines when the window
    /// enters a hidden or occluded state, marking it as needing a full draw
    /// once it becomes visible again.
    pub fn pause_for_visibility(&mut self) {
        self.needs_draw = true;
        self.redraw_at = None;
        self.animation_at = None;
        self.frame_at = None;
        self.redraw_requested = false;
    }

    /// Requests a frame that draws the window's widgets.
    pub fn request_draw(&mut self) {
        self.needs_draw = true;
        self.request_frame();
    }

    /// Requests a frame. It starts at once if it is the first since the
    /// display's last refresh, or the first for input; otherwise at the next
    /// refresh. See `frame_pacing`.
    pub fn request_frame(&mut self) {
        let _ = self.ask_for_frame(self.cause());
    }

    /// Why a frame asked for now is wanted: for input or its answer shortly
    /// after a key, IME text or a click, otherwise for input until it is
    /// handled.
    fn cause(&self) -> Cause {
        if self
            .replies
            .is_some_and(|(until, _)| Instant::now() < until)
        {
            Cause::Answer
        } else {
            self.pending
        }
    }

    /// Requests a frame for `cause`, and returns whether it starts at once.
    /// Otherwise it is due at the display's next refresh.
    fn ask_for_frame(&mut self, cause: Cause) -> bool {
        if self.visibility.skips_frames() {
            self.needs_draw = true;
            return false;
        }
        match self.frame_pacing.request_frame(
            self.raw.as_ref(),
            Instant::now(),
            cause,
        ) {
            Start::Now => true,
            Start::Held => false,
            Start::At(due) => {
                self.frame_at =
                    Some(self.frame_at.map_or(due, |at| at.min(due)));
                false
            }
        }
    }

    /// Notes a window event, so that a frame asked for until it has been
    /// handled counts as one for it: for input, such as a key or a click, or
    /// for motion, such as a scroll, a drag or a resize. Hovering, moving the
    /// window and focus changes are neither: their frames keep the display's
    /// pace. A key, IME text or a click may also be answered later; motion is
    /// answered in its own frame. Releasing a key is not input.
    pub fn note_event(&mut self, event: &winit::event::WindowEvent) {
        use winit::event::{ElementState, WindowEvent};

        let cause = match event {
            WindowEvent::PointerButton { state, .. } => {
                self.pointer_buttons = match state {
                    ElementState::Pressed => {
                        self.awaits_reply = true;
                        self.pointer_buttons.saturating_add(1)
                    }
                    ElementState::Released => {
                        self.pointer_buttons.saturating_sub(1)
                    }
                };
                Cause::Input
            }
            // A mouse leaving the window mid-drag still holds its button,
            // but a touch that leaves has been cancelled.
            WindowEvent::Focused(false)
            | WindowEvent::PointerLeft {
                kind: winit::event::PointerKind::Touch(_),
                ..
            } => {
                self.pointer_buttons = 0;
                Cause::Content
            }
            // A key's release rarely changes what is shown.
            WindowEvent::KeyboardInput { event, .. }
                if event.state == ElementState::Released =>
            {
                Cause::Content
            }
            WindowEvent::KeyboardInput { .. } | WindowEvent::Ime(_) => {
                self.awaits_reply = true;
                Cause::Input
            }
            WindowEvent::DragDropped { .. }
            | WindowEvent::DoubleTapGesture { .. } => Cause::Input,
            WindowEvent::PointerMoved { .. }
            | WindowEvent::DragMoved { .. }
                if self.pointer_buttons > 0 =>
            {
                Cause::Motion
            }
            WindowEvent::MouseWheel { .. }
            | WindowEvent::PinchGesture { .. }
            | WindowEvent::PanGesture { .. }
            | WindowEvent::RotationGesture { .. }
            | WindowEvent::SurfaceResized(_)
            | WindowEvent::ScaleFactorChanged { .. } => Cause::Motion,
            _ => Cause::Content,
        };
        self.pending = self.pending.max(cause);
    }

    /// Notes that the window's input has been handled, and any frame it
    /// needs requested.
    ///
    /// After a key, IME text or a click, the next two frames for it may
    /// show its answer, if they start soon: the input's own frame, and one
    /// after it for an answer that arrives later, such as a terminal's echo
    /// of a key.
    pub fn input_handled(&mut self) {
        self.pending = Cause::Content;
        if std::mem::take(&mut self.awaits_reply) {
            self.replies = Some((Instant::now() + INPUT_REPLY_WAIT, 2));
        }
    }

    /// When the next timed redraw or animation frame is due, if any.
    pub fn next_redraw(&self) -> Option<Instant> {
        [self.redraw_at, self.animation_at, self.frame_at]
            .into_iter()
            .flatten()
            .min()
    }

    /// Requests the frame for a timed redraw or animation frame that is due
    /// at `now`. A widget's timed redraw draws the window; an animation frame
    /// may only present it again.
    pub fn request_due_redraw(&mut self, now: Instant) {
        if self.redraw_at.is_some_and(|at| at <= now) {
            self.redraw_at = None;
            self.request_draw();
        }

        if self.animation_at.is_some_and(|at| at <= now) {
            self.animation_at = None;
            self.request_frame();
        }

        // The refresh this frame waited for.
        if self.frame_at.is_some_and(|at| at <= now) {
            self.frame_at = None;
            self.raw.request_redraw();
            self.redraw_requested = true;
        }
    }

    /// Asks for the next frame of the window's animation, if it has one,
    /// after a frame presented at `now`.
    pub fn schedule_animation(&mut self, now: Instant) {
        if self.visibility.skips_frames() {
            self.animation_at = None;
            return;
        }
        match self.animation {
            AnimationRequest::EveryFrame => {
                // At the display's next refresh. See `frame_pacing`.
                self.animation_at = None;
                let _ = self.ask_for_frame(Cause::Content);
            }
            AnimationRequest::Every(interval) => {
                self.animation_at = Some(now + interval);
            }
            AnimationRequest::None => {
                self.animation_at = None;
            }
        }
    }

    /// Notes that the window may be on another display, whose refresh rate
    /// paces its animations.
    pub fn display_may_have_changed(&mut self) {
        self.frame_pacing.display_may_have_changed();
    }

    /// Notes that a frame has started, which satisfies a frame still waiting
    /// for the display.
    pub fn frame_started(&mut self) {
        self.frame_at = None;
        // An animation's frame, or one the grid held, leaves the answer its
        // frame; any other frame asked for meanwhile may show it.
        if self.frame_pacing.frame_started(self.raw.as_ref(), Instant::now())
            > Cause::Content
        {
            self.replies = self.replies.and_then(|(until, frames)| {
                Some((until, frames.checked_sub(1).filter(|&left| left > 0)?))
            });
        }
    }

    pub fn request_input_method(&mut self, input_method: InputMethod) {
        match input_method {
            InputMethod::Disabled => {
                self.disable_ime();
            }
            InputMethod::Enabled {
                cursor,
                purpose,
                preedit,
            } => {
                self.enable_ime(cursor, purpose);

                if let Some(preedit) = preedit {
                    if preedit.content.is_empty() {
                        self.preedit = None;
                    } else {
                        let mut overlay =
                            self.preedit.take().unwrap_or_else(Preedit::new);

                        let mut background_color =
                            self.state.background_color();
                        if background_color.a < 1.0 {
                            let style = self.state.theme().base();
                            background_color = style.background_color;
                        }
                        overlay.update(
                            cursor,
                            &preedit,
                            background_color,
                            &self.renderer,
                        );

                        self.preedit = Some(overlay);
                    }
                } else {
                    self.preedit = None;
                }
            }
        }
    }

    pub fn update_mouse(&mut self, interaction: mouse::Interaction) {
        if self.on_resize_border {
            // The border's cursor shows until the pointer leaves it, or
            // comes onto a scroller, whose press its edges let through; the
            // widgets' is shown then.
            let held = interaction == mouse::Interaction::Scroller;
            if held != (self.mouse_interaction == mouse::Interaction::Scroller)
            {
                let cursor = if held && yields_to_scroller(self.resize_cursor)
                {
                    CursorIcon::Default
                } else {
                    self.resize_cursor
                };
                self.raw.set_cursor(cursor.into());
            }
            self.mouse_interaction = interaction;
            return;
        }
        let stale = std::mem::take(&mut self.cursor_stale);
        if stale || interaction != self.mouse_interaction {
            if let Some(icon) = conversion::mouse_interaction(interaction) {
                self.raw.set_cursor(icon.into());

                if stale || self.mouse_interaction == mouse::Interaction::Hidden
                {
                    self.raw.set_cursor_visible(true);
                }
            } else {
                self.raw.set_cursor_visible(false);
            }

            self.mouse_interaction = interaction;
        }
    }

    /// Notes that the pointer moved onto the resize border, whose cursor
    /// there is `on`, or off it.
    pub fn cross_resize_border(&mut self, on: Option<CursorIcon>) {
        self.on_resize_border = on.is_some();
        self.cursor_stale |= on.is_none();
        if let Some(cursor) = on {
            self.resize_cursor = cursor;
            // Still over the scroller it was over, along the border.
            if self.mouse_interaction == mouse::Interaction::Scroller
                && yields_to_scroller(cursor)
            {
                self.raw.set_cursor(CursorIcon::Default.into());
            }
        }
    }

    pub fn draw_preedit(&mut self) {
        if let Some(preedit) = &self.preedit {
            let mut text_color = self.state.text_color();
            let mut background_color = self.state.background_color();
            if background_color.a < 1.0 {
                let style = self.state.theme().base();
                text_color = style.text_color;
                background_color = style.background_color;
            }
            preedit.draw(
                &mut self.renderer,
                text_color,
                background_color,
                &Rectangle::new(
                    Point::ORIGIN,
                    self.state.viewport().logical_size(),
                ),
            );
        }
    }

    fn enable_ime(
        &mut self,
        cursor: Rectangle,
        purpose: input_method::Purpose,
    ) {
        if self.ime_state.is_none() {
            self.raw.set_ime_allowed(true);
        }

        if self.ime_state != Some((cursor, purpose)) {
            self.raw.set_ime_cursor_area(
                LogicalPosition::new(cursor.x, cursor.y).into(),
                LogicalSize::new(cursor.width, cursor.height).into(),
            );
            self.raw.set_ime_purpose(conversion::ime_purpose(purpose));

            self.ime_state = Some((cursor, purpose));
            #[cfg(target_os = "macos")]
            self.follow_option_key();
        }
    }

    fn disable_ime(&mut self) {
        if self.ime_state.is_some() {
            self.raw.set_ime_allowed(false);
            self.ime_state = None;
            #[cfg(target_os = "macos")]
            self.follow_option_key();
        }

        self.preedit = None;
    }

    /// Has winit take Option for Alt while a terminal has the keyboard and
    /// the layout makes it Alt there. A key then reports the text it types
    /// without Option, and Option+E starts no accent. Everywhere else in the
    /// window Option types its character.
    #[cfg(target_os = "macos")]
    pub(crate) fn follow_option_key(&mut self) {
        use winit::platform::macos::{OptionAsAlt, WindowExtMacOS};

        let is_alt = crate::option_key::is_alt()
            && matches!(
                self.ime_state,
                Some((_, input_method::Purpose::Terminal))
            );
        if is_alt != self.option_is_alt {
            self.option_is_alt = is_alt;
            self.raw.set_option_as_alt(if is_alt {
                OptionAsAlt::Both
            } else {
                OptionAsAlt::None
            });
        }
    }
}

impl<P, C> raw_window_handle::HasWindowHandle for Window<P, C>
where
    P: Program,
    C: Compositor<Renderer = P::Renderer>,
{
    fn window_handle(
        &self,
    ) -> Result<
        raw_window_handle::WindowHandle<'_>,
        raw_window_handle::HandleError,
    > {
        self.raw.window_handle()
    }
}

impl<P, C> raw_window_handle::HasDisplayHandle for Window<P, C>
where
    P: Program,
    C: Compositor<Renderer = P::Renderer>,
{
    fn display_handle(
        &self,
    ) -> Result<
        raw_window_handle::DisplayHandle<'_>,
        raw_window_handle::HandleError,
    > {
        self.raw.display_handle()
    }
}

struct Preedit<Renderer>
where
    Renderer: text::Renderer,
{
    position: Point,
    content: Renderer::Paragraph,
    spans: Vec<text::Span<'static, (), Renderer::Font>>,
}

impl<Renderer> Preedit<Renderer>
where
    Renderer: text::Renderer,
{
    fn new() -> Self {
        Self {
            position: Point::ORIGIN,
            spans: Vec::new(),
            content: Renderer::Paragraph::default(),
        }
    }

    fn update(
        &mut self,
        cursor: Rectangle,
        preedit: &input_method::Preedit,
        background: Color,
        renderer: &Renderer,
    ) {
        self.position = cursor.position() + Vector::new(0.0, cursor.height);

        let background = Color {
            a: 1.0,
            ..background
        };

        let spans = match &preedit.selection {
            Some(selection) => {
                vec![
                    text::Span::new(&preedit.content[..selection.start]),
                    text::Span::new(if selection.start == selection.end {
                        "\u{200A}"
                    } else {
                        &preedit.content[selection.start..selection.end]
                    })
                    .color(background),
                    text::Span::new(&preedit.content[selection.end..]),
                ]
            }
            _ => vec![text::Span::new(&preedit.content)],
        };

        if spans != self.spans.as_slice() {
            use text::Paragraph as _;

            self.content = Renderer::Paragraph::with_spans(Text {
                content: &spans,
                bounds: Size::INFINITE,
                size: preedit
                    .text_size
                    .unwrap_or_else(|| renderer.default_size()),
                line_height: text::LineHeight::default(),
                font: renderer.default_font(),
                align_x: text::Alignment::Default,
                align_y: alignment::Vertical::Top,
                shaping: text::Shaping::Advanced,
                wrapping: text::Wrapping::None,
                ellipsize: text::Ellipsize::default(),
            });

            self.spans.clear();
            self.spans
                .extend(spans.into_iter().map(text::Span::to_static));
        }
    }

    fn draw(
        &self,
        renderer: &mut Renderer,
        color: Color,
        background: Color,
        viewport: &Rectangle,
    ) {
        use text::Paragraph as _;

        if self.content.min_width() < 1.0 {
            return;
        }

        let mut bounds = Rectangle::new(
            self.position - Vector::new(0.0, self.content.min_height()),
            self.content.min_bounds(),
        );

        bounds.x = bounds
            .x
            .max(viewport.x)
            .min(viewport.x + viewport.width - bounds.width);

        bounds.y = bounds
            .y
            .max(viewport.y)
            .min(viewport.y + viewport.height - bounds.height);

        renderer.with_layer(bounds, |renderer| {
            let background = Color {
                a: 1.0,
                ..background
            };

            renderer.fill_quad(
                renderer::Quad {
                    bounds,
                    ..Default::default()
                },
                background,
            );

            renderer.fill_paragraph(
                &self.content,
                bounds.position(),
                color,
                bounds,
            );

            const UNDERLINE: f32 = 2.0;

            renderer.fill_quad(
                renderer::Quad {
                    bounds: bounds.shrink(Padding {
                        top: bounds.height - UNDERLINE,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                color,
            );

            for span_bounds in self.content.span_bounds(1) {
                renderer.fill_quad(
                    renderer::Quad {
                        bounds: span_bounds
                            + (bounds.position() - Point::ORIGIN),
                        ..Default::default()
                    },
                    color,
                );
            }
        });
    }
}
