use std::{borrow::Cow, collections::BTreeMap, sync::Arc};

use cagents::{
    agent::Provider,
    chat::{self, Attachment, ItemContent},
    model::{RecoveredChatPromptScope, RecoveredChatPrompts},
};

pub use cagents::{chat::unanswered::message_key, model::RecoveredChatPrompt as Prompt};

/// Sent prompts, recoverable submissions, and the draft set aside during recall.
pub struct History<Editor> {
    entries: Vec<Entry>,
    /// The conversation whose messages `entries` name.
    thread: Option<String>,
    recoverable: BTreeMap<RecoverySource, Vec<Prompt>>,
    checkpointed: BTreeMap<RecoveredChatPromptScope, Vec<Prompt>>,
    recovery_source: RecoverySource,
    browse: Option<Browse<Editor>>,
    /// Drafts that edited prompts took the place of, oldest first. A walk
    /// meets them between the sent prompts and the recoverable submissions.
    set_aside: Vec<Prompt>,
}

/// How many sent prompts are kept once the transcript no longer shows them,
/// the oldest going first. Together their text is also at most a window's.
const ENTRIES: usize = 128;

struct Entry {
    prompt: Prompt,
    /// Which message of the transcript this is, once a page has shown it.
    key: Option<String>,
}

impl Entry {
    /// Takes what a page shows of its message. A page can end between a
    /// message's words and its files, so one at its `edge` takes none away.
    fn show(&mut self, message: Sent<'_>, edge: bool) {
        if self.key.as_deref() != Some(message.key) {
            self.key = Some(message.key.to_owned());
        }
        if message.cut {
            return;
        }
        // Reuse existing prompt storage when a refresh keeps the same text.
        if self.prompt.text != message.text {
            self.prompt.text.clear();
            self.prompt.text.push_str(&message.text);
        }
        if !edge || message.attachments.len() >= self.prompt.attachments.len() {
            self.prompt.attachments = message.attachments;
        }
    }
}

impl From<Sent<'_>> for Entry {
    fn from(message: Sent<'_>) -> Self {
        Self {
            prompt: Prompt {
                text: message.text.into_owned(),
                attachments: message.attachments,
            },
            key: Some(message.key.to_owned()),
        }
    }
}

/// One message the reader sent, as a page of the transcript shows it.
struct Sent<'a> {
    first: &'a chat::Item,
    key: &'a str,
    /// The item its words are, which can take several rows.
    words: Option<&'a str>,
    text: Cow<'a, str>,
    /// How long the words are in full, where the page says so.
    bytes: u64,
    attachments: Vec<Attachment>,
    /// Whether the page lacks some of its words or the files before these.
    cut: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RecoverySource {
    Named(RecoveredChatPromptScope),
    Unscoped(Option<String>),
}

impl RecoverySource {
    fn thread(&self) -> Option<&str> {
        match self {
            Self::Named(scope) => Some(scope.thread()),
            Self::Unscoped(thread) => thread.as_deref(),
        }
    }
}

pub struct RecoveryChange {
    pub scope: RecoveredChatPromptScope,
    pub before: Vec<Prompt>,
    pub after: Vec<Prompt>,
}

/// The app supplies the editor and its undo state as one owned value.
pub struct Draft<Editor> {
    pub editor: Editor,
    pub attachments: Vec<Attachment>,
}

struct Browse<Editor> {
    index: usize,
    draft: Draft<Editor>,
}

pub enum Step<'a, Editor> {
    Unchanged,
    Recall {
        text: &'a str,
        attachments: Vec<Attachment>,
    },
    Restore(Draft<Editor>),
}

impl<Editor> Default for History<Editor> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            thread: None,
            recoverable: BTreeMap::new(),
            checkpointed: BTreeMap::new(),
            recovery_source: RecoverySource::Unscoped(None),
            browse: None,
            set_aside: Vec::new(),
        }
    }
}

impl<Editor> History<Editor> {
    pub fn is_browsing(&self) -> bool {
        self.browse.is_some()
    }

    pub fn release_if_idle(&mut self) {
        if !self.is_browsing() {
            self.entries = Vec::new();
        }
    }

    pub fn navigation(&self, on_first_line: bool) -> (bool, bool) {
        let browsing = self.is_browsing();
        (
            (!self.entries.is_empty()
                || !self.set_aside.is_empty()
                || !self.current_recoverable().is_empty())
                && (browsing || on_first_line),
            browsing,
        )
    }

    pub fn draft(&self) -> Option<&Draft<Editor>> {
        self.browse.as_ref().map(|browse| &browse.draft)
    }

    pub fn take_draft(&mut self) -> Option<Draft<Editor>> {
        self.browse.take().map(|browse| browse.draft)
    }

    pub fn take_draft_attachments(&mut self) -> Option<Vec<Attachment>> {
        self.take_draft().map(|draft| draft.attachments)
    }

    /// Makes the recalled prompt the draft, as editing it does. The draft it
    /// replaces joins those that wait. One recalled from among them, or from
    /// the recoverable submissions, waits no longer.
    pub fn adopt_recalled(&mut self, text: impl FnOnce(&Editor) -> String) {
        let Some(Browse { index, draft }) = self.browse.take() else {
            return;
        };
        // Only a sent prompt is shown with the draft's own files.
        let files_went_along = index < self.entries.len();
        if let Some(recovered) = index.checked_sub(self.first_recoverable()) {
            if let Some(prompts) = self.recoverable.get_mut(&self.recovery_source) {
                prompts.remove(recovered);
            }
        } else if let Some(waiting) = index.checked_sub(self.entries.len()) {
            self.set_aside.remove(waiting);
        }
        let prompt = Prompt {
            text: text(&draft.editor),
            attachments: draft.attachments,
        };
        if !prompt.text.trim().is_empty()
            || prompt
                .attachments
                .iter()
                .any(|attachment| !files_went_along || attachment.reference.is_some())
        {
            self.set_aside.push(prompt);
        }
    }

    /// Drafts that wait for the prompts edited in their place to be sent,
    /// oldest first.
    pub fn set_aside(&self) -> &[Prompt] {
        &self.set_aside
    }

    /// Takes back the draft set aside last, unless its files were all it had
    /// left and have been sent since.
    pub fn take_set_aside(&mut self) -> Option<Prompt> {
        while let Some(prompt) = self.set_aside.pop() {
            if !prompt.text.trim().is_empty() || !prompt.attachments.is_empty() {
                return Some(prompt);
            }
        }
        None
    }

    /// Consecutive sends of the same text and files form one history entry,
    /// as does a message that the transcript showed before it was confirmed.
    pub fn remember(&mut self, text: String, attachments: Vec<Attachment>) {
        let prompt = Prompt { text, attachments };
        if !self.is_browsing()
            && let Some(recoverable) = self.recoverable.get_mut(&self.recovery_source)
        {
            recoverable.retain(|recovered| recovered != &prompt);
        }
        if !self.entries.last().is_some_and(|newest| {
            newest.prompt == prompt
                || newest.key.is_some()
                    && same_words(&newest.prompt.text, &prompt.text)
                    && same_files(&newest.prompt.attachments, &prompt.attachments)
        }) {
            if let Some(browse) = &mut self.browse
                && browse.index >= self.entries.len()
            {
                browse.index += 1;
            }
            self.entries.push(Entry { prompt, key: None });
        }
    }

    /// Keeps an unsent submission separate from both the live draft and the
    /// accepted prompts that a transcript refresh can reconstruct.
    pub fn remember_recoverable(&mut self, text: String, attachments: Vec<Attachment>) {
        self.remember_recoverable_for(self.recovery_source.clone(), text, attachments);
    }

    pub fn remember_recoverable_for(
        &mut self,
        source: RecoverySource,
        text: String,
        attachments: Vec<Attachment>,
    ) -> usize {
        let prompt = Prompt { text, attachments };
        let recoverable = self.recoverable.entry(source).or_default();
        if let Some(index) = recoverable.iter().position(|held| *held == prompt) {
            return index;
        }
        let index = recoverable.len();
        recoverable.push(prompt);
        index
    }

    /// Displays the declined submission while keeping its conversation scope.
    pub fn show_recoverable(&mut self, prompt: Prompt, draft: Draft<Editor>) {
        let index = self.remember_recoverable_for(
            self.recovery_source.clone(),
            prompt.text,
            prompt.attachments,
        );
        self.browse = Some(Browse {
            index: self.first_recoverable() + index,
            draft,
        });
    }

    /// Whether a walk not yet begun would meet `text` among the recoverable
    /// submissions.
    pub fn waits_to_be_recalled(&self, text: &str) -> bool {
        !self.is_browsing()
            && self
                .current_recoverable()
                .iter()
                .any(|prompt| prompt.text == text && prompt.attachments.is_empty())
    }

    /// Takes back a recoverable submission of just `text`, which needs no
    /// sending again. One changed since stays. Returns the parked draft when
    /// it was the one shown.
    pub fn withdraw_recoverable(&mut self, text: &str) -> Option<Draft<Editor>> {
        let first = self.first_recoverable();
        let prompts = self.recoverable.get_mut(&self.recovery_source)?;
        let withdrawn = prompts
            .iter()
            .position(|prompt| prompt.text == text && prompt.attachments.is_empty())?;
        prompts.remove(withdrawn);
        let withdrawn = first + withdrawn;
        let browse = self.browse.as_mut()?;
        if browse.index == withdrawn {
            return self.take_draft();
        }
        if browse.index > withdrawn {
            browse.index -= 1;
        }
        None
    }

    pub fn recovery_source(&self) -> &RecoverySource {
        &self.recovery_source
    }

    pub fn set_recovery_source(&mut self, source: RecoverySource) {
        if self.recovery_source == source {
            return;
        }
        if self.recovery_source.thread().is_none()
            && source.thread().is_some()
            && let Some(unnamed) = self.recoverable.remove(&self.recovery_source)
        {
            let named = self.recoverable.entry(source.clone()).or_default();
            drop(named.splice(..0, unnamed));
        }
        self.recovery_source = source;
    }

    pub fn restore_recoverable(&mut self, saved: &RecoveredChatPrompts) {
        let key = RecoverySource::Named(saved.owner.clone());
        if let std::collections::btree_map::Entry::Vacant(entry) = self.recoverable.entry(key) {
            entry.insert(saved.prompts.clone());
            self.checkpointed
                .insert(saved.owner.clone(), saved.prompts.clone());
        }
    }

    /// The caller has checkpointed edits from both panes before adoption.
    /// A prompt still present keeps its editor. A consumed prompt returns
    /// the parked draft so it cannot be offered again after adoption.
    pub fn refresh_recoverable(
        &mut self,
        scope: RecoveredChatPromptScope,
        prompts: &[Prompt],
    ) -> Option<Draft<Editor>> {
        let source = RecoverySource::Named(scope.clone());
        let mut restore = None;
        let first = self.first_recoverable();
        if self.recovery_source == source
            && let Some(browse) = &mut self.browse
            && let Some(index) = browse.index.checked_sub(first)
        {
            let current = self.recoverable.get(&source).and_then(|old| old.get(index));
            if let Some(index) =
                current.and_then(|current| prompts.iter().position(|prompt| prompt == current))
            {
                browse.index = first + index;
            } else {
                restore = self.take_draft();
            }
        }
        self.recoverable.insert(source, prompts.to_vec());
        self.checkpointed.insert(scope, prompts.to_vec());
        restore
    }

    /// Report only work this history edited. Another runtime that loaded the
    /// same thread can keep additional prompts in the window's checkpoint.
    pub fn take_recovery_changes(&mut self) -> Vec<RecoveryChange> {
        let mut changes = Vec::new();
        for (source, prompts) in &self.recoverable {
            let RecoverySource::Named(scope) = source else {
                continue;
            };
            let previous = self.checkpointed.get(scope).map_or(&[][..], Vec::as_slice);
            if previous == prompts.as_slice() {
                continue;
            }
            changes.push(RecoveryChange {
                scope: scope.clone(),
                before: previous.to_vec(),
                after: prompts.clone(),
            });
            self.checkpointed.insert(scope.clone(), prompts.clone());
        }
        changes
    }

    fn current_recoverable(&self) -> &[Prompt] {
        self.recoverable
            .get(&self.recovery_source)
            .map_or(&[], Vec::as_slice)
    }

    /// The recoverable submission that came back last.
    pub fn last_recoverable(&self) -> Option<&Prompt> {
        self.current_recoverable().last()
    }

    /// Where a walk meets the recoverable submissions.
    fn first_recoverable(&self) -> usize {
        self.entries.len() + self.set_aside.len()
    }

    pub fn recalling_recoverable(&self) -> bool {
        self.browse
            .as_ref()
            .is_some_and(|browse| browse.index >= self.first_recoverable())
    }

    pub fn update_recalled_submission(&mut self, text: String, attachments: Vec<Attachment>) {
        let Some(index) = self
            .browse
            .as_ref()
            .and_then(|browse| browse.index.checked_sub(self.first_recoverable()))
        else {
            return;
        };
        if let Some(prompt) = self
            .recoverable
            .get_mut(&self.recovery_source)
            .and_then(|prompts| prompts.get_mut(index))
        {
            *prompt = Prompt { text, attachments };
        }
    }

    /// Files submitted with a recalled or edited prompt are consumed from
    /// the drafts that wait. Their inline images still belong to their text.
    pub fn finish_send(&mut self, sent: &[Attachment]) -> Option<Draft<Editor>> {
        let first_recoverable = self.first_recoverable();
        let mut draft = None;
        if let Some(browse) = self.browse.take() {
            if let Some(recovered) = browse.index.checked_sub(first_recoverable) {
                // The newly submitted prompt owns the recovered entry, including
                // any edits. Its files have no claim on the parked draft's files.
                if let Some(prompts) = self.recoverable.get_mut(&self.recovery_source) {
                    prompts.remove(recovered);
                }
                return Some(browse.draft);
            }
            if let Some(waiting) = browse.index.checked_sub(self.entries.len()) {
                self.set_aside.remove(waiting);
            }
            draft = Some(browse.draft);
        }
        for attachments in self
            .set_aside
            .iter_mut()
            .map(|prompt| &mut prompt.attachments)
            .chain(draft.iter_mut().map(|draft| &mut draft.attachments))
        {
            attachments.retain(|attachment| {
                attachment.reference.is_some()
                    || !sent
                        .iter()
                        .any(|gone| gone.reference.is_none() && gone.path == attachment.path)
            });
        }
        draft
    }

    /// Capture the live draft only when entering history and return it
    /// intact on the next step beyond the newest prompt.
    pub fn step(
        &mut self,
        older: bool,
        capture: impl FnOnce() -> Draft<Editor>,
    ) -> Step<'_, Editor> {
        let available = self.first_recoverable() + self.current_recoverable().len();
        match (&mut self.browse, older) {
            (None, true) => {
                let Some(index) = available.checked_sub(1) else {
                    return Step::Unchanged;
                };
                self.browse = Some(Browse {
                    index,
                    draft: capture(),
                });
            }
            (None, false) => return Step::Unchanged,
            (Some(browse), true) if browse.index > 0 => browse.index -= 1,
            (Some(_), true) => return Step::Unchanged,
            (Some(browse), false) if browse.index + 1 < available => browse.index += 1,
            (Some(_), false) => {
                return Step::Restore(self.take_draft().expect("active history walk"));
            }
        }
        let browse = self.browse.as_ref().expect("active history walk");
        let Some(Entry { prompt, .. }) = self.entries.get(browse.index) else {
            let unsent = browse.index - self.entries.len();
            let held = self
                .set_aside
                .get(unsent)
                .unwrap_or_else(|| &self.current_recoverable()[unsent - self.set_aside.len()]);
            return Step::Recall {
                text: &held.text,
                attachments: held.attachments.clone(),
            };
        };
        Step::Recall {
            text: prompt.text.trim_end_matches('\n'),
            attachments: browse
                .draft
                .attachments
                .iter()
                .filter(|attachment| {
                    attachment.reference.is_none() && !prompt.attachments.contains(attachment)
                })
                .chain(&prompt.attachments)
                .cloned()
                .collect(),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn entries(&self) -> Vec<&Prompt> {
        self.entries.iter().map(|entry| &entry.prompt).collect()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn texts(&self) -> Vec<&str> {
        self.entries
            .iter()
            .map(|entry| entry.prompt.text.as_str())
            .collect()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn seed_texts(&mut self, texts: &[&str]) {
        self.entries = texts
            .iter()
            .map(|&text| Entry {
                prompt: Prompt {
                    text: text.to_owned(),
                    attachments: Vec::new(),
                },
                key: None,
            })
            .collect();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn index(&self) -> Option<usize> {
        self.browse.as_ref().map(|browse| browse.index)
    }

    /// Restored and paged conversations carry their own prompt history. A page
    /// is only part of one, so what it says nothing about stays.
    /// Preserve a recalled index while the reader is walking it.
    pub fn refresh(&mut self, provider: Provider, page: &chat::Snapshot) {
        if self.is_browsing() {
            return;
        }
        if let Some(thread) = &page.session_id
            && self.thread.as_ref() != Some(thread)
            && self.thread.replace(thread.clone()).is_some()
        {
            self.entries.retain(|entry| entry.key.is_none());
        }
        let starts = !page.has_earlier && page.history.earlier() == 0 && !page.history_loading;
        let ends = !page.has_later;
        let mut sent = sent(provider, page, starts);
        let names = |entry: &Entry, message: &Sent<'_>| entry.key.as_deref() == Some(message.key);
        // Part of a message is another message, and no use to send again.
        sent.retain(|message| {
            !message.cut || self.entries.iter().any(|entry| names(entry, message))
        });
        if sent.is_empty() {
            return;
        }
        let known = |entry: &Entry| sent.iter().any(|message| names(entry, message));
        let first = self.entries.iter().position(known);
        let last = self.entries.iter().rposition(known);
        // The entries this page decides about. It knows best from the first
        // message it shares with them, which is how a rewound one goes.
        let decided = match (first, last) {
            _ if starts && ends => 0..self.entries.len(),
            (Some(first), Some(last)) => {
                let from = if starts { 0 } else { first };
                from..if ends { self.entries.len() } else { last + 1 }
            }
            _ if ends => 0..self.entries.len(),
            // Before all others, or the only ones known.
            _ if starts || self.entries.iter().all(|entry| entry.key.is_none()) => 0..0,
            // How far back it is can't be told.
            _ => return,
        };
        // Nothing shared with the end of the conversation: all of it is newer,
        // or the provider names the same messages anew.
        let apart = ends && !starts && first.is_none();
        let later = self.entries.split_off(decided.end);
        let old = self.entries.split_off(decided.start);

        // Which message of the page each of them is, in the page's order.
        let mut places = vec![None; old.len()];
        let mut before = sent.len();
        for (place, entry) in places.iter_mut().zip(&old).rev() {
            *place = sent[..before]
                .iter()
                .rposition(|message| names(entry, message));
            before = place.unwrap_or(before);
        }
        if ends {
            // One sent from here has no name until the page shows it, which it
            // does after the messages before it. Named anew, the messages are
            // all there up to the last: one that lacks a later message is
            // another that reads the same.
            let mut anew = apart;
            for index in (0..old.len()).rev() {
                let named = old[index].key.is_some();
                if places[index].is_some() || named && !anew {
                    continue;
                }
                let from = places[..index].iter().flatten().next_back();
                let from = from.map_or(0, |place| place + 1);
                let to = places[index + 1..].iter().flatten().next();
                let to = to.copied().unwrap_or(sent.len());
                places[index] = sent[from..to]
                    .iter()
                    .rposition(|message| same_words(&message.text, &old[index].prompt.text))
                    .map(|place| from + place);
                anew &= !named || places[index].is_some();
            }
        }

        let count = sent.len();
        let mut sent = sent.into_iter();
        let mut next = 0;
        if places.iter().all(Option::is_none) && old.iter().all(|entry| entry.key.is_none()) {
            // Those known were sent since, by a chat that kept none before.
            self.entries.extend(sent.by_ref().map(Entry::from));
        }
        for (mut entry, place) in old.into_iter().zip(places) {
            if let Some(place) = place {
                self.entries
                    .extend(sent.by_ref().take(place - next).map(Entry::from));
                next = place + 1;
                if let Some(message) = sent.next() {
                    let edge = place == 0 && !starts || next == count && !ends;
                    entry.show(message, edge);
                }
            } else if entry.key.is_some() && !apart {
                // The conversation no longer has it.
                continue;
            }
            self.entries.push(entry);
        }
        self.entries.extend(sent.map(Entry::from));
        self.entries.extend(later);

        let mut bytes = 0;
        let kept = self
            .entries
            .iter()
            .rev()
            .take(ENTRIES)
            .take_while(|entry| {
                bytes += entry.prompt.text.len();
                bytes <= chat::TRANSCRIPT_WINDOW_BYTES
            })
            .count()
            .max(1);
        self.entries.drain(..self.entries.len() - kept);
    }
}

/// Whether two prompts say the same, however their words are spaced.
fn same_words(one: &str, other: &str) -> bool {
    one.split_whitespace().eq(other.split_whitespace())
}

/// Whether two prompts carry the same files, in whatever order.
fn same_files(one: &[Attachment], other: &[Attachment]) -> bool {
    one.len() == other.len()
        && one
            .iter()
            .all(|file| other.iter().any(|with| with.is_same(file)))
}

/// The item a row shows, which is one of several when its text is long.
fn whole(id: &str) -> &str {
    chat::TranscriptPart::parse(id).map_or(id, |part| part.item)
}

/// The messages of the reader's on `page`, each whole where the page has all
/// of it. `starts` says that the conversation begins there.
fn sent<'a>(provider: Provider, page: &'a chat::Snapshot, starts: bool) -> Vec<Sent<'a>> {
    let sources = &page.text_copy_sources.conversation;
    let aligned = sources.len() == page.items.len();
    let begin = |first: &'a chat::Item| {
        let id = whole(&first.id);
        Sent {
            first,
            key: message_key(provider, id).unwrap_or(id),
            words: None,
            text: Cow::Borrowed(""),
            bytes: 0,
            attachments: Vec::new(),
            cut: false,
        }
    };
    let mut sent: Vec<Sent<'a>> = Vec::new();
    // Whether what follows can be more of the last message.
    let mut open = false;
    for (index, item) in page.items.iter().enumerate() {
        if item.role != chat::Role::User {
            open = false;
            continue;
        }
        match &item.content {
            ItemContent::Text { text, .. } => {
                let id = whole(&item.id);
                match sent.last_mut() {
                    Some(message) if open && message.words == Some(id) => {
                        message.text.to_mut().push_str(text);
                    }
                    // A blank original user block still starts a fresh
                    // image-only prompt instead of borrowing older prose.
                    _ => sent.push(Sent {
                        words: Some(id),
                        text: Cow::Borrowed(text),
                        bytes: aligned
                            .then(|| sources[index].as_ref())
                            .flatten()
                            .map_or(0, |source| source.bytes),
                        cut: id != item.id,
                        ..begin(item)
                    }),
                }
                open = true;
            }
            ItemContent::Image {
                path, reference, ..
            } => {
                if !open
                    || !sent
                        .last()
                        .is_some_and(|message| one_message(provider, message.first, item))
                {
                    sent.push(begin(item));
                    open = true;
                }
                if let Some(message) = sent.last_mut() {
                    message
                        .attachments
                        .extend(attachment(path, reference.as_ref()));
                }
            }
            _ => {}
        }
    }
    for message in &mut sent {
        message.cut |= message.bytes > message.text.len() as u64;
        if message.text.trim().is_empty() {
            // An image is named in the text it goes with.
            for reference in message
                .attachments
                .iter()
                .filter_map(|attachment| attachment.reference.as_ref())
            {
                let text = message.text.to_mut();
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(&reference.token());
            }
        }
    }
    // The page can begin among the files of a message.
    if !starts
        && let Some(item) = page.items.first()
        && matches!(item.content, ItemContent::Image { .. })
        && !(message_key(provider, &item.id).is_some()
            && (item.id.ends_with(":0") || item.id.ends_with("/0")))
        && let Some(message) = sent.first_mut()
        && (std::ptr::eq(message.first, &**item) || one_message(provider, item, message.first))
    {
        message.cut = true;
    }
    sent.retain(|message| !message.text.trim().is_empty() || !message.attachments.is_empty());
    sent
}

/// The file or image a transcript item shows, to send again. `None` for one the
/// conversation keeps only a trace of, such as a document's title.
fn attachment(path: &str, reference: Option<&chat::ImageReference>) -> Option<Attachment> {
    match reference {
        // Snapshot paths belong to the producing backend. Replay resolves the
        // immutable receipt on that backend.
        Some(reference) => reference.validate().is_ok().then(|| Attachment {
            path: path.into(),
            reference: Some(reference.clone()),
        }),
        None => path.starts_with('/').then(|| Attachment::file(path)),
    }
}

/// Whether `later`, the reader's item right after `earlier`, is another part of
/// the same message. Where their IDs don't say, a file goes with what it
/// follows: an agent that speaks ACP shows a message's words, then its files.
pub fn one_message(provider: Provider, earlier: &chat::Item, later: &chat::Item) -> bool {
    match (
        message_key(provider, &earlier.id),
        message_key(provider, &later.id),
    ) {
        (None, None) => matches!(later.content, ItemContent::Image { .. }),
        (earlier, later) => earlier == later,
    }
}

/// The last message the reader sent, as the composer would send it again.
/// `None` when the conversation no longer has all of it, such as a document
/// kept only by its title: what is left would be another message.
pub fn last_sent(provider: Provider, items: &[Arc<chat::Item>]) -> Option<Prompt> {
    let typed = |item: &chat::Item| {
        item.role == chat::Role::User && !matches!(item.content, ItemContent::Delivery { .. })
    };
    let last = items.iter().rposition(|item| typed(item))?;
    let mut first = last;
    while first > 0
        && typed(&items[first - 1])
        && one_message(provider, &items[first - 1], &items[first])
    {
        first -= 1;
    }
    let mut text = None;
    let mut attachments = Vec::new();
    for item in &items[first..=last] {
        match &item.content {
            ItemContent::Text { text: said, .. } if text.is_none() => text = Some(said.clone()),
            ItemContent::Image {
                path, reference, ..
            } => attachments.push(attachment(path, reference.as_ref())?),
            _ => return None,
        }
    }
    let text = match text {
        Some(text) if !text.trim().is_empty() => text.trim_end_matches('\n').to_owned(),
        // An image is named in the text it goes with.
        _ => attachments
            .iter()
            .filter_map(|attachment| attachment.reference.as_ref())
            .map(chat::ImageReference::token)
            .collect::<Vec<_>>()
            .join(" "),
    };
    (!text.is_empty() || !attachments.is_empty()).then_some(Prompt { text, attachments })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_message_comes_back_whole_or_not_at_all() {
        chat::attachment_assets::with_test_image(|sent_image| {
            let item = |id: &str, role, content| {
                Arc::new(chat::Item {
                    id: id.into(),
                    role,
                    content,
                    at: None,
                    started_at: None,
                })
            };
            let said = |text: &str| ItemContent::Text {
                text: text.into(),
                thinking: false,
                phase: chat::Phase::default(),
            };
            let file = |path: &str, reference| ItemContent::Image {
                path: path.into(),
                description: String::new(),
                reference,
                steered: false,
            };
            let user = chat::Role::User;
            let mut items = vec![
                item("a:0", user, said("Earlier")),
                item("b:0", chat::Role::Assistant, said("Answered")),
                item("c:0", user, said("Look at these\n")),
                item(
                    "c:1",
                    user,
                    file(
                        &sent_image.path.to_string_lossy(),
                        sent_image.reference.clone(),
                    ),
                ),
                item("c:2", user, file("/fixture/notes.txt", None)),
                item("d:0", chat::Role::System, said("Refused")),
            ];
            assert_eq!(
                last_sent(Provider::Claude, &items),
                Some(Prompt {
                    text: "Look at these".into(),
                    attachments: vec![sent_image.clone(), Attachment::file("/fixture/notes.txt")],
                })
            );
            // A document kept only by its title can't be sent again.
            items.insert(5, item("c:3", user, file("", None)));
            assert_eq!(last_sent(Provider::Claude, &items), None);
            assert_eq!(last_sent(Provider::Claude, &[]), None);

            // IDs that don't group a message leave its files with its words.
            let picture = || {
                file(
                    &sent_image.path.to_string_lossy(),
                    sent_image.reference.clone(),
                )
            };
            let items = [
                item("acp-1", user, said("Earlier")),
                item("acp-2", user, said("Look at this")),
                item("acp-3", user, picture()),
            ];
            assert_eq!(
                last_sent(Provider::Antigravity, &items),
                Some(Prompt {
                    text: "Look at this".into(),
                    attachments: vec![sent_image.clone()],
                })
            );
        });
    }

    #[test]
    fn recalling_a_prompt_borrows_files_and_restores_the_exact_editor() {
        chat::attachment_assets::with_test_image(|draft_image| {
            let sent_image = chat::attachment_assets::test_image("history.png");
            let sent_file = Attachment::file("/fixture/carry.txt");
            let kept_file = Attachment::file("/fixture/keep.txt");
            let editor = String::from("text that was never sent");
            let mut history = History::default();
            assert!(matches!(
                history.step(true, || unreachable!()),
                Step::Unchanged
            ));

            history.remember("first prompt".into(), Vec::new());
            history.remember("last prompt".into(), vec![sent_image.clone()]);
            let capture = || Draft {
                editor: editor.clone(),
                attachments: vec![sent_file.clone(), draft_image.clone(), kept_file.clone()],
            };

            let Step::Recall { text, attachments } = history.step(true, capture) else {
                panic!("newest prompt should be recalled")
            };
            assert_eq!(text, "last prompt");
            assert_eq!(
                attachments,
                [sent_file.clone(), kept_file.clone(), sent_image]
            );

            // The reader can still walk this exact history after a refresh.
            history.refresh(Provider::Codex, &chat::Snapshot::default());
            let Step::Recall { text, .. } = history.step(true, || unreachable!()) else {
                panic!("previous prompt should be recalled")
            };
            assert_eq!(text, "first prompt");
            assert!(matches!(
                history.step(true, || unreachable!()),
                Step::Unchanged
            ));
            assert!(matches!(
                history.step(false, || unreachable!()),
                Step::Recall { .. }
            ));
            let Step::Restore(draft) = history.step(false, || unreachable!()) else {
                panic!("moving past the newest prompt should restore the draft")
            };
            assert_eq!(draft.editor, editor);
            assert_eq!(
                draft.attachments,
                [sent_file.clone(), draft_image.clone(), kept_file.clone()]
            );

            assert!(matches!(history.step(true, capture), Step::Recall { .. }));
            let draft = history
                .finish_send(&[sent_file, draft_image.clone()])
                .unwrap();
            assert_eq!(draft.editor, editor);
            assert_eq!(draft.attachments, [draft_image, kept_file]);
            assert!(!history.is_browsing());
        });
    }

    #[test]
    fn a_bounded_number_of_sent_prompts_outlives_the_window() {
        let mut history = History::<String>::default();
        for turn in 0..=ENTRIES {
            let page = chat::Snapshot {
                has_earlier: true,
                items: vec![Arc::new(chat::Item {
                    id: format!("{turn}/input/0"),
                    role: chat::Role::User,
                    content: ItemContent::Text {
                        text: format!("message {turn}"),
                        thinking: false,
                        phase: chat::Phase::default(),
                    },
                    at: None,
                    started_at: None,
                })],
                ..chat::Snapshot::default()
            };
            history.refresh(Provider::Codex, &page);
        }
        let texts = history.texts();
        assert_eq!(texts.len(), ENTRIES);
        assert_eq!(texts[0], "message 1");
        assert_eq!(texts[ENTRIES - 1], format!("message {ENTRIES}"));
    }

    #[test]
    fn replaced_drafts_wait_until_the_edited_prompts_are_sent() {
        let notes = Attachment::file("/fixture/notes.txt");
        let mut history = History::<String>::default();
        history.remember("sent".into(), Vec::new());
        // Recalls the newest prompt or waiting draft, `steps` times.
        let recall = |history: &mut History<String>, draft: &str, steps: usize| {
            let mut shown = String::new();
            for _ in 0..steps {
                let Step::Recall { text, .. } = history.step(true, || Draft {
                    editor: draft.to_owned(),
                    attachments: vec![notes.clone()],
                }) else {
                    panic!("something older to recall")
                };
                shown = text.to_owned();
            }
            shown
        };
        // Nothing but files, which went with the recalled prompt.
        assert_eq!(recall(&mut history, " ", 1), "sent");
        history.adopt_recalled(String::clone);
        assert!(history.set_aside().is_empty());

        assert_eq!(recall(&mut history, "first", 1), "sent");
        history.adopt_recalled(String::clone);
        assert_eq!(recall(&mut history, "second", 2), "sent");
        history.adopt_recalled(String::clone);
        let waiting = |history: &History<String>| {
            let prompts = history.set_aside().iter();
            prompts
                .map(|prompt| prompt.text.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(waiting(&history), ["first", "second"]);

        // Writing on in one makes it the draft, and the other one waits.
        assert_eq!(recall(&mut history, "third", 2), "first");
        history.adopt_recalled(String::clone);
        assert_eq!(waiting(&history), ["second", "third"]);
        assert!(!history.is_browsing());

        // A refused submission stands apart, however many drafts wait.
        history.remember_recoverable("refused".into(), Vec::new());
        assert_eq!(recall(&mut history, "fourth", 1), "refused");
        assert!(history.recalling_recoverable());
        assert_eq!(history.finish_send(&[]).unwrap().editor, "fourth");
        assert_eq!(waiting(&history), ["second", "third"]);

        // One sent as it stands is not given back as well, and files sent
        // leave every draft that waits.
        assert_eq!(recall(&mut history, "fourth", 1), "third");
        assert!(!history.recalling_recoverable());
        let sent = history.finish_send(std::slice::from_ref(&notes)).unwrap();
        assert_eq!(
            (sent.editor.as_str(), sent.attachments.len()),
            ("fourth", 0)
        );
        let second = history.take_set_aside().unwrap();
        assert_eq!(
            (second.text.as_str(), second.attachments.len()),
            ("second", 0)
        );
        assert!(history.take_set_aside().is_none());
    }

    #[test]
    fn a_withdrawn_submission_leaves_the_walk_where_it_was() {
        let shown = |history: &mut History<String>, older| match history.step(older, || Draft {
            editor: "draft".to_owned(),
            attachments: Vec::new(),
        }) {
            Step::Recall { text, .. } => text.to_owned(),
            Step::Restore(draft) => draft.editor,
            Step::Unchanged => panic!("something to show"),
        };
        let fixture = || {
            let mut history = History::<String>::default();
            history.remember("sent".into(), Vec::new());
            for text in ["first", "second", "third"] {
                history.remember_recoverable(text.into(), Vec::new());
            }
            history
        };

        // One before the one shown, then the one shown itself.
        let mut history = fixture();
        assert!(history.waits_to_be_recalled("second"));
        assert_eq!(shown(&mut history, true), "third");
        assert_eq!(shown(&mut history, true), "second");
        assert!(!history.waits_to_be_recalled("second"));
        assert!(history.withdraw_recoverable("first").is_none());
        assert_eq!(shown(&mut history, false), "third");
        assert_eq!(shown(&mut history, true), "second");
        assert!(history.withdraw_recoverable("unknown").is_none());
        let draft = history.withdraw_recoverable("second").expect("it is shown");
        assert_eq!(draft.editor, "draft");
        assert!(!history.is_browsing());
        assert_eq!(shown(&mut history, true), "third");
        assert_eq!(shown(&mut history, true), "sent");

        // One edited in place of the draft is recoverable no longer, and the
        // draft waits.
        let mut history = fixture();
        assert_eq!(shown(&mut history, true), "third");
        history.adopt_recalled(String::clone);
        assert!(!history.waits_to_be_recalled("third"));
        assert!(history.waits_to_be_recalled("second"));
        assert_eq!(history.set_aside()[0].text, "draft");

        // A draft of files alone waits too: they aren't shown with it.
        let mut history = fixture();
        let notes = Attachment::file("/fixture/notes.txt");
        let step = history.step(true, || Draft {
            editor: String::new(),
            attachments: vec![notes.clone()],
        });
        assert!(matches!(step, Step::Recall { attachments, .. } if attachments.is_empty()));
        history.adopt_recalled(String::clone);
        assert_eq!(history.set_aside()[0].attachments, [notes]);
    }

    #[test]
    fn native_message_keys_strip_only_canonical_final_provider_block_suffixes() {
        for (provider, text, image, expected) in [
            (
                Provider::Codex,
                "raw/input/nested/input/0",
                "raw/input/nested/input/2",
                "raw/input/nested",
            ),
            (Provider::Claude, "raw:uuid:0", "raw:uuid:2", "raw:uuid"),
            (
                Provider::Omp,
                r#"user:"2026-10-22T00:00:00Z":0"#,
                r#"user:"2026-10-22T00:00:00Z":2"#,
                r#"user:"2026-10-22T00:00:00Z""#,
            ),
        ] {
            assert_eq!(message_key(provider, text), Some(expected));
            assert_eq!(message_key(provider, image), Some(expected));
        }
        for provider in [Provider::Codex, Provider::Claude, Provider::Omp] {
            for bad in [
                "unknown",
                ":",
                "/input/",
                "raw/input/01",
                "raw:01",
                "raw:184467440737095516160",
            ] {
                assert!(message_key(provider, bad).is_none());
            }
        }
    }
}
