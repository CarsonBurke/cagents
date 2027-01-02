//! What a person wrote or put into the window's chats and hasn't sent.
//!
//! The window's store has all of it too, up to two seconds later. Here it is
//! on disk within a tenth of a second, together with what decides whether it
//! was sent: text that leaves the composer is in the same write under what it
//! became. What a pane says here therefore replaces what the store says of it
//! as a whole, even where that is that nothing is left.

use super::*;
use crate::agent_execution::mailbox;
use crate::model::{
    ChatDraftDelivery, KeptChatDraft, ProjectChannel, RecoveredChatPrompts, SavedQueue, SentAfter,
    UpdateHeldPrompt,
};
use cagents_ui_composer::history::Prompt;
use chat_ui::{DraftOffsets, UnsentInPane};
use serde::{Deserializer, de::DeserializeOwned};
use typed::digest;

/// What is unsent in one pane's chat, and where its caret is.
pub(super) const DRAFT: &str = "chat.draft";
/// Where a pane with a [`DRAFT`] stands that is newer than what the window's
/// store had when this process started.
pub(super) const PANE: &str = "chat.pane";
/// What closed chats had not sent.
pub(super) const KEPT: &str = "chats.kept";
/// The last of each that gave way to something written later although nothing
/// else had it; see [`Aside`].
pub(super) const DRAFT_ASIDE: &str = "chat.draft.aside";
pub(super) const KEPT_ASIDE: &str = "chats.kept.aside";

/// What was handed over last, to hand over only what changed.
#[derive(Default)]
pub(in crate::app) struct Chats {
    /// Panes that hold or held something. Any other holds nothing, and the
    /// window's store agrees.
    panes: HashMap<CardId, Pane>,
    /// What [`Cagents::unsent_marks`] said when each chat was last looked at.
    marks: HashMap<CardId, u64>,
    /// The panes the window's store had when this process started.
    stored: HashSet<CardId>,
    kept: Option<Kept>,
    /// What the window's store last saved of [`KEPT`].
    kept_stored: SavedKept,
    /// Whether [`KEPT`] was missed when this process started and has not been
    /// handed over again yet.
    kept_missed: bool,
    /// Non-expired [`DRAFT_ASIDE`] entries, by card.
    draft_aside: HashMap<CardId, DraftAside>,
    /// Non-expired [`KEPT_ASIDE`] entry, if any.
    kept_aside: Option<KeptAside>,
    /// Maps a reopened pane to the closed card whose aside draft it carries.
    reopened_from: HashMap<CardId, CardId>,
}

struct DraftAside {
    composer: Composer,
    /// Cached kept-draft view for closed cards so the resume picker can borrow
    /// it directly.
    kept: KeptChatDraft,
}

impl DraftAside {
    fn new(gave_way_at_unix_ms: i64, composer: Composer) -> Self {
        let kept = KeptChatDraft {
            text: composer.text.clone(),
            attachments: composer.attachments.clone(),
            closed_at_unix_ms: gave_way_at_unix_ms,
            ..KeptChatDraft::default()
        };
        Self { composer, kept }
    }

    fn prompt(&self) -> Option<Prompt> {
        (!self.composer.text.trim().is_empty() || !self.composer.attachments.is_empty()).then(
            || Prompt {
                text: self.composer.text.clone(),
                attachments: self.composer.attachments.clone(),
            },
        )
    }
}

struct KeptAside {
    gave_way_at_unix_ms: i64,
    drafts: HashMap<CardId, KeptChatDraft>,
    prompts: Vec<RecoveredChatPrompts>,
    cards: Vec<CardState>,
}

impl KeptAside {
    fn from_found(gave_way_at_unix_ms: i64, mut found: FoundKept) -> Option<Self> {
        let cards = found.cards();
        let mut drafts = found.drafts.unwrap_or_default();
        drafts.retain(|_, draft| !draft.is_empty());
        for draft in drafts.values_mut() {
            if draft.closed_at_unix_ms == 0 {
                draft.closed_at_unix_ms = gave_way_at_unix_ms;
            }
        }
        let mut prompts = found.prompts.unwrap_or_default();
        prompts.retain(|saved| !saved.prompts.is_empty());
        let aside = Self {
            gave_way_at_unix_ms,
            drafts,
            prompts,
            cards,
        };
        (!aside.is_empty()).then_some(aside)
    }

    fn is_empty(&self) -> bool {
        self.prompts.is_empty() && self.drafts.values().all(KeptChatDraft::is_empty)
    }
}

fn same_aside_prompt(one: &Prompt, other: &Prompt) -> bool {
    one.text.trim_end_matches('\n') == other.text.trim_end_matches('\n')
        && one.attachments == other.attachments
}

/// Flattens a kept closed-chat draft into a single prompt entry for composer
/// history recall.
pub(in crate::app) fn kept_draft_prompt(draft: &KeptChatDraft) -> Option<Prompt> {
    let mut parts = Vec::new();
    let mut attachments = Vec::new();
    for sent in &draft.unconfirmed {
        if !sent.text.trim().is_empty() {
            parts.push(Cow::Borrowed(sent.text.as_str()));
        }
        for attachment in &sent.attachments {
            if !attachments.contains(attachment) {
                attachments.push(attachment.clone());
            }
        }
    }
    for waiting in &draft.waiting {
        // The beginning of what may be another agent's message is listed as
        // unsent, but can't be sent as the person's.
        if waiting
            .cut_text()
            .is_some_and(|text| mailbox::opens_as_frame(text.trim_start()))
        {
            continue;
        }
        let Some(text) = waiting.persons_text() else {
            continue;
        };
        if !text.trim().is_empty() {
            parts.push(text);
        }
        for attachment in &waiting.attachments {
            if !attachments.contains(attachment) {
                attachments.push(attachment.clone());
            }
        }
    }
    if !draft.text.trim().is_empty() {
        parts.push(Cow::Borrowed(draft.text.as_str()));
    }
    for attachment in &draft.attachments {
        if !attachments.contains(attachment) {
            attachments.push(attachment.clone());
        }
    }
    let text = parts.join("\n");
    (!text.trim().is_empty() || !attachments.is_empty()).then_some(Prompt { text, attachments })
}

/// Digests of what the window's store had of [`KEPT`] when it was written.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct SavedKept {
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    drafts: HashMap<CardId, String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    prompts: Vec<String>,
}

impl SavedKept {
    fn of(workspace: &WorkspaceState) -> Self {
        Self {
            drafts: workspace
                .kept_chat_drafts
                .iter()
                .map(|(card, draft)| (*card, digest(draft)))
                .collect(),
            prompts: workspace
                .recovered_chat_prompts
                .iter()
                .map(digest)
                .collect(),
        }
    }

    fn is_empty(&self) -> bool {
        self.drafts.is_empty() && self.prompts.is_empty()
    }

    fn has_draft(&self, card: CardId, draft: &KeptChatDraft) -> bool {
        self.drafts
            .get(&card)
            .is_some_and(|saved| *saved == digest(draft))
    }

    fn has_prompts(&self, prompts: &RecoveredChatPrompts) -> bool {
        self.prompts.contains(&digest(prompts))
    }
}

#[derive(Default)]
struct Pane {
    /// What the file or the window's store has of it, or `None` where they
    /// differ and neither has what the pane shows.
    unsent: Option<UnsentInPane>,
    caret: Option<DraftOffsets>,
    /// What [`written`] says of it as the window's store has it, once that was
    /// asked.
    stored: Option<String>,
    closed: bool,
}

struct Kept {
    drafts: HashMap<CardId, KeptChatDraft>,
    prompts: Vec<RecoveredChatPrompts>,
    /// Which of the closed chats went with it; see [`KeptChats::cards`].
    cards: Vec<CardId>,
}

impl Kept {
    fn saved(workspace: &WorkspaceState) -> Self {
        Self {
            drafts: workspace.kept_chat_drafts.clone(),
            prompts: workspace.recovered_chat_prompts.clone(),
            cards: Vec::new(),
        }
    }

    fn is_in(&self, workspace: &WorkspaceState) -> bool {
        self.drafts == workspace.kept_chat_drafts
            && self.prompts == workspace.recovered_chat_prompts
    }

    fn is_empty(&self) -> bool {
        self.prompts.is_empty() && self.drafts.values().all(KeptChatDraft::is_empty)
    }

    fn carried<'a>(
        &'a self,
        cards: &'a [&'a CardState],
        saved: Option<&'a SavedKept>,
    ) -> KeptChats<'a> {
        KeptChats {
            draft: !self.is_empty(),
            drafts: &self.drafts,
            prompts: &self.prompts,
            cards,
            saved,
        }
    }
}

#[derive(Serialize)]
struct Draft<'a> {
    /// Whether there is anything; see [`cagents_window_store::Carried`].
    draft: bool,
    #[serde(flatten)]
    unsent: &'a UnsentInPane,
    caret: &'a Option<DraftOffsets>,
    /// What [`written`] said of the pane as the window was last saved.
    saved: &'a str,
    /// Whether the pane was closed. [`KEPT`] then has what was kept of this,
    /// and here is only what that doesn't say.
    closed: bool,
}

/// Tells what is written in `card`, in its composer or held to go after the
/// turn at work, from anything else that could be. A message moves from the one
/// to the other as it is submitted, so neither says anything by itself.
fn written(workspace: &WorkspaceState, card: CardId) -> String {
    content(
        workspace.chat_drafts.get(&card),
        workspace.chat_draft_attachments.get(&card),
        workspace.chat_update_held.get(&card),
    )
}

fn content(
    text: Option<&String>,
    attachments: Option<&Vec<crate::chat::Attachment>>,
    held: Option<&Vec<UpdateHeldPrompt>>,
) -> String {
    // Where the conversation stood as one was held moves by itself.
    let held: Vec<_> = (held.into_iter().flatten())
        .map(|prompt| (&prompt.text, &prompt.attachments))
        .collect();
    digest(&(
        text.map_or("", String::as_str),
        attachments.map_or(&[][..], Vec::as_slice),
        held,
    ))
}

/// A [`Draft`] as any version wrote it. A part that is missing or can't be
/// read leaves what the window's store has of it.
#[derive(Default, Deserialize)]
#[serde(default)]
struct FoundDraft {
    #[serde(deserialize_with = "readable")]
    text: Option<String>,
    #[serde(deserialize_with = "readable")]
    attachments: Option<Vec<crate::chat::Attachment>>,
    #[serde(deserialize_with = "readable")]
    delivery: Option<Option<crate::model::ChatDraftDelivery>>,
    #[serde(deserialize_with = "readable")]
    sending: Option<Option<crate::model::SentAfter>>,
    #[serde(deserialize_with = "readable")]
    model: Option<Option<crate::model::ChatDraftModel>>,
    #[serde(deserialize_with = "readable")]
    next_choices: Option<Option<crate::model::ChatNextChoices>>,
    #[serde(deserialize_with = "readable")]
    update_held: Option<Vec<crate::model::UpdateHeldPrompt>>,
    #[serde(deserialize_with = "readable")]
    unconfirmed: Option<Vec<crate::model::UnconfirmedMessage>>,
    #[serde(deserialize_with = "readable")]
    waiting: Option<crate::model::SavedQueue>,
    #[serde(deserialize_with = "readable")]
    caret: Option<Option<DraftOffsets>>,
    #[serde(deserialize_with = "readable")]
    saved: Option<String>,
    #[serde(deserialize_with = "readable")]
    closed: Option<bool>,
}

/// What was in a composer.
#[derive(Clone, Serialize, Deserialize)]
struct Composer {
    text: String,
    attachments: Vec<crate::chat::Attachment>,
}

pub(super) fn readable<'de, D: Deserializer<'de>, T: DeserializeOwned>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

impl FoundDraft {
    /// `stored` with every part that this has in its place.
    fn over(self, stored: UnsentInPane) -> UnsentInPane {
        UnsentInPane {
            text: self.text.unwrap_or(stored.text),
            attachments: self.attachments.unwrap_or(stored.attachments),
            delivery: self.delivery.unwrap_or(stored.delivery),
            sending: self.sending.unwrap_or(stored.sending),
            model: self.model.unwrap_or(stored.model),
            next_choices: self.next_choices.unwrap_or(stored.next_choices),
            update_held: self.update_held.unwrap_or(stored.update_held),
            unconfirmed: self.unconfirmed.unwrap_or(stored.unconfirmed),
            waiting: self.waiting.unwrap_or(stored.waiting),
        }
    }

    /// `stored`, which a version without this facet may have saved since, with
    /// what never reached the window's store: messages it doesn't know were
    /// sent, and what was written, if nobody wrote or sent anything there since.
    fn beside(self, mut stored: UnsentInPane, untouched: bool) -> UnsentInPane {
        if untouched {
            stored.text = self.text.unwrap_or(stored.text);
            stored.attachments = self.attachments.unwrap_or(stored.attachments);
            stored.delivery = self.delivery.unwrap_or(stored.delivery);
            stored.sending = self.sending.unwrap_or(stored.sending);
            stored.model = self.model.unwrap_or(stored.model);
            stored.next_choices = self.next_choices.unwrap_or(stored.next_choices);
            stored.update_held = self.update_held.unwrap_or(stored.update_held);
            join(&mut stored.waiting, self.waiting.unwrap_or_default());
        }
        for message in self.unconfirmed.unwrap_or_default() {
            let key = message.sending.key;
            if !(stored.unconfirmed.iter()).any(|known| known.sending.key == key) {
                stored.unconfirmed.push(message);
            }
        }
        stored
    }

    /// Tells what was written from anything else, as [`written`] does.
    fn written(&self) -> String {
        content(
            self.text.as_ref(),
            self.attachments.as_ref(),
            self.update_held.as_ref(),
        )
    }

    /// What was written, unless the window's store had it: what was held ahead
    /// of what was in the composer, as when a chat closes.
    fn composer(&self) -> Option<Composer> {
        if self.saved == Some(self.written()) {
            return None;
        }
        let held = || self.update_held.iter().flatten();
        let text: Vec<_> = (held().map(|prompt| &prompt.text))
            .chain(&self.text)
            .filter(|text| !text.is_empty())
            .map(String::as_str)
            .collect();
        let composer = Composer {
            text: text.join("\n"),
            attachments: (held().map(|prompt| &prompt.attachments))
                .chain(&self.attachments)
                .flatten()
                .cloned()
                .collect(),
        };
        (!composer.text.is_empty() || !composer.attachments.is_empty()).then_some(composer)
    }

    /// What a pane opens with whose closing the window's store hasn't heard of:
    /// what closing it kept, which it is `taken` from, as where the
    /// conversation is reopened in the window that closed it. The rest was
    /// discarded, or went to another pane.
    fn reopened(
        self,
        taken: KeptChatDraft,
        session: Option<&crate::chat::Session>,
    ) -> UnsentInPane {
        let ids: HashSet<_> = taken.waiting.iter().map(|message| &message.id).collect();
        let mut waiting = self.waiting.unwrap_or_default();
        waiting.returning.retain(|id| ids.contains(id));
        waiting.messages = taken.waiting;
        waiting.restored = taken.restored_queue;
        // Closing it stops what held them, and the daemon that hosted that can
        // still be there. If it goes on after all, what it lists or has sent
        // isn't put back a second time.
        waiting.stopped = !waiting.messages.is_empty();
        let mut unsent = UnsentInPane {
            text: taken.text,
            attachments: taken.attachments,
            unconfirmed: taken.unconfirmed,
            model: self.model.flatten(),
            next_choices: self.next_choices.flatten(),
            waiting,
            ..UnsentInPane::default()
        };
        if taken.sending && (!unsent.text.is_empty() || !unsent.attachments.is_empty()) {
            match taken.sent_after {
                SentAfter::Same(anchor) => {
                    unsent.delivery = session
                        .filter(|_| unsent.attachments.is_empty())
                        .and_then(|session| ChatDraftDelivery::new(session, anchor, &unsent.text));
                    unsent.sending = unsent.delivery.is_none().then_some(SentAfter::Unseen);
                }
                after => unsent.sending = Some(after),
            }
        }
        unsent
    }
}

/// Adds to `stored`, what a chat's provider held as the window was last saved,
/// what it held `later` as carried. A daemon that came after the one holding
/// those says nothing of them.
fn join(stored: &mut SavedQueue, later: SavedQueue) {
    if stored.messages.is_empty() {
        *stored = SavedQueue {
            restored: stored.restored.take().or(later.restored),
            ..later
        };
    } else if stored.host == later.host {
        for message in later.messages {
            if !stored.messages.iter().any(|known| known.id == message.id) {
                if later.returning.contains(&message.id) {
                    stored.returning.push(message.id.clone());
                }
                stored.messages.push(message);
            }
        }
    }
}

/// Takes from what is kept of the closed chats what goes back to `card`. A queue
/// that is known to be complete stays, and so does the record of one that was
/// returned: they settle by themselves.
fn take_kept(workspace: &mut WorkspaceState, card: CardId) -> KeptChatDraft {
    let drafts = &mut workspace.kept_chat_drafts;
    let mut taken = drafts.remove(&card).unwrap_or_default();
    if taken.keeps_queue_at_origin() {
        let queue = KeptChatDraft {
            waiting: std::mem::take(&mut taken.waiting),
            confirmed_waiting: taken.confirmed_waiting.take(),
            restored_queue: taken.restored_queue.take(),
            returned_terminal: taken.returned_terminal,
            closed_at_unix_ms: taken.closed_at_unix_ms,
            ..KeptChatDraft::default()
        };
        drafts.insert(card, queue);
    }
    taken
}

#[derive(Serialize)]
struct Place<'a> {
    card: &'a CardState,
    /// The pane before it, in its channel if it is in one.
    after: Option<CardId>,
    scope: Option<&'a Path>,
    channel: Option<&'a ProjectChannel>,
    focused: bool,
}

#[derive(Deserialize)]
struct FoundPlace {
    card: CardState,
    #[serde(default)]
    after: Option<CardId>,
    #[serde(default)]
    scope: Option<PathBuf>,
    #[serde(default)]
    channel: Option<ProjectChannel>,
    #[serde(default)]
    focused: bool,
}

impl FoundPlace {
    /// Puts the pane where it stood, in a channel made again if the window's
    /// store doesn't have that either.
    fn restore(self, workspace: &mut WorkspaceState) {
        let Self {
            mut card,
            after,
            scope,
            channel,
            focused,
        } = self;
        let id = card.id;
        card.generation = 0;
        card.existence = crate::model::Existence::Open;
        let place = |cards: &mut dyn Iterator<Item = CardId>| {
            let mut len = 0;
            let mut found = None;
            for card in cards {
                len += 1;
                if after == Some(card) {
                    found = Some(len);
                }
            }
            found.unwrap_or(if after.is_none() { 0 } else { len })
        };
        if let Some(scope) = scope {
            workspace.card_scopes.insert(id, scope);
        }
        let filed = channel.as_ref().map(|channel| channel.id);
        if let Some(mut channel) = channel {
            let index = workspace
                .channels
                .iter()
                .position(|known| known.id == channel.id)
                .unwrap_or_else(|| {
                    channel.cards.clear();
                    workspace.channels.push(channel);
                    workspace.channels.len() - 1
                });
            let channel = &mut workspace.channels[index];
            let at = place(&mut channel.cards.iter().copied());
            channel.cards.insert(at, id);
            if focused {
                channel.focused = Some(id);
            }
            let end = workspace.cards.len();
            workspace.cards.insert(end, card);
        } else {
            let at = place(&mut workspace.cards.iter().map(|card| card.id));
            workspace.cards.insert(at, card);
        }
        if focused && filed == workspace.active_channel {
            workspace.focused = Some(id);
        }
    }
}

#[derive(Serialize)]
struct KeptChats<'a> {
    draft: bool,
    drafts: &'a HashMap<CardId, KeptChatDraft>,
    prompts: &'a [RecoveredChatPrompts],
    /// The closed chats among them that the window's store didn't have when
    /// this process started, by which their drafts are found.
    cards: &'a [&'a CardState],
    /// What the window's store had of this when it was written.
    #[serde(skip_serializing_if = "Option::is_none")]
    saved: Option<&'a SavedKept>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct FoundKept {
    #[serde(deserialize_with = "readable")]
    drafts: Option<HashMap<CardId, KeptChatDraft>>,
    #[serde(deserialize_with = "readable")]
    prompts: Option<Vec<RecoveredChatPrompts>>,
    #[serde(deserialize_with = "readable")]
    cards: Option<Vec<serde_json::Value>>,
    #[serde(deserialize_with = "readable")]
    saved: Option<SavedKept>,
}

impl FoundKept {
    /// The closed chats that came with it, as far as this version knows them.
    fn cards(&mut self) -> Vec<CardState> {
        (self.cards.take().into_iter().flatten())
            .filter_map(|card| serde_json::from_value(card).ok())
            .collect()
    }

    /// Has `workspace` keep just this, with the closed chats it doesn't know.
    fn restore(mut self, workspace: &mut WorkspaceState, unrestored: &HashSet<CardId>) {
        let cards = self.cards();
        if let Some(drafts) = self.drafts {
            workspace.kept_chat_drafts = drafts;
        }
        if let Some(prompts) = self.prompts {
            workspace.recovered_chat_prompts = prompts;
        }
        for mut card in cards {
            if !card.existence.is_open()
                && !unrestored.contains(&card.id)
                && !workspace.cards.iter().any(|known| known.id == card.id)
            {
                card.generation = 0;
                let end = workspace.cards.len();
                workspace.cards.insert(end, card);
            }
        }
    }
}

impl State {
    /// Has `workspace`, as the window's store has it, say what was carried.
    /// The store has more cards, `unrestored` as it couldn't read them. What
    /// is carried for those stays as it is.
    pub(in crate::app) fn put_back_chats(
        &mut self,
        workspace: &mut WorkspaceState,
        unrestored: &HashSet<CardId>,
    ) {
        let mut kept_aside = self
            .take_aside::<FoundKept>(CarriedKey::Window, KEPT_ASIDE)
            .and_then(|aside| KeptAside::from_found(aside.gave_way_at_unix_ms, aside.text));
        let mut draft_aside = HashMap::new();
        for card in self.found.cards(DRAFT_ASIDE) {
            if let Some(aside) = self.take_aside::<Composer>(CarriedKey::Card(card), DRAFT_ASIDE) {
                draft_aside.insert(card, DraftAside::new(aside.gave_way_at_unix_ms, aside.text));
            }
        }
        let mut chats = Chats {
            stored: workspace.cards.iter().map(|card| card.id).collect(),
            kept_stored: SavedKept::of(workspace),
            draft_aside,
            ..Chats::default()
        };
        let was_saved = self.found.was_saved(CarriedKey::Window, KEPT);
        match self.found.take::<FoundKept>(CarriedKey::Window, KEPT) {
            Some((kept, false)) => {
                kept.restore(workspace, unrestored);
                let cards = chats.kept_cards(workspace);
                chats.kept = Some(Kept {
                    cards: cards.iter().map(|card| card.id).collect(),
                    ..Kept::saved(workspace)
                });
            }
            Some((mut kept, true)) => {
                chats.kept_missed = true;
                if !was_saved {
                    let cards = kept.cards();
                    let saved = kept.saved.unwrap_or_default();
                    let mut drafts = kept.drafts.unwrap_or_default();
                    drafts.retain(|card, draft| {
                        !draft.is_empty()
                            && workspace.kept_chat_drafts.get(card) != Some(&*draft)
                            && !saved.has_draft(*card, draft)
                    });
                    let mut prompts = kept.prompts.unwrap_or_default();
                    prompts.retain(|prompt| {
                        !prompt.prompts.is_empty()
                            && !workspace.recovered_chat_prompts.contains(prompt)
                            && !saved.has_prompts(prompt)
                    });
                    let kept = Kept {
                        drafts,
                        prompts,
                        cards: Vec::new(),
                    };
                    if !kept.is_empty() {
                        let kept_cards: Vec<_> = cards
                            .iter()
                            .filter(|card| kept.drafts.contains_key(&card.id))
                            .collect();
                        if let Some(at) = self.set_aside(
                            CarriedKey::Window,
                            KEPT_ASIDE,
                            &kept.carried(&kept_cards, None),
                        ) {
                            let owned_cards = kept_cards.into_iter().cloned().collect();
                            let mut drafts = kept.drafts;
                            for draft in drafts.values_mut() {
                                if draft.closed_at_unix_ms == 0 {
                                    draft.closed_at_unix_ms = at;
                                }
                            }
                            kept_aside = Some(KeptAside {
                                gave_way_at_unix_ms: at,
                                drafts,
                                prompts: kept.prompts,
                                cards: owned_cards,
                            });
                        }
                    }
                }
            }
            None => chats.kept = Some(Kept::saved(workspace)),
        }

        for card in self.found.cards(PANE) {
            if chats.stored.contains(&card) {
                self.set::<()>(CarriedKey::Card(card), PANE, None);
            }
        }
        chats.restore_places(&mut self.found, workspace, unrestored);
        let mut unsaved = HashSet::new();
        for card in self.found.cards(DRAFT) {
            if unrestored.contains(&card) {
                continue;
            }
            let key = CarriedKey::Card(card);
            let was_saved = self.found.was_saved(key, DRAFT);
            match chats.restore_draft(&mut self.found, workspace, card) {
                Restored::Here => {
                    if !was_saved && chats.panes.contains_key(&card) {
                        unsaved.insert(card);
                    }
                }
                Restored::GaveWay(composer) => {
                    if let Some(at) = self.set_aside(key, DRAFT_ASIDE, &composer) {
                        chats
                            .draft_aside
                            .insert(card, DraftAside::new(at, composer));
                    }
                }
                Restored::Over(composer) => {
                    if let Some(composer) = composer
                        && let Some(at) = self.set_aside(key, DRAFT_ASIDE, &composer)
                    {
                        chats
                            .draft_aside
                            .insert(card, DraftAside::new(at, composer));
                    }
                    self.set::<()>(key, DRAFT, None);
                }
            }
        }
        chats.kept_aside = kept_aside;
        self.put_back_attachments(workspace, unrestored);
        // The window's store may still have the terminal that a chat replaced
        // when its carried draft is newer than the store. Once the store has
        // saved it as a terminal, settle_unsent clears chat-only state.
        workspace.settle_unsent(
            |card| unrestored.contains(card) || unsaved.contains(card),
            unix_millis(),
        );
        let restored: Vec<_> = chats.panes.keys().copied().collect();
        for card in restored {
            let settled = UnsentInPane::saved(workspace, card);
            let changed = chats.panes.get(&card).is_some_and(|pane| {
                !pane.closed && pane.unsent.as_ref().is_some_and(|had| *had != settled)
            });
            if !changed {
                continue;
            }
            if settled == UnsentInPane::default() {
                self.set::<()>(CarriedKey::Card(card), DRAFT, None);
                chats.panes.remove(&card);
            } else if let Some(pane) = chats.panes.get_mut(&card) {
                pane.unsent = None;
            }
        }
        for card in workspace
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
        {
            let unsent = UnsentInPane::saved(workspace, card.id);
            if unsent != UnsentInPane::default() {
                chats.panes.entry(card.id).or_insert_with(|| Pane {
                    unsent: Some(unsent),
                    ..Pane::default()
                });
            }
        }
        self.chats = chats;
    }

    pub(super) fn has_chat_asides(&self) -> bool {
        !self.chats.draft_aside.is_empty() || self.chats.kept_aside.is_some()
    }

    /// Older drafts kept aside for chats that are currently open in `cards`.
    pub(super) fn open_draft_asides(&self, cards: &crate::model::Cards) -> Vec<(CardId, Prompt)> {
        self.chats
            .draft_aside
            .iter()
            .filter(|(card, _)| {
                cards
                    .iter()
                    .any(|known| known.id == **card && known.existence.is_open())
            })
            .filter_map(|(card, aside)| Some((*card, aside.prompt()?)))
            .collect()
    }

    /// The closed-chat draft kept aside for `card`, whether from [`KEPT_ASIDE`]
    /// or from a closed pane's [`DRAFT_ASIDE`].
    pub(in crate::app) fn aside_kept_draft(&self, card: CardId) -> Option<&KeptChatDraft> {
        self.chats
            .kept_aside
            .as_ref()
            .and_then(|kept| kept.drafts.get(&card))
            .or_else(|| self.chats.draft_aside.get(&card).map(|aside| &aside.kept))
    }

    /// The closed card saved inside [`KEPT_ASIDE`] when the window's store
    /// never knew it.
    pub(in crate::app) fn aside_kept_card(&self, card: CardId) -> Option<&CardState> {
        self.chats
            .kept_aside
            .as_ref()
            .and_then(|kept| kept.cards.iter().find(|known| known.id == card))
    }

    /// All card IDs that hold a closed-chat aside draft.
    pub(in crate::app) fn aside_kept_draft_cards(&self) -> Vec<CardId> {
        let mut cards: Vec<CardId> = self
            .chats
            .kept_aside
            .as_ref()
            .into_iter()
            .flat_map(|kept| kept.drafts.keys().copied())
            .collect();
        for &card in self.chats.draft_aside.keys() {
            if !cards.contains(&card) {
                cards.push(card);
            }
        }
        cards
    }

    /// Older closed-chat drafts and recovered prompts matching `session` to
    /// offer in composer history, oldest first.
    pub(in crate::app) fn aside_prompts_for_session(
        &self,
        session: &crate::chat::Session,
        cards: &crate::model::Cards,
    ) -> Vec<Prompt> {
        let mut prompts = Vec::new();
        let mut push = |prompt: Prompt| {
            if !prompts
                .iter()
                .any(|known| same_aside_prompt(known, &prompt))
            {
                prompts.push(prompt);
            }
        };
        let matching_closed = |card: CardId| {
            if session.launch.session_id.is_none() {
                return false;
            }
            let state = cards
                .iter()
                .find(|known| known.id == card)
                .or_else(|| self.aside_kept_card(card));
            state.is_some_and(|state| {
                !state.existence.is_open()
                    && matches!(&state.kind, CardKind::Chat(closed)
                        if resume_ui::same_conversation(closed, session))
            })
        };
        if let Some(kept) = &self.chats.kept_aside {
            let mut closed_drafts: Vec<_> = kept
                .drafts
                .iter()
                .filter(|(card, _)| matching_closed(**card))
                .collect();
            closed_drafts.sort_unstable_by_key(|(card, draft)| (draft.closed_at_unix_ms, **card));
            for (_, draft) in closed_drafts {
                if let Some(prompt) = kept_draft_prompt(draft) {
                    push(prompt);
                }
            }
            if !session.is_unstarted() {
                let thread = session.launch.session_id.as_deref();
                for saved in &kept.prompts {
                    if saved.owner.belongs_to(session) && thread == Some(saved.owner.thread()) {
                        for prompt in &saved.prompts {
                            if !prompt.text.trim().is_empty() || !prompt.attachments.is_empty() {
                                push(prompt.clone());
                            }
                        }
                    }
                }
            }
        }
        let mut closed_open: Vec<_> = self
            .chats
            .draft_aside
            .iter()
            .filter(|(card, _)| matching_closed(**card))
            .collect();
        closed_open.sort_unstable_by_key(|(card, aside)| (aside.kept.closed_at_unix_ms, **card));
        for (_, aside) in closed_open {
            if let Some(prompt) = aside.prompt() {
                push(prompt);
            }
        }
        prompts
    }

    /// Notes that reopened pane `card` carries an aside prompt originating from
    /// closed pane `origin`, so consuming it forgets the origin's aside entry.
    pub(in crate::app) fn note_reopened_aside_origin(&mut self, origin: CardId, card: CardId) {
        let root = self
            .chats
            .reopened_from
            .get(&origin)
            .copied()
            .unwrap_or(origin);
        if self.aside_kept_draft(root).is_some() {
            self.chats.reopened_from.insert(card, root);
        }
    }

    /// Takes the closed-chat aside draft for `card` (and its saved closed card
    /// state, if stored inside [`KEPT_ASIDE`]) out of storage when the reader
    /// explicitly reopens or discards it.
    pub(in crate::app) fn take_aside_kept_draft(
        &mut self,
        card: CardId,
    ) -> Option<(KeptChatDraft, Option<CardState>)> {
        let taken = self.chats.kept_aside.as_mut().and_then(|kept| {
            let draft = kept.drafts.remove(&card)?;
            let state = kept.cards.iter().find(|known| known.id == card).cloned();
            Some((draft, state))
        });
        if let Some(taken) = taken {
            self.persist_or_forget_kept_aside();
            return Some(taken);
        }
        if let Some(aside) = self.chats.draft_aside.remove(&card) {
            self.set::<()>(CarriedKey::Card(card), DRAFT_ASIDE, None);
            return Some((aside.kept, None));
        }
        None
    }

    /// Forgets the closed-chat aside draft for `card`, if any.
    pub(in crate::app) fn forget_aside_kept_draft(&mut self, card: CardId) {
        drop(self.take_aside_kept_draft(card));
    }

    /// Forgets any chat aside entry matching `prompt` once the reader edits or
    /// sends it from `card`.
    pub(super) fn forget_consumed_chat_aside(
        &mut self,
        card: CardId,
        session: &crate::chat::Session,
        cards: &crate::model::Cards,
        prompt: &Prompt,
    ) {
        let origin = self.chats.reopened_from.get(&card).copied();
        for target in [Some(card), origin].into_iter().flatten() {
            if self
                .chats
                .draft_aside
                .get(&target)
                .and_then(DraftAside::prompt)
                .is_some_and(|aside| same_aside_prompt(&aside, prompt))
            {
                self.chats.draft_aside.remove(&target);
                self.set::<()>(CarriedKey::Card(target), DRAFT_ASIDE, None);
            }
        }
        let closed_matches: Vec<CardId> = if session.launch.session_id.is_some() {
            self.chats
                .draft_aside
                .iter()
                .filter(|(other, aside)| {
                    aside
                        .prompt()
                        .is_some_and(|held| same_aside_prompt(&held, prompt))
                        && cards
                            .iter()
                            .find(|state| state.id == **other)
                            .or_else(|| self.aside_kept_card(**other))
                            .is_some_and(|state| {
                                !state.existence.is_open()
                                    && matches!(&state.kind, CardKind::Chat(closed)
                                        if resume_ui::same_conversation(closed, session))
                            })
                })
                .map(|(other, _)| *other)
                .collect()
        } else {
            Vec::new()
        };
        for other in closed_matches {
            self.chats.draft_aside.remove(&other);
            self.set::<()>(CarriedKey::Card(other), DRAFT_ASIDE, None);
        }
        let mut kept_changed = false;
        if let Some(kept) = &mut self.chats.kept_aside {
            let before_drafts = kept.drafts.len();
            let kept_cards = &kept.cards;
            kept.drafts.retain(|other, draft| {
                let matches_prompt =
                    kept_draft_prompt(draft).is_some_and(|held| same_aside_prompt(&held, prompt));
                if !matches_prompt {
                    return true;
                }
                let matches_card = *other == card
                    || origin == Some(*other)
                    || (session.launch.session_id.is_some()
                        && cards
                            .iter()
                            .find(|state| state.id == *other)
                            .or_else(|| kept_cards.iter().find(|state| state.id == *other))
                            .is_some_and(|state| {
                                !state.existence.is_open()
                                    && matches!(&state.kind, CardKind::Chat(closed)
                                        if resume_ui::same_conversation(closed, session))
                            }));
                !matches_card
            });
            kept_changed |= kept.drafts.len() != before_drafts;
            if !session.is_unstarted() {
                let thread = session.launch.session_id.as_deref();
                for saved in &mut kept.prompts {
                    if saved.owner.belongs_to(session) && thread == Some(saved.owner.thread()) {
                        let before = saved.prompts.len();
                        saved
                            .prompts
                            .retain(|held| !same_aside_prompt(held, prompt));
                        kept_changed |= saved.prompts.len() != before;
                    }
                }
                kept.prompts.retain(|saved| !saved.prompts.is_empty());
            }
        }
        if kept_changed {
            self.persist_or_forget_kept_aside();
        }
    }

    fn persist_or_forget_kept_aside(&mut self) {
        let clear = self
            .chats
            .kept_aside
            .as_ref()
            .is_none_or(KeptAside::is_empty);
        if clear {
            self.chats.kept_aside = None;
            self.set::<()>(CarriedKey::Window, KEPT_ASIDE, None);
            return;
        }
        if let Some(aside) = &mut self.chats.kept_aside {
            aside
                .cards
                .retain(|card| aside.drafts.contains_key(&card.id));
        }
        if let Some(aside) = &self.chats.kept_aside {
            let cards: Vec<_> = aside.cards.iter().collect();
            let kept = KeptChats {
                draft: true,
                drafts: &aside.drafts,
                prompts: &aside.prompts,
                cards: &cards,
                saved: None,
            };
            self.rewrite_aside(
                CarriedKey::Window,
                KEPT_ASIDE,
                aside.gave_way_at_unix_ms,
                &kept,
            );
        }
    }
}

impl Chats {
    /// Makes the panes again that were written in and that the window's store
    /// never had: opening one, or writing in the one that a channel starts
    /// with, saves it a second later. The store still knows a pane that it
    /// had and that was closed.
    fn restore_places(
        &self,
        found: &mut CarriedState,
        workspace: &mut WorkspaceState,
        unrestored: &HashSet<CardId>,
    ) {
        let mut places: Vec<FoundPlace> = Vec::new();
        for card in found.cards(PANE) {
            if !self.stored.contains(&card)
                && !unrestored.contains(&card)
                && let Some((place, _)) = found.take::<FoundPlace>(CarriedKey::Card(card), PANE)
                && place.card.id == card
            {
                places.push(place);
            }
        }
        // Each after the one it stood after.
        while !places.is_empty() {
            let next = (places.iter())
                .position(|place| {
                    !places
                        .iter()
                        .any(|other| place.after == Some(other.card.id))
                })
                .unwrap_or_default();
            places.swap_remove(next).restore(workspace);
        }
    }

    /// Puts back what was unsent in `card`.
    fn restore_draft(
        &mut self,
        found: &mut CarriedState,
        workspace: &mut WorkspaceState,
        card: CardId,
    ) -> Restored {
        let key = CarriedKey::Card(card);
        let was_saved = found.was_saved(key, DRAFT);
        let Some((mut draft, missed)) = found.take::<FoundDraft>(key, DRAFT) else {
            return Restored::Here;
        };
        let closed = draft.closed == Some(true);
        // What a closed pane held is kept with [`KEPT`].
        let only_here = missed && !was_saved && !closed;
        let known = workspace.cards.iter().find(|known| known.id == card);
        let Some(known) = known.filter(|card| card.existence.is_open()) else {
            // One that neither was closed nor is known stands in a place that
            // this version can't read, and another may.
            if !closed && known.is_none() {
                return Restored::Here;
            }
            return Restored::Over(only_here.then(|| draft.composer()).flatten());
        };
        if closed && missed {
            return Restored::Over(None);
        }
        let last = written(workspace, card);
        if closed {
            // The window's store hadn't heard of it, nor what was still to be
            // stopped for it, so the pane opens again.
            let session = match &known.kind {
                CardKind::Chat(session) => Some(session.clone()),
                _ => None,
            };
            let taken = take_kept(workspace, card);
            (draft.reopened(taken, session.as_ref())).save(workspace, card);
            self.panes.insert(
                card,
                Pane {
                    stored: Some(last),
                    ..Pane::default()
                },
            );
            return Restored::Here;
        }
        let caret = draft.caret.take().flatten();
        let text = draft.text.clone();
        let stored = UnsentInPane::saved(workspace, card);
        let mut gave_way = None;
        let unsent = if !missed || !self.stored.contains(&card) {
            draft.over(stored)
        } else if only_here {
            let untouched = draft.saved.as_ref() == Some(&last);
            if !untouched && draft.written() != last {
                gave_way = draft.composer();
            }
            draft.beside(stored, untouched)
        } else {
            stored
        };
        unsent.clone().save(workspace, card);
        self.panes.insert(
            card,
            Pane {
                caret: caret.filter(|_| text.as_ref() == Some(&unsent.text)),
                unsent: (!missed).then_some(unsent),
                stored: Some(last),
                closed: false,
            },
        );
        gave_way.map_or(Restored::Here, Restored::GaveWay)
    }

    /// The closed chats that something of `workspace` is kept for and that the
    /// window's store didn't have when this process started.
    fn kept_cards<'a>(&self, workspace: &'a WorkspaceState) -> Vec<&'a CardState> {
        (workspace.kept_chat_drafts.keys())
            .filter(|card| !self.stored.contains(card))
            .filter_map(|card| workspace.cards.iter().find(|known| known.id == *card))
            .filter(|card| !card.existence.is_open())
            .collect()
    }
}

/// What became of a [`DRAFT`].
enum Restored {
    /// It is in its pane, or stays for a version that can read its place.
    Here,
    /// What was written there since replaces this.
    GaveWay(Composer),
    /// Nothing opens it any more. What it had and nothing else has is this.
    Over(Option<Composer>),
}

impl Cagents {
    /// Puts each caret back, before any chat opens with its draft.
    pub(in crate::app) fn restore_carets(&mut self) {
        for (card, pane) in &self.carried.chats.panes {
            if let Some(caret) = &pane.caret
                && let Some(draft) = self.durable.chat_drafts.get(card)
            {
                self.chat_ui.restore_caret(*card, draft, caret.clone());
            }
        }
    }

    /// Hands over what changed in the chats that anything happened to.
    pub(super) fn carry_chats(&mut self) {
        let known = &self.carried.chats;
        let (mut chats, mut new) = (0, 0);
        let mut moved = Vec::new();
        for (card, mark) in self.unsent_marks() {
            chats += 1;
            let before = known.marks.get(&card);
            new += usize::from(before.is_none());
            if before != Some(&mark) {
                moved.push((card, Some(mark)));
            }
        }
        if known.marks.len() + new != chats {
            let marked: HashSet<_> = self.unsent_marks().map(|(card, _)| card).collect();
            let gone = known.marks.keys().filter(|card| !marked.contains(*card));
            moved.extend(gone.map(|card| (*card, None)));
        }
        let any = !moved.is_empty();
        for (card, mark) in moved {
            if self.resume_ui.reopening.contains_key(&card) {
                continue;
            }
            let marks = &mut self.carried.chats.marks;
            match mark {
                Some(mark) => marks.insert(card, mark),
                None => marks.remove(&card),
            };
            let open = self
                .card_index(card)
                .is_some_and(|index| self.durable.cards[index].existence.is_open());
            if !open {
                self.carry_closed(card);
            } else if self.chat_is_unused_default(card) {
                self.carry_pane(card, &UnsentInPane::default());
            } else {
                self.carry_pane(card, &self.unsent_in_pane(card));
            }
        }
        if any || self.carried.chats.kept_missed {
            self.carry_kept();
        }
    }

    /// Hands over all that the snapshot of the window being made has of it, so
    /// that the snapshot can say so: `panes` are those it has open, `outside`
    /// is what is typed outside them. The window still says of all this what it
    /// was last saved with.
    pub(in crate::app) fn carry_snapshot(
        &mut self,
        outside: &crate::model::UnsentText,
        panes: &HashMap<CardId, UnsentInPane>,
    ) {
        let Some(store) = self.carried.store.clone() else {
            return;
        };
        store.hold();
        self.carried.carry_snapshot(outside, &self.durable);
        for (card, unsent) in panes {
            self.carry_pane(*card, unsent);
        }
        let closed: Vec<_> = (self.carried.chats.panes.keys())
            .filter(|card| {
                !panes.contains_key(card)
                    && !self.resume_ui.reopening.contains_key(card)
                    && !self.chat_is_unused_default(**card)
            })
            .copied()
            .collect();
        for card in closed {
            self.carry_closed(card);
        }
        for pane in self.carried.chats.panes.values_mut() {
            pane.stored = None;
        }
        self.carry_kept();
        self.carried.chats.kept_stored = SavedKept::of(&self.durable);
        self.carry_attachments();
        store.release();
    }

    fn carry_pane(&mut self, card: CardId, unsent: &UnsentInPane) {
        let Some(store) = &self.carried.store else {
            return;
        };
        let chats = &self.carried.chats;
        let caret = if unsent.text.is_empty() {
            None
        } else {
            self.caret_in_pane(card, &unsent.text)
        };
        let key = CarriedKey::Card(card);
        let stored = chats.stored.contains(&card);
        // What its device hasn't received needs the pane too, and is carried
        // for itself.
        let nothing =
            *unsent == UnsentInPane::default() && (stored || !self.pane_owes_device(card));
        let known = match chats.panes.get(&card) {
            Some(pane) => {
                !pane.closed && pane.unsent.as_ref() == Some(unsent) && pane.caret == caret
            }
            None if nothing => return,
            None => false,
        };
        if nothing && !stored && self.chat_is_unused_default(card) {
            // A channel starts with such a pane anyway.
            store.forget(key, DRAFT);
            store.forget(key, PANE);
            self.carried.chats.panes.remove(&card);
            return;
        }
        if known {
            return;
        }
        let saved = (chats.panes.get(&card))
            .and_then(|pane| pane.stored.clone())
            .unwrap_or_else(|| written(&self.durable, card));
        store.keep(
            key,
            DRAFT,
            &Draft {
                draft: unsent.holds_work(),
                unsent,
                caret: &caret,
                saved: &saved,
                closed: false,
            },
        );
        if !stored && let Some(place) = self.place_of(card) {
            store.keep(key, PANE, &place);
        }
        self.carried.chats.panes.insert(
            card,
            Pane {
                unsent: Some(unsent.clone()),
                caret,
                stored: Some(saved),
                closed: false,
            },
        );
    }

    /// Says of `card` that it is closed. The window's store opens it again until
    /// it has heard so too, and it can fail to for long, so this stays until
    /// the next process sees whether it has.
    fn carry_closed(&mut self, card: CardId) {
        let State { store, chats, .. } = &mut self.carried;
        let (Some(store), Some(pane)) = (store, chats.panes.get_mut(&card)) else {
            return;
        };
        if pane.closed {
            return;
        }
        let unsent = pane.unsent.take().unwrap_or_default();
        *pane = Pane {
            closed: true,
            ..Pane::default()
        };
        let key = CarriedKey::Card(card);
        store.keep(
            key,
            DRAFT,
            &Draft {
                draft: false,
                unsent: &UnsentInPane {
                    model: unsent.model,
                    next_choices: unsent.next_choices,
                    waiting: unsent.waiting,
                    ..UnsentInPane::default()
                },
                caret: &None,
                saved: "",
                closed: true,
            },
        );
        store.forget(key, PANE);
    }

    /// Hands over what closed chats had not sent, if that changed, with word
    /// that they closed.
    fn carry_kept(&mut self) {
        let Some(store) = self.carried.store.clone() else {
            return;
        };
        let chats = &self.carried.chats;
        let cards = chats.kept_cards(&self.durable);
        let before = chats.kept.as_ref();
        if before.is_some_and(|kept| {
            kept.is_in(&self.durable)
                && kept.cards.len() == cards.len()
                && cards.iter().all(|card| kept.cards.contains(&card.id))
        }) {
            return;
        }
        let new = |card: &CardId| {
            !before.is_some_and(|kept| kept.drafts.contains_key(card))
                && !chats.kept_stored.drafts.contains_key(card)
        };
        let closed: Vec<_> = (self.durable.cards.iter())
            .filter(|card| !card.existence.is_open())
            .map(|card| card.id)
            .filter(|card| self.durable.kept_chat_drafts.contains_key(card) && new(card))
            .collect();
        let kept = Kept {
            cards: cards.iter().map(|card| card.id).collect(),
            ..Kept::saved(&self.durable)
        };
        let saved = (!chats.kept_stored.is_empty()).then_some(&chats.kept_stored);
        store.keep(CarriedKey::Window, KEPT, &kept.carried(&cards, saved));
        self.carried.chats.kept = Some(kept);
        self.carried.chats.kept_missed = false;
        for card in closed {
            self.carried.chats.panes.entry(card).or_default();
            self.carry_closed(card);
        }
    }

    fn place_of(&self, card: CardId) -> Option<Place<'_>> {
        let index = self.card_index(card)?;
        let durable = &self.durable;
        let channel = (durable.channels.iter()).find(|channel| channel.cards.contains(&card));
        let after = match channel {
            Some(channel) => {
                let at = channel.cards.iter().position(|id| *id == card)?;
                at.checked_sub(1).map(|before| channel.cards[before])
            }
            None => index.checked_sub(1).map(|before| durable.cards[before].id),
        };
        Some(Place {
            card: &durable.cards[index],
            after,
            scope: durable.card_scopes.get(&card).map(PathBuf::as_path),
            channel,
            focused: self.workspace.focused() == Some(card),
        })
    }
}

#[cfg(test)]
pub(super) mod tests;
