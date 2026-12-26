//! What others gave an agent that its provider has yet to be given: the
//! prompts another agent or the CLI queued, for the queue of its conversation.
use super::{Deserialize, Serialize};
use crate::model::TerminalId;

/// What a window asks about the work that waits for the agent of a chat.
/// Either is answered with what waits then.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Request {
    Read(TerminalId),
    /// The person drops the [`Entry`] of this ID, which then never goes to
    /// the agent. Whoever gave it can see that.
    Remove {
        chat: TerminalId,
        id: uuid::Uuid,
    },
}

/// The bytes of a prompt that are sent, which is more than a row shows.
pub const TEXT_BYTES: usize = 2048;

/// One prompt that waits, in the order they go.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub id: uuid::Uuid,
    /// `None` where who gave it is not known.
    pub from: Option<Sender>,
    /// The start of it, as it was written, up to [`TEXT_BYTES`].
    pub text: String,
    /// The files it carries.
    #[serde(default)]
    pub files: usize,
    #[serde(default)]
    pub waits: For,
    /// Whether it also waits for what the person has queued in the
    /// conversation itself, as a message does, and whatever is behind one.
    #[serde(default)]
    pub after_person: bool,
    /// When [`Self::waits`] is [`For::Slot`], what currently holds the agent
    /// slots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slots: Option<crate::agent_execution::concurrency::SlotOccupancy>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sender {
    /// The person, from the CLI outside every session.
    Person,
    /// cagents itself, of something it watches for the agent.
    Cagents,
    /// Another conversation or terminal, by its title if it has one.
    Chat { title: Option<String> },
}

/// What an [`Entry`] waits for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum For {
    /// A slot under the limit on agents at once.
    Slot,
    /// Usage on the agent's account.
    Usage,
    /// The agent's account or model to take work again, for another reason
    /// than usage, such as a sign-in.
    Access,
    /// A later version of cagents, which was there before and which this
    /// needs.
    Newer,
    /// The agent's turn, or something a later daemon names.
    #[default]
    #[serde(other)]
    Turn,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_a_later_daemon_names_reads_as_the_turn() {
        let entry: Entry = serde_json::from_str(
            r#"{"id":"00000000-0000-0000-0000-000000000001","from":null,"text":"Go on","waits":"moon","more":1}"#,
        )
        .unwrap();
        assert_eq!(entry.waits, For::Turn);
        assert_eq!(serde_json::to_string(&For::Newer).unwrap(), r#""newer""#);
        assert_eq!(entry.files, 0);
        assert!(!entry.after_person);
        assert_eq!(entry.slots, None);
    }

    #[test]
    fn a_removal_keeps_its_form() {
        let id = uuid::Uuid::from_u128(2);
        let request = Request::Remove {
            chat: TerminalId::from_uuid(uuid::Uuid::from_u128(1)),
            id,
        };
        let json = r#"{"remove":{"chat":"00000000-0000-0000-0000-000000000001","id":"00000000-0000-0000-0000-000000000002"}}"#;
        assert_eq!(serde_json::to_string(&request).unwrap(), json);
        assert_eq!(serde_json::from_str::<Request>(json).unwrap(), request);
    }
}
