use super::*;

/// Sent prompts and the unsent draft set aside while the composer recalls them.
#[derive(Default)]
pub(super) struct PromptHistory {
    entries: Vec<PromptRecord>,
    browse: Option<HistoryBrowse>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PromptRecord {
    pub(super) text: String,
    pub(super) attachments: Vec<Attachment>,
}

struct HistoryBrowse {
    index: usize,
    draft: HistoryDraft,
}

/// The editor, attachments, and undo state restored together after a walk.
struct HistoryDraft {
    composer: text_editor::Content<cosmic::Renderer>,
    attachments: Vec<Attachment>,
    undo: draft_images::History,
    detached: Vec<draft_images::Detached>,
}

impl PromptHistory {
    pub(super) fn is_browsing(&self) -> bool {
        self.browse.is_some()
    }

    pub(super) fn release_if_idle(&mut self) {
        if !self.is_browsing() {
            self.entries = Vec::new();
        }
    }

    fn draft(&self) -> Option<&HistoryDraft> {
        self.browse.as_ref().map(|browse| &browse.draft)
    }

    pub(super) fn take_draft_attachments(&mut self) -> Option<Vec<Attachment>> {
        self.browse.take().map(|browse| browse.draft.attachments)
    }

    #[cfg(test)]
    pub(super) fn entries(&self) -> &[PromptRecord] {
        &self.entries
    }

    #[cfg(test)]
    pub(super) fn texts(&self) -> Vec<&str> {
        self.entries
            .iter()
            .map(|record| record.text.as_str())
            .collect()
    }

    #[cfg(test)]
    pub(super) fn seed_texts(&mut self, texts: &[&str]) {
        self.entries = texts
            .iter()
            .map(|&text| PromptRecord {
                text: text.to_owned(),
                attachments: Vec::new(),
            })
            .collect();
    }

    #[cfg(test)]
    pub(super) fn index(&self) -> Option<usize> {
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
            self.entries.push(PromptRecord {
                text: text.to_owned(),
                attachments: Vec::new(),
            });
        }
    }

    /// Restored and paged conversations carry their own prompt history.
    /// Preserve a recalled index while the reader is walking it.
    pub(super) fn refresh(&mut self, provider: Provider, items: &[Arc<chat::Item>]) {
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
                    let key = attachment_draft::message_key(provider, &item.id).unwrap_or(&item.id);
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
                    let key = attachment_draft::message_key(provider, &item.id).unwrap_or(&item.id);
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

impl Runtime {
    /// Consecutive sends of the same text and files form one history entry.
    pub(super) fn remember_with_attachments(&mut self, text: String, attachments: Vec<Attachment>) {
        let record = PromptRecord { text, attachments };
        if self.history.entries.last() != Some(&record) {
            self.history.entries.push(record);
        }
    }

    #[cfg(test)]
    pub(super) fn remember(&mut self, text: String) {
        self.remember_with_attachments(text, Vec::new());
    }

    fn restore_history_draft(&mut self, draft: HistoryDraft) {
        self.replace_attachments(draft.attachments);
        self.replace_draft(draft.composer);
        self.composer_undo = draft.undo;
        self.detached_attachments = draft.detached;
        self.refresh_reference_counts();
    }

    /// Restores the draft so incoming content replaces it rather than the
    /// sent prompt temporarily shown in the editor.
    pub(in crate::app) fn restore_unsent_after_recall(&mut self) {
        if let Some(browse) = self.history.browse.take() {
            self.restore_history_draft(browse.draft);
        }
    }

    /// Makes the prompt now shown the unsent draft.
    pub(super) fn end_history_walk(&mut self) {
        self.history.browse = None;
    }

    /// Replaces the unsent draft, including any draft set aside during recall.
    pub(super) fn replace_edited_draft(
        &mut self,
        composer: text_editor::Content<cosmic::Renderer>,
    ) {
        self.replace_draft(composer);
        self.end_history_walk();
    }

    /// The walk carries the draft's chosen files in each recalled prompt.
    /// Files sent with it do not come back again when the draft is restored.
    pub(super) fn finish_history_walk_after_send(&mut self, sent: &[Attachment]) {
        if let Some(HistoryBrowse { mut draft, .. }) = self.history.browse.take() {
            draft.attachments.retain(|attachment| {
                attachment.reference.is_some()
                    || !sent
                        .iter()
                        .any(|gone| gone.reference.is_none() && gone.path == attachment.path)
            });
            self.restore_history_draft(draft);
        } else {
            self.replace_draft(text_editor::Content::new());
        }
    }

    /// Moves to the next sent prompt, or restores the unsent draft after the newest.
    pub(super) fn recall(&mut self, older: bool) {
        match (&mut self.history.browse, older) {
            (None, true) => {
                let Some(index) = self.history.entries.len().checked_sub(1) else {
                    return;
                };
                self.history.browse = Some(HistoryBrowse {
                    index,
                    draft: HistoryDraft {
                        composer: std::mem::take(&mut self.composer),
                        attachments: self.attachments.clone(),
                        undo: std::mem::replace(
                            &mut self.composer_undo,
                            draft_images::History::new(),
                        ),
                        detached: std::mem::take(&mut self.detached_attachments),
                    },
                });
            }
            (None, false) => return,
            (Some(browse), true) if browse.index > 0 => browse.index -= 1,
            (Some(_), true) => return,
            (Some(browse), false) if browse.index + 1 < self.history.entries.len() => {
                browse.index += 1;
            }
            (Some(_), false) => {
                self.restore_unsent_after_recall();
                return;
            }
        }
        let browse = self.history.browse.as_ref().expect("active history walk");
        let record = &self.history.entries[browse.index];
        let composer = text_editor::Content::with_text(record.text.trim_end_matches('\n'));
        let attachments = browse
            .draft
            .attachments
            .iter()
            .filter(|attachment| attachment.reference.is_none())
            .chain(&record.attachments)
            .cloned()
            .collect();
        self.replace_attachments(attachments);
        self.replace_draft(composer);
    }

    /// Logical line zero is only a candidate for recall. The native editor
    /// resolves its wrapped rows when handling ComposerUp.
    pub(super) fn history_navigation(&self) -> (bool, bool) {
        let browsing = self.history.is_browsing();
        let older = !self.history.entries.is_empty()
            && (browsing || self.composer.cursor().position.line == 0);
        (older, browsing)
    }

    pub(super) fn unsent_composer(&self) -> &text_editor::Content<cosmic::Renderer> {
        self.history
            .draft()
            .map_or(&self.composer, |draft| &draft.composer)
    }

    /// Browsing sent prompts does not replace the unsent draft on disk.
    pub(in crate::app) fn unsent_text(&self) -> String {
        self.unsent_composer().text()
    }

    pub(super) fn unsent_attachments(&self) -> &[Attachment] {
        self.history
            .draft()
            .map_or(&self.attachments, |draft| &draft.attachments)
    }
}

#[cfg(test)]
mod alias_tests {
    use super::*;
    use crate::{
        app::{chat_ui::tests as chat_tests, tests::context_inspector_test_app},
        model::{ChannelId, ProjectChannel, ProjectId},
        workspace_model::{
            ModelChannel, ModelProject,
            views::{Pane, Scope, View},
        },
    };

    #[test]
    fn an_adopted_draft_replaces_the_recalled_prompt_and_survives_down() {
        let recalled_attachment = Attachment::file("/fixture/recalled.png");
        let attachment = Attachment::file("/fixture/adopted.png");
        for (text, attachments) in [
            ("Adopted draft", vec![]),
            ("", vec![attachment.clone()]),
            ("Adopted draft with attachment", vec![attachment]),
        ] {
            let mut app = context_inspector_test_app(false);
            let card = chat_tests::live_chat(&mut app, Some("fixture-thread"));
            let mut saved_alias = app.card_state(card).unwrap().clone();
            let pane = Pane::from_card(&saved_alias, None).unwrap();
            let alias = CardId::new();
            saved_alias.id = alias;
            let CardKind::Chat(alias_source) = &mut saved_alias.kind else {
                panic!("the retained copy holds the same chat");
            };
            alias_source.proof.as_mut().unwrap().host_incarnation = "older-fixture-daemon".into();
            let alias_source = alias_source.clone();
            let channel = ChannelId::new();
            let durable = Arc::make_mut(&mut app.durable);
            durable.channels.push(ProjectChannel {
                id: channel,
                project_id: ProjectId::new(),
                title: "Fixture".into(),
                title_source: Default::default(),
                ordinal: 1,
                shared: true,
                cards: vec![card, alias],
                focused: Some(card),
                checkout: None,
            });
            durable.active_channel = Some(channel);
            durable.cards.push(saved_alias);
            app.shared_views
                .initialize(Scope::Channel(channel), vec![pane.clone()]);
            app.workspace_model.identity = uuid::Uuid::new_v4();
            app.workspace_model.projects.push(ModelProject {
                repository: "/fixture/.git".into(),
                name: "Fixture".into(),
                kind: Default::default(),
                ordinal: 1,
            });
            app.workspace_model.channels.push(ModelChannel {
                id: channel,
                repository: "/fixture/.git".into(),
                title: "Fixture".into(),
                title_source: Default::default(),
                ordinal: 1,
                checkout: None,
            });
            app.workspace_model.views = vec![View {
                revision: 1,
                panes: vec![pane],
                ..View::empty(channel)
            }];
            if !text.is_empty() {
                app.chat_ui.drafts.insert(alias, text.into());
            }
            if !attachments.is_empty() {
                app.chat_ui
                    .draft_attachments
                    .insert(alias, attachments.clone());
            }
            // An older window kept this draft locally when the daemon
            // reissued its conversation proof. The copy cannot publish a new
            // pane before this pass compares its source with the canonical one.
            app.retain_local_pane(alias);
            app.await_shared_chat_admission(alias, alias_source);
            assert!(app.is_retained_chat_copy(alias));
            assert!(app.shared_chat_has_local_work(alias));
            assert!(!app.chat_alias_busy(alias));

            let runtime = chat_tests::chat_runtime_mut(&mut app, card);
            let target = runtime.target;
            runtime.remember_with_attachments(
                "Previous sent prompt".into(),
                vec![recalled_attachment.clone()],
            );
            runtime.recall(true);
            assert_eq!(runtime.composer.text(), "Previous sent prompt");
            assert_eq!(runtime.attachments, [recalled_attachment.clone()]);
            assert!(!app.shared_chat_has_local_work(card));

            drop(app.reconcile_shared_views());
            assert!(
                !app.card_state(alias)
                    .is_some_and(|state| state.existence.is_open())
            );
            let saved = app.persistent_workspace();
            assert_eq!(
                saved.chat_drafts.get(&card).map_or("", String::as_str),
                text,
            );
            assert_eq!(
                saved
                    .chat_draft_attachments
                    .get(&card)
                    .map_or(&[][..], Vec::as_slice),
                attachments,
            );
            let runtime = chat_tests::chat_runtime(&app, card);
            assert_eq!(runtime.composer.text(), text);
            assert_eq!(runtime.attachments, attachments);

            drop(app.handle_chat_ui(Action::HistoryNewer(target)));
            let runtime = chat_tests::chat_runtime(&app, card);
            assert_eq!(runtime.composer.text(), text);
            assert_eq!(runtime.attachments, attachments);
            assert!(!runtime.history.is_browsing());
        }
    }
}
