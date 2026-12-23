//! What a conversation says of a finish it holds back for a moment, while
//! cagents finds out whether the agent goes on by itself. Until that is
//! known the conversation reads as working, so an agent that goes on is
//! never announced as finished first.

use super::{Event, ItemContent, Role, Snapshot, latest::Latest};
use crate::notifications::{Content, Evidence};
use serde::{Deserialize, Serialize};

/// Who a turn answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Began {
    /// The person: their message began the turn or joined it.
    Person,
    /// Anyone else, such as cagents, another agent or a schedule.
    Other,
}

/// The conversation's last turn, as far as this process saw it start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastTurn {
    /// [`Snapshot::turn_generation`] of the turn.
    pub generation: u64,
    pub began: Began,
    /// Whether the conversation's own agent used a tool in it. A subagent's
    /// tools don't count.
    pub used_tools: bool,
}

/// A finish that is held back, as it is to be told of once it is let go.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldFinish {
    /// The notice of it. Absent while the provider hasn't said how the turn
    /// ended.
    pub notice: Option<(Evidence, Content)>,
    pub latest: Latest,
    pub finished_at: Option<u64>,
}

impl Snapshot {
    /// Follows the live turn, ahead of `event` being projected.
    pub fn observe_turn(&mut self, event: &Event) {
        match event {
            Event::TurnStarted => {
                self.last_turn = Some(LastTurn {
                    generation: self.turn_generation.wrapping_add(1),
                    began: if std::mem::take(&mut self.person_spoke) {
                        Began::Person
                    } else {
                        Began::Other
                    },
                    used_tools: false,
                });
            }
            // Nothing is known of how such a turn began.
            Event::TurnAdopted | Event::Reset { .. } => {
                self.last_turn = None;
                self.person_spoke = false;
            }
            Event::Item(item) if item.role == Role::User => {
                if item.reader_message() {
                    match &mut self.last_turn {
                        Some(turn) if self.parent_turn_active => turn.began = Began::Person,
                        _ => self.person_spoke = true,
                    }
                }
            }
            Event::Item(item) => {
                if self.parent_turn_active
                    && item.role == Role::Assistant
                    && matches!(
                        item.content,
                        ItemContent::Command { .. }
                            | ItemContent::Changes { .. }
                            | ItemContent::WebSearch { .. }
                            | ItemContent::Tool { .. }
                    )
                    && let Some(turn) = &mut self.last_turn
                {
                    turn.used_tools = true;
                }
            }
            _ => {}
        }
    }

    /// [`Self::last_turn`], where a run of the schedule is never the
    /// person's, though its prompt may read as theirs.
    pub fn latest_turn(&self) -> Option<LastTurn> {
        self.last_turn.map(|turn| LastTurn {
            began: if self.scheduled_turn {
                Began::Other
            } else {
                turn.began
            },
            ..turn
        })
    }

    /// Makes a copy that leaves this process say what [`Self::activity`]
    /// says: a held finish isn't told of, so the turn is still under way.
    pub fn conceal_held_finish(&mut self) {
        if std::mem::take(&mut self.finish_held) {
            self.busy = true;
            self.finished_at = None;
            // The provider's words are those of a conversation at rest.
            self.detail.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent::ActivityState,
        chat::{DeliveryKind, Item, Phase, ToolStatus},
    };

    fn item(role: Role, content: ItemContent) -> Event {
        Event::Item(Item {
            started_at: None,
            id: "item".into(),
            role,
            content,
            at: None,
        })
    }

    fn says(role: Role) -> Event {
        item(
            role,
            ItemContent::Text {
                text: "Words".into(),
                thinking: false,
                phase: Phase::Final,
            },
        )
    }

    fn mail() -> Event {
        item(
            Role::User,
            ItemContent::Delivery {
                kind: DeliveryKind::Message,
                from: "cagents".into(),
                sender: String::new(),
                summary: "Go on".into(),
                body: "Go on".into(),
            },
        )
    }

    fn tool() -> Event {
        item(
            Role::Assistant,
            ItemContent::Tool {
                name: "Read".into(),
                input: String::new(),
                output: String::new(),
                status: ToolStatus::Succeeded,
            },
        )
    }

    fn start(state: &mut Snapshot) {
        state.observe_turn(&Event::TurnStarted);
        state.turn_generation += 1;
        state.parent_turn_active = true;
    }

    #[test]
    fn a_turn_is_the_persons_when_they_begin_it_or_join_it() {
        let mut state = Snapshot::default();
        assert_eq!(state.latest_turn(), None);
        state.observe_turn(&says(Role::User));
        start(&mut state);
        state.observe_turn(&says(Role::Assistant));
        assert_eq!(
            state.latest_turn(),
            Some(LastTurn {
                generation: 1,
                began: Began::Person,
                used_tools: false,
            })
        );
        state.observe_turn(&tool());
        assert!(state.latest_turn().unwrap().used_tools);

        state.parent_turn_active = false;
        state.observe_turn(&mail());
        start(&mut state);
        assert_eq!(
            state.latest_turn(),
            Some(LastTurn {
                generation: 2,
                began: Began::Other,
                used_tools: false,
            })
        );
        state.observe_turn(&says(Role::User));
        assert_eq!(state.latest_turn().unwrap().began, Began::Person);
        state.scheduled_turn = true;
        assert_eq!(state.latest_turn().unwrap().began, Began::Other);

        state.observe_turn(&Event::TurnAdopted);
        assert_eq!(state.latest_turn(), None);
    }

    #[test]
    fn a_held_finish_reads_as_work_here_and_in_every_copy() {
        let mut state = Snapshot {
            finished_at: Some(7),
            detail: "Ready".into(),
            finish_held: true,
            ..Snapshot::default()
        };
        assert_eq!(state.activity(), ActivityState::Working);
        assert_eq!(state.settled_activity(), ActivityState::Idle);
        assert!(!state.has_finished() && !state.busy);
        let mut copy = state.clone();
        copy.conceal_held_finish();
        assert_eq!(copy.activity(), ActivityState::Working);
        assert!(copy.busy && copy.finished_at.is_none() && copy.detail.is_empty());

        state.finish_held = false;
        assert!(state.has_finished());
        let mut copy = state.clone();
        copy.conceal_held_finish();
        assert_eq!(copy, state);
    }
}
