//! Placing a reader's message within the parent turn as it reaches the
//! transcript: a steer into work under way, or the start of a turn.

use super::super::{Event, Role};

/// What the provider's events have said so far of the parent turn: whether
/// one is under way and whether the agent has said or done anything in it.
///
/// A reader's message first seen once the turn began and the agent was at
/// work reached work under way: a steer, whether the reader steered it, sent
/// it now, or the provider took it into the running turn itself. One that
/// begins a turn arrives before the agent's first word in it, on either side
/// of the turn's start, as providers differ in which they report first. The
/// store keeps the place a message first had when the provider repeats it.
///
/// A provider that takes a queued message into the same run once it would
/// otherwise stop (OMP) has that message read as a steer, which errs toward
/// keeping the work before it in view.
#[derive(Debug, Default)]
pub(super) struct TurnWork {
    active: bool,
    worked: bool,
}

impl TurnWork {
    /// Follows `event` into the turn, marking a reader's message in it as a
    /// steer when it reaches work under way. `adopted` says, for a turn found
    /// already running, whether the agent said or did anything since the
    /// reader's message that began it.
    pub(super) fn place(&mut self, event: &mut Event, adopted: impl FnOnce() -> bool) {
        match event {
            Event::TurnStarted => {
                self.active = true;
                self.worked = false;
            }
            Event::TurnAdopted => {
                self.active = true;
                self.worked = adopted();
            }
            Event::TurnSettled
            | Event::TurnFinished { .. }
            | Event::Reset { .. }
            | Event::Exited { .. }
            | Event::Status { busy: false, .. } => *self = Self::default(),
            Event::Item(item) if item.reader_message() => {
                if self.active && self.worked {
                    item.set_steered(true);
                }
            }
            Event::Item(item) => self.observe_work(item.role == Role::Assistant),
            Event::TextDelta { role, .. } => self.observe_work(*role == Role::Assistant),
            Event::ToolInputDelta { .. }
            | Event::OutputDelta { .. }
            | Event::ToolSettlement { parent: None, .. } => self.observe_work(true),
            _ => {}
        }
    }

    fn observe_work(&mut self, work: bool) {
        self.worked |= self.active && work;
    }
}
