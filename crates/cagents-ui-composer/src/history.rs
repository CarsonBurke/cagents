use std::{collections::BTreeMap, sync::Arc};

use cagents::{
    agent::Provider,
    chat::{self, Attachment, ItemContent},
    model::{RecoveredChatPromptScope, RecoveredChatPrompts},
};

pub use cagents::{chat::unanswered::message_key, model::RecoveredChatPrompt as Prompt};

/// Sent prompts, recoverable submissions, and the draft set aside during recall.
pub struct History<Editor, Mark = ()> {
    entries: Vec<Prompt>,
    /// Older drafts that gave way to a later save, oldest first. A walk meets
    /// them right after sent prompts (and immediately on Up when no live draft
    /// is parked or refused), without making them part of the live draft.
    aside: Vec<Prompt>,
    /// Offered older drafts the reader edited or sent since they were last
    /// taken, so storage can forget them.
    consumed_aside: Vec<Prompt>,
    recoverable: BTreeMap<RecoverySource, Vec<Prompt>>,
    checkpointed: BTreeMap<RecoveredChatPromptScope, Vec<Prompt>>,
    recovery_source: RecoverySource,
    browse: Option<Browse<Editor>>,
    /// Drafts that edited prompts took the place of, oldest first. A walk
    /// meets them between the sent prompts and the recoverable submissions.
    set_aside: Vec<SetAside<Mark>>,
    /// Which provider `entries` was last refreshed from, or `None` when
    /// optimistic sends, browsing, eviction, or test seeding diverged from
    /// the transcript snapshot.
    synced: Option<Provider>,
}

/// A draft set aside while an edited prompt takes its place, together with
/// whatever the owner keeps beside it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetAside<Mark = ()> {
    pub prompt: Prompt,
    pub mark: Mark,
}

/// What [`History::adopt_recalled`] took out of the walk when an edit made a
/// recalled prompt the draft.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Adopted<Mark = ()> {
    /// The mark carried by the waiting draft that became the live draft, if
    /// the edit adopted one from `set_aside`.
    pub mark: Option<Mark>,
    /// Whether the replaced draft's non-reference files went along with a
    /// recalled sent prompt.
    pub files_went_along: bool,
}

fn same_prompt(one: &Prompt, other: &Prompt) -> bool {
    one.text.trim_end_matches('\n') == other.text.trim_end_matches('\n')
        && one.attachments == other.attachments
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

impl<Editor, Mark> Default for History<Editor, Mark> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            aside: Vec::new(),
            consumed_aside: Vec::new(),
            recoverable: BTreeMap::new(),
            checkpointed: BTreeMap::new(),
            recovery_source: RecoverySource::Unscoped(None),
            browse: None,
            set_aside: Vec::new(),
            synced: None,
        }
    }
}

impl<Editor, Mark> History<Editor, Mark> {
    pub fn is_browsing(&self) -> bool {
        self.browse.is_some()
    }

    pub fn is_synced_for(&self, provider: Provider) -> bool {
        self.synced == Some(provider)
    }

    pub fn release_if_idle(&mut self) {
        if !self.is_browsing() {
            self.entries = Vec::new();
            self.synced = None;
        }
    }

    pub fn navigation(&self, on_first_line: bool) -> (bool, bool) {
        let browsing = self.is_browsing();
        (
            (!self.entries.is_empty()
                || !self.aside.is_empty()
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
    /// replaces joins those that wait, carrying `mark`. One recalled from
    /// among them, from an offered older draft, or from the recoverable
    /// submissions, waits no longer.
    pub fn adopt_recalled(
        &mut self,
        text: impl FnOnce(&Editor) -> String,
        mark: Mark,
    ) -> Option<Adopted<Mark>> {
        let Browse { index, draft } = self.browse.take()?;
        // Only a sent prompt is shown with the draft's own files.
        let files_went_along = index < self.entries.len();
        let mut adopted_mark = None;
        if let Some(recovered) = index.checked_sub(self.first_recoverable()) {
            if let Some(prompts) = self.recoverable.get_mut(&self.recovery_source) {
                prompts.remove(recovered);
            }
        } else if let Some(waiting) = index.checked_sub(self.first_set_aside()) {
            adopted_mark = Some(self.set_aside.remove(waiting).mark);
        } else if let Some(older) = index.checked_sub(self.first_aside()) {
            let adopted = self.aside.remove(older);
            self.consumed_aside.push(adopted);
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
            self.set_aside.push(SetAside { prompt, mark });
        }
        Some(Adopted {
            mark: adopted_mark,
            files_went_along,
        })
    }

    /// Offers an older draft that gave way to a later save in prompt history,
    /// without making it part of the live draft or duplicating an identical
    /// entry.
    pub fn remember_aside(&mut self, text: String, attachments: Vec<Attachment>) {
        if text.trim().is_empty() && attachments.is_empty() {
            return;
        }
        let prompt = Prompt { text, attachments };
        if self.aside.iter().any(|held| same_prompt(held, &prompt))
            || self
                .entries
                .last()
                .is_some_and(|last| same_prompt(last, &prompt))
        {
            return;
        }
        let first_set_aside = self.first_set_aside();
        if let Some(browse) = &mut self.browse
            && browse.index >= first_set_aside
        {
            browse.index += 1;
        }
        self.aside.push(prompt);
    }

    /// Older drafts offered in prompt history.
    pub fn aside(&self) -> &[Prompt] {
        &self.aside
    }

    /// Offered older drafts the reader has edited or sent since the last call.
    pub fn take_consumed_aside(&mut self) -> Vec<Prompt> {
        std::mem::take(&mut self.consumed_aside)
    }

    /// Drafts that wait for the prompts edited in their place to be sent,
    /// oldest first.
    pub fn set_aside(&self) -> &[SetAside<Mark>] {
        &self.set_aside
    }

    /// Mutable access to the waiting drafts, oldest first.
    pub fn set_aside_mut(&mut self) -> &mut [SetAside<Mark>] {
        &mut self.set_aside
    }

    /// The waiting draft currently shown by an active walk, if any.
    pub fn recalled_set_aside(&self) -> Option<&SetAside<Mark>> {
        let index = self
            .browse
            .as_ref()?
            .index
            .checked_sub(self.first_set_aside())?;
        self.set_aside.get(index)
    }

    /// Mutable access to the waiting draft currently shown by an active walk.
    pub fn recalled_set_aside_mut(&mut self) -> Option<&mut SetAside<Mark>> {
        let index = self
            .browse
            .as_ref()?
            .index
            .checked_sub(self.first_set_aside())?;
        self.set_aside.get_mut(index)
    }

    /// Takes back the draft set aside last, unless its files were all it had
    /// left and have been sent since.
    pub fn take_set_aside(&mut self) -> Option<SetAside<Mark>> {
        while let Some(waiting) = self.set_aside.pop() {
            if !waiting.prompt.text.trim().is_empty() || !waiting.prompt.attachments.is_empty() {
                return Some(waiting);
            }
        }
        None
    }

    /// Consecutive sends of the same text and files form one history entry.
    pub fn remember(&mut self, text: String, attachments: Vec<Attachment>) {
        let prompt = Prompt { text, attachments };
        if !self.is_browsing() {
            let mut index = 0;
            while index < self.aside.len() {
                if same_prompt(&self.aside[index], &prompt) {
                    let removed = self.aside.remove(index);
                    self.consumed_aside.push(removed);
                } else {
                    index += 1;
                }
            }
            if let Some(recoverable) = self.recoverable.get_mut(&self.recovery_source) {
                recoverable.retain(|recovered| recovered != &prompt);
            }
        }
        if self.entries.last() != Some(&prompt) {
            if let Some(browse) = &mut self.browse
                && browse.index >= self.entries.len()
            {
                browse.index += 1;
            }
            self.entries.push(prompt);
            self.synced = None;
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

    /// Where a walk meets the offered older drafts.
    fn first_aside(&self) -> usize {
        self.entries.len()
    }

    /// Where a walk meets the drafts parked during recall.
    fn first_set_aside(&self) -> usize {
        self.entries.len() + self.aside.len()
    }

    /// Where a walk meets the recoverable submissions.
    fn first_recoverable(&self) -> usize {
        self.first_set_aside() + self.set_aside.len()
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
        let first_set_aside = self.first_set_aside();
        let first_aside = self.first_aside();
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
            if let Some(waiting) = browse.index.checked_sub(first_set_aside) {
                self.set_aside.remove(waiting);
            } else if let Some(older) = browse.index.checked_sub(first_aside) {
                let removed = self.aside.remove(older);
                self.consumed_aside.push(removed);
                return Some(browse.draft);
            }
            draft = Some(browse.draft);
        }
        for attachments in self
            .set_aside
            .iter_mut()
            .map(|waiting| &mut waiting.prompt.attachments)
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
        if let Some(prompt) = self.entries.get(browse.index) {
            return Step::Recall {
                text: prompt.text.trim_end_matches('\n'),
                attachments: browse
                    .draft
                    .attachments
                    .iter()
                    .filter(|attachment| attachment.reference.is_none())
                    .chain(&prompt.attachments)
                    .cloned()
                    .collect(),
            };
        }
        let unsent = browse.index - self.entries.len();
        let held = if let Some(older) = self.aside.get(unsent) {
            older
        } else {
            let unsent = unsent - self.aside.len();
            self.set_aside
                .get(unsent)
                .map(|waiting| &waiting.prompt)
                .unwrap_or_else(|| &self.current_recoverable()[unsent - self.set_aside.len()])
        };
        Step::Recall {
            text: &held.text,
            attachments: held.attachments.clone(),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn entries(&self) -> &[Prompt] {
        &self.entries
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn texts(&self) -> Vec<&str> {
        self.entries
            .iter()
            .map(|prompt| prompt.text.as_str())
            .collect()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn seed_texts(&mut self, texts: &[&str]) {
        self.entries = texts
            .iter()
            .map(|&text| Prompt {
                text: text.to_owned(),
                attachments: Vec::new(),
            })
            .collect();
        self.synced = None;
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn index(&self) -> Option<usize> {
        self.browse.as_ref().map(|browse| browse.index)
    }

    /// Reuse existing prompt storage when a refresh keeps the same text.
    fn reuse_entry(&mut self, index: usize, text: &str) {
        if let Some(record) = self.entries.get_mut(index) {
            if record.text != text {
                record.text.clear();
                record.text.push_str(text);
            }
            record.attachments.clear();
        } else {
            self.entries.push(Prompt {
                text: text.to_owned(),
                attachments: Vec::new(),
            });
        }
    }

    /// Restored and paged conversations carry their own prompt history.
    /// Preserve a recalled index while the reader is walking it.
    pub fn refresh(&mut self, provider: Provider, items: &[Arc<chat::Item>]) {
        if self.is_browsing() {
            self.synced = None;
            return;
        }
        let mut prompt_count = 0;
        let mut prompt = None;
        for item in items {
            match (&item.role, &item.content) {
                (chat::Role::User, ItemContent::Text { text, .. }) => {
                    // A blank original user block still starts a fresh
                    // image-only prompt instead of borrowing older prose.
                    let index = prompt_count;
                    prompt_count += 1;
                    self.reuse_entry(index, text);
                    let key = message_key(provider, &item.id).unwrap_or(&item.id);
                    prompt = Some((key, index, text.trim().is_empty()));
                }
                (
                    chat::Role::User,
                    ItemContent::Image {
                        path,
                        reference: Some(reference),
                        ..
                    },
                ) if reference.validate().is_ok() => {
                    let key = message_key(provider, &item.id).unwrap_or(&item.id);
                    let (index, image_only) = match prompt {
                        Some((current, index, image_only)) if current == key => (index, image_only),
                        _ => {
                            let index = prompt_count;
                            prompt_count += 1;
                            self.reuse_entry(index, "");
                            prompt = Some((key, index, true));
                            (index, true)
                        }
                    };
                    let record = &mut self.entries[index];
                    if image_only {
                        if !record.text.is_empty() {
                            record.text.push(' ');
                        }
                        record.text.push_str(&reference.token());
                    }
                    // Snapshot paths belong to the producing backend. Replay
                    // resolves the immutable receipt on that backend.
                    record.attachments.push(Attachment {
                        path: path.into(),
                        reference: Some(reference.clone()),
                    });
                }
                (chat::Role::User, _) => {}
                _ => prompt = None,
            }
        }
        self.entries.truncate(prompt_count);
        self.entries
            .retain(|record| !record.text.trim().is_empty() || !record.attachments.is_empty());
        self.synced = Some(provider);
    }
}

/// Whether `later`, the reader's item right after `earlier`, is another part of
/// the same message. Where their IDs don't say, a file goes with what it
/// follows: an agent that speaks ACP shows a message's words, then its files.
pub fn one_message(provider: Provider, earlier: &chat::Item, later: &chat::Item) -> bool {
    // Text too long for one row is shown in parts that name the item it is.
    fn whole(id: &str) -> &str {
        chat::TranscriptPart::parse(id).map_or(id, |part| part.item)
    }
    let (first, second) = (whole(&earlier.id), whole(&later.id));
    if first == second {
        return true;
    }
    match (message_key(provider, first), message_key(provider, second)) {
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
            } => attachments.push(match reference {
                Some(reference) if reference.validate().is_ok() => Attachment {
                    path: path.into(),
                    reference: Some(reference.clone()),
                },
                None if path.starts_with('/') => Attachment::file(path),
                _ => return None,
            }),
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
            // Nor can a long message by the last of the parts it is shown in.
            let part = chat::TranscriptPart {
                item: "e:0",
                index: 1,
                layout: "a",
                fields: [(9, 12), (0, 0)],
            };
            let parts = [
                item("e:0", user, said("The start")),
                item(&part.id(), user, said("end")),
            ];
            assert!(one_message(Provider::Claude, &parts[0], &parts[1]));
            assert_eq!(last_sent(Provider::Claude, &parts), None);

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
            let mut history = History::<String>::default();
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
            history.refresh(Provider::Codex, &[]);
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
        history.adopt_recalled(String::clone, ());
        assert!(history.set_aside().is_empty());

        assert_eq!(recall(&mut history, "first", 1), "sent");
        history.adopt_recalled(String::clone, ());
        assert_eq!(recall(&mut history, "second", 2), "sent");
        history.adopt_recalled(String::clone, ());
        let waiting = |history: &History<String>| {
            let prompts = history.set_aside().iter();
            prompts
                .map(|waiting| waiting.prompt.text.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(waiting(&history), ["first", "second"]);

        // Writing on in one makes it the draft, and the other one waits.
        assert_eq!(recall(&mut history, "third", 2), "first");
        history.adopt_recalled(String::clone, ());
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
            (second.prompt.text.as_str(), second.prompt.attachments.len()),
            ("second", 0)
        );
        assert!(history.take_set_aside().is_none());
    }

    #[test]
    fn set_aside_marks_follow_their_drafts_through_recall_and_send() {
        let mut history = History::<String, Option<&'static str>>::default();
        history.remember("sent".into(), Vec::new());
        let recall = |history: &mut History<String, Option<&'static str>>, draft: &str| {
            let Step::Recall { text, .. } = history.step(true, || Draft {
                editor: draft.to_owned(),
                attachments: Vec::new(),
            }) else {
                panic!("something older to recall")
            };
            text.to_owned()
        };

        assert_eq!(recall(&mut history, "first"), "sent");
        assert!(history.recalled_set_aside().is_none());
        let adopted = history
            .adopt_recalled(String::clone, Some("first-mark"))
            .unwrap();
        assert_eq!(
            adopted,
            Adopted {
                mark: None,
                files_went_along: true,
            }
        );

        // Walking into set_aside exposes that waiting draft's mark, and
        // adopting it returns its mark while parking the live draft's mark.
        assert_eq!(recall(&mut history, "second"), "first");
        assert_eq!(
            history.recalled_set_aside().map(|waiting| waiting.mark),
            Some(Some("first-mark"))
        );
        let adopted = history.adopt_recalled(String::clone, None).unwrap();
        assert_eq!(
            adopted,
            Adopted {
                mark: Some(Some("first-mark")),
                files_went_along: false,
            }
        );
        assert_eq!(
            history
                .set_aside()
                .iter()
                .map(|waiting| (waiting.prompt.text.as_str(), waiting.mark))
                .collect::<Vec<_>>(),
            [("second", None)]
        );

        // Dismissing a recalled waiting draft clears only its own mark.
        assert_eq!(recall(&mut history, "first"), "second");
        assert_eq!(
            history.adopt_recalled(String::clone, Some("first-mark")),
            Some(Adopted {
                mark: Some(None),
                files_went_along: false,
            })
        );
        assert_eq!(recall(&mut history, "second"), "first");
        history.recalled_set_aside_mut().unwrap().mark = None;
        let Step::Restore(restored) = history.step(false, || unreachable!()) else {
            panic!("restores parked draft")
        };
        assert_eq!(restored.editor, "second");
        let waiting = history.take_set_aside().unwrap();
        assert_eq!(
            (waiting.prompt.text.as_str(), waiting.mark),
            ("first", None)
        );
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
        history.adopt_recalled(String::clone, ());
        assert!(!history.waits_to_be_recalled("third"));
        assert!(history.waits_to_be_recalled("second"));
        assert_eq!(history.set_aside()[0].prompt.text, "draft");

        // A draft of files alone waits too: they aren't shown with it.
        let mut history = fixture();
        let notes = Attachment::file("/fixture/notes.txt");
        let step = history.step(true, || Draft {
            editor: String::new(),
            attachments: vec![notes.clone()],
        });
        assert!(matches!(step, Step::Recall { attachments, .. } if attachments.is_empty()));
        history.adopt_recalled(String::clone, ());
        assert_eq!(history.set_aside()[0].prompt.attachments, [notes]);
    }

    #[test]
    fn offered_aside_drafts_recall_without_joining_the_live_draft() {
        let notes = Attachment::file("/fixture/notes.txt");
        let aside_file = Attachment::file("/fixture/aside.txt");
        let mut history = History::<String>::default();

        // Blank entries are ignored, and identical entries are never duplicated.
        history.remember_aside("   ".into(), Vec::new());
        assert!(history.aside().is_empty());
        assert_eq!(history.navigation(true), (false, false));

        history.remember_aside("older draft".into(), vec![aside_file.clone()]);
        history.remember_aside("older draft\n".into(), vec![aside_file.clone()]);
        assert_eq!(history.aside().len(), 1);
        assert_eq!(history.navigation(true), (true, false));

        // Transcript refresh keeps offered aside entries intact.
        history.refresh(Provider::Codex, &[]);
        assert_eq!(history.aside().len(), 1);

        // Peeking with Up and returning with Down leaves the aside unconsumed
        // and restores the live draft and its attachments intact.
        let Step::Recall { text, attachments } = history.step(true, || Draft {
            editor: "newer".into(),
            attachments: vec![notes.clone()],
        }) else {
            panic!("aside entry should be recalled on first Up");
        };
        assert_eq!(text, "older draft");
        assert_eq!(attachments, [aside_file.clone()]);
        let Step::Restore(draft) = history.step(false, || unreachable!()) else {
            panic!("Down returns to live draft");
        };
        assert_eq!(draft.editor, "newer");
        assert_eq!(draft.attachments, [notes.clone()]);
        assert!(history.take_consumed_aside().is_empty());

        // Sending a recalled aside consumes it and restores the parked draft
        // with its own attachments untouched.
        assert!(matches!(
            history.step(true, || Draft {
                editor: "newer".into(),
                attachments: vec![notes.clone()],
            }),
            Step::Recall {
                text: "older draft",
                ..
            }
        ));
        let restored = history
            .finish_send(std::slice::from_ref(&aside_file))
            .unwrap();
        assert_eq!(restored.editor, "newer");
        assert_eq!(restored.attachments, [notes.clone()]);
        assert!(history.aside().is_empty());
        assert_eq!(
            history.take_consumed_aside(),
            [Prompt {
                text: "older draft".into(),
                attachments: vec![aside_file.clone()],
            }]
        );

        // Editing a recalled aside adopts it, parks the live draft in set_aside,
        // and marks the aside consumed.
        history.remember("sent".into(), Vec::new());
        history.remember_aside("second aside".into(), Vec::new());
        assert!(matches!(
            history.step(true, || Draft {
                editor: "live".into(),
                attachments: Vec::new(),
            }),
            Step::Recall {
                text: "second aside",
                ..
            }
        ));
        history.adopt_recalled(String::clone, ());
        assert!(history.aside().is_empty());
        assert_eq!(history.set_aside().len(), 1);
        assert_eq!(history.set_aside()[0].prompt.text, "live");
        assert_eq!(history.take_consumed_aside().len(), 1);

        // Sending identical text directly consumes any matching aside.
        history.remember_aside("manual".into(), Vec::new());
        history.remember("manual".into(), Vec::new());
        assert!(history.aside().is_empty());
        assert_eq!(history.take_consumed_aside().len(), 1);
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

    #[test]
    fn synced_flag_invalidates_on_unaccepted_remember_provider_change_and_release() {
        let items = vec![Arc::new(chat::Item {
            id: "u1".into(),
            role: chat::Role::User,
            content: ItemContent::Text {
                text: "Accepted prompt".into(),
                thinking: false,
                phase: chat::Phase::default(),
            },
            at: None,
            started_at: None,
        })];
        let mut history = History::<String>::default();
        assert!(!history.is_synced_for(Provider::Claude));

        history.refresh(Provider::Claude, &items);
        assert!(history.is_synced_for(Provider::Claude));
        assert!(!history.is_synced_for(Provider::Codex));
        assert_eq!(history.texts(), ["Accepted prompt"]);

        // An optimistic send that the provider later rejects/returns must
        // clear `synced` so the next refresh reconciles it away even if the
        // snapshot's User items are unchanged.
        history.remember("Rejected prompt".into(), Vec::new());
        assert!(!history.is_synced_for(Provider::Claude));
        assert_eq!(history.texts(), ["Accepted prompt", "Rejected prompt"]);

        history.refresh(Provider::Claude, &items);
        assert!(history.is_synced_for(Provider::Claude));
        assert_eq!(history.texts(), ["Accepted prompt"]);

        history.release_if_idle();
        assert!(!history.is_synced_for(Provider::Claude));

        history.refresh(Provider::Claude, &items);
        assert!(history.is_synced_for(Provider::Claude));
        history.seed_texts(&["Seeded"]);
        assert!(!history.is_synced_for(Provider::Claude));
    }
}
