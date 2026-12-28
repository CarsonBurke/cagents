//! Asking an agent about lines selected in a comparison: they go in a chat's
//! message box, for the person to write the question and send it.
use super::*;
use crate::{
    chat::quotation::Quoted,
    repository_widget::{AskedLines, OpenedFrom},
    work::show::Subject,
};

/// Says that the chat for what the person asked about on `card` is being found.
pub(super) fn finding_chat(card: CardId, asked: Quoted) -> TransientNotice {
    TransientNotice::progress(
        Raised::Asked,
        NoticeKey::AskedLines(card),
        match asked {
            Quoted::Lines => "Finding the chat that worked on these lines…",
            Quoted::Discussion | Quoted::Checks => {
                "Finding the chat that worked on this pull request…"
            }
        },
    )
}

/// Takes `quote` off those that wait for their chat to be found.
pub(super) fn take_asked(asking: &mut Vec<AskedLines>, quote: &str) -> Option<AskedLines> {
    let index = asking.iter().position(|asked| asked.quote == quote)?;
    Some(asking.remove(index))
}

impl Cagents {
    /// Puts `quote`, the lines selected in the comparison `card` shows, with
    /// whatever is written in the chat that reported the change it was opened
    /// from, folded above the words. Opened any other way, looks up off the UI
    /// thread whose work the worktree is, for
    /// [`Self::put_diff_lines_in_agents_chat`]. A pull request's go to whose
    /// work it is, see [`Self::put_lines_in_agents_chat`]. Nothing is sent.
    pub(in crate::app) fn ask_about_lines(&mut self, card: CardId, quote: String) -> Task<Message> {
        if matches!(self.cards.get(&card), Some(CardRuntime::PullRequests(_))) {
            return self.ask_agent_about_quote(card, quote);
        }
        let Some(directory) = self
            .card_state(card)
            .and_then(worktree_ui::card_directory)
            .map(Path::to_owned)
        else {
            return Task::none();
        };
        let from = self.comparison_opener(card);
        let reported = from.is_some_and(|from| from.reported);
        let opener = from.and_then(|from| self.find_open_chat(from.chat));
        let to = opener
            .as_ref()
            .map(|(chat, _)| *chat)
            .or_else(|| self.chat_beside(card, &directory));
        // The daemon asked is the primary's, and a chat has to be open here
        // for its work to matter.
        let named = directory
            .to_str()
            .filter(|_| !reported || opener.is_none())
            .filter(|_| self.card_elsewhere_device(card).is_none())
            .filter(|_| self.open_chats().any(|(chat, _)| Some(chat) != to))
            .map(|worktree| Subject::Card(worktree.to_owned()));
        let Some(worktree) = named else {
            return match opener {
                Some((chat, session)) => self.quote_in_open_chat(chat, &session, quote, None),
                None => self.quote_beside(card, to, directory, quote),
            };
        };
        let focused = self.workspace.focused();
        let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) else {
            return Task::none();
        };
        // Asked again before that is known, they still go there once.
        if runtime
            .asking_about
            .iter()
            .any(|asked| asked.quote == quote)
        {
            return Task::none();
        }
        runtime.asking_about.push(AskedLines {
            quote: quote.clone(),
            file: runtime.selected_path().map(Path::to_owned),
            opener: opener.map(|(chat, _)| chat),
        });
        self.status = Some(finding_chat(card, Quoted::Lines));
        let workers = ask_about_pull_request::workers_on(worktree);
        cosmic::task::future(async move {
            Message::DiffLinesAsked {
                card,
                focused,
                quote,
                worktree: directory,
                workers: workers.await,
            }
        })
    }

    /// Puts `quote`, lines of a comparison in `worktree` selected on `card`,
    /// in the first chat of `workers` that is open, wherever it was started,
    /// or else in the one the comparison was opened from, in the one
    /// [`Self::chat_beside`] `card`, or in a new one. Whoever went to another
    /// pane since is not taken from it, and whoever went on to another file
    /// there keeps reading it. A notice says where they went when none of
    /// `workers` is open. Nothing is sent.
    pub(in crate::app) fn put_diff_lines_in_agents_chat(
        &mut self,
        card: CardId,
        focused: Option<CardId>,
        quote: String,
        worktree: PathBuf,
        workers: &[TerminalId],
    ) -> Task<Message> {
        let (mut still_there, mut read_on, mut waiting) = (false, false, false);
        let mut opener = None;
        if let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) {
            still_there = runtime.descriptor.worktree == worktree;
            if let Some(asked) = take_asked(&mut runtime.asking_about, &quote) {
                read_on = asked.file.as_deref() != runtime.selected_path();
                opener = asked.opener;
            }
            waiting = !runtime.asking_about.is_empty();
        }
        if !waiting {
            self.resolve_notice(NoticeKey::AskedLines(card));
        }
        let worker = self.open_chat_of(workers);
        let found = worker.is_some();
        let known = worker.or_else(|| self.find_open_chat(opener?));
        let to = known
            .as_ref()
            .map(|(chat, _)| *chat)
            .or_else(|| self.chat_beside(card, &worktree));
        if !still_there || self.went_on(focused, to) {
            let folder = worktree.file_name().map_or_else(
                || worktree.display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            );
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                format!(
                    "You left the changes in {folder} before the lines were added to a chat. Select them there to ask again."
                ),
            ));
            return Task::none();
        }
        if let Some(chat) = to.filter(|_| read_on) {
            return self.quote_out_of_the_way(card, chat, quote);
        }
        let Some((chat, session)) = known else {
            return self.quote_beside(card, to, worktree, quote);
        };
        self.quote_in_open_chat(chat, &session, quote, (!found).then_some(card))
    }

    /// Whether the person who asked about lines while the keyboard was in
    /// `focused` has gone to another pane since, other than the chat `to`
    /// that the lines go to.
    pub(super) fn went_on(&self, focused: Option<CardId>, to: Option<CardId>) -> bool {
        let now = self.workspace.focused();
        now != focused && (now.is_none() || now != to)
    }

    /// What the comparison `card` shows was opened from, if from a chat.
    fn comparison_opener(&self, card: CardId) -> Option<&OpenedFrom> {
        let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card) else {
            return None;
        };
        runtime
            .opened_from
            .as_ref()
            .filter(|from| runtime.selected_path() == Some(from.file.as_path()))
    }

    /// `card`, if it is a chat open in this window that can take a message.
    pub(super) fn find_open_chat(&self, card: CardId) -> Option<(CardId, chat::Session)> {
        self.open_chats()
            .find(|(chat, _)| *chat == card)
            .map(|(chat, session)| (chat, session.clone()))
    }

    /// The first chat of `workers` that is open in this window and can take a
    /// message.
    pub(super) fn open_chat_of(&self, workers: &[TerminalId]) -> Option<(CardId, chat::Session)> {
        workers
            .iter()
            .find_map(|worker| self.open_chats().find(|(_, session)| session.id == *worker))
            .map(|(chat, session)| (chat, session.clone()))
    }

    /// The chats open in this window that can take a message.
    pub(super) fn open_chats(&self) -> impl Iterator<Item = (CardId, &chat::Session)> {
        self.durable
            .cards
            .iter()
            .filter_map(move |card| match &card.kind {
                CardKind::Chat(session)
                    if card.existence.is_open() && self.takes_messages(card.id) =>
                {
                    Some((card.id, session))
                }
                _ => None,
            })
    }

    /// Puts `quote` in the open `chat`, going to where its pane is when that
    /// is not among those on screen. Whoever asked on `unsure` is told which
    /// chat it is, as it isn't known to have worked on this.
    pub(super) fn quote_in_open_chat(
        &mut self,
        chat: CardId,
        session: &chat::Session,
        quote: String,
        unsure: Option<CardId>,
    ) -> Task<Message> {
        let mut shown = Task::none();
        if self.workspace.card(chat).is_none() {
            let (revealed, reveal) = self.reveal_conversation_card(chat, session);
            if !revealed {
                self.report_conversation_scope_refusal();
                return reveal;
            }
            shown = reveal;
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&chat) else {
            return shown;
        };
        let target = runtime.target;
        let quoted = self.quote_in_chat(target, quote.clone());
        if let Some(card) = unsure {
            self.say_where_quoted(card, chat, &quote, self.pane_name(chat));
        }
        Task::batch([shown, quoted])
    }

    /// Puts `quote` from `card` in `chat`, or else in a new one in
    /// `directory`, and says which: neither is known to have worked on it.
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
            let (chat, opened) = self.draft_new_chat_at(directory, &quote);
            if let Some(chat) = chat {
                self.say_where_quoted(card, chat, &quote, "a new chat".to_owned());
            }
            return opened;
        };
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&chat) else {
            return Task::none();
        };
        let target = runtime.target;
        let quoted = self.quote_in_chat(target, quote.clone());
        self.say_where_quoted(card, chat, &quote, self.pane_name(chat));
        quoted
    }

    /// Says that `quote`, asked about on `card`, is in the message box of
    /// `chat`, called `name`, once it is. While `card` waits for the chat of
    /// another quote, the notice about that stays instead.
    pub(super) fn say_where_quoted(
        &mut self,
        card: CardId,
        chat: CardId,
        quote: &str,
        name: String,
    ) {
        let waiting = match self.cards.get(&card) {
            Some(CardRuntime::PullRequests(pane)) => !pane.asking_about.is_empty(),
            Some(CardRuntime::Repository(runtime)) => !runtime.asking_about.is_empty(),
            _ => false,
        };
        if waiting {
            return;
        }
        // An automation run's chat takes them only once it has opened.
        let arrived = matches!(
            self.cards.get(&chat),
            Some(CardRuntime::Chat(runtime))
                if runtime.composer.text().contains(quote.trim_end())
        );
        if !arrived {
            return;
        }
        let what = match Quoted::in_quote(quote) {
            Quoted::Lines => "The lines are",
            Quoted::Discussion => "The discussion is",
            Quoted::Checks => "The failed checks are",
        };
        // The next quote asked about there replaces it.
        self.status = Some(
            TransientNotice::success(
                Raised::Asked,
                format!("{what} in the message box of {name}."),
            )
            .with_key(NoticeKey::AskedLines(card)),
        );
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

    /// Puts `quote` in the message box of `chat` for someone who has gone on
    /// reading `card`: the keyboard and the panes stay as they are, and a notice
    /// says where it went.
    pub(super) fn quote_out_of_the_way(
        &mut self,
        card: CardId,
        chat: CardId,
        quote: String,
    ) -> Task<Message> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&chat) else {
            return Task::none();
        };
        let target = runtime.target;
        let quoted = self.handle_chat_ui(Action::Quote(target, quote.clone()));
        self.persist();
        self.say_where_quoted(card, chat, &quote, self.pane_name(chat));
        quoted
    }

    /// [`Action::Quote`].
    pub(super) fn quote_in_draft(&mut self, target: Target, quote: &str) {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return;
        };
        // A sent message shown again isn't what they were writing.
        runtime.restore_unsent_after_recall();
        if !runtime.change_quotes(|composer| composer.quote(quote)) {
            // What doesn't fold reads as the text it is.
            let text = format!("{quote}{}", runtime.composer.text());
            runtime.insert_in_draft(
                text_editor::Content::with_text(&text),
                0,
                attachment_draft::Side::After,
            );
        }
    }

    /// [`Action::QuoteWords`]: after what is written so far, as Markdown has
    /// it, with the cursor under it for what they say about it.
    pub(super) fn quote_words_in_draft(&mut self, target: Target, words: &str) -> Task<Message> {
        let Some(quoted) = chat::quotation::words(words) else {
            return Task::none();
        };
        if self.chat_composer_read_only(target.card) {
            self.say_in_chat(
                target.card,
                "This chat takes no message for now, so nothing was quoted.",
            );
            return Task::none();
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        // A sent message shown again isn't what they were writing.
        runtime.restore_unsent_after_recall();
        let written = runtime.composer.words();
        let written = written.trim_end_matches([' ', '\t']);
        let apart = if written.trim().is_empty() || written.ends_with("\n\n") {
            ""
        } else if written.ends_with('\n') {
            "\n"
        } else {
            "\n\n"
        };
        runtime.composer_action(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
        let pasted = text_editor::Edit::Paste(Arc::new(format!("{apart}{quoted}\n\n")));
        let pasted =
            self.handle_chat_ui(Action::Composer(target, text_editor::Action::Edit(pasted)));
        self.persist();
        // The words are read off the UI thread, so a dialog may have opened
        // since they were asked for, and it keeps the keyboard.
        if !self.card_holds_keyboard(target.card) {
            return pasted;
        }
        Task::batch([
            pasted,
            iced::widget::operation::focus(card_control_id(target.card, "chat-composer"))
                .map(cosmic::Action::App),
        ])
    }

    /// The chat used last among the panes beside `card` that works in
    /// `directory` and can take a message.
    pub(super) fn chat_beside(&self, card: CardId, directory: &Path) -> Option<CardId> {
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
        if self.chat_awaiting_admission(card)
            || (self.chat_start_pending(card)
                && !self.chat_opens_to_page(card)
                && !(self.start_keeps_draft(card) && !self.chat_composer_read_only(card)))
        {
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

    /// Words quoted from the conversation go after what is written, which is
    /// written on from under them.
    #[test]
    fn quoted_words_follow_what_is_written() {
        let folder = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let chat = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("open"));
        let target = chat_runtime(&app, chat).target;
        drop(app.handle_chat_ui(Action::QuoteWords(target, "One.\n\nTwo.\n".into())));
        assert_eq!(draft(&app, chat).trim_end(), "> One.\n>\n> Two.");
        // What they write next is under it, and so is the next quotation.
        write(&mut app, chat, "First this.");
        let both = "> One.\n>\n> Two.\n\nFirst this.\n\n> One.";
        drop(app.handle_chat_ui(Action::QuoteWords(target, "One.".into())));
        assert_eq!(draft(&app, chat).trim_end(), both);
        drop(app.handle_chat_ui(Action::QuoteWords(target, "\n".into())));
        assert_eq!(draft(&app, chat).trim_end(), both);
        assert!(
            chat_runtime(&app, chat).commands.is_idle(),
            "nothing is sent"
        );
        // A message box that can't be written in isn't quoted into either.
        app.chat_ui.phases.insert(
            chat,
            crate::app::chat_ui::Phase::Closing {
                target,
                restart: None,
            },
        );
        drop(app.handle_chat_ui(Action::QuoteWords(target, "Two.".into())));
        assert_eq!(draft(&app, chat).trim_end(), both);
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

    fn session(app: &Cagents, chat: CardId) -> TerminalId {
        chat_runtime(app, chat).session.id
    }

    fn asking_about(app: &Cagents, diff: CardId) -> Vec<&str> {
        let runtime = crate::app::tests::repository_runtime(app, diff);
        let asked = runtime.asking_about.iter();
        asked.map(|asked| asked.quote.as_str()).collect()
    }

    /// Whoever worked in the worktree has the lines, wherever it was started
    /// and whichever chat beside the comparison was used last.
    #[test]
    fn lines_go_to_the_chat_that_worked_in_their_worktree() {
        let (folder, runtime) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let nested = folder.path().join(".worktrees/x");
        std::fs::create_dir_all(&nested).unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.worktree_protections
            .use_fixture_runtime(runtime.path().to_owned());
        app.known_worktree_roots
            .extend([folder.path().to_owned(), nested.clone()]);
        let writer = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("writer"));
        write(&mut app, writer, "First this.");
        let beside = live_chat_in(&mut app, Provider::Claude, &nested, Some("beside"));
        let diff = diff_of(&mut app, &nested);
        assert_eq!(app.chat_beside(diff, &nested), Some(beside));

        // With no one known to have worked there, the folder decides.
        let other = QUOTE.replace("retry", "other");
        drop(app.put_diff_lines_in_agents_chat(
            diff,
            Some(diff),
            other.clone(),
            nested.clone(),
            &[TerminalId::new()],
        ));
        assert_eq!(draft(&app, beside).trim_end(), other.trim_end());
        assert_eq!(draft(&app, writer).trim_end(), "First this.");
        let said = |app: &Cagents| app.status.as_ref().map(|notice| notice.message.clone());
        assert!(
            said(&app).is_some_and(|said| said.starts_with("The lines are in")),
            "it isn't theirs for sure, so it is said"
        );

        app.status = None;
        let workers = [TerminalId::new(), session(&app, writer)];
        drop(app.put_diff_lines_in_agents_chat(diff, Some(diff), QUOTE.into(), nested, &workers));
        assert_eq!(
            draft(&app, writer).trim_end(),
            format!("{QUOTE}First this.")
        );
        assert!(said(&app).is_none_or(|said| !said.starts_with("The lines are in")));
        assert!(
            chat_runtime(&app, writer).commands.is_idle(),
            "nothing is sent"
        );
        assert_eq!(draft(&app, beside).trim_end(), other.trim_end());
    }

    /// Until it is known whose work they are, the same lines are on their way
    /// once and others wait beside them. Each answer takes only its own.
    #[test]
    fn lines_asked_about_together_stay_apart() {
        let (folder, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let writer = live_chat_in(&mut app, Provider::Claude, other.path(), Some("writer"));
        let diff = diff_of(&mut app, folder.path());
        let second = QUOTE.replace("retry", "other");
        for quote in [QUOTE, QUOTE, second.as_str()] {
            drop(app.ask_about_lines(diff, quote.into()));
        }
        assert_eq!(asking_about(&app, diff), [QUOTE, second.as_str()]);
        let finding = NoticeKey::AskedLines(diff);
        assert!(app.notice_stands(finding.clone()), "the wait is said");
        assert_eq!(draft(&app, writer).trim(), "");
        assert_eq!(app.workspace.focused(), Some(diff));

        let workers = [session(&app, writer)];
        let worktree = folder.path().to_owned();
        drop(app.put_diff_lines_in_agents_chat(
            diff,
            Some(diff),
            QUOTE.into(),
            worktree.clone(),
            &workers,
        ));
        assert_eq!(asking_about(&app, diff), [second.as_str()]);
        assert!(app.notice_stands(finding.clone()), "the others still wait");
        assert_eq!(draft(&app, writer).trim_end(), QUOTE.trim_end());

        // The first answer took the person to the chat, where the second
        // still follows.
        app.workspace.focus(writer).unwrap();
        drop(app.put_diff_lines_in_agents_chat(diff, Some(diff), second, worktree, &workers));
        assert!(asking_about(&app, diff).is_empty());
        assert!(!app.notice_stands(finding));
        assert_eq!(chat_runtime(&app, writer).composer.quotes().len(), 2);
    }

    /// Whoever has gone on to the next file while the chat was being found
    /// keeps reading it, and is told where the lines went.
    #[test]
    fn lines_asked_about_before_going_on_leave_the_reader_where_they_are() {
        let (folder, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let writer = live_chat_in(&mut app, Provider::Claude, other.path(), Some("writer"));
        let diff = diff_of(&mut app, folder.path());
        drop(app.ask_about_lines(diff, QUOTE.into()));
        let runtime = crate::app::tests::repository_runtime_mut(&mut app, diff);
        // The pane showed another file when they were asked about.
        runtime.asking_about[0].file = Some("src/retry.rs".into());
        let workers = [session(&app, writer)];
        let worktree = folder.path().to_owned();
        let task =
            app.put_diff_lines_in_agents_chat(diff, Some(diff), QUOTE.into(), worktree, &workers);
        let executor = crate::app::tests::current_thread_runtime();
        let _entered = executor.enter();
        let after = crate::app::tests::ready_app_messages(task);
        assert!(
            !after
                .iter()
                .any(|message| matches!(message, Message::FocusCard(_))),
            "nothing takes the keyboard"
        );
        assert_eq!(app.workspace.focused(), Some(diff));
        assert_eq!(draft(&app, writer).trim_end(), QUOTE.trim_end());
        let said = app.status.as_ref().expect("it says where they went");
        assert!(said.message.starts_with("The lines are in"));
    }

    #[test]
    fn lines_go_nowhere_once_the_person_left_their_comparison() {
        let (folder, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let writer = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("writer"));
        let elsewhere = live_chat_in(&mut app, Provider::Claude, other.path(), Some("other"));
        let diff = diff_of(&mut app, folder.path());
        drop(app.ask_about_lines(diff, QUOTE.into()));
        assert_eq!(asking_about(&app, diff), [QUOTE]);
        app.workspace.focus(elsewhere).unwrap();
        let workers = [session(&app, writer)];
        drop(app.put_diff_lines_in_agents_chat(
            diff,
            Some(diff),
            QUOTE.into(),
            folder.path().to_owned(),
            &workers,
        ));
        assert_eq!(app.workspace.focused(), Some(elsewhere));
        assert_eq!(draft(&app, writer).trim(), "");
        assert_eq!(draft(&app, elsewhere).trim(), "");
        assert!(
            app.status
                .as_ref()
                .is_some_and(|notice| notice.message.contains("You left the changes in"))
        );
        assert!(
            asking_about(&app, diff).is_empty(),
            "they can be asked about again"
        );
    }

    /// A chat in another folder has other files, so unless it is known to
    /// have worked on these the lines begin a new one.
    #[test]
    fn lines_begin_a_new_chat_when_none_beside_them_has_their_files() {
        let (folder, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let chat = live_chat_in(&mut app, Provider::Claude, other.path(), Some("other"));
        let diff = diff_of(&mut app, folder.path());
        drop(app.put_diff_lines_in_agents_chat(
            diff,
            Some(diff),
            QUOTE.into(),
            folder.path().to_owned(),
            &[],
        ));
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
