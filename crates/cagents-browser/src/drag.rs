//! A drag that starts in a pane and stays in it.
//!
//! A drag carries Chromium's own drag data, which never passes the system
//! clipboard. The host takes a drag only from a press of the person's in
//! the pane, and plays it back into the browser it came from, and no other:
//! while the pointer is over that pane, Chromium's drag target hears it
//! enter, move and drop there, and its source hears where it ended. Off the
//! pane, it is over nothing, and a release there drops nothing. So what a
//! page lets be dragged can reach only that page's own frames, never
//! another pane's, an agent's included. Files the person drops on their page
//! from outside the pane are no drag of a page's: the UI hands them over
//! with [`crate::protocol::Request::DropFiles`].
//!
//! [`Drag`] decides, for each pointer event, what the browser is told; the
//! host makes the calls.

use cef_dll_sys::cef_drag_operations_mask_t;

/// What the pane's browser is told, in order, about its drag. Points are in
/// the view's DIPs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    /// The drag came over the view: `DragTargetDragEnter`, with the drag's
    /// data.
    Enter { x: f32, y: f32 },
    /// It moved over the view: `DragTargetDragOver`.
    Over { x: f32, y: f32 },
    /// It left the view, or ends there without a drop:
    /// `DragTargetDragLeave`.
    Leave,
    /// It was released over the view: `DragTargetDrop`.
    Drop { x: f32, y: f32 },
    /// It ended, having done `operation`: `DragSourceEndedAt` and then
    /// `DragSourceSystemDragEnded`.
    End { x: f32, y: f32, operation: u32 },
}

/// No operation: what a drag that dropped nowhere did.
pub const NONE: u32 = cef_drag_operations_mask_t::DRAG_OPERATION_NONE.0;

/// A drag under way in one pane.
#[derive(Clone, Debug, PartialEq)]
pub struct Drag {
    /// The operations its source allows.
    pub allowed: u32,
    /// The operation the page under the pointer last said a drop would do.
    operation: u32,
    /// The pointer is over the view, where the drag target has it.
    over: bool,
    /// Where the pointer last was, in DIPs.
    at: (f32, f32),
}

impl Drag {
    /// A drag from `x`, `y`, where it starts over the view.
    pub fn start(allowed: u32, x: f32, y: f32) -> (Self, Step) {
        let drag = Self {
            allowed,
            operation: NONE,
            over: true,
            at: (x, y),
        };
        (drag, Step::Enter { x, y })
    }

    /// The page under the pointer says what a drop there would do.
    pub fn set_operation(&mut self, operation: u32) {
        self.operation = operation;
    }

    /// The operation a drop where the pointer is would do.
    pub fn operation(&self) -> u32 {
        if self.over { self.operation } else { NONE }
    }

    /// The pointer moved to `x`, `y`, over the view or not.
    pub fn moved(&mut self, x: f32, y: f32, over: bool) -> Option<Step> {
        self.at = (x, y);
        let step = match (self.over, over) {
            (true, true) => Step::Over { x, y },
            (false, true) => Step::Enter { x, y },
            (true, false) => Step::Leave,
            (false, false) => return None,
        };
        // What a drop would do is the page's to say again once the drag is
        // back over it.
        if self.over != over {
            self.operation = NONE;
        }
        self.over = over;
        Some(step)
    }

    /// The person pressed or let go of a modifier, which may change what a
    /// drop would do: the page is asked again where the pointer is.
    pub fn modifiers_changed(&self) -> Option<Step> {
        let (x, y) = self.at;
        self.over.then_some(Step::Over { x, y })
    }

    /// The pointer left the view without a point, such as by leaving the
    /// window.
    pub fn left(&mut self) -> Option<Step> {
        let (x, y) = self.at;
        self.moved(x, y, false)
    }

    /// The button was released at `x`, `y`: a drop there if the page takes
    /// one, and the end of the drag.
    pub fn released(mut self, x: f32, y: f32, over: bool) -> Vec<Step> {
        let mut steps: Vec<Step> = self.moved(x, y, over).into_iter().collect();
        let operation = self.operation();
        if self.over {
            steps.push(if operation == NONE {
                Step::Leave
            } else {
                Step::Drop { x, y }
            });
        }
        steps.push(Step::End { x, y, operation });
        steps
    }

    /// The drag ends without a drop, where the pointer last was.
    pub fn cancelled(self) -> Vec<Step> {
        let (x, y) = self.at;
        let mut steps = Vec::with_capacity(2);
        if self.over {
            steps.push(Step::Leave);
        }
        steps.push(Step::End {
            x,
            y,
            operation: NONE,
        });
        steps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOVE: u32 = cef_drag_operations_mask_t::DRAG_OPERATION_MOVE.0;
    const EVERY: u32 = cef_drag_operations_mask_t::DRAG_OPERATION_EVERY.0;

    #[test]
    fn a_drag_enters_where_it_starts_and_moves_over_the_view() {
        let (mut drag, step) = Drag::start(EVERY, 10.0, 20.0);
        assert_eq!(step, Step::Enter { x: 10.0, y: 20.0 });
        assert_eq!(
            drag.moved(12.0, 24.0, true),
            Some(Step::Over { x: 12.0, y: 24.0 })
        );
    }

    #[test]
    fn a_modifier_asks_the_page_again_only_while_the_drag_is_over_it() {
        let (mut drag, _) = Drag::start(EVERY, 10.0, 20.0);
        drag.moved(12.0, 24.0, true);
        assert_eq!(
            drag.modifiers_changed(),
            Some(Step::Over { x: 12.0, y: 24.0 })
        );
        drag.left();
        assert_eq!(drag.modifiers_changed(), None);
    }

    /// The window says the pointer left before a release over the part of
    /// the pane that is scrolled out of sight.
    #[test]
    fn a_release_right_after_leaving_drops_nothing_even_at_a_point_in_the_view() {
        let (mut drag, _) = Drag::start(EVERY, 10.0, 20.0);
        drag.moved(12.0, 24.0, true);
        drag.set_operation(MOVE);
        drag.left();
        let steps = drag.released(12.0, 24.0, true);
        assert!(
            !steps.iter().any(|step| matches!(step, Step::Drop { .. })),
            "{steps:?}"
        );
        assert!(matches!(
            steps.last(),
            Some(Step::End {
                operation: NONE,
                ..
            })
        ));
    }

    #[test]
    fn a_release_drops_where_the_page_takes_it() {
        let (mut drag, _) = Drag::start(EVERY, 10.0, 20.0);
        drag.moved(40.0, 60.0, true);
        drag.set_operation(MOVE);
        assert_eq!(
            drag.released(42.0, 62.0, true),
            [
                Step::Over { x: 42.0, y: 62.0 },
                Step::Drop { x: 42.0, y: 62.0 },
                Step::End {
                    x: 42.0,
                    y: 62.0,
                    operation: MOVE
                },
            ]
        );
    }

    #[test]
    fn a_release_where_the_page_takes_nothing_drops_nothing() {
        let (mut drag, _) = Drag::start(EVERY, 10.0, 20.0);
        drag.moved(40.0, 60.0, true);
        assert_eq!(
            drag.released(40.0, 60.0, true),
            [
                Step::Over { x: 40.0, y: 60.0 },
                Step::Leave,
                Step::End {
                    x: 40.0,
                    y: 60.0,
                    operation: NONE
                },
            ]
        );
    }

    #[test]
    fn off_the_view_the_drag_is_over_nothing_and_a_release_there_drops_nothing() {
        let (mut drag, _) = Drag::start(EVERY, 10.0, 20.0);
        drag.set_operation(MOVE);
        assert_eq!(drag.moved(-5.0, 20.0, false), Some(Step::Leave));
        assert_eq!(drag.operation(), NONE);
        assert_eq!(drag.moved(-9.0, 20.0, false), None);
        assert_eq!(
            drag.released(-12.0, 20.0, false),
            [Step::End {
                x: -12.0,
                y: 20.0,
                operation: NONE
            }]
        );
    }

    #[test]
    fn coming_back_over_the_view_enters_it_again_and_waits_for_the_page() {
        let (mut drag, _) = Drag::start(EVERY, 10.0, 20.0);
        drag.set_operation(MOVE);
        drag.moved(-5.0, 20.0, false);
        assert_eq!(
            drag.moved(3.0, 20.0, true),
            Some(Step::Enter { x: 3.0, y: 20.0 })
        );
        assert_eq!(drag.operation(), NONE);
        drag.set_operation(MOVE);
        assert_eq!(drag.operation(), MOVE);
    }

    #[test]
    fn leaving_the_window_leaves_the_view_where_the_pointer_last_was() {
        let (mut drag, _) = Drag::start(EVERY, 10.0, 20.0);
        drag.moved(30.0, 40.0, true);
        assert_eq!(drag.left(), Some(Step::Leave));
        assert_eq!(drag.left(), None);
        assert_eq!(
            drag.released(30.0, 40.0, false),
            [Step::End {
                x: 30.0,
                y: 40.0,
                operation: NONE
            }]
        );
    }

    #[test]
    fn a_cancelled_drag_leaves_the_view_and_does_nothing() {
        let (mut drag, _) = Drag::start(EVERY, 10.0, 20.0);
        drag.moved(30.0, 40.0, true);
        drag.set_operation(MOVE);
        assert_eq!(
            drag.cancelled(),
            [
                Step::Leave,
                Step::End {
                    x: 30.0,
                    y: 40.0,
                    operation: NONE
                }
            ]
        );
        let (mut drag, _) = Drag::start(EVERY, 10.0, 20.0);
        drag.moved(-1.0, 40.0, false);
        assert_eq!(
            drag.cancelled(),
            [Step::End {
                x: -1.0,
                y: 40.0,
                operation: NONE
            }]
        );
    }
}
