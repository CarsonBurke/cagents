//! What a person wrote or put into the window's chats and hasn't sent.
//!
//! The window's store has all of it too, up to two seconds later. Here it is
//! on disk within a tenth of a second, together with what decides whether it
//! was sent: text that leaves the composer is in the same write under what it
//! became. What a pane says here therefore replaces what the store says of it
//! as a whole, even where that is that nothing is left.

use super::*;
use crate::model::{KeptChatDraft, ProjectChannel, RecoveredChatPrompts};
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

/// How long what a closed pane held stays here, which is well past when the
/// window's store has it as closed.
const CLOSED_FOR: Duration = Duration::from_secs(5);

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
}

#[derive(Default)]
struct Pane {
    /// What the file or the window's store has of it, or `None` where they
    /// differ and neither has what the pane shows.
    unsent: Option<UnsentInPane>,
    caret: Option<DraftOffsets>,
    /// What [`composer`] says of it as the window's store has it, once that was
    /// asked.
    stored: Option<String>,
    closed: Option<Instant>,
}

#[derive(Clone, PartialEq)]
struct Kept {
    drafts: HashMap<CardId, KeptChatDraft>,
    prompts: Vec<RecoveredChatPrompts>,
}

impl Kept {
    fn saved(workspace: &WorkspaceState) -> Self {
        Self {
            drafts: workspace.kept_chat_drafts.clone(),
            prompts: workspace.recovered_chat_prompts.clone(),
        }
    }

    fn is_in(&self, workspace: &WorkspaceState) -> bool {
        self.drafts == workspace.kept_chat_drafts
            && self.prompts == workspace.recovered_chat_prompts
    }

    fn is_empty(&self) -> bool {
        self.prompts.is_empty() && self.drafts.values().all(KeptChatDraft::is_empty)
    }

    fn carried(&self) -> KeptChats<'_> {
        KeptChats {
            draft: !self.is_empty(),
            drafts: &self.drafts,
            prompts: &self.prompts,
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
    /// What [`composer`] said of the pane as the window was last saved.
    saved: &'a str,
    /// Whether the pane was closed. [`KEPT`] then has what was kept of this.
    closed: bool,
}

/// Tells one content of `card`'s composer from another.
fn composer(workspace: &WorkspaceState, card: CardId) -> String {
    content(
        workspace.chat_drafts.get(&card),
        workspace.chat_draft_attachments.get(&card),
    )
}

fn content(text: Option<&String>, attachments: Option<&Vec<crate::chat::Attachment>>) -> String {
    digest(&(
        text.map_or("", String::as_str),
        attachments.map_or(&[][..], Vec::as_slice),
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
#[derive(Serialize, Deserialize)]
struct Composer {
    text: String,
    attachments: Vec<crate::chat::Attachment>,
}

fn readable<'de, D: Deserializer<'de>, T: DeserializeOwned>(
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
            update_held: self.update_held.unwrap_or(stored.update_held),
            unconfirmed: self.unconfirmed.unwrap_or(stored.unconfirmed),
            waiting: self.waiting.unwrap_or(stored.waiting),
        }
    }

    /// `stored`, which a version without this facet may have saved since, with
    /// what never reached the window's store: messages it doesn't know were
    /// sent, and what was in the composer, if nobody wrote there since.
    fn beside(self, mut stored: UnsentInPane, untouched: bool) -> UnsentInPane {
        if untouched {
            stored.text = self.text.unwrap_or(stored.text);
            stored.attachments = self.attachments.unwrap_or(stored.attachments);
            stored.delivery = self.delivery.unwrap_or(stored.delivery);
            stored.sending = self.sending.unwrap_or(stored.sending);
            stored.model = self.model.unwrap_or(stored.model);
        }
        for message in self.unconfirmed.unwrap_or_default() {
            let key = message.sending.key;
            if !(stored.unconfirmed.iter()).any(|known| known.sending.key == key) {
                stored.unconfirmed.push(message);
            }
        }
        stored
    }

    /// What was in the composer, unless the window's store had it.
    fn composer(&self) -> Option<Composer> {
        if self.saved == Some(content(self.text.as_ref(), self.attachments.as_ref())) {
            return None;
        }
        let composer = Composer {
            text: self.text.clone().unwrap_or_default(),
            attachments: self.attachments.clone().unwrap_or_default(),
        };
        (!composer.text.is_empty() || !composer.attachments.is_empty()).then_some(composer)
    }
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
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct FoundKept {
    #[serde(deserialize_with = "readable")]
    drafts: Option<HashMap<CardId, KeptChatDraft>>,
    #[serde(deserialize_with = "readable")]
    prompts: Option<Vec<RecoveredChatPrompts>>,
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
        self.forget_old_aside(CarriedKey::Window, KEPT_ASIDE);
        for card in self.found.cards(DRAFT_ASIDE) {
            self.forget_old_aside(CarriedKey::Card(card), DRAFT_ASIDE);
        }
        let mut chats = Chats {
            stored: workspace.cards.iter().map(|card| card.id).collect(),
            ..Chats::default()
        };
        let was_saved = self.found.was_saved(CarriedKey::Window, KEPT);
        match self.found.take::<FoundKept>(CarriedKey::Window, KEPT) {
            Some((kept, false)) => {
                if let Some(drafts) = kept.drafts {
                    workspace.kept_chat_drafts = drafts;
                }
                if let Some(prompts) = kept.prompts {
                    workspace.recovered_chat_prompts = prompts;
                }
                chats.kept = Some(Kept::saved(workspace));
            }
            Some((kept, true)) => {
                let kept = Kept {
                    drafts: kept.drafts.unwrap_or_default(),
                    prompts: kept.prompts.unwrap_or_default(),
                };
                if !was_saved && !kept.is_empty() && !kept.is_in(workspace) {
                    self.set_aside(CarriedKey::Window, KEPT_ASIDE, &kept.carried());
                }
            }
            None => chats.kept = Some(Kept::saved(workspace)),
        }

        chats.restore_places(&mut self.found, workspace, unrestored);
        for card in self.found.cards(DRAFT) {
            if !unrestored.contains(&card)
                && let Some(gave_way) = chats.restore_draft(&mut self.found, workspace, card)
            {
                self.set_aside(CarriedKey::Card(card), DRAFT_ASIDE, &gave_way);
            }
        }
        workspace.settle_unsent(|card| unrestored.contains(card), unix_millis());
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

    /// Puts back what was unsent in `card`, or returns what gives way to what
    /// was written there since.
    fn restore_draft(
        &mut self,
        found: &mut CarriedState,
        workspace: &mut WorkspaceState,
        card: CardId,
    ) -> Option<Composer> {
        let key = CarriedKey::Card(card);
        let was_saved = found.was_saved(key, DRAFT);
        let (mut draft, missed) = found.take::<FoundDraft>(key, DRAFT)?;
        let closed = draft.closed == Some(true);
        // What a closed pane held is kept with [`KEPT`].
        let only_here = missed && !was_saved && !closed;
        let known = workspace.cards.iter().find(|known| known.id == card);
        if !known.is_some_and(|card| card.existence.is_open()) {
            // One that neither was closed nor is known stands in a place that
            // this version can't read, and another may.
            if closed || known.is_some() {
                self.panes.insert(card, Pane::forgotten());
            }
            return only_here.then(|| draft.composer()).flatten();
        }
        // The window's store hadn't heard that it was closed, so it opens
        // again, with what was kept of it. The rest was dropped, or went to
        // another pane.
        if closed && !missed {
            let kept = workspace.kept_chat_drafts.get(&card);
            if kept.is_none_or(KeptChatDraft::is_empty) {
                draft = FoundDraft::nothing();
            }
        }
        let caret = draft.caret.take().flatten();
        let text = draft.text.clone();
        let last = composer(workspace, card);
        let stored = UnsentInPane::saved(workspace, card);
        let mut gave_way = None;
        let unsent = if !missed || !self.stored.contains(&card) {
            draft.over(stored)
        } else if only_here {
            let untouched = draft.saved.as_ref() == Some(&last);
            if !untouched && content(draft.text.as_ref(), draft.attachments.as_ref()) != last {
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
                unsent: (!missed && !closed).then_some(unsent),
                stored: Some(last),
                closed: None,
            },
        );
        gave_way
    }
}

impl FoundDraft {
    /// Says that nothing is left.
    fn nothing() -> Self {
        Self {
            text: Some(String::new()),
            attachments: Some(Vec::new()),
            delivery: Some(None),
            sending: Some(None),
            model: Some(None),
            update_held: Some(Vec::new()),
            unconfirmed: Some(Vec::new()),
            waiting: Some(Default::default()),
            caret: Some(None),
            saved: None,
            closed: Some(false),
        }
    }
}

impl Pane {
    /// One whose record goes as soon as the window is saved.
    fn forgotten() -> Self {
        Self {
            closed: Some(
                Instant::now()
                    .checked_sub(CLOSED_FOR)
                    .unwrap_or_else(Instant::now),
            ),
            ..Self::default()
        }
    }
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
            let gone = known.marks.keys().filter(|card| !self.has_chat(**card));
            moved.extend(gone.map(|card| (*card, None)));
        }
        let any = !moved.is_empty();
        for (card, mark) in moved {
            let marks = &mut self.carried.chats.marks;
            match mark {
                Some(mark) => marks.insert(card, mark),
                None => marks.remove(&card),
            };
            if self.resume_ui.reopening.contains_key(&card) {
                continue;
            }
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
        if any {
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
        self.carried.chats.panes.retain(|card, pane| {
            let over = (pane.closed).is_some_and(|closed| closed.elapsed() >= CLOSED_FOR);
            pane.stored = None;
            if over {
                store.forget(CarriedKey::Card(*card), DRAFT);
                store.forget(CarriedKey::Card(*card), PANE);
            }
            !over
        });
        self.carry_kept();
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
        let nothing = *unsent == UnsentInPane::default();
        let known = match chats.panes.get(&card) {
            Some(pane) => {
                pane.closed.is_none() && pane.unsent.as_ref() == Some(unsent) && pane.caret == caret
            }
            None => nothing,
        };
        if known {
            return;
        }
        let key = CarriedKey::Card(card);
        let stored = chats.stored.contains(&card);
        if nothing && !stored && self.chat_is_unused_default(card) {
            // A channel starts with such a pane anyway.
            store.forget(key, DRAFT);
            store.forget(key, PANE);
            self.carried.chats.panes.remove(&card);
            return;
        }
        let saved = (chats.panes.get(&card))
            .and_then(|pane| pane.stored.clone())
            .unwrap_or_else(|| composer(&self.durable, card));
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
                closed: None,
            },
        );
    }

    /// Says of what `card` held that it is closed. The window's store opens it
    /// again until it has heard so too, which [`CLOSED_FOR`] waits for.
    fn carry_closed(&mut self, card: CardId) {
        let State { store, chats, .. } = &mut self.carried;
        let (Some(store), Some(pane)) = (store, chats.panes.get_mut(&card)) else {
            return;
        };
        if pane.closed.is_some() {
            return;
        }
        pane.closed = Some(Instant::now());
        let key = CarriedKey::Card(card);
        store.keep(
            key,
            DRAFT,
            &Draft {
                draft: false,
                unsent: pane.unsent.get_or_insert_default(),
                caret: &pane.caret,
                saved: "",
                closed: true,
            },
        );
        store.forget(key, PANE);
    }

    fn carry_kept(&mut self) {
        let State { store, chats, .. } = &mut self.carried;
        let known = (chats.kept.as_ref()).is_some_and(|kept| kept.is_in(&self.durable));
        if let Some(store) = store
            && !known
        {
            let kept = chats.kept.insert(Kept::saved(&self.durable));
            store.keep(CarriedKey::Window, KEPT, &kept.carried());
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
mod tests;
