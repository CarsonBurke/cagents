//! What a person put into a chat on another computer and that hasn't reached
//! it. The window's store has none of it: a file is only named, and a pasted
//! picture is one of this window's [`CarriedFiles`], so both are offered again
//! from here.

use super::*;
use crate::{chat::PromptMode, model::KeptChatDraft};
use cagents_window_store::CarriedFiles;
use chat_ui::{
    attachment_inserts::{Owed, Source, Unsent},
    pasted_picture::Picture,
};

pub(super) const ATTACHMENTS: &str = "chat.attachments";
pub(super) const QUICK_CHAT: &str = "quick-chat.attachments";

/// What the process before this one left of open panes, closed ones and the
/// quick chat.
pub(in crate::app) struct FoundAttachments {
    pub(in crate::app) open: HashMap<CardId, Unsent>,
    pub(in crate::app) closed: HashMap<CardId, Unsent>,
    pub(in crate::app) quick_chat: Option<Unsent>,
}

#[derive(Default)]
pub(in crate::app) struct Attachments {
    /// Where the pictures are, in a window that saves its state.
    files: Option<CarriedFiles>,
    /// What was handed over last for each pane.
    known: HashMap<CardId, Known>,
    /// What was handed over last for the quick chat.
    quick_chat_known: Option<Known>,
    /// Items in `things` from a newer version that this one couldn't read,
    /// kept per pane so editing what this version can read doesn't drop them.
    unread: HashMap<CardId, Unread>,
    /// Items in `things` from a newer version that this one couldn't read,
    /// for the quick chat.
    quick_chat_unread: Option<Unread>,
    /// Cards whose unreadable entries moved since the last
    /// [`Cagents::carry_attachments`], reconciled inside the next
    /// `carry_changes` batch.
    unread_dirty: HashSet<CardId>,
    /// Whether the quick chat's unreadable entries moved since the last
    /// [`Cagents::carry_attachments`].
    quick_chat_unread_dirty: bool,
    /// What the process before this one left, of open panes, closed ones and
    /// the quick chat.
    open: HashMap<CardId, Unsent>,
    closed: HashMap<CardId, Unsent>,
    quick_chat: Option<Unsent>,
}

/// Items in `things` that a newer version wrote and this one doesn't know.
struct Unread {
    things: Vec<serde_json::Value>,
    reason: String,
    closed_at_unix_ms: Option<i64>,
}

impl Unread {
    fn extend(&mut self, mut other: Self) {
        self.things.append(&mut other.things);
        if self.reason.is_empty() {
            self.reason = other.reason;
        }
        self.closed_at_unix_ms = None;
    }
}

impl Attachments {
    pub(super) fn beside(store: &StateStore) -> Self {
        Self {
            files: Some(CarriedFiles::beside(store)),
            ..Self::default()
        }
    }
}

/// It holds on to the pictures that the value names.
struct Known {
    sources: Vec<Source>,
    /// How many of them the value has, which is all but the pictures that
    /// aren't on disk yet and the files it can't name.
    carried: usize,
    reason: String,
    send: Option<PromptMode>,
    closed_at_unix_ms: Option<i64>,
}

impl Known {
    fn new(owed: &Owed<'_>, carried: usize, closed_at_unix_ms: Option<i64>) -> Self {
        Self {
            sources: owed.sources.iter().copied().cloned().collect(),
            carried,
            reason: owed.reason.to_owned(),
            send: owed.send,
            closed_at_unix_ms,
        }
    }

    fn is(&self, owed: &Owed<'_>, closed_at_unix_ms: Option<i64>) -> bool {
        self.closed_at_unix_ms == closed_at_unix_ms
            && self.send == owed.send
            && self.reason == owed.reason
            && self.carried == things(owed).count()
            && self.sources.iter().eq(owed.sources.iter().copied())
    }
}

#[derive(Serialize)]
struct Left<'a> {
    /// See [`cagents_window_store::Carried`].
    draft: bool,
    things: Vec<CarriedThing<'a>>,
    /// Why they weren't sent.
    reason: &'a str,
    /// How the message that waits for them was to be sent.
    send: Option<PromptMode>,
    closed_at_unix_ms: Option<i64>,
}

/// One entry in `things`: something this version knows, or a foreign entry
/// left by a newer version.
#[derive(Serialize)]
#[serde(untagged)]
enum CarriedThing<'a> {
    Known(Thing<'a>),
    Unread(&'a serde_json::Value),
}

/// A picture, or the files of one drop or choice.
#[derive(Serialize)]
struct Thing<'a> {
    /// What it is called among [`CarriedFiles`].
    picture: Option<&'a str>,
    mime: &'a str,
    files: &'a [PathBuf],
}

fn things<'a>(owed: &Owed<'a>) -> impl Iterator<Item = Thing<'a>> {
    owed.sources.iter().filter_map(|source| match *source {
        Source::Image(picture) => Some(Thing {
            picture: Some(picture.file()?.name()),
            mime: picture.mime(),
            files: &[],
        }),
        // A value is text, and a name can be anything.
        Source::Files(files) => files
            .iter()
            .all(|file| file.to_str().is_some())
            .then_some(Thing {
                picture: None,
                mime: "",
                files,
            }),
    })
}

fn keep_owed(
    store: &Carried,
    key: CarriedKey,
    facet: &'static str,
    owed: &Owed<'_>,
    closed_at: Option<i64>,
    unread: Option<&Unread>,
) -> Known {
    let mut carried_things: Vec<CarriedThing<'_>> = things(owed).map(CarriedThing::Known).collect();
    // Counted once: a picture can reach the disk at any time.
    let carried = carried_things.len();
    if let Some(unread) = unread {
        carried_things.extend(unread.things.iter().map(CarriedThing::Unread));
    }
    if carried_things.is_empty() {
        store.forget(key, facet);
    } else {
        let left = Left {
            draft: true,
            things: carried_things,
            reason: owed.reason,
            // It doesn't go without what is lost with this process or what
            // this version doesn't know.
            send: owed
                .send
                .filter(|_| carried == owed.sources.len() && unread.is_none()),
            closed_at_unix_ms: closed_at,
        };
        store.keep(key, facet, &left);
    }
    Known::new(owed, carried, closed_at)
}

fn keep_unread(
    store: &Carried,
    key: CarriedKey,
    facet: &'static str,
    unread: &Unread,
    closed_at: Option<i64>,
) {
    let left = Left {
        draft: true,
        things: unread.things.iter().map(CarriedThing::Unread).collect(),
        reason: &unread.reason,
        send: None,
        closed_at_unix_ms: closed_at,
    };
    store.keep(key, facet, &left);
}

fn is_open_chat(workspace: &WorkspaceState, card: CardId) -> bool {
    workspace.cards.iter().any(|known| {
        known.id == card && known.existence.is_open() && matches!(known.kind, CardKind::Chat(_))
    })
}

fn unread_closed_at(workspace: &WorkspaceState, card: CardId, unread: &mut Unread) -> Option<i64> {
    if is_open_chat(workspace, card) {
        unread.closed_at_unix_ms = None;
        return None;
    }
    let closed_at = workspace
        .kept_chat_drafts
        .get(&card)
        .map(|draft| draft.closed_at_unix_ms)
        .unwrap_or_else(|| *unread.closed_at_unix_ms.get_or_insert_with(unix_millis));
    unread.closed_at_unix_ms = Some(closed_at);
    Some(closed_at)
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Found {
    #[serde(deserialize_with = "chats::readable")]
    things: Option<Vec<serde_json::Value>>,
    #[serde(deserialize_with = "chats::readable")]
    reason: Option<String>,
    #[serde(deserialize_with = "chats::readable")]
    send: Option<Option<PromptMode>>,
    #[serde(deserialize_with = "chats::readable")]
    closed_at_unix_ms: Option<Option<i64>>,
}

/// One that has neither is something this version doesn't know.
#[derive(Default, Deserialize)]
#[serde(default)]
struct FoundThing {
    picture: Option<String>,
    mime: String,
    files: Vec<PathBuf>,
}

impl Found {
    /// What it has, as far as this version can read it, the entries it can't
    /// read, and whether nothing was left unreadable.
    fn things(&mut self) -> (Vec<FoundThing>, Vec<serde_json::Value>, bool) {
        let Some(values) = self.things.take() else {
            return (Vec::new(), Vec::new(), false);
        };
        let mut readable = Vec::new();
        let mut unread = Vec::new();
        for value in values {
            match serde_json::from_value::<FoundThing>(value.clone()) {
                Ok(thing) if thing.picture.is_some() || !thing.files.is_empty() => {
                    readable.push(thing);
                }
                _ => unread.push(value),
            }
        }
        let all = unread.is_empty();
        (readable, unread, all)
    }

    /// What there still is of its `things`, and whether every picture it named
    /// was still on disk. The message that waited goes with all of them, if
    /// they are the `whole`, or waits for the person.
    fn unsent(
        self,
        things: Vec<FoundThing>,
        mut whole: bool,
        files: &CarriedFiles,
    ) -> (Option<Unsent>, bool) {
        let mut sources = Vec::new();
        let mut all_pictures = true;
        for thing in things {
            if let Some(name) = thing.picture {
                match files.find(&name) {
                    Some(file) => {
                        sources.push(Source::Image(Picture::found(file, thing.mime)));
                    }
                    None => {
                        tracing::warn!("a pasted picture is gone from beside the window's store");
                        whole = false;
                        all_pictures = false;
                    }
                }
            }
            if !thing.files.is_empty() {
                sources.push(Source::Files(thing.files));
            }
        }
        let send = self.send.flatten().filter(|_| whole);
        let reason = self.reason.unwrap_or_default();
        let unsent = (!sources.is_empty()).then(|| Unsent::left_by_window(sources, reason, send));
        (unsent, all_pictures)
    }
}

impl State {
    /// Where a pasted picture is put to be carried, if anything is.
    pub(in crate::app) fn files(&self) -> Option<CarriedFiles> {
        self.store.as_ref()?;
        self.attachments.files.clone()
    }

    /// Whether the window's next process has all that is `owed` too.
    pub(in crate::app) fn keeps(&self, owed: &Owed<'_>) -> bool {
        let on_disk = (self.store.as_ref())
            .is_some_and(|store| store.has_written(store.last_change(&[ATTACHMENTS, QUICK_CHAT])));
        on_disk
            && owed.sources.iter().all(|source| {
                self.attachments
                    .known
                    .values()
                    .chain(&self.attachments.quick_chat_known)
                    .any(|known| {
                        known.carried == known.sources.len() && known.sources.contains(source)
                    })
            })
    }

    /// Has `workspace` say which closed chats have something that wasn't sent,
    /// ahead of its [`WorkspaceState::settle_unsent`], which drops the drafts
    /// that hold nothing. What this version can't read, or not the place of,
    /// as that of cards that are `unrestored`, stays as it is.
    pub(super) fn put_back_attachments(
        &mut self,
        workspace: &mut WorkspaceState,
        unrestored: &HashSet<CardId>,
    ) {
        let Some(files) = self.attachments.files.clone() else {
            return;
        };
        let now = unix_millis();
        for card in self.found.cards(ATTACHMENTS) {
            if unrestored.contains(&card) {
                continue;
            }
            let key = CarriedKey::Card(card);
            let Some((mut raw, missed)) = self.found.take::<serde_json::Value>(key, ATTACHMENTS)
            else {
                continue;
            };
            let Ok(mut found) = serde_json::from_value::<Found>(raw.clone()) else {
                continue;
            };
            let (things, unread_things, all) = found.things();
            let recorded_closed_at = found.closed_at_unix_ms.flatten();
            let closed_at = recorded_closed_at
                .or_else(|| {
                    workspace
                        .kept_chat_drafts
                        .get(&card)
                        .map(|draft| draft.closed_at_unix_ms)
                })
                .unwrap_or(now);
            let reason = found.reason.clone().unwrap_or_default();
            // The person may also have changed the message where this was
            // missed.
            let (unsent, all_pictures) = found.unsent(things, all && !missed, &files);
            let known = workspace.cards.iter().find(|known| known.id == card);
            let open = known.is_some_and(|known| {
                known.existence.is_open() && matches!(known.kind, CardKind::Chat(_))
            });
            let has_place = known.is_some_and(|known| matches!(known.kind, CardKind::Chat(_)))
                || workspace.kept_chat_drafts.contains_key(&card);
            let over = now.saturating_sub(closed_at) > KeptChatDraft::RETENTION_MS;
            let has_unsent = unsent.is_some();
            if !unread_things.is_empty() && (open || !over) {
                self.attachments.unread.insert(
                    card,
                    Unread {
                        things: unread_things,
                        reason,
                        closed_at_unix_ms: (!open).then_some(closed_at),
                    },
                );
            }
            match unsent {
                Some(unsent) if open => {
                    if !missed && all_pictures && recorded_closed_at.is_none() {
                        let owed = unsent.owed();
                        let carried = self::things(&owed).count();
                        self.attachments
                            .known
                            .insert(card, Known::new(&owed, carried, None));
                    }
                    self.attachments.open.insert(card, unsent);
                }
                Some(unsent) if has_place && !over => {
                    let kept = &mut workspace.kept_chat_drafts;
                    let draft = kept.entry(card).or_insert_with(|| KeptChatDraft {
                        closed_at_unix_ms: closed_at,
                        ..KeptChatDraft::default()
                    });
                    draft.unsent_attachments = true;
                    if !missed
                        && all_pictures
                        && recorded_closed_at == Some(draft.closed_at_unix_ms)
                    {
                        let owed = unsent.owed();
                        let carried = self::things(&owed).count();
                        self.attachments.known.insert(
                            card,
                            Known::new(&owed, carried, Some(draft.closed_at_unix_ms)),
                        );
                    }
                    self.attachments.closed.insert(card, unsent);
                }
                _ if (!all || (has_unsent && !has_place)) && (open || !over) => {
                    if open {
                        if recorded_closed_at.is_some()
                            && let Some(object) = raw.as_object_mut()
                        {
                            object.remove("closed_at_unix_ms");
                            if missed {
                                object.remove("send");
                            }
                            self.set(key, ATTACHMENTS, Some(&raw));
                        }
                    } else if recorded_closed_at.is_none()
                        && let Some(object) = raw.as_object_mut()
                    {
                        object.insert("closed_at_unix_ms".into(), serde_json::json!(closed_at));
                        if missed {
                            object.remove("send");
                        }
                        self.set(key, ATTACHMENTS, Some(&raw));
                    }
                }
                _ => self.set::<()>(key, ATTACHMENTS, None),
            }
        }
        self.put_back_quick_chat_attachments(&files);
    }

    fn put_back_quick_chat_attachments(&mut self, files: &CarriedFiles) {
        let key = CarriedKey::Window;
        let Some((raw, missed)) = self.found.take::<serde_json::Value>(key, QUICK_CHAT) else {
            return;
        };
        let Ok(mut found) = serde_json::from_value::<Found>(raw) else {
            return;
        };
        let (things, unread_things, all) = found.things();
        let reason = found.reason.clone().unwrap_or_default();
        let (unsent, all_pictures) = found.unsent(things, all && !missed, files);
        if !unread_things.is_empty() {
            self.attachments.quick_chat_unread = Some(Unread {
                things: unread_things,
                reason,
                closed_at_unix_ms: None,
            });
        }
        match unsent {
            Some(unsent) => {
                if !missed && all_pictures {
                    let owed = unsent.owed();
                    let carried = self::things(&owed).count();
                    self.attachments.quick_chat_known = Some(Known::new(&owed, carried, None));
                }
                self.attachments.quick_chat = Some(unsent);
            }
            None if !all => {}
            None => self.set::<()>(key, QUICK_CHAT, None),
        }
    }

    /// Moves unreadable foreign attachment entries from `from` to `to` when a
    /// chat's draft moves to another card. Reconciled with `carried.sqlite3`
    /// inside the next [`Cagents::carry_attachments`] batch.
    pub(in crate::app) fn move_unread_attachments(&mut self, from: CardId, to: CardId) {
        if from == to {
            return;
        }
        let Some(moved) = self.attachments.unread.remove(&from) else {
            return;
        };
        self.attachments.known.remove(&from);
        self.attachments.known.remove(&to);
        self.attachments.unread_dirty.insert(from);
        self.attachments.unread_dirty.insert(to);
        match self.attachments.unread.entry(to) {
            std::collections::hash_map::Entry::Occupied(mut existing) => {
                existing.get_mut().extend(moved);
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(Unread {
                    closed_at_unix_ms: None,
                    ..moved
                });
            }
        }
    }

    /// Moves unreadable foreign attachment entries from a refused chat card
    /// into the quick chat. Reconciled inside the next
    /// [`Cagents::carry_attachments`] batch.
    pub(in crate::app) fn move_unread_attachments_to_quick_chat(&mut self, from: CardId) {
        let Some(moved) = self.attachments.unread.remove(&from) else {
            return;
        };
        self.attachments.known.remove(&from);
        self.attachments.quick_chat_known = None;
        self.attachments.unread_dirty.insert(from);
        self.attachments.quick_chat_unread_dirty = true;
        match &mut self.attachments.quick_chat_unread {
            Some(existing) => existing.extend(moved),
            slot @ None => {
                *slot = Some(Unread {
                    closed_at_unix_ms: None,
                    ..moved
                });
            }
        }
    }

    /// Moves unreadable foreign attachment entries from the quick chat onto
    /// the card created when its message is sent. Reconciled inside the next
    /// [`Cagents::carry_attachments`] batch.
    pub(in crate::app) fn move_quick_chat_unread_attachments(&mut self, to: CardId) {
        let Some(moved) = self.attachments.quick_chat_unread.take() else {
            return;
        };
        self.attachments.quick_chat_known = None;
        self.attachments.known.remove(&to);
        self.attachments.quick_chat_unread_dirty = true;
        self.attachments.unread_dirty.insert(to);
        match self.attachments.unread.entry(to) {
            std::collections::hash_map::Entry::Occupied(mut existing) => {
                existing.get_mut().extend(moved);
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(Unread {
                    closed_at_unix_ms: None,
                    ..moved
                });
            }
        }
    }

    /// Takes what the process before this one left, of open panes, closed ones
    /// and the quick chat.
    pub(in crate::app) fn found_attachments(&mut self) -> FoundAttachments {
        let found = &mut self.attachments;
        FoundAttachments {
            open: std::mem::take(&mut found.open),
            closed: std::mem::take(&mut found.closed),
            quick_chat: found.quick_chat.take(),
        }
    }
}

impl Cagents {
    /// Hands over what changed of what chats' devices haven't received.
    pub(super) fn carry_attachments(&mut self) {
        let Some(store) = self.carried.store.clone() else {
            return;
        };
        let mut before = std::mem::take(&mut self.carried.attachments.known);
        let mut dirty = std::mem::take(&mut self.carried.attachments.unread_dirty);
        let mut known: HashMap<CardId, Known> = HashMap::new();
        for (card, owed) in self.owed_to_devices() {
            if known.contains_key(&card) {
                continue;
            }
            dirty.remove(&card);
            let closed_at = (self.durable.kept_chat_drafts.get(&card))
                .filter(|draft| draft.unsent_attachments)
                .map(|draft| draft.closed_at_unix_ms);
            let same = before
                .remove(&card)
                .filter(|known| known.is(&owed, closed_at));
            let now = same.unwrap_or_else(|| {
                let unread = self.carried.attachments.unread.get(&card);
                keep_owed(
                    &store,
                    CarriedKey::Card(card),
                    ATTACHMENTS,
                    &owed,
                    closed_at,
                    unread,
                )
            });
            known.insert(card, now);
        }
        dirty.extend(before.into_keys());
        for card in dirty {
            if known.contains_key(&card) {
                continue;
            }
            if let Some(unread) = self.carried.attachments.unread.get_mut(&card) {
                let closed_at = unread_closed_at(&self.durable, card, unread);
                keep_unread(
                    &store,
                    CarriedKey::Card(card),
                    ATTACHMENTS,
                    unread,
                    closed_at,
                );
            } else {
                store.forget(CarriedKey::Card(card), ATTACHMENTS);
            }
        }
        for (&card, unread) in &mut self.carried.attachments.unread {
            if known.contains_key(&card) {
                continue;
            }
            let open = is_open_chat(&self.durable, card);
            if open && unread.closed_at_unix_ms.is_some() {
                unread.closed_at_unix_ms = None;
                keep_unread(&store, CarriedKey::Card(card), ATTACHMENTS, unread, None);
            } else if !open && unread.closed_at_unix_ms.is_none() {
                let closed_at = unread_closed_at(&self.durable, card, unread);
                keep_unread(
                    &store,
                    CarriedKey::Card(card),
                    ATTACHMENTS,
                    unread,
                    closed_at,
                );
            }
        }
        self.carried.attachments.known = known;

        let quick_before = self.carried.attachments.quick_chat_known.take();
        let quick_dirty = std::mem::take(&mut self.carried.attachments.quick_chat_unread_dirty);
        let quick_known = match self.quick_chat_owed_to_device() {
            Some(owed) => Some(
                quick_before
                    .filter(|known| known.is(&owed, None))
                    .unwrap_or_else(|| {
                        keep_owed(
                            &store,
                            CarriedKey::Window,
                            QUICK_CHAT,
                            &owed,
                            None,
                            self.carried.attachments.quick_chat_unread.as_ref(),
                        )
                    }),
            ),
            None => {
                if quick_before.is_some() || quick_dirty {
                    if let Some(unread) = self.carried.attachments.quick_chat_unread.as_ref() {
                        keep_unread(&store, CarriedKey::Window, QUICK_CHAT, unread, None);
                    } else {
                        store.forget(CarriedKey::Window, QUICK_CHAT);
                    }
                }
                None
            }
        };
        self.carried.attachments.quick_chat_known = quick_known;

        if let Some(files) = &self.carried.attachments.files {
            files.clean_up(|| store.barrier());
        }
    }
}

#[cfg(test)]
mod tests;
