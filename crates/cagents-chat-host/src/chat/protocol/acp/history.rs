//! A resumed conversation's history, as `session/load` replays it.
//!
//! ACP has no history paging: an agent answers `session/load` only after it
//! has streamed the whole conversation as ordinary session updates. Those
//! updates are folded here into the items they make, keeping the newest that
//! fit the bounds, and published as one `History` event once the load is
//! answered. A long conversation therefore costs a bounded buffer rather
//! than one transcript event per chunk.
use super::super::image_references::restore_list;
use super::super::saved_plan::SavedPlan;
use crate::chat::{Event, Item, ItemContent, OpeningTitle, Phase, PlanStep, Role};
use std::collections::{HashMap, VecDeque};

/// The most replayed items kept; older ones are left out, with a note.
pub(super) const MAX_ITEMS: usize = 2048;
/// The most replayed text and output kept, counted the same way.
const MAX_BYTES: usize = 24 * 1024 * 1024;
/// A single replayed message keeps no more than this of its text.
const MAX_TEXT: usize = 4 * 1024 * 1024;

pub(super) const TRUNCATED_ID: &str = crate::chat::asked::EARLIER_LEFT_OUT;

/// The user's text being replayed. It is more than one message where the agent
/// doesn't say that another began.
struct UserText {
    ordinal: u64,
    /// Where in it another message may begin.
    starts: Vec<usize>,
    /// The images it carried, each with how much of the text came before it.
    images: Vec<(u64, usize)>,
}

#[derive(Default)]
pub(super) struct Replay {
    items: VecDeque<Item>,
    /// The ordinal of `items[0]`; an ordinal below it was dropped.
    first: u64,
    ordinals: HashMap<String, u64>,
    bytes: usize,
    dropped: bool,
    /// The opening may have scrolled out of the bounded replay before it
    /// reaches the store that can derive a title from it.
    opening_title: Option<OpeningTitle>,
    /// The user's message being replayed and the images it carried, so the
    /// image list cagents appended when sending it can be read back.
    user: Option<UserText>,
    /// The next of the user's text may begin another message.
    may_begin: bool,
    /// The plan the conversation opens with. A replay marks no turns, so each
    /// message of the person's is taken to start one.
    plan: SavedPlan,
}

impl Replay {
    /// The user's text that comes next goes on in the same item, though nothing
    /// says that it is of the same message.
    pub fn may_begin_message(&mut self) {
        self.may_begin = true;
    }

    /// Folds a transcript event into the history. Any other event describes
    /// the session's current state rather than its past, and is handed back
    /// to be published as it is.
    pub fn absorb(&mut self, event: Event) -> Option<Event> {
        match event {
            Event::TextDelta {
                id,
                role,
                thinking,
                delta,
            } => {
                let may_begin = std::mem::take(&mut self.may_begin);
                let continues = role == Role::User
                    && self
                        .user
                        .as_ref()
                        .is_some_and(|user| self.ordinals.get(&id) == Some(&user.ordinal));
                self.close_user_unless(continues);
                if role == Role::User && !continues {
                    self.plan.turn_started();
                }
                if let Some(item) = self.get_mut(&id)
                    && let ItemContent::Text { text, .. } = &mut item.content
                {
                    let room = MAX_TEXT.saturating_sub(text.len());
                    let delta = prefix(&delta, room);
                    let start = text.len();
                    text.push_str(delta);
                    self.bytes += delta.len();
                    if continues
                        && may_begin
                        && !delta.is_empty()
                        && let Some(user) = &mut self.user
                    {
                        user.starts.push(start);
                    }
                } else {
                    let ordinal = self.push(Item {
                        started_at: None,
                        id,
                        role,
                        content: ItemContent::Text {
                            text: prefix(&delta, MAX_TEXT).to_owned(),
                            thinking,
                            phase: Phase::Final,
                        },
                        at: None,
                    });
                    if role == Role::User {
                        self.user = Some(UserText {
                            ordinal,
                            starts: Vec::new(),
                            images: Vec::new(),
                        });
                    }
                }
                self.trim();
                None
            }
            Event::Item(item) => {
                let user_image =
                    item.role == Role::User && matches!(item.content, ItemContent::Image { .. });
                if !user_image {
                    self.close_user_unless(false);
                }
                if item.role == Role::User {
                    self.plan.turn_started();
                }
                let replaced = self.ordinals.get(&item.id).copied();
                match replaced {
                    Some(ordinal) if ordinal >= self.first => {
                        let index = (ordinal - self.first) as usize;
                        self.bytes = self.bytes.saturating_sub(size(&self.items[index]));
                        self.bytes += size(&item);
                        self.items[index] = item;
                    }
                    // A revision of something already dropped stays dropped
                    // rather than reappearing out of place.
                    Some(_) => {}
                    None => {
                        let ordinal = self.push(item);
                        if user_image {
                            let before = self.user_text().map_or(0, str::len);
                            self.user
                                .get_or_insert(UserText {
                                    ordinal: u64::MAX,
                                    starts: Vec::new(),
                                    images: Vec::new(),
                                })
                                .images
                                .push((ordinal, before));
                        }
                    }
                }
                self.trim();
                None
            }
            Event::Plan { steps } => {
                self.plan.publish(steps);
                None
            }
            // A subagent's replayed step is as old as the rest of it.
            Event::SubagentItem { id, item } => Some(Event::SubagentHistory {
                id,
                items: vec![item],
            }),
            other => Some(other),
        }
    }

    /// The retained history, oldest first, any title from its omitted
    /// start, and the plan the conversation's last turn left.
    pub fn finish(mut self) -> (Vec<Item>, Option<OpeningTitle>, Option<Vec<PlanStep>>) {
        self.close_user_unless(false);
        self.trim();
        let mut items = Vec::from(self.items);
        // A message of images alone has no words once their list is off it.
        items.retain(|item| {
            item.role != Role::User
                || !matches!(&item.content, ItemContent::Text { text, .. } if text.is_empty())
        });
        if self.dropped {
            items.insert(
                0,
                Item {
                    started_at: None,
                    id: TRUNCATED_ID.into(),
                    role: Role::System,
                    content: ItemContent::Text {
                        text: "Earlier parts of this conversation are not shown: it is longer than cagents loads when resuming it.".into(),
                        thinking: false,
                        phase: Phase::Final,
                    },
                    at: None,
                },
            );
        }
        (items, self.opening_title, self.plan.pinned())
    }

    fn get_mut(&mut self, id: &str) -> Option<&mut Item> {
        let ordinal = *self.ordinals.get(id)?;
        let index = ordinal.checked_sub(self.first)? as usize;
        self.items.get_mut(index)
    }

    fn push(&mut self, item: Item) -> u64 {
        let ordinal = self.first + self.items.len() as u64;
        self.bytes += size(&item);
        self.ordinals.insert(item.id.clone(), ordinal);
        self.items.push_back(item);
        ordinal
    }

    fn trim(&mut self) {
        while self.items.len() > MAX_ITEMS || (self.bytes > MAX_BYTES && self.items.len() > 1) {
            let Some(item) = self.items.pop_front() else {
                break;
            };
            OpeningTitle::observe(&mut self.opening_title, &item);
            self.bytes = self.bytes.saturating_sub(size(&item));
            self.ordinals.remove(&item.id);
            self.first += 1;
            self.dropped = true;
        }
    }

    /// What is kept of the user's text being replayed.
    fn user_text(&self) -> Option<&str> {
        let index = self.user.as_ref()?.ordinal.checked_sub(self.first)?;
        match &self.items.get(index as usize)?.content {
            ItemContent::Text { text, .. } => Some(text),
            _ => None,
        }
    }

    /// Ends the user's text being replayed, unless `continues`, and tells the
    /// messages in it apart.
    fn close_user_unless(&mut self, continues: bool) {
        if continues {
            return;
        }
        let messages = match (&self.user, self.user_text()) {
            (Some(user), Some(text)) if !user.starts.is_empty() => {
                crate::chat::asked::messages(text, &user.starts)
            }
            _ => Vec::new(),
        };
        let Some(user) = self.user.take() else {
            return;
        };
        if messages.is_empty() {
            let images = user.images.into_iter().map(|(ordinal, _)| ordinal);
            self.restore_images(user.ordinal, images.collect());
            return;
        }
        // Nothing but its images follows the text.
        let at = (user.ordinal - self.first) as usize;
        let mut kept = self.items.split_off(at).into_iter();
        let Some(text) = kept.next() else {
            return;
        };
        let images: Vec<Item> = kept.collect();
        for item in std::iter::once(&text).chain(&images) {
            self.bytes = self.bytes.saturating_sub(size(item));
        }
        let befores: Vec<usize> = user.images.iter().map(|(_, before)| *before).collect();
        let mut images = images.into_iter().zip(befores).peekable();
        let ends: Vec<usize> = messages.iter().skip(1).map(|(start, _)| *start).collect();
        for (index, (_, message)) in messages.into_iter().enumerate() {
            let mut item = text.clone();
            if index > 0 {
                item.id = format!("{}/{}", text.id, index + 1);
            }
            if let ItemContent::Text { text, .. } = &mut item.content {
                *text = message;
            }
            let ordinal = self.push(item);
            let mut carried = Vec::new();
            while let Some((image, _)) =
                images.next_if(|(_, before)| ends.get(index).is_none_or(|end| before <= end))
            {
                carried.push(self.push(image));
            }
            self.restore_images(ordinal, carried);
        }
    }

    /// Reads back the `images` a message of the user's carried from the list
    /// cagents appended to its text.
    fn restore_images(&mut self, text_ordinal: u64, images: Vec<u64>) {
        if images.is_empty() {
            return;
        }
        let index = |ordinal: u64| ordinal.checked_sub(self.first).map(|index| index as usize);
        let (ordinals, sources): (Vec<u64>, Vec<String>) = images
            .iter()
            .filter_map(|ordinal| match &self.items.get(index(*ordinal)?)?.content {
                ItemContent::Image { path, .. } => Some((*ordinal, path.clone())),
                _ => None,
            })
            .unzip();
        if sources.len() != images.len() {
            return;
        }
        let Some(text_index) = index(text_ordinal) else {
            return;
        };
        let Some(Item {
            content: ItemContent::Text { text, .. },
            ..
        }) = self.items.get(text_index)
        else {
            return;
        };
        let restored = match restore_list(text, &sources) {
            Some((plain, references)) => Some((plain.to_owned(), ordinals, references)),
            // The list has only the images that went inline, not what went
            // beside them as links.
            None => {
                let (ordinals, sources): (Vec<u64>, Vec<String>) = ordinals
                    .into_iter()
                    .zip(sources)
                    .filter(|(_, source)| source.starts_with("data:"))
                    .unzip();
                restore_list(text, &sources)
                    .map(|(plain, references)| (plain.to_owned(), ordinals, references))
            }
        };
        let Some((plain, ordinals, references)) = restored else {
            return;
        };
        if let Some(Item {
            content: ItemContent::Text { text, .. },
            ..
        }) = self.items.get_mut(text_index)
        {
            *text = plain;
        }
        for (ordinal, restored) in ordinals.into_iter().zip(references) {
            if let Some(Item {
                content:
                    ItemContent::Image {
                        reference,
                        description,
                        ..
                    },
                ..
            }) = index(ordinal).and_then(|index| self.items.get_mut(index))
                && let Some(restored) = restored
            {
                *description = restored.label();
                *reference = Some(restored);
            }
        }
    }
}

/// Exclude courier prompts from title inference even before Store can verify
/// their seals. Keep authentication and delivery projection in Store.
fn prefix(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// What an item costs the history's byte budget: the text and output it
/// carries, which is what grows with a conversation.
fn size(item: &Item) -> usize {
    item.id.len()
        + match &item.content {
            ItemContent::Text { text, .. } => text.len(),
            ItemContent::Command {
                command, output, ..
            } => command.len() + output.len(),
            ItemContent::Changes { changes, .. } => changes
                .iter()
                .map(|change| change.path.len() + change.diff.len())
                .sum(),
            ItemContent::Tool { input, output, .. } => input.len() + output.len(),
            ItemContent::Image { path, .. } => path.len(),
            ItemContent::WebSearch { query, .. } => query.len(),
            ItemContent::Delivery { body, .. } => body.len(),
        }
}
