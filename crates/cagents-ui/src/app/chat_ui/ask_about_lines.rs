//! Asking an agent about lines selected in a comparison: they go in a chat's
//! message box, for the person to write the question and send it.
use super::*;

impl Cagents {
    /// Puts `quote`, the lines selected in the comparison `card` shows, after
    /// whatever is written in the chat [`Self::chat_beside`] it, or else in a
    /// new chat, with the caret after it. Nothing is sent.
    pub(in crate::app) fn ask_about_lines(&mut self, card: CardId, quote: String) -> Task<Message> {
        let Some(directory) = self
            .card_state(card)
            .and_then(worktree_ui::card_directory)
            .map(Path::to_owned)
        else {
            return Task::none();
        };
        let Some(chat) = self.chat_beside(card, &directory) else {
            // A new chat here wouldn't have that device's folder.
            if let Some(device) = self.card_elsewhere_device(card) {
                self.refuse_elsewhere(device);
                return Task::none();
            }
            return self.draft_native_thread_at(directory, &quote);
        };
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&chat) else {
            return Task::none();
        };
        // A sent message shown again isn't what they were writing.
        runtime.restore_unsent_after_recall();
        let target = runtime.target;
        let written = runtime.composer.lines().count();
        let blank = runtime.composer.lines().fold(0, |blank, line| {
            if line.text.trim().is_empty() {
                blank + 1
            } else {
                0
            }
        });
        let gap = if blank == written {
            ""
        } else {
            ["\n\n", "\n", ""][blank.min(2)]
        };
        let pasted = Arc::new(format!("{gap}{quote}"));
        // As a paste, it can be undone and leaves the draft's images alone.
        let edits = [
            text_editor::Action::Move(text_editor::Motion::DocumentEnd),
            text_editor::Action::Edit(text_editor::Edit::Paste(pasted)),
        ]
        .map(|edit| self.handle_chat_ui(Action::Composer(target, edit)));
        self.persist();
        Task::batch(
            edits
                .into_iter()
                .chain([cosmic::task::message(Message::FocusCard(chat))]),
        )
    }

    /// The chat used last among the panes beside `card` that works in
    /// `directory` and can take a message. A pull request's lines are asked about in any of them:
    /// they aren't those of the files in a chat's folder either way.
    fn chat_beside(&self, card: CardId, directory: &Path) -> Option<CardId> {
        let pull_request = matches!(
            self.card_state(card).map(|state| &state.kind),
            Some(CardKind::PullRequests(_))
        );
        let recent = &self.slots_ui.recent_panes;
        let device = self.card_elsewhere_device(card);
        self.workspace
            .cards()
            .iter()
            .map(|pane| pane.id)
            .filter(|pane| self.takes_messages(*pane))
            .filter(|pane| self.card_elsewhere_device(*pane) == device)
            .filter(|pane| {
                pull_request
                    || self
                        .card_state(*pane)
                        .and_then(worktree_ui::card_directory)
                        .is_some_and(|folder| {
                            // A worktree inside the repository has files of
                            // its own.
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

    /// Whether `card` is a chat whose message box can be sent from, now or
    /// once it is done starting or reconnecting.
    fn takes_messages(&self, card: CardId) -> bool {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return false;
        };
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

    /// The lines follow what is written in the chat of the same folder, and
    /// wait there.
    #[test]
    fn lines_go_after_the_draft_of_the_chat_beside_them() {
        let folder = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let chat = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("open"));
        write(&mut app, chat, "First this.");
        let diff = diff_of(&mut app, folder.path());
        drop(app.ask_about_lines(diff, QUOTE.into()));
        assert_eq!(
            draft(&app, chat).trim_end(),
            format!("First this.\n\n{}", QUOTE.trim_end())
        );
        assert!(
            chat_runtime(&app, chat).commands.is_idle(),
            "nothing is sent"
        );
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
        assert_eq!(
            draft(&app, chat).trim_end(),
            format!("Not sent yet.\n\n{}", QUOTE.trim_end())
        );
        drop(app.handle_chat_ui(Action::ComposerUndo(target, false)));
        assert_eq!(draft(&app, chat).trim_end(), "Not sent yet.");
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
