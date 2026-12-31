//! How the keyboard steps through a list: which keys do, how far each goes,
//! and what a page is, one rule for every list, menu and picker.

use super::Id;
use cosmic::iced::{
    self, Rectangle,
    advanced::widget::{Operation, operate, operation},
    keyboard::{self, Key, Modifiers, key::Named},
};

/// A step through a list by key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListStep {
    /// Down.
    Next,
    /// Up.
    Previous,
    PageDown,
    PageUp,
    /// Home.
    First,
    /// End.
    Last,
}

/// What Up on a list's first row does, and Down on its last. A page never
/// goes round: it stops at the end it reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ends {
    Stop,
    Wrap,
}

impl ListStep {
    /// The step `key` takes, whatever is held with it.
    pub fn named(key: Named) -> Option<Self> {
        Some(match key {
            Named::ArrowDown => Self::Next,
            Named::ArrowUp => Self::Previous,
            Named::PageDown => Self::PageDown,
            Named::PageUp => Self::PageUp,
            Named::Home => Self::First,
            Named::End => Self::Last,
            _ => return None,
        })
    }

    /// The step `event` takes in a list whose rows have the keyboard.
    pub fn pressed(event: &keyboard::Event) -> Option<Self> {
        let (step, modifiers) = Self::of(event)?;
        modifiers.is_empty().then_some(step)
    }

    /// The step `event` takes in a list driven from a text field. Home and
    /// End are the field's while it has text for its caret to move through;
    /// with Ctrl (Cmd on macOS) they are always the list's.
    pub fn pressed_in_field(event: &keyboard::Event, field_empty: bool) -> Option<Self> {
        let (step, modifiers) = Self::of(event)?;
        let to_an_end = matches!(step, Self::First | Self::Last);
        let takes = if modifiers.is_empty() {
            field_empty || !to_an_end
        } else {
            to_an_end && modifiers == Modifiers::COMMAND
        };
        takes.then_some(step)
    }

    fn of(event: &keyboard::Event) -> Option<(Self, Modifiers)> {
        let keyboard::Event::KeyPressed {
            key: Key::Named(key),
            modifiers,
            ..
        } = event
        else {
            return None;
        };
        Some((Self::named(*key)?, *modifiers))
    }

    /// The row this reaches from `current` in a list of `count`, or `None`
    /// where the keyboard stops on none of them.
    ///
    /// `stops` says which rows the keyboard stops on: a heading among them
    /// isn't one. `one_view` says whether two rows, the first above the
    /// second, show at once: a page goes as far as still shows the row it
    /// left, and at least one row. With no `current` row, Up starts from the
    /// end and every other step from the start.
    pub fn target(
        self,
        current: Option<usize>,
        count: usize,
        ends: Ends,
        stops: impl Fn(usize) -> bool,
        one_view: impl Fn(usize, usize) -> bool,
    ) -> Option<usize> {
        let first = || (0..count).find(|row| stops(*row));
        let last = || (0..count).rev().find(|row| stops(*row));
        let Some(current) = current.filter(|row| *row < count) else {
            return match self {
                Self::Previous | Self::Last => last(),
                Self::Next | Self::PageDown | Self::PageUp | Self::First => first(),
            };
        };
        let below = || (current + 1..count).find(|row| stops(*row));
        let above = || (0..current).rev().find(|row| stops(*row));
        match self {
            Self::First => first(),
            Self::Last => last(),
            Self::Next => below().or_else(|| match ends {
                Ends::Stop => last(),
                Ends::Wrap => first(),
            }),
            Self::Previous => above().or_else(|| match ends {
                Ends::Stop => first(),
                Ends::Wrap => last(),
            }),
            Self::PageDown => (current + 1..count)
                .take_while(|row| one_view(current, *row))
                .filter(|row| stops(*row))
                .last()
                .or_else(below)
                .or_else(last),
            Self::PageUp => (0..current)
                .rev()
                .take_while(|row| one_view(*row, current))
                .filter(|row| stops(*row))
                .last()
                .or_else(above)
                .or_else(first),
        }
    }

    /// The control this reaches from `current` among `rows`, a list's
    /// controls in order, by where they are drawn: for a list whose rows
    /// differ in height and which the application doesn't lay out itself.
    pub fn among_drawn<Focused: Send + 'static>(
        self,
        rows: Vec<Id>,
        current: Id,
        ends: Ends,
        focus: impl Fn(Id) -> iced::Task<Focused> + Send + 'static,
    ) -> iced::Task<Focused> {
        operate(AmongDrawn {
            step: self,
            ends,
            drawn: vec![None; rows.len()],
            rows,
            next: 0,
            current,
            view: Views::default(),
            of_list: None,
        })
        .then(focus)
    }
}

/// Whether `from` and `to`, the first above the second, show at once in a
/// view `view` tall.
pub(super) fn show_at_once(from: Rectangle, to: Rectangle, view: f32) -> bool {
    to.y + to.height - from.y <= view
}

/// How tall the view of the scrollable being walked is, for an operation to
/// ask of the control it is at.
#[derive(Clone, Copy, Default)]
pub(super) struct Views {
    /// The view of the scrollable walked next.
    entering: Option<f32>,
    /// The nearest around what is being walked.
    pub(super) around: Option<f32>,
}

impl Views {
    /// A scrollable `bounds` large says itself: its content is walked next.
    pub(super) fn scrollable(&mut self, bounds: Rectangle) {
        self.entering = Some(bounds.height);
    }

    /// What is beneath is about to be walked. Returns what to put back after.
    pub(super) fn enter(&mut self) -> Self {
        let before = Self {
            entering: None,
            around: self.around,
        };
        self.around = self.entering.take().or(self.around);
        before
    }
}

struct AmongDrawn {
    step: ListStep,
    ends: Ends,
    rows: Vec<Id>,
    /// The row after the last one found, which is met next.
    next: usize,
    drawn: Vec<Option<Rectangle>>,
    current: Id,
    view: Views,
    /// The view the current row is in.
    of_list: Option<f32>,
}

impl Operation<Id> for AmongDrawn {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<Id>)) {
        let before = self.view.enter();
        visit(self);
        self.view = before;
    }

    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        bounds: Rectangle,
        _content: Rectangle,
        _translation: iced::Vector,
        _state: &mut dyn operation::Scrollable,
    ) {
        self.view.scrollable(bounds);
    }

    fn focusable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        _state: &mut dyn operation::Focusable,
    ) {
        let Some(id) = id else {
            return;
        };
        let next = Some(self.next).filter(|next| self.rows.get(*next) == Some(id));
        if let Some(row) = next.or_else(|| self.rows.iter().position(|row| row == id)) {
            self.next = row + 1;
            self.drawn[row] = Some(bounds);
            if *id == self.current {
                self.of_list = self.view.around;
            }
        }
    }

    fn finish(&self) -> operation::Outcome<Id> {
        let view = self.of_list.unwrap_or(f32::INFINITY);
        self.rows
            .iter()
            .position(|row| *row == self.current)
            .and_then(|current| {
                self.step.target(
                    Some(current),
                    self.rows.len(),
                    self.ends,
                    |row| self.drawn[row].is_some(),
                    |from, to| {
                        self.drawn[from]
                            .zip(self.drawn[to])
                            .is_some_and(|(from, to)| show_at_once(from, to, view))
                    },
                )
            })
            .map_or(operation::Outcome::None, |row| {
                operation::Outcome::Some(self.rows[row].clone())
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ListStep::{First, Last, Next, PageDown, PageUp, Previous};

    fn press(key: Named, modifiers: Modifiers) -> keyboard::Event {
        keyboard::Event::KeyPressed {
            key: Key::Named(key),
            modified_key: Key::Named(key),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        }
    }

    #[test]
    fn home_and_end_are_a_fields_own_while_it_has_text() {
        let none = Modifiers::empty();
        for (key, step) in [(Named::Home, First), (Named::End, Last)] {
            let bare = press(key, none);
            assert_eq!(ListStep::pressed(&bare), Some(step));
            assert_eq!(ListStep::pressed_in_field(&bare, true), Some(step));
            assert_eq!(ListStep::pressed_in_field(&bare, false), None);
            let command = press(key, Modifiers::COMMAND);
            assert_eq!(ListStep::pressed(&command), None);
            assert_eq!(ListStep::pressed_in_field(&command, false), Some(step));
            let selecting = press(key, Modifiers::SHIFT);
            assert_eq!(ListStep::pressed_in_field(&selecting, true), None);
        }
        for (key, step) in [
            (Named::ArrowDown, Next),
            (Named::ArrowUp, Previous),
            (Named::PageDown, PageDown),
            (Named::PageUp, PageUp),
        ] {
            assert_eq!(
                ListStep::pressed_in_field(&press(key, none), false),
                Some(step)
            );
            let command = press(key, Modifiers::COMMAND);
            assert_eq!(ListStep::pressed_in_field(&command, true), None);
        }
    }

    #[test]
    fn only_an_arrow_goes_round_and_a_page_keeps_the_row_it_left_in_view() {
        let from = |step: ListStep, current, ends| {
            step.target(current, 10, ends, |_| true, |from, to| to - from <= 3)
        };
        for ends in [Ends::Stop, Ends::Wrap] {
            assert_eq!(from(Next, Some(4), ends), Some(5));
            assert_eq!(from(Previous, Some(4), ends), Some(3));
            assert_eq!(from(PageDown, Some(4), ends), Some(7));
            assert_eq!(from(PageDown, Some(8), ends), Some(9));
            assert_eq!(from(PageDown, Some(9), ends), Some(9));
            assert_eq!(from(PageUp, Some(4), ends), Some(1));
            assert_eq!(from(PageUp, Some(1), ends), Some(0));
            assert_eq!(from(PageUp, Some(0), ends), Some(0));
            assert_eq!(from(First, Some(4), ends), Some(0));
            assert_eq!(from(Last, Some(4), ends), Some(9));
            assert_eq!(from(Next, None, ends), Some(0));
            assert_eq!(from(Previous, None, ends), Some(9));
            assert_eq!(from(PageUp, None, ends), Some(0));
        }
        assert_eq!(from(Next, Some(9), Ends::Stop), Some(9));
        assert_eq!(from(Next, Some(9), Ends::Wrap), Some(0));
        assert_eq!(from(Previous, Some(0), Ends::Stop), Some(0));
        assert_eq!(from(Previous, Some(0), Ends::Wrap), Some(9));
    }

    #[test]
    fn a_step_passes_over_rows_that_are_no_stop() {
        // Headings at 0 and 3, and the view shows three rows.
        let from = |step: ListStep, current| {
            step.target(
                Some(current),
                6,
                Ends::Stop,
                |row| row % 3 != 0,
                |from, to| to - from <= 2,
            )
        };
        assert_eq!(from(First, 5), Some(1));
        assert_eq!(from(Next, 2), Some(4));
        assert_eq!(from(Previous, 4), Some(2));
        assert_eq!(from(Previous, 1), Some(1));
        assert_eq!(from(PageDown, 1), Some(2), "not the heading it reaches");
        assert_eq!(from(PageDown, 2), Some(4));
        // A row taller than the view still leads to the next.
        let alone = |step: ListStep, current| {
            step.target(Some(current), 6, Ends::Stop, |_| true, |_, _| false)
        };
        assert_eq!(alone(PageDown, 2), Some(3));
        assert_eq!(alone(PageUp, 2), Some(1));
        let empty = Next.target(Some(0), 0, Ends::Wrap, |_| true, |_, _| true);
        assert_eq!(empty, None);
    }
}
