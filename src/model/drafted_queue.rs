//! Individual messages recovered into a chat's draft. A later queue can carry
//! them under another process and alongside work the draft has never seen.
use super::{CardKind, CardState, ConfirmedQueueSource, WorkspaceState};
use crate::{agent::Provider, chat, digest::DigestWriter};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

/// What stays the same when the chat reopens or changes accounts.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct QueueConversation {
    provider: Provider,
    session: String,
    working_directory: PathBuf,
}

impl QueueConversation {
    pub fn of(session: &chat::Session) -> Option<Self> {
        Self::named(session, session.launch.session_id.as_deref())
    }

    pub fn confirmed(proof: &ConfirmedQueueSource) -> Option<Self> {
        Self::named(&proof.source, proof.confirmed_session.as_deref())
    }

    fn named(session: &chat::Session, name: Option<&str>) -> Option<Self> {
        Some(Self {
            provider: session.launch.provider,
            session: name.filter(|name| !name.is_empty())?.to_owned(),
            working_directory: session.launch.recipe.working_directory.clone(),
        })
    }

    pub fn follows_account_moves(&self) -> bool {
        matches!(self.provider, Provider::Claude | Provider::Codex)
    }
}

/// Only what entered the composer's text or attachments, owned by the pane
/// that holds them. A queue or notice on its own proves no such thing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftedQueue {
    pub conversation: QueueConversation,
    pub ids: Vec<String>,
    saved_for: Option<String>,
}

/// The only additional data on disk. Recover the conversation from the pane
/// after verifying that the two were saved together.
#[derive(Serialize, Deserialize)]
pub struct SavedDraftedQueue {
    ids: Vec<String>,
    draft: String,
}

impl DraftedQueue {
    // As for RestoredQueue, room for an exit snapshot and a final queue.
    const LIMIT: usize = 2 * chat::QueuedMessage::LIMIT;

    pub fn new(conversation: QueueConversation) -> Self {
        Self {
            conversation,
            ids: Vec::new(),
            saved_for: None,
        }
    }

    pub fn valid_id(id: &str) -> bool {
        !id.is_empty() && id.len() <= 256
    }

    /// The caller has already checked that the window hasn't taken this ID.
    pub fn remember(&mut self, id: String) {
        if !Self::valid_id(&id) || self.ids.iter().any(|existing| existing == &id) {
            return;
        }
        if self.ids.len() == Self::LIMIT {
            self.ids.remove(0);
        }
        self.ids.push(id);
    }

    /// Bind the IDs to the exact contents and owner of the saved draft. An
    /// older writer can change those without knowing about this record.
    fn fingerprint(&self, state: &WorkspaceState, card: &CardState) -> Option<String> {
        let CardKind::Chat(session) = &card.kind else {
            return None;
        };
        if !self.conversation.follows_account_moves()
            || QueueConversation::of(session).as_ref() != Some(&self.conversation)
            || self.ids.is_empty()
            || self.ids.len() > Self::LIMIT
            || self.ids.iter().any(|id| id.is_empty() || id.len() > 256)
        {
            return None;
        }
        let open = card.existence.is_open();
        let (text, attachments) = if open {
            (
                state.chat_drafts.get(&card.id).map_or("", String::as_str),
                state
                    .chat_draft_attachments
                    .get(&card.id)
                    .map_or(&[][..], Vec::as_slice),
            )
        } else {
            let kept = state.kept_chat_drafts.get(&card.id)?;
            (kept.text.as_str(), kept.attachments.as_slice())
        };
        if text.trim().is_empty()
            && !attachments
                .iter()
                .any(|file| file.reference.is_some() || !file.path.as_os_str().is_empty())
        {
            return None;
        }
        let mut writer = DigestWriter(Sha256::new());
        serde_json::to_writer(
            &mut writer,
            &(
                state.id,
                card.id,
                session.id,
                open,
                &self.conversation,
                &self.ids,
                text,
                attachments,
            ),
        )
        .ok()?;
        Some(crate::digest::hex(&writer.0.finalize()))
    }

    pub fn for_save(&self, state: &WorkspaceState, card: &CardState) -> Option<SavedDraftedQueue> {
        let draft = self.fingerprint(state, card)?;
        if self.saved_for.as_ref().is_some_and(|saved| *saved != draft) {
            return None;
        }
        Some(SavedDraftedQueue {
            ids: self.ids.clone(),
            draft,
        })
    }

    /// Carried work can replace the stored draft before the window opens.
    /// Once it checks out, edits in this window go with the same IDs.
    pub fn opened(&self, state: &WorkspaceState, card: &CardState) -> Option<Self> {
        if self.saved_for.as_ref()? != &self.fingerprint(state, card)? {
            return None;
        }
        Some(Self {
            saved_for: None,
            ..self.clone()
        })
    }
}

impl SavedDraftedQueue {
    pub fn restore(self, state: &WorkspaceState, card: &CardState) -> Option<DraftedQueue> {
        let CardKind::Chat(session) = &card.kind else {
            return None;
        };
        let receipt = DraftedQueue {
            conversation: QueueConversation::of(session)?,
            ids: self.ids,
            saved_for: Some(self.draft),
        };
        (receipt.fingerprint(state, card)? == *receipt.saved_for.as_ref()?).then_some(receipt)
    }
}
