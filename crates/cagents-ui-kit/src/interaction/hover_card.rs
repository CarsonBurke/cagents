//! A card that opens over part of a widget, such as one link among a
//! paragraph's words, and holds controls.
//!
//! A tooltip says something and goes as soon as the pointer leaves its
//! control, so nothing on it can be pressed. A hover card is for what the
//! reader may want to act on: it opens once the pointer has rested on the part
//! a little longer than a tooltip waits, and stays while the pointer is on
//! the part or on the card. Crossing the gap between them, or briefly
//! overshooting the card's edge, does not close it: it closes only once the
//! pointer has been away from both for [`LEAVE_GRACE`]. Escape closes it, as
//! it would any layer above the window, and it stays closed while the pointer
//! stays on the part. The card takes the presses and wheel turns over it, so
//! nothing beneath it, such as the text it explains, reacts to them.
//!
//! The owner, the widget whose part it is, keeps the card in its state while
//! the pointer is on the part: it tells the card when the pointer leaves the
//! part and when it returns, asks for frames until [`HoverCard::wakes_at`],
//! and drops the card once [`HoverCard::closes`] says so. The card's overlay
//! tells it when the pointer is on it.
//!
//! A key can open the card too ([`HoverCard::opened_by_key`]). It then opens at
//! once and takes the keyboard: Tab goes around its controls, Space presses
//! one as Enter does, and Escape hands the keyboard back to the part
//! ([`HoverCard::returns_focus`]). It stays wherever the pointer is, and
//! closes once the keyboard goes elsewhere. A card the pointer opened offers
//! its controls to the pointer alone: it goes when the pointer does, and would
//! take the keyboard with it.

use std::time::Duration;

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, layout, overlay, renderer,
    widget::{Id, Operation, Tree, operation},
};
use cosmic::iced::keyboard::{self, key::Named};
use cosmic::iced::{Event, Point, Rectangle, Size, Vector, mouse, time::Instant, window};
use cosmic::{Element, Renderer, Theme};

use crate::design::space;

/// How long the pointer rests on the part before its card opens: longer than
/// a tooltip waits, so reading across a paragraph of links opens nothing.
pub const OPEN_DELAY: Duration = Duration::from_millis(450);
/// How long the pointer may be off both the part and its card before the card
/// closes: long enough to cross the gap, or to overshoot the card's edge.
pub const LEAVE_GRACE: Duration = Duration::from_millis(300);
/// The gap between the part and its card: enough clearance that the card
/// never touches the hovered line, short enough to cross comfortably within
/// [`LEAVE_GRACE`].
const GAP: f32 = space::S;
/// The least room the card keeps from the window's edges.
const MARGIN: f32 = space::S;

/// An open or opening hover card, with the content it shows once open.
pub struct HoverCard<Message> {
    hovered: Instant,
    content: Option<(Element<'static, Message>, Tree)>,
    /// Whether the pointer is on the card, as its overlay last saw.
    on_card: bool,
    /// When the pointer left the part and the card, while it is away.
    left_at: Option<Instant>,
    /// Escape closed it, or the keyboard left it.
    dismissed: bool,
    /// A key opened it, so it holds the keyboard.
    keyed: bool,
    /// Its first control has yet to take the keyboard.
    settling: bool,
    /// One of its controls has had the keyboard.
    seated: bool,
    /// Escape closed it, so its part takes the keyboard back.
    returns_focus: bool,
    /// Where a card a key opened was last laid out, in the window.
    placed: Option<layout::Node>,
}

impl<Message: 'static> HoverCard<Message> {
    /// A card for a part the pointer came to rest on at `hovered`.
    pub fn new(hovered: Instant) -> Self {
        Self {
            hovered,
            content: None,
            on_card: false,
            left_at: None,
            dismissed: false,
            keyed: false,
            settling: false,
            seated: false,
            returns_focus: false,
            placed: None,
        }
    }

    /// A card a key opened at `now`, whose first control takes the keyboard.
    pub fn opened_by_key(now: Instant) -> Self {
        Self {
            keyed: true,
            settling: true,
            ..Self::new(now)
        }
    }

    /// Whether a key opened it.
    pub fn is_keyed(&self) -> bool {
        self.keyed
    }

    /// Whether the part takes the keyboard back from the closed card.
    pub fn returns_focus(&self) -> bool {
        self.returns_focus
    }

    /// When the card opens.
    pub fn opens_at(&self) -> Instant {
        self.hovered + OPEN_DELAY
    }

    pub fn is_open(&self, now: Instant) -> bool {
        self.keyed || now >= self.opens_at()
    }

    /// Shows `content`, in place of what it showed, keeping the state of the
    /// controls the two share.
    pub fn show(&mut self, mut content: Element<'static, Message>) {
        if self.keyed {
            content = super::space_presses(super::form_focus_scope(content));
        }
        match &mut self.content {
            Some((shown, tree)) => {
                tree.diff(content.as_widget_mut());
                *shown = content;
            }
            None => {
                let tree = Tree::new(content.as_widget());
                self.content = Some((content, tree));
            }
        }
    }

    pub fn has_content(&self) -> bool {
        self.content.is_some()
    }

    /// Whether Escape closed it, or the keyboard leaving it did.
    pub fn is_dismissed(&self) -> bool {
        self.dismissed
    }

    /// Whether the pointer is on the card, which a press there must not
    /// close.
    pub fn holds_pointer(&self) -> bool {
        self.on_card
    }

    /// The pointer is off the part at `now`.
    pub fn pointer_left(&mut self, now: Instant) {
        if !self.on_card {
            self.left_at.get_or_insert(now);
        }
    }

    /// The pointer is back on the part.
    pub fn pointer_returned(&mut self) {
        self.left_at = None;
    }

    /// When the card closes unless the pointer comes back: at once for one
    /// that had not opened yet. The pointer closes no card a key opened.
    fn closes_at(&self) -> Option<Instant> {
        if self.keyed {
            return None;
        }
        let left = self.left_at.filter(|_| !self.on_card)?;
        Some(if left < self.opens_at() {
            left
        } else {
            left + LEAVE_GRACE
        })
    }

    /// Whether the card is done at `now`.
    pub fn closes(&self, now: Instant) -> bool {
        self.dismissed || self.closes_at().is_some_and(|at| now >= at)
    }

    /// When the owner next needs a frame to open or close the card.
    pub fn wakes_at(&self, now: Instant) -> Option<Instant> {
        if !self.is_open(now) {
            return Some(self.opens_at());
        }
        self.closes_at().filter(|at| *at > now)
    }

    /// The card beside `anchor`, the part's bounds in the overlay's frame,
    /// once it is open and shows something.
    pub fn overlay(
        &mut self,
        anchor: Rectangle,
        now: Instant,
    ) -> Option<overlay::Element<'_, Message, Theme, Renderer>> {
        if !self.is_open(now) || self.dismissed {
            return None;
        }
        let (content, tree) = self.content.as_mut()?;
        Some(overlay::Element::new(Box::new(CardOverlay {
            content,
            tree,
            anchor,
            on_card: &mut self.on_card,
            left_at: &mut self.left_at,
            dismissed: &mut self.dismissed,
            keyed: self.keyed,
            settling: &mut self.settling,
            seated: &mut self.seated,
            returns_focus: &mut self.returns_focus,
            placed: &mut self.placed,
        })))
    }

    /// The accessible nodes of a card a key opened. An overlay is left out of
    /// the window's accessible tree, so the part offers them beside its own:
    /// `offset` is how far the window's frame is from the part's.
    pub fn a11y_nodes(
        &self,
        offset: Vector,
        cursor: mouse::Cursor,
    ) -> Option<iced_accessibility::A11yTree> {
        if !self.keyed || self.dismissed {
            return None;
        }
        let (content, tree) = self.content.as_ref()?;
        let placed = self.placed.as_ref()?;
        let mut nodes = content
            .as_widget()
            .a11y_nodes(Layout::new(placed), tree, cursor);
        let (dx, dy) = (f64::from(offset.x), f64::from(offset.y));
        let reframe = |node: &mut iced_accessibility::A11yNode| {
            let node = node.node_mut();
            if let Some(bounds) = node.bounds() {
                node.set_bounds(iced_accessibility::accesskit::Rect::new(
                    bounds.x0 - dx,
                    bounds.y0 - dy,
                    bounds.x1 - dx,
                    bounds.y1 - dy,
                ));
            }
        };
        nodes.root_mut().iter_mut().for_each(reframe);
        nodes.children_mut().iter_mut().for_each(reframe);
        Some(nodes)
    }
}

/// Where a card of `size` goes beside `anchor` in `bounds`: above it by
/// default so the hovered line and the prose continuing beneath it stay
/// visible, flipping beneath it when there is no room above, or to its side
/// when neither vertical side fits, and never past the window's margin.
pub fn place_for_anchor(anchor: Rectangle, size: Size, bounds: Size) -> Point {
    let max_x = (bounds.width - size.width - MARGIN).max(MARGIN);
    let max_y = (bounds.height - size.height - MARGIN).max(MARGIN);
    let clamp_x = |x: f32| x.clamp(MARGIN, max_x);
    let clamp_y = |y: f32| y.clamp(MARGIN, max_y);

    let above = anchor.y - GAP - size.height;
    let below = anchor.y + anchor.height + GAP;
    let fits_above = above >= MARGIN && above <= max_y;
    let fits_below = below >= MARGIN && below <= max_y;

    if fits_above {
        return Point::new(clamp_x(anchor.x), above);
    }
    if fits_below {
        return Point::new(clamp_x(anchor.x), below);
    }

    // Neither vertical side has room for the full card: place beside the
    // anchor when the viewport is wide enough, rather than clamping back over
    // the hovered line.
    let right = anchor.x + anchor.width + GAP;
    if right + size.width <= bounds.width - MARGIN {
        return Point::new(right, clamp_y(anchor.y));
    }
    let left = anchor.x - GAP - size.width;
    if left >= MARGIN {
        return Point::new(left, clamp_y(anchor.y));
    }

    // Too tight in both axes to avoid overlap completely: take the vertical
    // side with more room.
    let space_above = (anchor.y - MARGIN).max(0.0);
    let space_below = (bounds.height - MARGIN - (anchor.y + anchor.height)).max(0.0);
    let y = if space_above >= space_below {
        above
    } else {
        below
    };
    Point::new(clamp_x(anchor.x), clamp_y(y))
}

/// Runs an operation over a card the pointer opened without offering it the
/// card's controls, so neither Tab nor a request for focus lands on one.
struct Withheld<'a>(&'a mut dyn Operation);

impl Operation for Withheld<'_> {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        self.0
            .traverse(&mut |operation| operate(&mut Withheld(operation)));
    }
    fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
        self.0.container(id, bounds);
    }
    fn scrollable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        content_bounds: Rectangle,
        translation: Vector,
        state: &mut dyn operation::Scrollable,
    ) {
        self.0
            .scrollable(id, bounds, content_bounds, translation, state);
    }
    fn text(&mut self, id: Option<&Id>, bounds: Rectangle, text: &str) {
        self.0.text(id, bounds, text);
    }
    fn custom(&mut self, id: Option<&Id>, bounds: Rectangle, state: &mut dyn std::any::Any) {
        self.0.custom(id, bounds, state);
    }
}

struct CardOverlay<'a, Message> {
    content: &'a mut Element<'static, Message>,
    tree: &'a mut Tree,
    anchor: Rectangle,
    on_card: &'a mut bool,
    left_at: &'a mut Option<Instant>,
    dismissed: &'a mut bool,
    keyed: bool,
    settling: &'a mut bool,
    seated: &'a mut bool,
    returns_focus: &'a mut bool,
    placed: &'a mut Option<layout::Node>,
}

impl<Message> overlay::Overlay<Message, Theme, Renderer> for CardOverlay<'_, Message> {
    fn layout(&mut self, renderer: &Renderer, bounds: Size) -> layout::Node {
        let room = Size::new(
            (bounds.width - 2.0 * MARGIN).max(0.0),
            (bounds.height - 2.0 * MARGIN).max(0.0),
        );
        let node = self.content.as_widget_mut().layout(
            self.tree,
            renderer,
            &layout::Limits::new(Size::ZERO, room),
        );
        let at = place_for_anchor(self.anchor, node.size(), bounds);
        let node = node.move_to(at);
        if self.keyed {
            if std::mem::take(self.settling) {
                let mut first = super::FocusNth {
                    target: 0,
                    index: 0,
                };
                self.content.as_widget_mut().operate(
                    self.tree,
                    Layout::new(&node),
                    renderer,
                    &mut first,
                );
                *self.seated = first.index > 0;
            }
            *self.placed = Some(node.clone());
        }
        node
    }

    fn operate(&mut self, layout: Layout<'_>, renderer: &Renderer, operation: &mut dyn Operation) {
        let content = self.content.as_widget_mut();
        if self.keyed {
            content.operate(self.tree, layout, renderer, operation);
        } else {
            content.operate(self.tree, layout, renderer, &mut Withheld(operation));
        }
    }

    fn update(
        &mut self,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
    ) {
        match event {
            Event::Mouse(mouse::Event::CursorMoved { .. } | mouse::Event::CursorLeft) => {
                let over = cursor.is_over(layout.bounds());
                if over {
                    *self.left_at = None;
                } else if *self.on_card {
                    self.left_at.get_or_insert_with(Instant::now);
                    shell.request_redraw_at(Instant::now() + LEAVE_GRACE);
                }
                *self.on_card = over;
            }
            // A press takes the keyboard off the control it lands on, and the
            // card must still be there for the release that activates it.
            Event::Mouse(mouse::Event::ButtonPressed(_)) if self.keyed => {
                *self.on_card = cursor.is_over(layout.bounds());
            }
            Event::Window(window::Event::RedrawRequested(_))
                if self.keyed && *self.seated && !*self.on_card =>
            {
                let focus = super::HeldFocus::of(self.content, self.tree, layout, renderer);
                if !focus.any {
                    // The keyboard is somewhere else now, such as in the
                    // message being written, and stays there.
                    *self.dismissed = true;
                    shell.request_redraw();
                    return;
                }
            }
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(Named::Escape),
                ..
            }) => {
                *self.dismissed = true;
                *self.returns_focus = self.keyed;
                shell.capture_event();
                shell.request_redraw();
                return;
            }
            _ => {}
        }
        self.content.as_widget_mut().update(
            self.tree,
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            &layout.bounds(),
        );
        // What lands on the card is the card's, whether or not a control
        // took it.
        if matches!(
            event,
            Event::Mouse(
                mouse::Event::ButtonPressed(_)
                    | mouse::Event::ButtonReleased(_)
                    | mouse::Event::WheelScrolled { .. }
            )
        ) && cursor.is_over(layout.bounds())
        {
            shell.capture_event();
        }
        // Nor does what is beneath scroll while the keyboard is on the card.
        if self.keyed
            && !shell.is_event_captured()
            && matches!(
                event,
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(
                        Named::PageUp
                            | Named::PageDown
                            | Named::Home
                            | Named::End
                            | Named::ArrowUp
                            | Named::ArrowDown
                    ),
                    ..
                })
            )
        {
            shell.capture_event();
        }
    }

    fn mouse_interaction(
        &self,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        if !cursor.is_over(layout.bounds()) {
            return mouse::Interaction::None;
        }
        // The card covers what is beneath it, controls or not.
        match self.content.as_widget().mouse_interaction(
            self.tree,
            layout,
            cursor,
            &layout.bounds(),
            renderer,
        ) {
            mouse::Interaction::None => mouse::Interaction::Idle,
            interaction => interaction,
        }
    }

    fn draw(
        &self,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
    ) {
        self.content.as_widget().draw(
            self.tree,
            renderer,
            theme,
            style,
            layout,
            cursor,
            &layout.bounds(),
        );
    }

    fn overlay<'b>(
        &'b mut self,
        layout: Layout<'b>,
        renderer: &Renderer,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        self.content.as_widget_mut().overlay(
            self.tree,
            layout,
            renderer,
            &layout.bounds(),
            Vector::ZERO,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: f32, y: f32) -> Rectangle {
        Rectangle::new(Point::new(x, y), Size::new(40.0, 20.0))
    }

    #[test]
    fn a_card_opens_above_its_part_and_flips_beneath_near_the_top_without_covering_the_line() {
        let window = Size::new(1000.0, 600.0);
        let card = Size::new(360.0, 200.0);

        // With room above, the card opens strictly above the hovered line so
        // the line and the continuation of the sentence beneath stay visible.
        let mid = at(100.0, 300.0);
        let above = place_for_anchor(mid, card, window);
        assert_eq!(above, Point::new(100.0, 300.0 - GAP - 200.0));
        assert!(above.y + card.height <= mid.y);

        // Near the top edge, where there is no room above, it flips strictly
        // beneath the hovered line.
        let top = at(100.0, 40.0);
        let beneath = place_for_anchor(top, card, window);
        assert_eq!(beneath, Point::new(100.0, 40.0 + 20.0 + GAP));
        assert!(beneath.y >= top.y + top.height);

        // Near the trailing edge it keeps inside the window margin while
        // staying strictly above the hovered line.
        let trailing = at(900.0, 300.0);
        let clamped = place_for_anchor(trailing, card, window);
        assert_eq!(clamped.x, 1000.0 - 360.0 - MARGIN);
        assert!(clamped.y + card.height <= trailing.y);
    }

    #[test]
    fn a_card_moves_beside_its_part_in_a_short_viewport_rather_than_covering_it() {
        let short_window = Size::new(1000.0, 280.0);
        let card = Size::new(360.0, 200.0);

        // Neither above nor below fits vertically; room to the right keeps the
        // hovered line completely uncovered.
        let left_anchor = at(100.0, 130.0);
        let right = place_for_anchor(left_anchor, card, short_window);
        assert_eq!(right.x, left_anchor.x + left_anchor.width + GAP);
        assert!(right.x >= left_anchor.x + left_anchor.width);

        // When the anchor is on the right, the card moves to the left instead.
        let right_anchor = at(800.0, 130.0);
        let left = place_for_anchor(right_anchor, card, short_window);
        assert_eq!(left.x, right_anchor.x - GAP - card.width);
        assert!(left.x + card.width <= right_anchor.x);

        // An anchor that scrolled past the viewport edge during leave grace
        // still keeps the card inside the window margins.
        let off_bottom = place_for_anchor(at(100.0, 900.0), card, Size::new(1000.0, 600.0));
        assert!(off_bottom.y >= MARGIN && off_bottom.y + card.height <= 600.0 - MARGIN);
        let off_top = place_for_anchor(at(100.0, -200.0), card, Size::new(1000.0, 600.0));
        assert!(off_top.y >= MARGIN && off_top.y + card.height <= 600.0 - MARGIN);
    }

    #[test]
    fn a_card_waits_for_the_pointer_to_rest_and_forgives_a_short_absence() {
        let start = Instant::now();
        let mut card = HoverCard::<()>::new(start);
        assert!(!card.is_open(start));
        assert_eq!(card.wakes_at(start), Some(start + OPEN_DELAY));
        // Leaving before it opens closes it at once.
        card.pointer_left(start + OPEN_DELAY / 2);
        assert!(card.closes(start + OPEN_DELAY / 2));

        let mut card = HoverCard::<()>::new(start);
        let open = start + OPEN_DELAY;
        assert!(card.is_open(open));
        card.pointer_left(open);
        assert!(!card.closes(open + LEAVE_GRACE / 2));
        assert_eq!(card.wakes_at(open), Some(open + LEAVE_GRACE));
        // Coming back in time keeps it.
        card.pointer_returned();
        assert!(!card.closes(open + LEAVE_GRACE * 2));
        card.pointer_left(open + LEAVE_GRACE * 2);
        assert!(card.closes(open + LEAVE_GRACE * 3));
    }

    #[test]
    fn the_pointer_on_a_card_keeps_it_open() {
        let start = Instant::now();
        let mut card = HoverCard::<()>::new(start);
        card.on_card = true;
        card.pointer_left(start + OPEN_DELAY);
        assert!(card.holds_pointer());
        assert!(!card.closes(start + OPEN_DELAY + LEAVE_GRACE * 4));
    }

    const WINDOW: Size = Size::new(1000.0, 600.0);
    const OPEN: u8 = 1;
    const COPY: u8 = 2;

    fn controls() -> Element<'static, u8> {
        let control = |name: &'static str, message| -> Element<'static, u8> {
            cosmic::widget::button::custom(cosmic::widget::text(name))
                .id(Id::new(name))
                .on_press(message)
                .into()
        };
        cosmic::widget::column::with_children(vec![control("open", OPEN), control("copy", COPY)])
            .into()
    }

    /// The card's controls: bounds and whether each has the keyboard.
    #[derive(Default)]
    struct Controls(Vec<(Rectangle, bool)>);

    impl Operation for Controls {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            _id: Option<&Id>,
            bounds: Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            self.0.push((bounds, state.is_focused()));
        }
    }

    struct Shown {
        card: HoverCard<u8>,
        renderer: Renderer,
    }

    impl Shown {
        fn new(card: HoverCard<u8>) -> Self {
            let mut shown = Self {
                card,
                renderer: crate::ui_controls::accessibility_probe::headless_renderer(),
            };
            shown.card.show(controls());
            shown
        }

        fn by_key() -> Self {
            Self::new(HoverCard::opened_by_key(Instant::now()))
        }

        fn operates(&mut self, operation: &mut dyn Operation) {
            let now = Instant::now() + OPEN_DELAY;
            let card = self.card.overlay(at(100.0, 300.0), now);
            let mut card = overlay::Nested::new(card.expect("an open card"));
            let node = card.layout(&self.renderer, WINDOW);
            card.operate(Layout::new(&node), &self.renderer, operation);
        }

        fn controls(&mut self) -> Vec<(Rectangle, bool)> {
            let mut controls = Controls::default();
            self.operates(&mut controls);
            controls.0
        }

        fn focused(&mut self) -> Option<usize> {
            self.controls().iter().position(|(_, focused)| *focused)
        }

        /// What `event` publishes, and whether the card took it.
        fn sends(&mut self, event: Event, cursor: mouse::Cursor) -> (Vec<u8>, bool) {
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            let card = self.card.overlay(at(100.0, 300.0), Instant::now());
            let mut card = overlay::Nested::new(card.expect("an open card"));
            let node = card.layout(&self.renderer, WINDOW);
            card.update(
                &event,
                Layout::new(&node),
                cursor,
                &self.renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut shell,
            );
            let captured = shell.is_event_captured();
            (messages, captured)
        }

        fn presses(&mut self, key: keyboard::Key, repeat: bool) -> (Vec<u8>, bool) {
            let code = match &key {
                keyboard::Key::Named(Named::Tab) => keyboard::key::Code::Tab,
                keyboard::Key::Named(Named::Escape) => keyboard::key::Code::Escape,
                keyboard::Key::Named(Named::PageDown) => keyboard::key::Code::PageDown,
                keyboard::Key::Character(text) if text.as_str() == " " => {
                    keyboard::key::Code::Space
                }
                _ => keyboard::key::Code::KeyA,
            };
            let event = Event::Keyboard(keyboard::Event::KeyPressed {
                modified_key: key.clone(),
                key,
                physical_key: keyboard::key::Physical::Code(code),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat,
            });
            self.sends(event, mouse::Cursor::Unavailable)
        }

        fn draws_a_frame(&mut self) {
            let event = Event::Window(window::Event::RedrawRequested(Instant::now()));
            self.sends(event, mouse::Cursor::Unavailable);
        }
    }

    fn space() -> keyboard::Key {
        keyboard::Key::Character(" ".into())
    }

    #[test]
    fn a_card_the_pointer_opened_offers_the_keyboard_no_control() {
        let mut shown = Shown::new(HoverCard::new(Instant::now()));
        assert!(shown.controls().is_empty());

        /// How many widgets an operation read the state of.
        struct Read(usize);
        impl Operation for Read {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn custom(
                &mut self,
                _id: Option<&Id>,
                _bounds: Rectangle,
                _state: &mut dyn std::any::Any,
            ) {
                self.0 += 1;
            }
        }
        let mut read = Read(0);
        Withheld(&mut read).traverse(&mut |operation| {
            operation.custom(None, at(0.0, 0.0), &mut ());
        });
        assert_eq!(read.0, 1, "the rest is still there to read");
    }

    #[test]
    fn a_card_a_key_opened_keeps_the_keyboard_until_escape() {
        let mut shown = Shown::by_key();
        assert!(shown.card.is_open(Instant::now()));
        assert_eq!(shown.focused(), Some(0));
        assert_eq!(shown.presses(space(), false), (vec![OPEN], true));
        assert_eq!(shown.presses(space(), true), (Vec::new(), true));

        let tab = || keyboard::Key::Named(Named::Tab);
        shown.presses(tab(), false);
        assert_eq!(shown.focused(), Some(1));
        shown.card.show(controls());
        assert_eq!(shown.focused(), Some(1), "its content was read again");
        shown.draws_a_frame();
        assert!(!shown.card.is_dismissed());
        shown.presses(tab(), false);
        assert_eq!(shown.focused(), Some(0), "Tab goes around");

        let page_down = keyboard::Key::Named(Named::PageDown);
        assert!(shown.presses(page_down, false).1, "nothing scrolls beneath");
        let letter = keyboard::Key::Character("a".into());
        assert!(!shown.presses(letter, false).1, "a letter is for the draft");

        let escape = keyboard::Key::Named(Named::Escape);
        assert!(shown.presses(escape, false).1);
        assert!(shown.card.is_dismissed() && shown.card.returns_focus());
    }

    #[test]
    fn a_card_the_keyboard_left_closes_without_calling_it_back() {
        let mut shown = Shown::by_key();
        assert_eq!(shown.focused(), Some(0));
        shown.operates(&mut operation::focusable::unfocus::<()>());
        shown.draws_a_frame();
        assert!(shown.card.is_dismissed() && !shown.card.returns_focus());
    }

    #[test]
    fn a_click_on_a_card_a_key_opened_reaches_its_control() {
        let mut shown = Shown::by_key();
        let copy = shown.controls()[1].0.center();
        let cursor = mouse::Cursor::Available(copy);
        let button = mouse::Button::Left;
        shown.sends(Event::Mouse(mouse::Event::ButtonPressed(button)), cursor);
        shown.draws_a_frame();
        assert!(!shown.card.is_dismissed());
        let (messages, _) = shown.sends(Event::Mouse(mouse::Event::ButtonReleased(button)), cursor);
        assert_eq!(messages, [COPY]);
    }
}
