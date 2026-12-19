//! The fingers on a pane, so that what Chromium hears of each makes a whole
//! touch.
//!
//! Chromium follows a finger from one press through moves to a release or
//! cancel, takes any id but -1, and follows at most [`MAX_TOUCHES`] at once,
//! ignoring the rest. [`Fingers`] passes on only the events that keep that
//! sequence whole, and remembers where each finger is so the host can end
//! them all, as the compositor would, when the pane loses focus or is
//! hidden: their lifts would then go elsewhere, and the page would keep a
//! touch that never ends.

use crate::protocol::Touch;

/// The most fingers Chromium follows on one browser at once.
pub const MAX_TOUCHES: usize = 16;

/// One finger, by the UI's id, at a point in the view's DIPs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Finger {
    pub id: i32,
    pub x: f32,
    pub y: f32,
}

/// Whether Chromium hears a finger's event, and what it hears first.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Heard {
    /// The event would break its finger's sequence.
    Nothing,
    /// The event as it is.
    Event,
    /// A press of an id still held: the finger the UI forgot ended there,
    /// cancelled, before the new one goes down.
    AfterCancelling(Finger),
}

/// The fingers on a pane now, in the order they went down.
#[derive(Debug, Default)]
pub struct Fingers(Vec<Finger>);

impl Fingers {
    /// What Chromium should hear of `action` of finger `id` at `x`, `y`,
    /// following the finger if anything.
    ///
    /// The compositor reuses a lifted finger's id, and the UI can forget a
    /// finger without its lift reaching the host, as when the pane is
    /// covered. A press of an id still held is then a new finger: the old
    /// one is cancelled where it last was, so the id isn't lost for good.
    pub fn apply(&mut self, id: i32, x: f32, y: f32, action: Touch) -> Heard {
        let finger = Finger { id, x, y };
        let active = self.0.iter().position(|held| held.id == id);
        match (action, active) {
            (Touch::Press, None) if id != -1 && self.0.len() < MAX_TOUCHES => self.0.push(finger),
            (Touch::Press, Some(index)) => {
                let forgotten = self.0.remove(index);
                self.0.push(finger);
                return Heard::AfterCancelling(forgotten);
            }
            (Touch::Move, Some(index)) => self.0[index] = finger,
            (Touch::Release | Touch::Cancel, Some(index)) => {
                self.0.remove(index);
            }
            _ => return Heard::Nothing,
        }
        Heard::Event
    }

    /// Forgets every finger, returning them, for the host to cancel each.
    pub fn take(&mut self) -> Vec<Finger> {
        std::mem::take(&mut self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_finger_is_heard_from_its_press_to_its_lift() {
        let mut fingers = Fingers::default();
        assert_eq!(
            Heard::Nothing,
            fingers.apply(1, 0.0, 0.0, Touch::Move),
            "never pressed"
        );
        assert_eq!(
            Heard::Nothing,
            fingers.apply(1, 0.0, 0.0, Touch::Release),
            "never pressed"
        );
        assert_eq!(Heard::Event, fingers.apply(1, 1.0, 2.0, Touch::Press));
        assert_eq!(Heard::Event, fingers.apply(1, 3.0, 4.0, Touch::Move));
        assert_eq!(Heard::Event, fingers.apply(1, 3.0, 4.0, Touch::Release));
        assert_eq!(
            Heard::Nothing,
            fingers.apply(1, 3.0, 4.0, Touch::Cancel),
            "already lifted"
        );
        // Its id may name another finger after that.
        assert_eq!(Heard::Event, fingers.apply(1, 5.0, 6.0, Touch::Press));
        assert_eq!(Heard::Event, fingers.apply(1, 5.0, 6.0, Touch::Cancel));
        assert!(fingers.take().is_empty());
    }

    #[test]
    fn a_held_id_pressed_again_cancels_the_forgotten_finger_first() {
        let mut fingers = Fingers::default();
        assert_eq!(Heard::Event, fingers.apply(1, 1.0, 2.0, Touch::Press));
        assert_eq!(Heard::Event, fingers.apply(1, 3.0, 4.0, Touch::Move));
        assert_eq!(
            fingers.apply(1, 9.0, 9.0, Touch::Press),
            Heard::AfterCancelling(Finger {
                id: 1,
                x: 3.0,
                y: 4.0
            })
        );
        // The new finger goes on as any other.
        assert_eq!(Heard::Event, fingers.apply(1, 9.5, 9.0, Touch::Move));
        assert_eq!(Heard::Event, fingers.apply(1, 9.5, 9.0, Touch::Release));
        assert!(fingers.take().is_empty());
    }

    #[test]
    fn chromium_s_reserved_id_and_fingers_past_its_limit_are_left_out() {
        let mut fingers = Fingers::default();
        assert_eq!(Heard::Nothing, fingers.apply(-1, 0.0, 0.0, Touch::Press));
        for id in 0..MAX_TOUCHES as i32 {
            assert_eq!(Heard::Event, fingers.apply(id, 0.0, 0.0, Touch::Press));
        }
        let extra = MAX_TOUCHES as i32;
        assert_eq!(Heard::Nothing, fingers.apply(extra, 0.0, 0.0, Touch::Press));
        assert_eq!(Heard::Nothing, fingers.apply(extra, 1.0, 1.0, Touch::Move));
        assert_eq!(
            Heard::Nothing,
            fingers.apply(extra, 1.0, 1.0, Touch::Release)
        );
        // Once one lifts, another may go down.
        assert_eq!(Heard::Event, fingers.apply(0, 0.0, 0.0, Touch::Release));
        assert_eq!(Heard::Event, fingers.apply(extra, 0.0, 0.0, Touch::Press));
    }

    #[test]
    fn taking_the_fingers_gives_where_each_last_was_and_ends_them() {
        let mut fingers = Fingers::default();
        assert_eq!(Heard::Event, fingers.apply(4, 1.0, 1.0, Touch::Press));
        assert_eq!(Heard::Event, fingers.apply(9, 2.0, 2.0, Touch::Press));
        assert_eq!(Heard::Event, fingers.apply(4, 7.5, 8.5, Touch::Move));
        assert_eq!(
            fingers.take(),
            [
                Finger {
                    id: 4,
                    x: 7.5,
                    y: 8.5
                },
                Finger {
                    id: 9,
                    x: 2.0,
                    y: 2.0
                },
            ]
        );
        assert_eq!(
            Heard::Nothing,
            fingers.apply(4, 0.0, 0.0, Touch::Release),
            "already ended"
        );
    }
}
