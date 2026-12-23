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
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&chat) {
            let mut text = runtime.composer.text();
            text.truncate(text.trim_end().len());
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(&quote);
            let mut composer = text_editor::Content::with_text(&text);
            composer.perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
            runtime.replace_edited_draft(composer);
            self.persist();
        }
        cosmic::task::message(Message::FocusCard(chat))
    }

    /// The chat used last among the panes beside `card` that works in
    /// `directory`. A pull request's lines are asked about in any of them:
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
            .filter(|pane| matches!(self.cards.get(pane), Some(CardRuntime::Chat(_))))
            .filter(|pane| self.card_elsewhere_device(*pane) == device)
            .filter(|pane| {
                pull_request
                    || self
                        .card_state(*pane)
                        .and_then(worktree_ui::card_directory)
                        .is_some_and(|folder| folder.starts_with(directory))
            })
            .min_by_key(|pane| {
                recent
                    .iter()
                    .position(|used| used == pane)
                    .unwrap_or(usize::MAX)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{chat_runtime, live_chat_in, write};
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
}
