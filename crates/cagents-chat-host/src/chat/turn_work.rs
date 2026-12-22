//! Placing a reader's message within the parent turn as it reaches the
//! transcript: a steer into work under way, or one that begins an exchange.

use super::protocol::{COMPACT_CONTEXT, HOOK_CONTEXT};
use super::{Event, Item, ItemContent, Role};
use crate::agent_execution::mailbox::may_be_frame;

/// What has been seen so far of the parent turn: whether one is under way,
/// whether the reader began it, and whether the agent has said or done
/// anything in it.
///
/// A reader's message is a steer ([`Phase::Steer`](super::Phase::Steer))
/// when it reaches work in a turn the reader began. In a turn that began
/// otherwise, with another agent's delivery, on a schedule or by the provider
/// alone, as with a goal it carries on with, the reader's first message
/// begins an exchange and those after it steer: what they had asked before
/// was over, whatever the agent has gone on to do. The message that begins a
/// turn never is a steer, on
/// either side of the turn's start (Claude and ACP report it before the
/// start, Codex after) and whatever the harness does ahead of it
/// ([`works`]). Nor is one the reader queued for after the turn that the
/// provider took into the same run once it would otherwise have stopped, as
/// OMP does: the adapter names those, and each begins an exchange of its
/// own. A message the transcript already holds, as when the provider repeats
/// it, keeps the place it first had and is not placed again.
///
/// A message whose provider gives no turn start, or one read from a history
/// that records none, is never placed as a steer.
#[derive(Debug, Default)]
pub(crate) struct TurnWork {
    /// A parent turn is under way.
    active: bool,
    /// The reader began the turn under way, or an exchange in it; or they
    /// have sent the message that is about to begin one.
    asked: bool,
    /// The agent said or did something in it, since the newest message that
    /// began an exchange there.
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
            Event::TurnStarted => self.begin(),
            Event::TurnAdopted => {
                self.begin();
                // Nothing says what began it, and most turns are the reader's.
                self.asked = true;
                self.worked = adopted();
            }
            Event::TurnSettled
            | Event::TurnFinished { .. }
            | Event::Reset { .. }
            | Event::Exited { .. }
            | Event::Status { busy: false, .. } => *self = Self::default(),
            // A repeat is not placed again, but the turn may begin with it.
            Event::Item(item) if item.reader_message() && held(&item.id) => {
                self.asked |= !self.worked;
            }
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
            asked: self.asked && !self.worked,
            worked: false,
        };
    }

    /// Places `item` in the turn, or counts it as the agent's work.
    /// `follow_up` marks a reader's message queued for after the turn.
    pub(crate) fn place_item(&mut self, item: &mut Item, follow_up: bool) {
        if works(item) {
            self.work();
        } else if item.reader_message() && !may_be_frame(item) {
            // A message cagents delivered is a frame in a saved conversation,
            // where its seal is yet to be checked, and is not the reader's.
            if self.worked && self.asked && !follow_up {
                item.set_steered(true);
            } else {
                // It begins the exchange the agent now works on.
                self.asked = true;
                self.worked = false;
            }
        }
    }

    /// The agent said or did something, as a call read from history that
    /// no item describes yet.
    pub(crate) fn work(&mut self) {
        self.worked |= self.active;
    }
}

/// Whether `item` is something the agent said or did, rather than a step the
/// harness takes for itself. Codex reports those among the turn's work, and
/// can ahead of the message that began the turn: a hook's prompt, or making
/// room for that message by compacting.
fn works(item: &Item) -> bool {
    item.role == Role::Assistant
        && !matches!(&item.content, ItemContent::Tool { name, .. }
            if name == HOOK_CONTEXT || name == COMPACT_CONTEXT)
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

    fn step(name: &str) -> Item {
        Item {
            content: ItemContent::Tool {
                name: name.into(),
                input: String::new(),
                output: String::new(),
                status: crate::chat::ToolStatus::Succeeded,
            },
            ..text(name, Role::Assistant)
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
        // Codex reports a hook's prompt, and compacting to make room, as the
        // agent's steps ahead of the message that began the turn.
        let mut turn = TurnWork::default();
        let events = vec![
            Event::TurnStarted,
            Event::Item(step(HOOK_CONTEXT)),
            Event::Item(step(COMPACT_CONTEXT)),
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
    fn the_first_message_into_a_turn_the_reader_did_not_begin_begins_an_exchange() {
        let message = |id: &str, content| Item {
            content,
            ..text(id, Role::User)
        };
        let report = message(
            "report",
            ItemContent::Delivery {
                kind: crate::chat::DeliveryKind::Report,
                from: "Survey".into(),
                sender: String::new(),
                summary: String::new(),
                body: "Done.".into(),
            },
        );
        // As a saved conversation holds one cagents delivered.
        let framed = message(
            "framed",
            ItemContent::Text {
                text: "[cagents message from session 1234 \"Survey\"]\nDone.".into(),
                thinking: false,
                phase: Phase::Final,
            },
        );
        // Another agent began the turn, or the provider went on by itself, as
        // with a goal or a job of its own.
        for begun_by in [Some(report), Some(framed), None] {
            let mut turn = TurnWork::default();
            // The turn before was the reader's, and is over.
            placed(
                &mut turn,
                vec![
                    Event::Item(text("prompt", Role::User)),
                    Event::TurnStarted,
                    Event::Item(text("answer", Role::Assistant)),
                    Event::TurnSettled,
                ],
                &[],
            );
            let mut events: Vec<_> = begun_by.into_iter().map(Event::Item).collect();
            events.extend([
                Event::TurnStarted,
                Event::Item(text("work", Role::Assistant)),
                Event::Item(text("begins", Role::User)),
                Event::Item(text("more work", Role::Assistant)),
                Event::Item(text("steer", Role::User)),
            ]);
            let placed = placed(&mut turn, events, &[]);
            assert_eq!(
                placed[placed.len() - 2..],
                expect(&[("begins", false), ("steer", true)])
            );
        }
    }

    #[test]
    fn an_image_is_placed_as_words_are() {
        let image = |id: &str| Item {
            content: ItemContent::Image {
                path: "/shot.png".into(),
                description: String::new(),
                reference: None,
                steered: false,
            },
            ..text(id, Role::User)
        };
        let mut turn = TurnWork::default();
        let events = vec![
            Event::TurnStarted,
            Event::Item(image("prompt")),
            Event::Item(text("work", Role::Assistant)),
            Event::Item(image("steer")),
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
