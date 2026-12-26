use super::*;
use crate::model::{RecoveredChatPromptScope, RecoveredChatPrompts};
use cagents_ui_composer::history::{
    Draft, History, Prompt, RecoveryChange, RecoverySource, SetAside, Step,
};

pub(super) type PromptHistory = History<EditorDraft, Option<composer_note::MaybeSent>>;

/// Native state which the history owner puts aside and restores intact.
pub(super) struct EditorDraft {
    composer: quotes::Composer,
    undo: draft_images::History,
    detached: Vec<draft_images::Detached>,
    /// The plan it was written about; see [`plan_changes`](super::plan_changes).
    plan: Option<u64>,
}

/// The lines `offer` has besides those of `placed`, which it holds around
/// them; `None` when it doesn't hold them all.
pub(super) fn offer_beyond(placed: &str, offer: &str) -> Option<String> {
    let placed = placed.split('\n').collect::<Vec<_>>();
    let offer = offer.split('\n').collect::<Vec<_>>();
    let same = |pair: &(&&str, &&str)| pair.0 == pair.1;
    let before = placed.iter().zip(&offer).take_while(same).count();
    let after = placed.len() - before;
    let end = offer.len().checked_sub(after)?;
    (before <= end && placed[before..] == offer[end..]).then(|| offer[before..end].join("\n"))
}

impl Runtime {
    pub(super) fn remember_with_attachments(&mut self, text: String, attachments: Vec<Attachment>) {
        self.history.remember(text, attachments);
    }

    #[cfg(test)]
    pub(super) fn remember(&mut self, text: String) {
        self.remember_with_attachments(text, Vec::new());
    }

    fn restore_history_draft(
        &mut self,
        Draft {
            editor,
            attachments,
        }: Draft<EditorDraft>,
    ) {
        self.replace_attachments(attachments);
        self.replace_draft(editor.composer);
        self.composer_undo = editor.undo;
        self.detached_attachments = editor.detached;
        self.draft_plan = editor.plan;
        self.refresh_reference_counts();
        self.aim_empty_draft();
    }

    /// Restores the draft so incoming content replaces it rather than the
    /// sent prompt temporarily shown in the editor.
    pub(in crate::app) fn restore_unsent_after_recall(&mut self) {
        self.keep_recalled_submission();
        if let Some(draft) = self.history.take_draft() {
            self.restore_history_draft(draft);
        }
    }

    /// Whether the composer shows a submission that is saved apart from the
    /// draft, edits included. Only the prompts OMP refused are: another
    /// provider's side question is saved once editing makes it the draft.
    fn recalling_saved_submission(&self) -> bool {
        self.session.launch.provider == Provider::Omp && self.history.recalling_recoverable()
    }

    /// Editing a recalled prompt makes it the draft, and the draft it
    /// replaces waits in the history until that prompt is sent. A saved
    /// submission is separate, so its edits leave the walk and the parked
    /// draft as they are.
    pub(super) fn adopt_recalled_prompt(&mut self) {
        if self.recalling_saved_submission() || !self.history.is_browsing() {
            return;
        }
        let sent = self.take_live_maybe_sent();
        let carried_file = sent
            .as_ref()
            .is_some_and(composer_note::MaybeSent::has_files)
            && self.history.draft().is_some_and(|draft| {
                draft
                    .attachments
                    .iter()
                    .any(|file| file.reference.is_none() && self.attachments.contains(file))
            });
        let Some(adopted) = self
            .history
            .adopt_recalled(|editor| editor.composer.text(), sent)
        else {
            return;
        };
        self.draft_echo = None;
        if let Some(mark) = adopted.mark.flatten() {
            self.adopt_maybe_sent(mark);
        } else if adopted.files_went_along && carried_file {
            self.adopt_maybe_sent(composer_note::MaybeSent::files_only());
        }
    }

    /// Ends a walk whose parked draft is in the composer again, or is given up.
    pub(super) fn end_history_walk(&mut self) {
        if !self.recalling_saved_submission() {
            drop(self.history.take_draft());
        }
    }

    /// Puts the drafts that wait back in the composer, ahead of what is
    /// there, once nothing more will be sent from it.
    pub(super) fn return_set_aside(&mut self) {
        if self.history.set_aside().is_empty() {
            return;
        }
        self.restore_unsent_after_recall();
        self.draft_echo = None;
        while let Some(SetAside { prompt, mark }) = self.history.take_set_aside() {
            let mark = mark.filter(|sent| sent.holds(&prompt.text, &prompt.attachments));
            self.prepend_to_draft(&prompt.text, prompt.attachments);
            self.merge_maybe_sent(mark);
        }
    }

    fn keep_recalled_submission(&mut self) {
        if self.history.recalling_recoverable() {
            self.history
                .update_recalled_submission(self.composer.text(), self.attachments.clone());
        }
    }

    pub(super) fn recovery_source(session: &chat::Session, thread: Option<&str>) -> RecoverySource {
        thread
            .and_then(|thread| RecoveredChatPromptScope::for_thread(session, thread))
            .map_or_else(
                || RecoverySource::Unscoped(thread.map(str::to_owned)),
                RecoverySource::Named,
            )
    }

    pub(super) fn select_recovery_source(&mut self, source: RecoverySource) {
        if self.history.recovery_source() != &source && self.history.recalling_recoverable() {
            self.restore_unsent_after_recall();
        }
        self.history.set_recovery_source(source);
    }

    pub(super) fn load_recovered_prompts(&mut self, saved: &[RecoveredChatPrompts]) {
        if self.session.launch.provider != Provider::Omp || self.session.is_unstarted() {
            return;
        }
        for saved in saved
            .iter()
            .filter(|saved| saved.owner.belongs_to(&self.session))
        {
            self.history.restore_recoverable(saved);
        }
        self.select_recovery_source(Self::recovery_source(
            &self.session,
            self.session.launch.session_id.as_deref(),
        ));
    }

    fn recovery_changes(&mut self) -> Vec<RecoveryChange> {
        if self.session.launch.provider == Provider::Omp {
            self.keep_recalled_submission();
        }
        self.history.take_recovery_changes()
    }

    pub(super) fn show_refused_prompt(&mut self, text: String, attachments: Vec<Attachment>) {
        let composer = text_editor::Content::with_text(&text);
        self.history.show_recoverable(
            Prompt {
                text,
                attachments: attachments.clone(),
            },
            Draft {
                editor: EditorDraft {
                    composer: std::mem::take(&mut self.composer),
                    undo: std::mem::replace(&mut self.composer_undo, draft_images::History::new()),
                    detached: std::mem::take(&mut self.detached_attachments),
                    plan: self.draft_plan,
                },
                attachments: std::mem::take(&mut self.attachments),
            },
        );
        self.replace_attachments(attachments);
        self.replace_draft(composer);
    }

    /// Gives back what was sent as `text` and came to nothing: to an empty
    /// composer at once, and otherwise by Up, so it never takes the place of
    /// what is being written.
    pub(super) fn give_back(&mut self, text: String) {
        if self.has_unsent_words_or_attachments()
            || self.history.is_browsing()
            || self.composer_awaits_insertion()
        {
            self.history.remember_recoverable(text, Vec::new());
        } else {
            self.show_refused_prompt(text, Vec::new());
        }
    }

    /// Withdraws what [`Self::give_back`] gave back once it needs no sending
    /// again. One the reader has changed, or is adding to, stays.
    pub(super) fn withdraw_given_back(&mut self, text: &str) {
        if self.history.recalling_recoverable() && self.composer_awaits_insertion() {
            return;
        }
        self.keep_recalled_submission();
        if let Some(draft) = self.history.withdraw_recoverable(text) {
            self.restore_history_draft(draft);
        }
    }

    /// Whether files or spoken words are still on their way into the composer.
    fn composer_awaits_insertion(&self) -> bool {
        self.attachment_inserts.count() > 0
            || self
                .dictation
                .as_ref()
                .is_some_and(dictation::Pane::is_session)
    }

    /// What of the provider's suggested draft `offer` to put below the draft
    /// `text`: all of it but what this window put there and is there still.
    pub(super) fn offer_beyond_draft(&self, offer: &str, text: &str) -> String {
        self.placed_offer
            .as_deref()
            .filter(|placed| text.contains(placed))
            .and_then(|placed| offer_beyond(placed, offer))
            .unwrap_or_else(|| offer.to_owned())
    }

    /// Forgets the suggested draft this window put in the composer once the
    /// provider offers something else, also while the chat is hidden: the same
    /// text offered again after that is another offer.
    pub(super) fn follow_placed_offer(&mut self, snapshot: &Snapshot) {
        let offer = (self.revealed_draft.as_deref())
            .or(snapshot.composer.as_deref())
            .unwrap_or_default();
        self.placed_offer =
            (self.placed_offer.take()).filter(|placed| offer_beyond(placed, offer).is_some());
    }

    /// Replaces the unsent draft, including any draft set aside during recall.
    pub(super) fn replace_edited_draft(&mut self, composer: impl Into<quotes::Composer>) {
        self.replace_draft(composer);
        self.end_history_walk();
    }

    pub(super) fn finish_history_walk_after_send(&mut self, sent: &[Attachment]) {
        self.rest_queue_key();
        self.placed_offer = None;
        let parked = self.history.finish_send(sent);
        let kept_files = parked.is_none() && self.live_maybe_sent_files();
        // An empty draft doesn't hold back one that waits.
        if let Some(draft) = parked.filter(|draft| {
            !draft.editor.composer.is_empty()
                || !draft.attachments.is_empty()
                || self.history.set_aside().is_empty()
        }) {
            self.restore_history_draft(draft);
        } else if let Some(SetAside { prompt, mark }) = self.history.take_set_aside() {
            let mark = mark.filter(|sent| sent.holds(&prompt.text, &prompt.attachments));
            let mut composer = text_editor::Content::with_text(&prompt.text);
            composer.perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
            self.merge_attachments(prompt.attachments);
            self.replace_draft(composer);
            self.draft_echo = None;
            self.restore_maybe_sent(kept_files.then(composer_note::MaybeSent::files_only));
            self.merge_maybe_sent(mark);
        } else {
            self.replace_draft(text_editor::Content::new());
            self.restore_maybe_sent(kept_files.then(composer_note::MaybeSent::files_only));
            self.draft_echo = None;
        }
    }

    /// Moves to the next sent prompt, or restores the unsent draft after the newest.
    ///
    /// What a device is still being sent, or didn't receive, files being chosen
    /// or loading, and words still being heard have no place in a sent prompt,
    /// and would be lost to the draft they were going into.
    pub(super) fn recall(&mut self, older: bool) {
        let (can_go_older, can_go_newer) = self.history_navigation();
        let moves = if older { can_go_older } else { can_go_newer };
        if moves && let Some(refusal) = self.recall_refusal() {
            self.note_attempt(refusal);
            return;
        }
        self.keep_recalled_submission();
        match self.history.step(older, || Draft {
            editor: EditorDraft {
                composer: std::mem::take(&mut self.composer),
                undo: std::mem::replace(&mut self.composer_undo, draft_images::History::new()),
                detached: std::mem::take(&mut self.detached_attachments),
                plan: self.draft_plan,
            },
            attachments: self.attachments.clone(),
        }) {
            Step::Unchanged => {}
            Step::Recall { text, attachments } => {
                let composer = text_editor::Content::with_text(text);
                self.replace_attachments(attachments);
                self.replace_draft(composer);
            }
            Step::Restore(draft) => self.restore_history_draft(draft),
        }
    }

    /// What is still on its way into the draft, which another message can't
    /// take the place of until it lands.
    fn recall_refusal(&self) -> Option<&'static str> {
        if self.attachment_inserts.owes_device() {
            Some(
                "Finish sending this draft's attachments, or discard them, to recall earlier messages.",
            )
        } else if self
            .dictation
            .as_ref()
            .is_some_and(dictation::Pane::is_session)
        {
            Some("Finish dictating, or discard it, to recall earlier messages.")
        } else if self.choosing_attachments() {
            Some("Finish or cancel the file chooser to recall earlier messages.")
        } else if self.attachment_inserts.count() > 0 {
            Some("Wait for the attachments to finish loading to recall earlier messages.")
        } else {
            None
        }
    }

    /// Logical line zero is only a candidate for recall. The native editor
    /// resolves its wrapped rows when handling ComposerUp.
    pub(super) fn history_navigation(&self) -> (bool, bool) {
        self.history
            .navigation(self.composer.cursor().position.line == 0)
    }

    pub(super) fn unsent_composer(&self) -> &quotes::Composer {
        self.history
            .draft()
            .map_or(&self.composer, |draft| &draft.editor.composer)
    }

    /// Browsing sent prompts does not replace the unsent draft on disk.
    pub(in crate::app) fn unsent_text(&self) -> String {
        self.unsent_composer().text()
    }

    pub(in crate::app) fn take_consumed_aside(
        &mut self,
    ) -> Vec<cagents_ui_composer::history::Prompt> {
        self.history.take_consumed_aside()
    }

    /// Everything written here and not sent: the drafts that wait, oldest
    /// first, then the current one.
    pub(super) fn unsent_drafts_text(&self) -> String {
        let draft = self.unsent_text();
        self.history
            .set_aside()
            .iter()
            .map(|waiting| waiting.prompt.text.as_str())
            .chain([draft.as_str()])
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub(super) fn unsent_attachments(&self) -> &[Attachment] {
        self.history
            .draft()
            .map_or(&self.attachments, |draft| &draft.attachments)
    }
}

impl Cagents {
    pub(super) fn checkpoint_recovered_prompts(&mut self) {
        let active = self.cards.values_mut().filter_map(|card| match card {
            CardRuntime::Chat(runtime) => Some(runtime.as_mut()),
            _ => None,
        });
        let parked = self.chat_ui.parked.values_mut().map(Box::as_mut);
        let changes = active
            .chain(parked)
            .flat_map(Runtime::recovery_changes)
            .collect::<Vec<_>>();
        self.apply_recovered_prompt_changes(changes);
    }

    pub(in crate::app) fn checkpoint_card_recovered_prompts(&mut self, card: CardId) -> bool {
        let runtime = match self.cards.get_mut(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime.as_mut()),
            _ => self.chat_ui.parked.get_mut(&card).map(Box::as_mut),
        };
        let Some(runtime) = runtime else {
            return false;
        };
        let changes = runtime.recovery_changes();
        let changed = !changes.is_empty();
        self.apply_recovered_prompt_changes(changes);
        changed
    }

    pub(in crate::app) fn refresh_adopted_chat_prompts(&mut self, alias: CardId, card: CardId) {
        self.checkpoint_card_recovered_prompts(alias);
        self.checkpoint_card_recovered_prompts(card);
        let runtime = match self.cards.get_mut(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime.as_mut()),
            _ => self.chat_ui.parked.get_mut(&card).map(Box::as_mut),
        };
        let Some(runtime) = runtime else {
            return;
        };
        let RecoverySource::Named(scope) = runtime.history.recovery_source() else {
            return;
        };
        let saved = self
            .durable
            .recovered_chat_prompts
            .iter()
            .find(|saved| &saved.owner == scope)
            .map_or(&[][..], |saved| saved.prompts.as_slice());
        if let Some(draft) = runtime.history.refresh_recoverable(scope.clone(), saved) {
            runtime.restore_history_draft(draft);
        }
    }

    fn apply_recovered_prompt_changes(&mut self, changes: Vec<RecoveryChange>) {
        if changes.is_empty() {
            return;
        }
        let saved = &mut Arc::make_mut(&mut self.durable).recovered_chat_prompts;
        for RecoveryChange {
            scope,
            before,
            after,
        } in changes
        {
            if let Some(record) = saved.iter_mut().find(|record| record.owner == scope) {
                if record.prompts == before {
                    record.prompts = after;
                    continue;
                }
                record
                    .prompts
                    .retain(|prompt| !before.contains(prompt) || after.contains(prompt));
                for prompt in after {
                    if !before.contains(&prompt) && !record.prompts.contains(&prompt) {
                        record.prompts.push(prompt);
                    }
                }
            } else {
                let prompts = after
                    .into_iter()
                    .filter(|prompt| !before.contains(prompt))
                    .collect::<Vec<_>>();
                if !prompts.is_empty() {
                    saved.push(RecoveredChatPrompts {
                        owner: scope,
                        prompts,
                    });
                }
            }
        }
        saved.retain(|record| !record.prompts.is_empty());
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
    fn adoption_preserves_unsent_drafts_and_recoverable_prompts_during_recall() {
        let recalled_attachment = Attachment::file("/fixture/recalled.png");
        let attachment = Attachment::file("/fixture/adopted.png");
        for (provider, text, attachments, recalling_refusal) in [
            (Provider::Codex, "Adopted draft", vec![], false),
            (Provider::Codex, "", vec![attachment.clone()], false),
            (
                Provider::Omp,
                "Adopted draft with attachment",
                vec![attachment.clone()],
                false,
            ),
            (Provider::Omp, "", Vec::new(), true),
        ] {
            let mut app = context_inspector_test_app(false);
            let thread = if provider == Provider::Omp {
                "12345678-1234-4234-8234-123456789abc"
            } else {
                "fixture-thread"
            };
            let card = chat_tests::live_chat_for_provider(&mut app, provider, Some(thread));
            let mut saved_alias = app.card_state(card).unwrap().clone();
            let pane = Pane::from_card(&saved_alias, None).unwrap();
            let alias = CardId::new();
            saved_alias.id = alias;
            let CardKind::Chat(alias_source) = &mut saved_alias.kind else {
                panic!("the retained copy holds the same chat");
            };
            alias_source.proof.as_mut().unwrap().host_incarnation = "older-fixture-daemon".into();
            let alias_source = alias_source.clone();
            let recovered_scope = RecoveredChatPromptScope::for_thread(&alias_source, thread);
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
            if let Some(owner) = recovered_scope {
                durable.recovered_chat_prompts.push(RecoveredChatPrompts {
                    owner,
                    prompts: vec![Prompt {
                        text: "The alias's refused submission".into(),
                        attachments: vec![recalled_attachment.clone()],
                    }],
                });
            }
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
                internal: false,
                agent_title: None,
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
            assert_eq!(app.shared_chat_has_local_work(alias), !recalling_refusal);
            assert!(!app.chat_alias_busy(alias));

            let runtime = chat_tests::chat_runtime_mut(&mut app, card);
            let target = runtime.target;
            if recalling_refusal {
                runtime.replace_edited_draft(text_editor::Content::with_text(
                    "Canonical parked draft",
                ));
                runtime.replace_attachments(vec![attachment.clone()]);
                runtime.show_refused_prompt("The canonical pane's refusal".into(), Vec::new());
                runtime.replace_edited_draft(text_editor::Content::with_text(
                    "Edited canonical refusal",
                ));
                drop(app.reconcile_shared_views());
                assert!(
                    !app.card_state(alias)
                        .is_some_and(|state| state.existence.is_open())
                );
                let runtime = chat_tests::chat_runtime(&app, card);
                assert_eq!(runtime.composer.text(), "Edited canonical refusal");
                assert_eq!(runtime.unsent_text(), "Canonical parked draft");
                drop(app.handle_chat_ui(Action::HistoryOlder(target)));
                let runtime = chat_tests::chat_runtime(&app, card);
                assert_eq!(runtime.composer.text(), "The alias's refused submission");
                assert_eq!(runtime.attachments, [recalled_attachment.clone()]);
                drop(app.handle_chat_ui(Action::HistoryNewer(target)));
                assert_eq!(
                    chat_tests::chat_runtime(&app, card).composer.text(),
                    "Edited canonical refusal"
                );
                drop(app.handle_chat_ui(Action::HistoryNewer(target)));
                let runtime = chat_tests::chat_runtime(&app, card);
                assert_eq!(runtime.composer.text(), "Canonical parked draft");
                assert_eq!(runtime.attachments, [attachment.clone()]);
                continue;
            }
            runtime.remember_with_attachments(
                "Previous sent prompt".into(),
                vec![recalled_attachment.clone()],
            );
            runtime.recall(true);
            assert_eq!(runtime.composer.text(), "Previous sent prompt");
            assert_eq!(runtime.attachments, [recalled_attachment.clone()]);
            if provider == Provider::Omp {
                runtime
                    .history
                    .remember_recoverable("The canonical pane's refusal".into(), vec![]);
            }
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
            if provider == Provider::Omp {
                drop(app.handle_chat_ui(Action::HistoryOlder(target)));
                assert_eq!(
                    chat_tests::chat_runtime(&app, card).composer.text(),
                    "The canonical pane's refusal"
                );
                drop(app.handle_chat_ui(Action::HistoryOlder(target)));
                let runtime = chat_tests::chat_runtime(&app, card);
                assert_eq!(runtime.composer.text(), "The alias's refused submission");
                assert_eq!(runtime.attachments, [recalled_attachment.clone()]);
                assert_eq!(runtime.unsent_text(), text);
            }
        }
    }
}
