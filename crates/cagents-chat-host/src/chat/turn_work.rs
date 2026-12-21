//! Placing a reader's message within the parent turn as it reaches the
//! transcript: a steer into work under way, or one that begins an exchange.

use super::{Event, Item, ItemContent, Role};

/// What has been seen so far of the parent turn: whether one is under way,
/// whether the reader's message that began it has arrived, and whether the
/// agent has said or done anything since.
///
/// A reader's message is a steer ([`Phase::Steer`](super::Phase::Steer))
/// when it reaches a turn that its opening message already began and that
/// the agent has been at work on since. The message that begins a turn
/// never is, on either side of the turn's start (Claude and ACP report it
/// before the start, Codex after) and whatever the provider reports ahead of
/// it, such as a hook's prompt. Nor is one the reader queued for after the
/// turn that the provider took into the same run once it would otherwise
/// have stopped, as OMP does: the adapter names those, and each begins an
/// exchange of its own. A message the transcript already holds, as when the
/// provider repeats it, keeps the place it first had and is not placed again.
///
/// A message whose provider gives no turn start, or one read from a history
/// that records none, is never placed as a steer.
#[derive(Debug, Default)]
pub(crate) struct TurnWork {
    /// A parent turn is under way.
    active: bool,
    /// The reader's message that began the turn under way has arrived.
    opened: bool,
    /// A reader's message arrived while no turn was under way, so it opens
    /// the next one to start.
    awaiting: bool,
    /// The agent said or did something since the turn's opening message.
    worked: bool,
}

impl TurnWork {
    /// Follows a live `event` into the turn, placing a reader's message in
    /// it. `follow_up` says whether the adapter knows a message to be one
    /// the reader queued for after the turn; `held` whether the transcript
    /// already holds an item; `adopted` whether, for a turn found already
    /// running, the agent said or did anything since the reader's message
    /// that began it.
    pub(crate) fn place(
        &mut self,
        event: &mut Event,
        follow_up: impl Fn(&str) -> bool,
        held: impl Fn(&str) -> bool,
        adopted: impl FnOnce() -> bool,
    ) {
        match event {
            Event::TurnStarted => {
                let opened = std::mem::take(&mut self.awaiting);
                self.begin();
                self.opened = opened;
            }
            Event::TurnAdopted => {
                self.begin();
                self.opened = true;
                self.worked = adopted();
            }
            Event::TurnSettled
            | Event::TurnFinished { .. }
            | Event::Reset { .. }
            | Event::Exited { .. }
            | Event::Status { busy: false, .. } => *self = Self::default(),
            // A repeat neither opens a turn nor steers one.
            Event::Item(item) if opens(item) && held(&item.id) => {}
            Event::Item(item) => {
                let follow_up = item.reader_message() && follow_up(&item.id);
                self.place_item(item, follow_up);
            }
            Event::TextDelta { role, .. } => {
                if *role == Role::Assistant {
                    self.work();
                }
            }
            Event::ToolInputDelta { .. }
            | Event::OutputDelta { .. }
            | Event::ToolSettlement { parent: None, .. } => self.work(),
            _ => {}
        }
    }

    /// A turn begins, as one read from history does at its start.
    pub(crate) fn begin(&mut self) {
        *self = Self {
            active: true,
            ..Self::default()
        };
    }

    /// Places `item` in the turn, or counts it as the agent's work.
    /// `follow_up` marks a reader's message queued for after the turn.
    pub(crate) fn place_item(&mut self, item: &mut Item, follow_up: bool) {
        let reader = item.reader_message();
        if !opens(item) {
            if item.role == Role::Assistant {
                self.work();
            }
            return;
        }
        if !self.active {
            self.awaiting = true;
        } else if !self.opened || reader && follow_up {
            // It begins the exchange the agent now works on.
            self.opened = true;
            self.worked = false;
        } else if reader && self.worked {
            item.set_steered(true);
        }
    }

    /// The agent said or did something, as a call read from history that
    /// no item describes yet.
    pub(crate) fn work(&mut self) {
        self.worked |= self.active && self.opened;
    }
}

/// Whether `item` can begin a turn: the reader's message, or what another
/// agent sends, which begins one as the reader's does but never steers one.
fn opens(item: &Item) -> bool {
    item.reader_message()
        || item.role == Role::User && matches!(item.content, ItemContent::Delivery { .. })
}

#[cfg(test)]
impl TurnWork {
    /// Places a provider's `step` as the actor does, returning the words of
    /// each reader's message in it with whether it steered.
    pub(crate) fn place_step(&mut self, step: &mut super::protocol::Step) -> Vec<(String, bool)> {
        let super::protocol::Step {
            events, follow_ups, ..
        } = step;
        let mut placed = Vec::new();
        for event in events {
            self.place(
                event,
                |id| follow_ups.iter().any(|f| f == id),
                |_| false,
                || false,
            );
            if let Event::Item(item) = event
                && item.reader_message()
                && let ItemContent::Text { text, .. } = &item.content
            {
                placed.push((text.clone(), item.steered()));
            }
        }
        placed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::Phase;

    fn text(id: &str, role: Role) -> Item {
        Item {
            id: id.into(),
            role,
            content: ItemContent::Text {
                text: id.into(),
                thinking: false,
                phase: Phase::Final,
            },
            started_at: None,
            at: None,
        }
    }

    /// Feeds `events` to a turn, returning the reader's messages as placed.
    fn placed(turn: &mut TurnWork, events: Vec<Event>, follow_ups: &[&str]) -> Vec<(String, bool)> {
        let mut placed = Vec::new();
        for mut event in events {
            turn.place(
                &mut event,
                |id| follow_ups.contains(&id),
                |_| false,
                || false,
            );
            if let Event::Item(item) = event
                && item.reader_message()
            {
                let steered = item.steered();
                placed.push((item.id, steered));
            }
        }
        placed
    }

    fn expect(placements: &[(&str, bool)]) -> Vec<(String, bool)> {
        placements
            .iter()
            .map(|&(id, steered)| (id.to_owned(), steered))
            .collect()
    }

    #[test]
    fn what_a_provider_reports_before_the_opening_message_is_not_work_it_steers() {
        // Codex reports a hook's prompt, as the agent's, ahead of the
        // message that began the turn.
        let mut turn = TurnWork::default();
        let events = vec![
            Event::TurnStarted,
            Event::Item(text("hook", Role::Assistant)),
            Event::Item(text("prompt", Role::User)),
            Event::Item(text("work", Role::Assistant)),
            Event::Item(text("steer", Role::User)),
        ];
        assert_eq!(
            placed(&mut turn, events, &[]),
            expect(&[("prompt", false), ("steer", true)])
        );
    }

    #[test]
    fn a_message_queued_for_after_the_turn_begins_an_exchange_wherever_it_arrives() {
        let mut turn = TurnWork::default();
        let events = vec![
            Event::Item(text("prompt", Role::User)),
            Event::TurnStarted,
            Event::Item(text("work", Role::Assistant)),
            Event::Item(text("queued", Role::User)),
            Event::Item(text("early", Role::User)),
            Event::Item(text("more", Role::Assistant)),
            Event::Item(text("steer", Role::User)),
        ];
        assert_eq!(
            placed(&mut turn, events, &["queued"]),
            expect(&[
                ("prompt", false),
                ("queued", false),
                ("early", false),
                ("steer", true)
            ])
        );
    }

    #[test]
    fn a_turn_found_running_was_opened_before_it_was_found() {
        let mut turn = TurnWork::default();
        let mut adopted = Event::TurnAdopted;
        turn.place(&mut adopted, |_| false, |_| false, || true);
        let mut steer = Event::Item(text("steer", Role::User));
        turn.place(&mut steer, |_| false, |_| false, || false);
        let Event::Item(steer) = steer else {
            unreachable!()
        };
        assert!(steer.steered());
    }
}
