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

use std::time::Duration;

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, layout, overlay, renderer,
    widget::{Operation, Tree},
};
use cosmic::iced::keyboard::{self, key::Named};
use cosmic::iced::{Event, Point, Rectangle, Size, Vector, mouse, time::Instant};
use cosmic::{Element, Renderer, Theme};

use crate::design::space;

/// How long the pointer rests on the part before its card opens: longer than
/// a tooltip waits, so reading across a paragraph of links opens nothing.
pub const OPEN_DELAY: Duration = Duration::from_millis(450);
/// How long the pointer may be off both the part and its card before the card
/// closes: long enough to cross the gap, or to overshoot the card's edge.
pub const LEAVE_GRACE: Duration = Duration::from_millis(300);
/// The gap between the part and its card.
const GAP: f32 = space::XS;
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
    /// Escape closed it.
    dismissed: bool,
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
        }
    }

    /// When the card opens.
    pub fn opens_at(&self) -> Instant {
        self.hovered + OPEN_DELAY
    }

    pub fn is_open(&self, now: Instant) -> bool {
        now >= self.opens_at()
    }

    /// Shows `content`, in place of what it showed, keeping the state of the
    /// controls the two share.
    pub fn show(&mut self, mut content: Element<'static, Message>) {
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

    /// Whether Escape closed it.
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
    /// that had not opened yet.
    fn closes_at(&self) -> Option<Instant> {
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
        })))
    }
}

/// Where a card of `size` goes beside `anchor` in `bounds`: beneath it, its
/// leading edge with the part's, or above it where there is no room beneath,
/// and never past the window's margin.
fn place(anchor: Rectangle, size: Size, bounds: Size) -> Point {
    let below = anchor.y + anchor.height + GAP;
    let above = anchor.y - GAP - size.height;
    let y = if below + size.height <= bounds.height - MARGIN || above < MARGIN {
        below
    } else {
        above
    };
    let x = anchor.x;
    Point::new(
        x.clamp(MARGIN, (bounds.width - size.width - MARGIN).max(MARGIN)),
        y.clamp(MARGIN, (bounds.height - size.height - MARGIN).max(MARGIN)),
    )
}

struct CardOverlay<'a, Message> {
    content: &'a mut Element<'static, Message>,
    tree: &'a mut Tree,
    anchor: Rectangle,
    on_card: &'a mut bool,
    left_at: &'a mut Option<Instant>,
    dismissed: &'a mut bool,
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
        let at = place(self.anchor, node.size(), bounds);
        node.move_to(at)
    }

    fn operate(&mut self, layout: Layout<'_>, renderer: &Renderer, operation: &mut dyn Operation) {
        self.content
            .as_widget_mut()
            .operate(self.tree, layout, renderer, operation);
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
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(Named::Escape),
                ..
            }) => {
                *self.dismissed = true;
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
    fn a_card_opens_beneath_its_part_and_above_it_only_without_room_beneath() {
        let window = Size::new(1000.0, 600.0);
        let card = Size::new(360.0, 200.0);
        let beneath = place(at(100.0, 100.0), card, window);
        assert_eq!(beneath, Point::new(100.0, 100.0 + 20.0 + GAP));
        let above = place(at(100.0, 500.0), card, window);
        assert_eq!(above.y, 500.0 - GAP - 200.0);
        // Near the trailing edge it keeps to the window rather than overflow.
        let trailing = place(at(900.0, 100.0), card, window);
        assert_eq!(trailing.x, 1000.0 - 360.0 - MARGIN);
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
}
