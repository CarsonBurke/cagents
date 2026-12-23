//! Messages waiting in a chat that never go by themselves, as storage keeps
//! them.
//!
//! A version from before [`HeldFor`] was recorded sends by itself all it
//! finds in `chat_update_held`. So a message that only its reader sends, and
//! one with nothing recorded to tell whether it was sent, is stored at the
//! start of the chat's draft, which every version leaves to the reader. An
//! entry beside it says which part of that draft waits in the queue, and
//! this version puts it back there. Where the draft has changed since,
//! another version showed it to the reader, who has it as a draft now.
use super::*;
use crate::chat::Attachment;
use crate::model::{ChatDraftDelivery, HeldFor, SentAfter, UpdateHeldPrompt};
use std::borrow::Cow;

/// What of a chat's stored draft waits in its queue, and the draft without it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct ReaderHeld {
    /// Each with its place in the queue.
    held: Vec<(usize, UpdateHeldPrompt)>,
    #[serde(default)]
    draft: String,
    #[serde(default)]
    attachments: Vec<Attachment>,
    #[serde(default)]
    delivery: Option<ChatDraftDelivery>,
    #[serde(default)]
    sending: Option<SentAfter>,
}

impl ReaderHeld {
    /// The draft as stored: the messages in order, then what was written
    /// after them, and each file once.
    fn folded(&self) -> (String, Vec<Attachment>) {
        let text = self
            .held
            .iter()
            .map(|(_, prompt)| prompt.text.as_str())
            .chain(std::iter::once(self.draft.as_str()))
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        let mut attachments = Vec::new();
        for attachment in self
            .held
            .iter()
            .flat_map(|(_, prompt)| &prompt.attachments)
            .chain(&self.attachments)
        {
            if !attachments.contains(attachment) {
                attachments.push(attachment.clone());
            }
        }
        (text, attachments)
    }
}

/// Whether a version that knows nothing of [`HeldFor`] could send `prompt`
/// where this one would not.
fn for_the_reader(prompt: &UpdateHeldPrompt) -> bool {
    matches!(prompt.held_for, HeldFor::Reader | HeldFor::Check) || prompt.anchor.is_none()
}

/// A workspace's drafts and waiting messages as storage keeps them.
pub(super) struct Folded<'a> {
    pub(super) drafts: Cow<'a, HashMap<CardId, String>>,
    pub(super) attachments: Cow<'a, HashMap<CardId, Vec<Attachment>>>,
    pub(super) deliveries: Cow<'a, HashMap<CardId, ChatDraftDelivery>>,
    pub(super) sending: Cow<'a, HashMap<CardId, SentAfter>>,
    pub(super) held: HashMap<CardId, Vec<UpdateHeldPrompt>>,
    pub(super) reader_held: HashMap<CardId, ReaderHeld>,
}

impl<'a> Folded<'a> {
    pub(super) fn of(state: &'a WorkspaceState, is_open: impl Fn(&CardId) -> bool) -> Self {
        let mut folded = Self {
            drafts: Cow::Borrowed(&state.chat_drafts),
            attachments: Cow::Borrowed(&state.chat_draft_attachments),
            deliveries: Cow::Borrowed(&state.chat_draft_deliveries),
            sending: Cow::Borrowed(&state.chat_drafts_sending),
            held: HashMap::new(),
            reader_held: HashMap::new(),
        };
        for (&card, queue) in &state.chat_update_held {
            if !is_open(&card) {
                continue;
            }
            let (reader, going): (Vec<_>, Vec<_>) = queue
                .iter()
                .cloned()
                .enumerate()
                .partition(|(_, prompt)| for_the_reader(prompt));
            if !going.is_empty() {
                folded
                    .held
                    .insert(card, going.into_iter().map(|(_, prompt)| prompt).collect());
            }
            if reader.is_empty() {
                continue;
            }
            let doubtful = reader
                .iter()
                .any(|(_, prompt)| prompt.held_for == HeldFor::Check);
            let entry = ReaderHeld {
                held: reader,
                draft: state.chat_drafts.get(&card).cloned().unwrap_or_default(),
                attachments: state
                    .chat_draft_attachments
                    .get(&card)
                    .cloned()
                    .unwrap_or_default(),
                delivery: state.chat_draft_deliveries.get(&card).cloned(),
                sending: state.chat_drafts_sending.get(&card).cloned(),
            };
            let (text, attachments) = entry.folded();
            if !text.is_empty() {
                folded.drafts.to_mut().insert(card, text);
            }
            if !attachments.is_empty() {
                folded.attachments.to_mut().insert(card, attachments);
            }
            // Part of it may have been sent, which no longer leads the draft.
            if entry.delivery.is_some() {
                folded.deliveries.to_mut().remove(&card);
            }
            if doubtful || entry.sending.is_some() || entry.delivery.is_some() {
                folded.sending.to_mut().insert(card, SentAfter::Unseen);
            }
            folded.reader_held.insert(card, entry);
        }
        folded
    }
}

/// Puts back in each chat's queue what `manifest` has of it in its draft.
pub(super) fn unfold(manifest: &mut WorkspaceManifest) {
    for (card, entry) in std::mem::take(&mut manifest.chat_reader_held) {
        let (text, attachments) = entry.folded();
        if manifest.chat_drafts.get(&card).map_or("", String::as_str) != text
            || manifest
                .chat_draft_attachments
                .get(&card)
                .map_or(&[][..], Vec::as_slice)
                != attachments
        {
            continue;
        }
        put(
            &mut manifest.chat_drafts,
            card,
            Some(entry.draft).filter(|draft| !draft.is_empty()),
        );
        put(
            &mut manifest.chat_draft_attachments,
            card,
            Some(entry.attachments).filter(|attachments| !attachments.is_empty()),
        );
        put(&mut manifest.chat_draft_deliveries, card, entry.delivery);
        put(&mut manifest.chat_drafts_sending, card, entry.sending);
        let queue = manifest.chat_update_held.entry(card).or_default();
        for (place, prompt) in entry.held {
            queue.insert(place.min(queue.len()), prompt);
        }
    }
}

fn put<V>(map: &mut HashMap<CardId, V>, card: CardId, value: Option<V>) {
    match value {
        Some(value) => map.insert(card, value),
        None => map.remove(&card),
    };
}
