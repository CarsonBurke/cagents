//! Scrolling a text editor under a selection dragged past its top or bottom.

use std::time::Instant;

use cosmic::iced::advanced::{Shell, mouse, text::editor::Action};
use cosmic::iced::{Event, Point, Rectangle, window};

use super::document::{edge_delta, edge_step};

/// The pointer of a drag that selects text in an editor, which scrolls its
/// own text rather than standing in a scrollable.
#[derive(Debug, Default)]
pub(crate) struct EdgeDrag {
    /// Where the drag has reached.
    pointer: Option<Point>,
    /// When a drag held past an edge scrolls next.
    next_scroll: Option<Instant>,
}

/// An editor's text, as it is laid out now.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Text {
    /// Where the editor is. A drag within it is the editor's own to follow.
    pub editor: Rectangle,
    /// Where the visible lines start.
    pub origin: Point,
    /// The part of the lines' area that is on screen.
    pub visible: Rectangle,
    pub line_height: f32,
    /// How far the text goes on above and below its area.
    pub overflow: (f32, f32),
}

impl Text {
    /// How far a drag at `pointer` scrolls in a frame: nothing once no text
    /// is left on that side.
    fn delta(&self, pointer: Point) -> f32 {
        let delta = edge_delta(pointer, self.visible);
        let left = if delta < 0.0 {
            self.overflow.0
        } else {
            self.overflow.1
        };
        if left > 0.5 { delta } else { 0.0 }
    }

    /// Where in the lines a drag at `pointer` selects to. While it scrolls,
    /// that is the outermost line wholly in view: the editor brings the
    /// caret's line into view, so one cut off by the edge would make every
    /// step a whole line.
    fn select_to(&self, pointer: Point) -> Point {
        let delta = self.delta(pointer);
        let (top, bottom) = (self.visible.y, self.visible.y + self.visible.height);
        let y = if delta < 0.0 {
            (top + self.line_height - 1.0).min(bottom)
        } else if delta > 0.0 {
            (bottom - self.line_height).max(top)
        } else {
            pointer.y
        };
        Point::new(pointer.x - self.origin.x, y - self.origin.y)
    }
}

impl EdgeDrag {
    /// Follows `event` for the editor of `text`, where a drag that selects is
    /// under way if `dragging`.
    pub fn update<Message>(
        &mut self,
        event: &Event,
        cursor: mouse::Cursor,
        dragging: bool,
        text: Text,
        shell: &mut Shell<'_, Message>,
        publish: impl Fn(Action) -> Message,
    ) {
        match event {
            Event::Mouse(
                mouse::Event::ButtonPressed(mouse::Button::Left)
                | mouse::Event::ButtonReleased(mouse::Button::Left),
            )
            // A release outside the window may never arrive.
            | Event::Window(window::Event::Unfocused) => *self = Self::default(),
            Event::Mouse(mouse::Event::CursorMoved { .. }) if dragging => {
                let Some(pointer) = cursor.land().position() else {
                    return;
                };
                self.pointer = Some(pointer);
                if !text.editor.contains(pointer) {
                    shell.publish(publish(Action::Drag(text.select_to(pointer))));
                }
                if text.delta(pointer) != 0.0 {
                    shell.request_redraw();
                }
            }
            Event::Window(window::Event::RedrawRequested(now)) => {
                let Some(pointer) = self.pointer.filter(|_| dragging) else {
                    *self = Self::default();
                    return;
                };
                let delta = text.delta(pointer);
                let scrolled = self.next_scroll.is_some();
                let step = edge_step(&mut self.next_scroll, delta, *now);
                if let Some(down) = step {
                    shell.publish(publish(Action::Scroll {
                        lines: down / text.line_height,
                    }));
                }
                // Once the text's own end is in view, the drag selects to it.
                if step.is_some() || (scrolled && delta == 0.0) {
                    shell.publish(publish(Action::Drag(text.select_to(pointer))));
                }
                if delta != 0.0 {
                    shell.request_redraw();
                }
            }
            _ => {}
        }
    }
}
