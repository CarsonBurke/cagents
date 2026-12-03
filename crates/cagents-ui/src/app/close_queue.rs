//! Window-local scheduling for pane closes and the strip's commit callback.

use std::collections::VecDeque;

use crate::model::CardId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct QueuedCardClose {
    pub(super) card: CardId,
    pub(super) unasked: bool,
    pub(super) preserve_source: bool,
}

pub(super) enum Transition {
    Enqueue(QueuedCardClose),
    Withdraw(CardId),
    BeginDrain,
    TakeNext,
    EndDrain,
    RemovalScheduled,
    CommitDelivered {
        card: CardId,
        reserved: Option<CardId>,
    },
    RemovalAbandoned(CardId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Effect {
    None,
    DrainQueue,
    ClosePane(QueuedCardClose),
}

#[derive(Default)]
pub(super) struct State {
    waiting: VecDeque<QueuedCardClose>,
    /// Starting the next close can synchronously dispatch a whole update.
    /// The outer drain owns the queue until that update returns.
    draining: bool,
    /// A commit reached this removal, which may still be waiting on one
    /// of the async closes it started. Scheduling a fresh commit clears it.
    delivered_commit: Option<CardId>,
}

impl State {
    pub(super) fn update(&mut self, event: Transition) -> Effect {
        match event {
            Transition::Enqueue(request) => {
                if let Some(queued) = self
                    .waiting
                    .iter_mut()
                    .find(|queued| queued.card == request.card)
                {
                    queued.unasked |= request.unasked;
                    queued.preserve_source |= request.preserve_source;
                } else {
                    self.waiting.push_back(request);
                }
            }
            Transition::Withdraw(card) => self.waiting.retain(|queued| queued.card != card),
            Transition::BeginDrain => {
                if self.draining {
                    return Effect::None;
                }
                self.draining = true;
                return Effect::DrainQueue;
            }
            Transition::TakeNext if self.draining => {
                return self
                    .waiting
                    .pop_front()
                    .map_or(Effect::None, Effect::ClosePane);
            }
            Transition::TakeNext => {}
            Transition::EndDrain => self.draining = false,
            Transition::RemovalScheduled => self.delivered_commit = None,
            Transition::CommitDelivered { card, reserved } if reserved == Some(card) => {
                self.delivered_commit = Some(card);
            }
            Transition::RemovalAbandoned(card) if self.delivered_commit == Some(card) => {
                self.delivered_commit = None;
            }
            Transition::CommitDelivered { .. } | Transition::RemovalAbandoned(_) => {}
        }
        Effect::None
    }

    pub(super) fn is_empty(&self) -> bool {
        self.waiting.is_empty()
    }

    pub(super) fn len(&self) -> usize {
        self.waiting.len()
    }

    pub(super) fn contains(&self, card: CardId) -> bool {
        self.waiting.iter().any(|queued| queued.card == card)
    }

    pub(super) fn commit_delivered_for(&self, card: CardId) -> bool {
        self.delivered_commit == Some(card)
    }

    #[cfg(test)]
    pub(super) fn front(&self) -> Option<&QueuedCardClose> {
        self.waiting.front()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repeated_close_upgrades_its_request_without_taking_a_new_turn() {
        let mut queue = State::default();
        let first = QueuedCardClose {
            card: CardId::new(),
            unasked: false,
            preserve_source: true,
        };
        let next = QueuedCardClose {
            card: CardId::new(),
            unasked: false,
            preserve_source: false,
        };
        queue.update(Transition::Enqueue(first));
        queue.update(Transition::Enqueue(next));
        queue.update(Transition::Enqueue(QueuedCardClose {
            card: first.card,
            unasked: true,
            preserve_source: false,
        }));

        assert_eq!(queue.update(Transition::TakeNext), Effect::None);
        assert_eq!(queue.update(Transition::BeginDrain), Effect::DrainQueue);
        assert_eq!(queue.update(Transition::BeginDrain), Effect::None);
        assert_eq!(
            queue.update(Transition::TakeNext),
            Effect::ClosePane(QueuedCardClose {
                unasked: true,
                ..first
            }),
        );
        assert_eq!(queue.update(Transition::TakeNext), Effect::ClosePane(next));
        queue.update(Transition::EndDrain);
        assert!(queue.is_empty());
        assert_eq!(queue.update(Transition::BeginDrain), Effect::DrainQueue);
    }

    #[test]
    fn a_commit_callback_belongs_to_the_strip_reservation() {
        let mut queue = State::default();
        let card = CardId::new();
        let other = CardId::new();
        queue.update(Transition::CommitDelivered {
            card,
            reserved: Some(other),
        });
        assert!(!queue.commit_delivered_for(card));

        queue.update(Transition::CommitDelivered {
            card,
            reserved: Some(card),
        });
        queue.update(Transition::RemovalAbandoned(other));
        assert!(queue.commit_delivered_for(card));
        queue.update(Transition::RemovalScheduled);
        assert!(!queue.commit_delivered_for(card));

        queue.update(Transition::CommitDelivered {
            card,
            reserved: Some(card),
        });
        queue.update(Transition::RemovalAbandoned(card));
        assert!(!queue.commit_delivered_for(card));
    }
}
