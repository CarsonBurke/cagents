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

#[derive(Default)]
pub(in crate::app) struct Attachments {
    /// Where the pictures are, in a window that saves its state.
    files: Option<CarriedFiles>,
    /// What was handed over last for each pane.
    known: HashMap<CardId, Known>,
    /// What the process before this one left, of open panes and of closed ones.
    open: HashMap<CardId, Unsent>,
    closed: HashMap<CardId, Unsent>,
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
    things: Vec<Thing<'a>>,
    /// Why they weren't sent.
    reason: &'a str,
    /// How the message that waits for them was to be sent.
    send: Option<PromptMode>,
    closed_at_unix_ms: Option<i64>,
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
    /// What it has, as far as this version can read it, and whether that is
    /// all.
    fn things(&mut self) -> (Vec<FoundThing>, bool) {
        let Some(values) = self.things.take() else {
            return (Vec::new(), false);
        };
        let count = values.len();
        let things: Vec<FoundThing> = (values.into_iter())
            .filter_map(|value| serde_json::from_value(value).ok())
            .filter(|thing: &FoundThing| thing.picture.is_some() || !thing.files.is_empty())
            .collect();
        let all = things.len() == count;
        (things, all)
    }

    /// What there still is of its `things`. The message that waited goes with
    /// all of them, if they are the `whole`, or waits for the person.
    fn unsent(
        self,
        things: Vec<FoundThing>,
        mut whole: bool,
        files: &CarriedFiles,
    ) -> Option<Unsent> {
        let mut sources = Vec::new();
        for thing in things {
            if let Some(name) = thing.picture {
                match files.find(&name) {
                    Some(file) => {
                        sources.push(Source::Image(Picture::found(file, thing.mime)));
                    }
                    None => {
                        tracing::warn!("a pasted picture is gone from beside the window's store");
                        whole = false;
                    }
                }
            }
            if !thing.files.is_empty() {
                sources.push(Source::Files(thing.files));
            }
        }
        let send = self.send.flatten().filter(|_| whole);
        let reason = self.reason.unwrap_or_default();
        (!sources.is_empty()).then(|| Unsent::left_by_window(sources, reason, send))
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
            .is_some_and(|store| store.has_written(store.last_change(&[ATTACHMENTS])));
        on_disk
            && owed.sources.iter().all(|source| {
                (self.attachments.known.values()).any(|known| {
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
            let (things, all) = found.things();
            let recorded_closed_at = found.closed_at_unix_ms.flatten();
            let closed_at = recorded_closed_at
                .or_else(|| {
                    workspace
                        .kept_chat_drafts
                        .get(&card)
                        .map(|draft| draft.closed_at_unix_ms)
                })
                .unwrap_or(now);
            // The person may also have changed the message where this was
            // missed.
            let unsent = found.unsent(things, all && !missed, &files);
            let known = workspace.cards.iter().find(|known| known.id == card);
            let open = known.is_some_and(|known| known.existence.is_open());
            let has_place = known.is_some() || workspace.kept_chat_drafts.contains_key(&card);
            let over = now.saturating_sub(closed_at) > KeptChatDraft::RETENTION_MS;
            let has_unsent = unsent.is_some();
            match unsent {
                Some(unsent) if open => {
                    self.attachments.open.insert(card, unsent);
                }
                Some(unsent) if has_place && !over => {
                    let kept = &mut workspace.kept_chat_drafts;
                    let draft = kept.entry(card).or_insert_with(|| KeptChatDraft {
                        closed_at_unix_ms: closed_at,
                        ..KeptChatDraft::default()
                    });
                    draft.unsent_attachments = true;
                    self.attachments.closed.insert(card, unsent);
                }
                _ if (!all || (has_unsent && !has_place)) && !over => {
                    if !open
                        && recorded_closed_at.is_none()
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
    }

    /// Takes what the process before this one left, of open panes and of closed
    /// ones.
    pub(in crate::app) fn found_attachments(
        &mut self,
    ) -> (HashMap<CardId, Unsent>, HashMap<CardId, Unsent>) {
        let found = &mut self.attachments;
        (
            std::mem::take(&mut found.open),
            std::mem::take(&mut found.closed),
        )
    }
}

impl Cagents {
    /// Hands over what changed of what chats' devices haven't received.
    pub(super) fn carry_attachments(&mut self) {
        let Some(store) = self.carried.store.clone() else {
            return;
        };
        let mut before = std::mem::take(&mut self.carried.attachments.known);
        let mut known: HashMap<CardId, Known> = HashMap::new();
        for (card, owed) in self.owed_to_devices() {
            if known.contains_key(&card) {
                continue;
            }
            let closed_at = (self.durable.kept_chat_drafts.get(&card))
                .filter(|draft| draft.unsent_attachments)
                .map(|draft| draft.closed_at_unix_ms);
            let same = before
                .remove(&card)
                .filter(|known| known.is(&owed, closed_at));
            let now = same.unwrap_or_else(|| {
                let things: Vec<_> = things(&owed).collect();
                // Counted once: a picture can reach the disk at any time.
                let carried = things.len();
                let key = CarriedKey::Card(card);
                if things.is_empty() {
                    store.forget(key, ATTACHMENTS);
                } else {
                    let left = Left {
                        draft: true,
                        things,
                        reason: owed.reason,
                        // It doesn't go without what is lost with this process.
                        send: owed.send.filter(|_| carried == owed.sources.len()),
                        closed_at_unix_ms: closed_at,
                    };
                    store.keep(key, ATTACHMENTS, &left);
                }
                Known::new(&owed, carried, closed_at)
            });
            known.insert(card, now);
        }
        for card in before.into_keys() {
            store.forget(CarriedKey::Card(card), ATTACHMENTS);
        }
        self.carried.attachments.known = known;
        if let Some(files) = &self.carried.attachments.files {
            files.clean_up(|| store.barrier());
        }
    }
}

#[cfg(test)]
mod tests;
