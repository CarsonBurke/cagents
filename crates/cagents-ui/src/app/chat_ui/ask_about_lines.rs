//! Asking an agent about lines selected in a comparison: they go in a chat's
//! message box, for the person to write the question and send it.
use super::*;

impl Cagents {
    /// Puts `quote`, the lines selected in the comparison `card` shows, with
    /// whatever is written in the chat [`Self::chat_beside`] it, or else in a
    /// new chat, folded above the words. A pull request's go to whose work it
    /// is, see [`Self::put_lines_in_agents_chat`]. Nothing is sent.
    pub(in crate::app) fn ask_about_lines(&mut self, card: CardId, quote: String) -> Task<Message> {
        if let Some(CardRuntime::PullRequests(pane)) = self.cards.get(&card)
            && let Some(target) = pane.review.target()
        {
            return self.ask_agent_about_lines(card, target.clone(), quote);
        }
        let Some(directory) = self
            .card_state(card)
            .and_then(worktree_ui::card_directory)
            .map(Path::to_owned)
        else {
            return Task::none();
        };
        let chat = self.chat_beside(card, &directory);
        self.quote_beside(card, chat, directory, quote)
    }

    /// Puts `quote` from `card` in `chat`, or else in a new one in
    /// `directory`.
    pub(super) fn quote_beside(
        &mut self,
        card: CardId,
        chat: Option<CardId>,
        directory: PathBuf,
        quote: String,
    ) -> Task<Message> {
        let Some(chat) = chat else {
            // A new chat here wouldn't have that device's folder.
            if let Some(device) = self.card_elsewhere_device(card) {
                self.refuse_elsewhere(device);
                return Task::none();
            }
            return self.draft_native_thread_at(directory, &quote);
        };
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&chat) else {
            return Task::none();
        };
        let target = runtime.target;
        self.quote_in_chat(target, quote)
    }

    /// Puts `quote` in the message box of `target`, and the keyboard there.
    pub(super) fn quote_in_chat(&mut self, target: Target, quote: String) -> Task<Message> {
        let quoted = self.handle_chat_ui(Action::Quote(target, quote));
        self.persist();
        Task::batch([
            quoted,
            cosmic::task::message(Message::FocusCard(target.card)),
        ])
    }

    /// [`Action::Quote`].
    pub(super) fn quote_in_draft(&mut self, target: Target, quote: &str) {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return;
        };
        // A sent message shown again isn't what they were writing.
        runtime.restore_unsent_after_recall();
        if !runtime.change_quotes(|composer| composer.quote(quote)) {
            // A name with a line break in it doesn't fold, so it reads as
            // the text it is.
            let text = format!("{quote}{}", runtime.composer.text());
            runtime.insert_in_draft(
                text_editor::Content::with_text(&text),
                0,
                attachment_draft::Side::After,
            );
        }
    }

    /// The chat used last among the panes beside `card` that works in
    /// `directory` and can take a message. A pull request's lines aren't
    /// those of the files in a chat's folder, so any of its project will do.
    pub(super) fn chat_beside(&self, card: CardId, directory: &Path) -> Option<CardId> {
        let pull_request = matches!(
            self.card_state(card).map(|state| &state.kind),
            Some(CardKind::PullRequests(_))
        );
        let project = self.project_of(directory);
        let recent = &self.slots_ui.recent_panes;
        let device = self.card_elsewhere_device(card);
        self.workspace
            .cards()
            .iter()
            .map(|pane| pane.id)
            .filter(|pane| self.takes_messages(*pane))
            .filter(|pane| self.card_elsewhere_device(*pane) == device)
            .filter(|pane| {
                self.card_state(*pane)
                    .and_then(worktree_ui::card_directory)
                    .is_some_and(|folder| {
                        if pull_request {
                            return folder.starts_with(directory)
                                || (project.is_some() && self.project_of(folder) == project);
                        }
                        // A worktree inside the repository has files of its
                        // own.
                        folder.starts_with(directory)
                            && self
                                .worktree_scope_for(folder)
                                .is_none_or(|root| directory.starts_with(root))
                    })
            })
            .min_by_key(|pane| {
                recent
                    .iter()
                    .position(|used| used == pane)
                    .unwrap_or(usize::MAX)
            })
    }

    /// Whether `card` is a chat whose message box can be written in now, and
    /// sent from now or once it is done reconnecting.
    pub(super) fn takes_messages(&self, card: CardId) -> bool {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return false;
        };
        if self.chat_awaiting_admission(card) || self.chat_start_pending(card) {
            return false;
        }
        !matches!(
            self.chat_send_refusal(runtime.target),
            Some((
                SendRefusal::PaneClosed
                    | SendRefusal::PaneClosing
                    | SendRefusal::ConversationUnavailable
                    | SendRefusal::AccountRecoveryRequired,
                _
            ))
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{chat_runtime, chat_runtime_mut, live_chat_in, write};
    use super::*;

    const QUOTE: &str = "About src/retry.rs:6, in the unstaged changes:\n\n```rs\nlet a;\n```\n\n";

    /// Shows a diff of `folder` beside whatever the window shows.
    fn diff_of(app: &mut Cagents, folder: &Path) -> CardId {
        let (card, load) =
            app.add_repository_card(ProjectId::new(), folder.to_owned(), folder.to_owned(), None);
        drop(load);
        card
    }

    fn draft(app: &Cagents, card: CardId) -> String {
        chat_runtime(app, card).composer.text()
    }

    /// The lines join what is written in the chat of the same folder, and
    /// wait there.
    #[test]
    fn lines_go_with_the_draft_of_the_chat_beside_them() {
        let folder = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let chat = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("open"));
        write(&mut app, chat, "First this.");
        let diff = diff_of(&mut app, folder.path());
        drop(app.ask_about_lines(diff, QUOTE.into()));
        assert_eq!(draft(&app, chat).trim_end(), format!("{QUOTE}First this."));
        let written = chat_runtime(&app, chat).composer.words();
        assert_eq!(written.trim_end(), "First this.", "the lines are folded");
        assert!(
            chat_runtime(&app, chat).commands.is_idle(),
            "nothing is sent"
        );
    }

    /// Lines of an edit the chat reported go in its own message box, named
    /// from its folder.
    #[test]
    fn lines_of_a_reported_edit_go_with_the_draft_of_its_own_chat() {
        use crate::app::chat_ui::patch_view::Event;
        use crate::repository_widget::DiffTextCommand;

        let folder = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let chat = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("open"));
        write(&mut app, chat, "Why?");
        let runtime = chat_runtime_mut(&mut app, chat);
        let target = runtime.target;
        let diff = "@@ -6 +6 @@\n-let a;\n+let b;\n".to_owned();
        runtime.changes.show_page(chat::FileChangePage {
            request_id: 0,
            key: chat::FileChangeKey {
                source: chat::FileChangeSource::Conversation,
                path: folder.path().join("src/retry.rs").display().to_string(),
            },
            revision: 1,
            patches: vec![chat::FileChangePatch {
                lines: chat::LineOrigin::File,
                item_id: "edit-1".into(),
                kind: chat::ChangeKind::Updated,
                status: chat::ToolStatus::Succeeded,
                imported: false,
                ownership_unverified: false,
                offset: 0,
                total_bytes: diff.len(),
                diff,
                patch_too_large: false,
            }],
            next: None,
            error: None,
        });
        for command in [DiffTextCommand::SelectAll, DiffTextCommand::AskAgent] {
            drop(app.handle_chat_ui(Action::ChangePatchView(target, Event::Text(command))));
        }
        assert_eq!(
            draft(&app, chat).trim_end(),
            "About src/retry.rs:6, in a reported edit:\n\n```diff\n-let a;\n+let b;\n```\n\nWhy?"
        );
        assert_eq!(chat_runtime(&app, chat).composer.quotes().len(), 1);
    }

    /// A chat in another folder has other files, so the lines begin a new one.
    #[test]
    fn lines_begin_a_new_chat_when_none_beside_them_has_their_files() {
        let (folder, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let chat = live_chat_in(&mut app, Provider::Claude, other.path(), Some("other"));
        let diff = diff_of(&mut app, folder.path());
        drop(app.ask_about_lines(diff, QUOTE.into()));
        assert_eq!(draft(&app, chat).trim(), "");
        let asked = app.workspace.focused().unwrap();
        assert!(asked != chat && asked != diff);
        let runtime = chat_runtime(&app, asked);
        assert!(runtime.is_draft());
        assert_eq!(
            runtime.session.launch.recipe.working_directory,
            folder.path()
        );
        assert_eq!(runtime.composer.text().trim_end(), QUOTE.trim_end());
    }

    /// A sent message being looked at again gives way to the draft it
    /// replaced, and one undo takes the lines back out.
    #[test]
    fn lines_follow_the_unsent_draft_and_can_be_undone() {
        let folder = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let chat = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("open"));
        write(&mut app, chat, "Not sent yet.");
        let runtime = chat_runtime_mut(&mut app, chat);
        runtime.remember_with_attachments("Sent before".into(), Vec::new());
        runtime.recall(true);
        let target = runtime.target;
        assert_eq!(draft(&app, chat).trim_end(), "Sent before");
        let diff = diff_of(&mut app, folder.path());
        drop(app.ask_about_lines(diff, QUOTE.into()));
        let quoted = format!("{QUOTE}Not sent yet.");
        assert_eq!(draft(&app, chat).trim_end(), quoted);
        drop(app.handle_chat_ui(Action::ComposerUndo(target, false)));
        assert_eq!(draft(&app, chat).trim_end(), "Not sent yet.");
        drop(app.handle_chat_ui(Action::ComposerUndo(target, true)));
        assert_eq!(draft(&app, chat).trim_end(), quoted);
        // Taking the chip off is a step of its own too.
        drop(app.handle_chat_ui(Action::RemoveQuote(target, 0, Removal::Key)));
        assert_eq!(draft(&app, chat).trim_end(), "Not sent yet.");
        drop(app.handle_chat_ui(Action::ComposerUndo(target, false)));
        assert_eq!(draft(&app, chat).trim_end(), quoted);
    }

    /// Lines alone can be sent, stay when the window closes, and come back
    /// folded from a message shown again.
    #[test]
    fn lines_alone_are_a_draft_that_is_saved_and_recalled() {
        let folder = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let chat = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("open"));
        let diff = diff_of(&mut app, folder.path());
        drop(app.ask_about_lines(diff, QUOTE.into()));
        drop(app.ask_about_lines(diff, QUOTE.replace("retry", "other")));
        let runtime = chat_runtime_mut(&mut app, chat);
        assert!(runtime.composer_has_draft() && !runtime.composer_is_untouched());
        assert_eq!(runtime.composer.quotes().len(), 2);
        let saved = runtime.unsent_text();
        assert_eq!(saved, format!("{QUOTE}{}", QUOTE.replace("retry", "other")));
        runtime.replace_draft(text_editor::Content::with_text(&saved));
        assert_eq!(runtime.composer.quotes().len(), 2);
        assert!(runtime.composer.words().is_empty());

        runtime.replace_draft(text_editor::Content::new());
        runtime.remember_with_attachments(format!("{QUOTE}Why?"), Vec::new());
        runtime.recall(true);
        assert_eq!(runtime.composer.quotes().len(), 1);
        assert_eq!(runtime.composer.words(), "Why?");
    }

    /// A command that would leave the quoted lines behind says so instead,
    /// and the draft stays.
    #[test]
    fn a_command_without_a_message_does_not_drop_the_lines() {
        let folder = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let chat = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("open"));
        for command in ["/resume", " /resume other"] {
            let runtime = chat_runtime_mut(&mut app, chat);
            runtime.replace_draft(text_editor::Content::with_text(command));
            let target = runtime.target;
            assert!(runtime.change_quotes(|composer| composer.quote(QUOTE)));
            let written = runtime.composer.text();
            drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
            assert_eq!(draft(&app, chat), written);
            assert_eq!(chat_runtime(&app, chat).composer.quotes().len(), 1);
            assert!(chat_runtime(&app, chat).commands.is_idle());
        }
    }

    /// Lines quoted while an earlier message is refused stay folded.
    #[test]
    fn lines_stay_folded_when_a_message_comes_back() {
        let folder = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let chat = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("open"));
        let diff = diff_of(&mut app, folder.path());
        drop(app.ask_about_lines(diff, QUOTE.into()));
        let runtime = chat_runtime_mut(&mut app, chat);
        runtime.take_back("Why?", Vec::new(), PromptMode::Queue);
        assert_eq!(runtime.composer.quotes().len(), 1);
        assert_eq!(runtime.composer.words().trim_end(), "Why?");
    }

    /// A worktree kept inside the repository has other files, and a chat
    /// closed in another window can't be sent from.
    #[test]
    fn lines_pass_over_a_nested_worktree_and_a_closed_chat() {
        let folder = tempfile::tempdir().unwrap();
        let nested = folder.path().join(".worktrees/other");
        std::fs::create_dir_all(&nested).unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.known_worktree_roots
            .extend([folder.path().to_owned(), nested.clone()]);
        let inside = live_chat_in(&mut app, Provider::Claude, &nested, Some("inside"));
        let diff = diff_of(&mut app, folder.path());
        assert_eq!(app.chat_beside(diff, folder.path()), None);
        assert_eq!(app.chat_beside(diff, &nested), Some(inside));
        chat_runtime_mut(&mut app, inside).closed_elsewhere = true;
        assert_eq!(app.chat_beside(diff, &nested), None);
    }
}
