//! Exact tool bodies within the lifetime of one Claude adapter. The tool
//! index separately owns correlation and decides when these bodies expire.
#[cfg(test)]
pub(super) use super::super::spill::RESIDENT_BYTES;
pub(super) use super::super::spill::{Bodies, Body};
use crate::chat::{ChangeKind, CommandAction, FileChange, Item, ItemContent, ToolStatus};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Command(CommandAction),
    Agent,
    SendMessage,
    Skill,
    Placeholder,
    Tool,
    Changes,
}

pub(super) struct Tool {
    pub(super) kind: Kind,
    pub(super) status: Option<ToolStatus>,
    pub(super) body: Body<Item>,
}

impl Tool {
    pub(super) fn save(bodies: &mut Bodies, item: &Item, replacing: Option<&Self>) -> Self {
        let kind = match &item.content {
            ItemContent::Command { action, .. } => Kind::Command(*action),
            ItemContent::Tool { name, .. } if name == "Agent" => Kind::Agent,
            ItemContent::Tool { name, .. } if name == "SendMessage" => Kind::SendMessage,
            ItemContent::Tool { name, .. } if name == "Skill" => Kind::Skill,
            ItemContent::Tool { name, input, .. } if name == "Tool" && input.is_empty() => {
                Kind::Placeholder
            }
            ItemContent::Changes { .. } => Kind::Changes,
            _ => Kind::Tool,
        };
        Self {
            kind,
            status: item.content.status(),
            body: bodies.save(item, bytes(item), replacing.map(|old| &old.body)),
        }
    }

    pub(super) fn load(&self, bodies: &Bodies) -> Option<Item> {
        let mut item = bodies.load(&self.body)?;
        if let (Some(status), Some(cached)) = (item.content.status_mut(), self.status) {
            *status = cached;
        }
        Some(item)
    }
}

/// Cloning these values allocates one copy of each string's length and one
/// array of the changes' length. Count the nested arrays and rename paths as
/// well as the payload metric used for transcript limits.
fn bytes(item: &Item) -> usize {
    let changes = match &item.content {
        ItemContent::Changes { changes, .. } => {
            changes.len() * std::mem::size_of::<FileChange>()
                + changes
                    .iter()
                    .map(|change| match &change.kind {
                        ChangeKind::Renamed { from } => from.len(),
                        _ => 0,
                    })
                    .sum::<usize>()
        }
        _ => 0,
    };
    std::mem::size_of::<Item>() + item.id.len() + item.content.byte_len() + changes
}
