use std::{collections::BTreeMap, sync::Arc};

use cagents::{
    agent::Provider,
    chat::{self, Attachment, ItemContent},
    model::{RecoveredChatPromptScope, RecoveredChatPrompts},
};

pub use cagents::{chat::unanswered::message_key, model::RecoveredChatPrompt as Prompt};

/// Sent prompts, recoverable submissions, and the draft set aside during recall.
pub struct History<Editor> {
    entries: Vec<Prompt>,
    recoverable: BTreeMap<RecoverySource, Vec<Prompt>>,
    checkpointed: BTreeMap<RecoveredChatPromptScope, Vec<Prompt>>,
    recovery_source: RecoverySource,
    browse: Option<Browse<Editor>>,
    /// The draft an edited prompt took the place of, until that prompt is
    /// sent. It is held among the recoverable submissions.
    set_aside: Option<Prompt>,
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
            recoverable: BTreeMap::new(),
            checkpointed: BTreeMap::new(),
            recovery_source: RecoverySource::Unscoped(None),
            browse: None,
            set_aside: None,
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
            (!self.entries.is_empty() || !self.current_recoverable().is_empty())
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
    /// replaces stays within reach beyond the newest prompt. Its plain files
    /// were already added to the recalled prompt, so they go with that one.
    pub fn adopt_recalled(&mut self, text: impl FnOnce(&Editor) -> String) {
        let Some(draft) = self.take_draft() else {
            return;
        };
        let text = text(&draft.editor);
        let mut attachments = draft.attachments;
        attachments.retain(|attachment| attachment.reference.is_some());
        if text.trim().is_empty() && attachments.is_empty() {
            return;
        }
        self.remember_recoverable(text.clone(), attachments.clone());
        self.set_aside = Some(Prompt { text, attachments });
    }

    /// Takes the draft that waits for the prompt edited in its place to be
    /// sent, unless the reader has recalled and changed or sent it since.
    pub fn take_set_aside(&mut self) -> Option<Prompt> {
        let set_aside = self.set_aside.take()?;
        let held = self.recoverable.get_mut(&self.recovery_source)?;
        let index = held.iter().rposition(|prompt| *prompt == set_aside)?;
        Some(held.remove(index))
    }

    /// Consecutive sends of the same text and files form one history entry.
    pub fn remember(&mut self, text: String, attachments: Vec<Attachment>) {
        let prompt = Prompt { text, attachments };
        if !self.is_browsing()
            && let Some(recoverable) = self.recoverable.get_mut(&self.recovery_source)
        {
            recoverable.retain(|recovered| recovered != &prompt);
        }
        if self.entries.last() != Some(&prompt) {
            if let Some(browse) = &mut self.browse
                && browse.index >= self.entries.len()
            {
                browse.index += 1;
            }
            self.entries.push(prompt);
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
            index: self.entries.len() + index,
            draft,
        });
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
        if self.recovery_source == source
            && let Some(browse) = &mut self.browse
            && let Some(index) = browse.index.checked_sub(self.entries.len())
        {
            let current = self.recoverable.get(&source).and_then(|old| old.get(index));
            if let Some(index) =
                current.and_then(|current| prompts.iter().position(|prompt| prompt == current))
            {
                browse.index = self.entries.len() + index;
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

    pub fn recalling_recoverable(&self) -> bool {
        self.browse
            .as_ref()
            .is_some_and(|browse| browse.index >= self.entries.len())
    }

    pub fn update_recalled_submission(&mut self, text: String, attachments: Vec<Attachment>) {
        let Some(index) = self
            .browse
            .as_ref()
            .and_then(|browse| browse.index.checked_sub(self.entries.len()))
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

    /// Files submitted with a recalled prompt are consumed from the draft.
    /// Its inline images still belong to its own text.
    pub fn finish_send(&mut self, sent: &[Attachment]) -> Option<Draft<Editor>> {
        let Browse { index, mut draft } = self.browse.take()?;
        if let Some(recovered) = index.checked_sub(self.entries.len()) {
            // The newly submitted prompt owns the recovered entry, including
            // any edits. Its files have no claim on the parked draft's files.
            if let Some(prompts) = self.recoverable.get_mut(&self.recovery_source) {
                prompts.remove(recovered);
            }
            return Some(draft);
        }
        draft.attachments.retain(|attachment| {
            attachment.reference.is_some()
                || !sent
                    .iter()
                    .any(|gone| gone.reference.is_none() && gone.path == attachment.path)
        });
        Some(draft)
    }

    /// Capture the live draft only when entering history and return it
    /// intact on the next step beyond the newest prompt.
    pub fn step(
        &mut self,
        older: bool,
        capture: impl FnOnce() -> Draft<Editor>,
    ) -> Step<'_, Editor> {
        let available = self.entries.len() + self.current_recoverable().len();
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
        let Some(prompt) = self.entries.get(browse.index) else {
            let recovered = &self.current_recoverable()[browse.index - self.entries.len()];
            return Step::Recall {
                text: &recovered.text,
                attachments: recovered.attachments.clone(),
            };
        };
        Step::Recall {
            text: prompt.text.trim_end_matches('\n'),
            attachments: browse
                .draft
                .attachments
                .iter()
                .filter(|attachment| attachment.reference.is_none())
                .chain(&prompt.attachments)
                .cloned()
                .collect(),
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
    fn a_replaced_draft_waits_until_the_edited_prompt_is_sent() {
        let mut history = History::<String>::default();
        history.remember("sent".into(), Vec::new());
        let draft = |text: &str| Draft {
            editor: text.to_owned(),
            attachments: vec![Attachment::file("/fixture/notes.txt")],
        };
        // Nothing but files, which went with the recalled prompt.
        assert!(matches!(
            history.step(true, || draft(" ")),
            Step::Recall { .. }
        ));
        history.adopt_recalled(String::clone);
        assert!(history.take_set_aside().is_none());

        assert!(matches!(
            history.step(true, || draft("first draft")),
            Step::Recall { .. }
        ));
        history.adopt_recalled(String::clone);
        // Reading the conversation again leaves it be.
        history.refresh(Provider::Claude, &[]);
        let Step::Recall { text, attachments } = history.step(true, || draft("edited")) else {
            panic!("the draft is the newest thing to recall")
        };
        assert_eq!((text, attachments.len()), ("first draft", 0));
        // Sent from there, it is not given back as well.
        assert_eq!(history.finish_send(&[]).unwrap().editor, "edited");
        assert!(history.take_set_aside().is_none());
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
