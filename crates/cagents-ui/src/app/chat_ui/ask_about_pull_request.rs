//! Asking an agent about the pull request a page shows: what the person wrote
//! goes in the message box of the chat that worked on it, or of a new one,
//! beneath the pull request's address. They send it from there.
use super::*;
use crate::{
    app::{
        request_failure::Activity,
        work_ui::transport::{Context, Purpose},
    },
    pull_request_review::{Action as ReviewAction, AgentAsk, Quoted, ReviewTarget, discussion_ui},
    repository_widget::AskedLines,
    work::show::{Asked, Subject},
};

/// How long a question waits to hear whose work it is about before it goes
/// where it would with no one known.
const LOOKUP: Duration = Duration::from_secs(3);

impl Cagents {
    /// Looks up, off the UI thread, whose work the pull request is, for
    /// [`Self::put_in_agents_chat`].
    pub(in crate::app) fn ask_agent_about(&self, card: CardId, ask: AgentAsk) -> Task<Message> {
        let workers = workers_on(pull_request(&ask.target));
        cosmic::task::future(async move {
            Message::AgentAsked {
                card,
                ask: Box::new(ask),
                workers: workers.await,
            }
        })
    }

    /// The same for `quote`, of lines, a discussion or the failed checks of the
    /// pull request on `card`, for [`Self::put_lines_in_agents_chat`]. Asked
    /// again before that is known, it still goes there once.
    pub(in crate::app) fn ask_agent_about_quote(
        &mut self,
        card: CardId,
        quote: String,
    ) -> Task<Message> {
        let focused = self.workspace.focused();
        let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) else {
            return Task::none();
        };
        let Some(target) = pane.review.target().cloned() else {
            return Task::none();
        };
        if pane.asking_about.iter().any(|asked| asked.quote == quote) {
            return Task::none();
        }
        let asked = Quoted::in_quote(&quote);
        pane.asking_about.push(AskedLines {
            quote: quote.clone(),
            file: pane.runtime.selected_path().map(Path::to_owned),
            opener: None,
        });
        self.status = Some(ask_about_lines::finding_chat(card, asked));
        let workers = workers_on(pull_request(&target));
        cosmic::task::future(async move {
            Message::LinesAsked {
                card,
                focused,
                quote,
                target: Box::new(target),
                workers: workers.await,
            }
        })
    }

    /// Puts `quote` in the chat [`Self::chat_working_on`] the pull request.
    /// With none, lines go in the chat beside `card` in the checkout it is
    /// read from, and a discussion or checks only in one there that already
    /// quotes the pull request or in the one [`Self::asked_in`]. Either goes
    /// in a new one otherwise, and a notice says which. Whoever went to
    /// another pane since is not taken from it, and whoever went on to another
    /// file there keeps reading it. Nothing is sent.
    pub(in crate::app) fn put_lines_in_agents_chat(
        &mut self,
        card: CardId,
        focused: Option<CardId>,
        quote: String,
        target: ReviewTarget,
        workers: &[TerminalId],
    ) -> Task<Message> {
        let (mut still_there, mut read_on, mut waiting) = (false, false, false);
        if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) {
            read_on = ask_about_lines::take_asked(&mut pane.asking_about, &quote)
                .is_some_and(|asked| asked.file.as_deref() != pane.runtime.selected_path());
            waiting = !pane.asking_about.is_empty();
            still_there = pane.review.target().is_some_and(|shown| {
                shown.repository == target.repository
                    && shown.pull_request.number == target.pull_request.number
            });
        }
        if !waiting {
            self.resolve_notice(NoticeKey::AskedLines(card));
        }
        let mut known = self.chat_working_on(&target, workers);
        let found = known.is_some();
        let lines = Quoted::in_quote(&quote) == Quoted::Lines;
        let mut to = known.as_ref().map(|(chat, _)| *chat).or_else(|| {
            let number = Some(target.pull_request.number);
            self.chat_beside_where(card, &target.worktree, |chat| {
                let mut quotes = chat.composer.quotes().iter();
                lines || quotes.any(|quote| quote.pull_request() == number)
            })
        });
        if to.is_none() && !lines {
            known = self.asked_in(card, &target);
            to = known.as_ref().map(|(chat, _)| *chat);
        }
        if !still_there || self.went_on(focused, to) {
            let (what, again) = match Quoted::in_quote(&quote) {
                Quoted::Lines => ("lines were", "Select them there to ask again."),
                Quoted::Discussion => ("discussion was", "Ask again there."),
                Quoted::Checks => ("failed checks were", "Ask again there."),
            };
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                format!(
                    "You left pull request #{} before its {what} added to a chat. {again}",
                    target.pull_request.number
                ),
            ));
            return Task::none();
        }
        // The chat beside the page takes lines whatever it is about.
        if let Some(chat) = to.filter(|_| !lines) {
            self.remember_asked_in(card, chat);
        }
        if let Some(chat) = to.filter(|_| read_on) {
            return self.quote_out_of_the_way(chat, quote);
        }
        let Some((chat, session)) = known else {
            return self.quote_beside(card, to, target.worktree, quote);
        };
        let quoted = self.quote_in_open_chat(chat, &session, quote.clone());
        if !found {
            self.say_where_quoted(chat, &quote, self.pane_name(chat));
        }
        quoted
    }

    /// The chat that last took a discussion or the failed checks of the pull
    /// request from the page `card`, or was begun for its lines, whether or not
    /// they were sent since, if it is still open in the same project.
    fn asked_in(&self, card: CardId, target: &ReviewTarget) -> Option<(CardId, chat::Session)> {
        let Some(CardRuntime::PullRequests(pane)) = self.cards.get(&card) else {
            return None;
        };
        let chat = *pane.asked_in.get(&target.pull_request.number)?;
        if self.card_elsewhere_device(chat) != self.card_elsewhere_device(card) {
            return None;
        }
        let (chat, session) = self.find_open_chat(chat)?;
        // It may have moved to a worktree of its own when it started.
        let folder = &session.launch.recipe.working_directory;
        let project = self.worktree_paths.project_of(folder);
        let same = *folder == target.worktree
            || project.is_some() && project == self.worktree_paths.project_of(&target.worktree);
        same.then_some((chat, session))
    }

    /// Notes, for [`Self::asked_in`], that `chat` took a discussion or the
    /// failed checks from `card`, or was begun for lines of it, if that is a
    /// pull request's page.
    pub(super) fn remember_asked_in(&mut self, card: CardId, chat: CardId) {
        let cards = &self.durable.cards;
        if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card)
            && let Some(shown) = pane.review.target()
        {
            let number = shown.pull_request.number;
            pane.asked_in.retain(|_, held| {
                cards
                    .iter()
                    .any(|card| card.id == *held && card.existence.is_open())
            });
            pane.asked_in.insert(number, chat);
        }
    }

    /// The first chat of `workers` that is open in this window and can take a
    /// message, or else one that works on the pull request's branch.
    fn chat_working_on(
        &self,
        target: &ReviewTarget,
        workers: &[TerminalId],
    ) -> Option<(CardId, chat::Session)> {
        // One it has no record of may have the branch checked out.
        self.open_chat_of(workers).or_else(|| {
            let now = crate::live_read::now_ms();
            self.open_chats()
                .filter_map(|(chat, session)| {
                    let relation = self.pull_request_memory.works_on(
                        session.id,
                        &target.repository,
                        target.pull_request.number,
                        now,
                    )?;
                    Some((relation, chat, session))
                })
                .min_by_key(|(relation, ..)| *relation)
                .map(|(_, chat, session)| (chat, session.clone()))
        })
    }

    /// Puts `ask` in the chat [`Self::chat_working_on`] the pull request, or
    /// else in a new one, unless the page has gone on to something else since.
    /// The page keeps it if the person went to another pane meanwhile. Nothing
    /// is sent.
    pub(in crate::app) fn put_in_agents_chat(
        &mut self,
        card: CardId,
        ask: AgentAsk,
        workers: &[TerminalId],
    ) -> Task<Message> {
        let waits = matches!(
            self.cards.get(&card),
            Some(CardRuntime::PullRequests(pane)) if pane.review.is_asking(&ask.target)
        );
        if !waits {
            return Task::none();
        }
        if self.workspace.focused() != Some(card) {
            let kept = discussion_ui::Action::HandedOver(None);
            return self.apply_pull_request_review(card, ReviewAction::Discussion(kept));
        }
        let AgentAsk { target, text } = ask;
        let about = target
            .repository
            .pull_request_url(target.pull_request.number);
        let message = format!("{about}\n\n{text}");
        let chat = self.chat_working_on(&target, workers);
        let (handed, shown) = match chat {
            Some((chat, session)) => {
                let (revealed, shown) = self.reveal_conversation_card(chat, &session);
                if revealed {
                    self.add_to_draft(chat, &message);
                } else {
                    self.report_conversation_scope_refusal();
                }
                (revealed, shown)
            }
            None => {
                let (chat, opened) = self.draft_new_chat_at(target.worktree, &message);
                (chat.is_some(), opened)
            }
        };
        let answered = discussion_ui::Action::HandedOver(handed.then_some(text));
        let answered = self.apply_pull_request_review(card, ReviewAction::Discussion(answered));
        Task::batch([answered, shown])
    }

    /// Writes `text` after whatever is written in the chat `card`.
    pub(super) fn add_to_draft(&mut self, card: CardId, text: &str) {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return;
        };
        // A sent message shown again isn't what they were writing.
        runtime.restore_unsent_after_recall();
        let written = runtime.composer.text();
        let mut composer = match written.trim_end() {
            "" => text_editor::Content::with_text(text),
            written => text_editor::Content::with_text(&format!("{written}\n\n{text}")),
        };
        composer.perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
        // What was written about a plan that waits still is.
        let plan = (!written.trim().is_empty()).then_some(runtime.draft_plan);
        runtime.insert_in_draft(
            composer,
            written.trim_end().len(),
            attachment_draft::Side::Before,
        );
        if let Some(plan) = plan {
            runtime.draft_plan = plan;
        }
        self.persist();
    }
}

fn pull_request(target: &ReviewTarget) -> Subject {
    Subject::PullRequest {
        repository: Some(target.repository.clone()),
        number: target.pull_request.number,
    }
}

/// [`workers`] on `subject`, or none if that isn't known soon.
pub(super) fn workers_on(subject: Subject) -> impl Future<Output = Vec<TerminalId>> + Send {
    let context = Context::capture();
    let asked = Asked {
        scope: crate::work::Scope::All,
        subject,
    };
    async move {
        let lookup = tokio::task::spawn_blocking(move || workers(&context, asked));
        tokio::time::timeout(LOOKUP, lookup)
            .await
            .map_err(|elapsed| elapsed.to_string())
            .and_then(|joined| joined.unwrap_or_else(|error| Err(error.to_string())))
            .unwrap_or_else(|error| {
                // Another chat can answer just as well.
                tracing::debug!(%error, "could not look up whose work a question is about");
                Vec::new()
            })
    }
}

/// The sessions that made the changes asked about and still remember them,
/// the one that has the work now first.
fn workers(context: &Context, asked: Asked) -> Result<Vec<TerminalId>, String> {
    // With no daemon running there is no agent to ask either.
    let mut client = context.connect_for(false, Purpose::Read, Activity::ViewWork)?;
    let shown = client
        .work_show(context.authority(), asked, LOOKUP)
        .map_err(|error| error.to_string())?
        .unwrap_or_default();
    Ok(shown
        .holder
        .into_iter()
        // One that only reviewed or merged it knows less than its maker.
        .chain(
            shown
                .others
                .into_iter()
                .filter(|worker| worker.relation.holds()),
        )
        .filter(|worker| !worker.moved_on)
        .map(|worker| worker.session)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::super::tests::{chat_runtime, chat_runtime_mut, live_chat_in, write};
    use super::*;
    use crate::app::tests::{pull_request_test_app, task_focuses};
    use crate::pull_request_review::test_support as review;
    use crate::work::{
        ConversationPullRequest, ConversationPullRequests, Relation, TranscriptCoverage,
    };
    use cosmic::iced::keyboard;

    const ABOUT: &str = "https://github.com/o/r/pull/7";

    /// An app whose page of pull request 7 has just been asked to put `text`
    /// before an agent, with that page and what it asked.
    fn asking(text: &str) -> (Cagents, CardId, AgentAsk) {
        let (mut app, _) = pull_request_test_app(&[7]);
        let (card, opened) = app.add_pull_requests_card("/repo".into());
        drop(opened);
        drop(app.apply_pull_request_review(card, ReviewAction::Select(7)));
        let mut loaded = review::loaded(Vec::new(), Vec::new());
        loaded.pull_request = review::pull_request(7);
        loaded.range.number = 7;
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&card) else {
            panic!("a pull request pane");
        };
        review::finish_load(&mut pane.review, loaded);
        press(
            &mut app,
            card,
            discussion_ui::Action::CommentBox(text_editor::Action::Edit(text_editor::Edit::Paste(
                Arc::new(text.to_owned()),
            ))),
        );
        press(&mut app, card, discussion_ui::Action::AskAgent);
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get(&card) else {
            panic!("a pull request pane");
        };
        let ask = AgentAsk {
            target: pane.review.target().expect("it is open").clone(),
            text: text.to_owned(),
        };
        (app, card, ask)
    }

    fn press(app: &mut Cagents, card: CardId, action: discussion_ui::Action) {
        drop(app.apply_pull_request_review(card, ReviewAction::Discussion(action)));
    }

    /// Reading a description and answering it takes no press in between.
    #[test]
    fn what_is_typed_on_a_description_goes_into_its_comment() {
        let (mut app, card, _) = asking("Why");
        drop(app.workspace.focus(card));
        press(
            &mut app,
            card,
            discussion_ui::Action::HandedOver(Some("Why".to_owned())),
        );
        let key = |text: &str, modifiers| keyboard::Event::KeyPressed {
            key: keyboard::Key::Character(text.into()),
            modified_key: keyboard::Key::Character(text.into()),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyX),
            location: keyboard::Location::Standard,
            modifiers,
            text: Some(text.into()),
            repeat: false,
        };
        let review = |app: &Cagents| match app.cards.get(&card) {
            Some(CardRuntime::PullRequests(pane)) => {
                let answer = pane.review.answer_id().cloned();
                (pane.review.answer_text(), answer)
            }
            _ => panic!("a pull request pane"),
        };
        let answer = review(&app).1.expect("the box takes text");
        assert!(
            app.type_into_answer(&key(" ", keyboard::Modifiers::empty()))
                .is_none(),
            "a space alone begins nothing"
        );
        let typed = app.type_into_answer(&key("N", keyboard::Modifiers::SHIFT));
        assert!(task_focuses(typed.expect("it is typed"), &answer).0);
        assert_eq!(review(&app).0.trim_end(), "N");
        for text in [" ", "o"] {
            drop(app.type_into_answer(&key(text, keyboard::Modifiers::empty())));
        }
        assert_eq!(review(&app).0.trim_end(), "N o", "a space in it stays");
        assert!(
            app.type_into_answer(&key("c", keyboard::Modifiers::CTRL))
                .is_none(),
            "a chord types nothing"
        );
        press(&mut app, card, discussion_ui::Action::ToggleReview);
        assert!(
            app.type_into_answer(&key("t", keyboard::Modifiers::empty()))
                .is_none(),
            "the popover has the keyboard"
        );
    }

    fn session(app: &Cagents, chat: CardId) -> TerminalId {
        chat_runtime(app, chat).session.id
    }

    /// How many chats this window has open.
    fn chats(app: &Cagents) -> usize {
        app.durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open() && matches!(card.kind, CardKind::Chat(_)))
            .count()
    }

    /// It joins what is written in the chat that made the pull request, and
    /// waits there for the person to send it.
    #[test]
    fn a_question_waits_in_the_chat_that_made_the_pull_request() {
        let (mut app, card, ask) = asking("Why two reads?");
        let (folder, runtime) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        app.worktree_protections
            .use_fixture_runtime(runtime.path().to_owned());
        let maker = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("maker"));
        let other = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("other"));
        write(&mut app, maker, "First this.");
        drop(app.workspace.focus(card));
        let workers = [
            TerminalId::new(),
            session(&app, maker),
            session(&app, other),
        ];
        drop(app.put_in_agents_chat(card, ask.clone(), &workers));

        let asked = format!("First this.\n\n{ABOUT}\n\nWhy two reads?");
        let runtime = chat_runtime(&app, maker);
        assert_eq!(runtime.composer.text().trim_end(), asked);
        assert!(runtime.commands.is_idle(), "nothing is sent");
        assert_eq!(chat_runtime(&app, other).composer.text().trim(), "");
        assert_eq!(chats(&app), 2);

        // The same press answered again puts nothing more there.
        drop(app.put_in_agents_chat(card, ask, &workers));
        let runtime = chat_runtime(&app, maker);
        assert_eq!(runtime.composer.text().trim_end(), asked);
    }

    /// The daemon records who wrote a pull request; this window also knows
    /// whose folder has its branch checked out.
    #[test]
    fn a_question_waits_in_the_chat_that_has_the_branch_checked_out() {
        let (mut app, card, ask) = asking("Why two reads?");
        let folder = tempfile::tempdir().unwrap();
        let other = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("other"));
        let maker = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("maker"));
        for (chat, current_branch) in [(other, false), (maker, true)] {
            let listed = ConversationPullRequests {
                issues: Vec::new(),
                generated_at_unix_ms: crate::live_read::now_ms(),
                repository: Some(ask.target.repository.clone()),
                pull_requests: vec![ConversationPullRequest {
                    repository: ask.target.repository.clone(),
                    number: 7,
                    relation: Relation::Mentioned,
                    by_subagent: false,
                    current_branch,
                    pull_request: None,
                    observed_at_unix_ms: None,
                    diff: None,
                    checks: Vec::new(),
                    changed_files: None,
                }],
                transcript: TranscriptCoverage::Complete,
                forge_error: None,
                worktrees: Vec::new(),
            };
            let chat = session(&app, chat);
            assert!(app.pull_request_memory.remember(chat, &listed));
        }
        drop(app.workspace.focus(card));
        drop(app.put_in_agents_chat(card, ask, &[TerminalId::new()]));

        assert_eq!(
            chat_runtime(&app, maker).composer.text().trim_end(),
            format!("{ABOUT}\n\nWhy two reads?")
        );
        assert_eq!(chat_runtime(&app, other).composer.text().trim(), "");
        assert_eq!(chats(&app), 2);
    }

    /// Only the person's words and the address go in the chat: the title and
    /// the description are someone else's.
    #[test]
    fn a_question_begins_a_new_chat_when_no_chat_made_the_pull_request() {
        let (mut app, card, ask) = asking("Why two reads?");
        let folder = tempfile::tempdir().unwrap();
        let other = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("other"));
        drop(app.workspace.focus(card));
        drop(app.put_in_agents_chat(card, ask, &[TerminalId::new()]));

        assert_eq!(chat_runtime(&app, other).composer.text().trim(), "");
        let opened = app.workspace.focused().expect("the new chat is shown");
        assert!(opened != card && opened != other);
        let runtime = chat_runtime(&app, opened);
        assert!(runtime.is_draft(), "nothing is started");
        assert_eq!(
            runtime.composer.text().trim_end(),
            format!("{ABOUT}\n\nWhy two reads?")
        );
    }

    /// Lines selected in its changes go to whoever made them, not to the chat
    /// used last, which can be about something else altogether.
    #[test]
    fn lines_of_a_pull_request_go_to_the_chat_that_made_it() {
        const LINES: &str = "About src/a.rs:6, in pull request #7:\n\n```rs\nlet a;\n```\n\n";
        let (mut app, card, ask) = asking("");
        let (folder, runtime) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        app.worktree_protections
            .use_fixture_runtime(runtime.path().to_owned());
        let maker = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("maker"));
        let other = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("other"));
        write(&mut app, maker, "First this.");
        app.workspace.focus(card).unwrap();
        let workers = [session(&app, maker)];
        let target = ask.target.clone();
        drop(app.put_lines_in_agents_chat(card, Some(card), LINES.into(), target, &workers));
        assert_eq!(
            chat_runtime(&app, maker).composer.text().trim_end(),
            format!("{LINES}First this.")
        );
        assert_eq!(chat_runtime(&app, other).composer.text().trim(), "");
        assert_eq!(chats(&app), 2);

        // More lines asked about before that took the person to the chat
        // still follow.
        app.workspace.focus(maker).unwrap();
        let more = LINES.replace(":6", ":9");
        drop(app.put_lines_in_agents_chat(card, Some(card), more, ask.target, &workers));
        let written = chat_runtime(&app, maker).composer.text();
        assert!(written.contains("a.rs:6") && written.contains("a.rs:9"));
    }

    #[test]
    fn lines_begin_a_new_chat_when_no_chat_made_the_pull_request() {
        const LINES: &str = "About src/a.rs:6, in pull request #7:\n\n```rs\nlet a;\n```\n\n";
        let (mut app, card, ask) = asking("");
        let folder = tempfile::tempdir().unwrap();
        let other = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("other"));
        app.workspace.focus(card).unwrap();
        let workers = [TerminalId::new()];
        drop(app.put_lines_in_agents_chat(card, Some(card), LINES.into(), ask.target, &workers));
        assert_eq!(chat_runtime(&app, other).composer.text().trim(), "");
        assert_eq!(chats(&app), 2);
    }

    #[test]
    fn lines_go_nowhere_once_the_person_left_their_pull_request() {
        const LINES: &str = "About src/a.rs:6, in pull request #7:\n\n```rs\nlet a;\n```\n\n";
        let (mut app, card, ask) = asking("");
        let folder = tempfile::tempdir().unwrap();
        let maker = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("maker"));
        let other = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("other"));
        let workers = [session(&app, maker)];
        app.workspace.focus(card).unwrap();
        // Pressed twice, they are on their way once.
        for _ in 0..2 {
            drop(app.ask_about_lines(card, LINES.into()));
            let Some(CardRuntime::PullRequests(pane)) = app.cards.get(&card) else {
                panic!("a pull request pane");
            };
            assert!(matches!(&pane.asking_about[..], [asked] if asked.quote == LINES));
            assert!(app.notice_stands(NoticeKey::AskedLines(card)));
        }
        drop(app.workspace.focus(other));
        drop(app.put_lines_in_agents_chat(card, Some(card), LINES.into(), ask.target, &workers));
        assert_eq!(app.workspace.focused(), Some(other));
        assert!(!app.notice_stands(NoticeKey::AskedLines(card)));
        assert_eq!(chat_runtime(&app, maker).composer.text().trim(), "");
        assert!(
            app.status
                .as_ref()
                .is_some_and(|notice| notice.message.contains("You left pull request #7"))
        );
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get(&card) else {
            panic!("a pull request pane");
        };
        assert!(
            pane.asking_about.is_empty(),
            "they can be asked about again"
        );
    }

    const THREAD: &str = "About src/a.rs:6, in a discussion on pull request #7:\n\n```text\nann wrote:\n> Why?\n```\n\n";

    /// A discussion waits folded above what is written there, and unsent.
    #[test]
    fn a_discussion_goes_to_the_chat_that_made_the_pull_request() {
        let (mut app, card, ask) = asking("");
        let (folder, runtime) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        app.worktree_protections
            .use_fixture_runtime(runtime.path().to_owned());
        let maker = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("maker"));
        let other = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("other"));
        write(&mut app, maker, "First this.");
        app.workspace.focus(card).unwrap();
        let workers = [session(&app, maker)];
        drop(app.put_lines_in_agents_chat(card, Some(card), THREAD.into(), ask.target, &workers));
        let runtime = chat_runtime(&app, maker);
        let quotes = runtime.composer.quotes();
        assert!(matches!(quotes, [quote] if quote.subject() == Quoted::Discussion));
        assert_eq!(runtime.composer.words().trim_end(), "First this.");
        assert!(runtime.commands.is_idle(), "nothing is sent");
        assert_eq!(chat_runtime(&app, other).composer.text().trim(), "");
        assert_eq!(chats(&app), 2);
    }

    #[test]
    fn failed_checks_begin_a_new_chat_when_no_chat_made_it() {
        const CHECKS: &str = "About 1 check that didn't pass, in the failed checks of pull request #7:\n\n```text\nCI / test: failed\n```\n\n";
        let (mut app, card, ask) = asking("");
        let folder = tempfile::tempdir().unwrap();
        let other = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("other"));
        app.workspace.focus(card).unwrap();
        let workers = [TerminalId::new()];
        drop(app.put_lines_in_agents_chat(card, Some(card), CHECKS.into(), ask.target, &workers));
        assert_eq!(chat_runtime(&app, other).composer.text().trim(), "");
        assert_eq!(chats(&app), 2);
        let opened = app
            .durable
            .cards
            .iter()
            .find(|card| matches!(card.kind, CardKind::Chat(_)) && card.id != other)
            .expect("a new chat")
            .id;
        let runtime = chat_runtime(&app, opened);
        assert!(runtime.is_draft(), "nothing is started");
        let quotes = runtime.composer.quotes();
        assert!(matches!(quotes, [quote] if quote.subject() == Quoted::Checks));
        assert!(
            app.status
                .as_ref()
                .is_some_and(|notice| notice.message.starts_with("The failed checks are in"))
        );
    }

    /// The chat last used in the same folder can be about anything. One that
    /// quotes the pull request already isn't.
    #[test]
    fn a_discussion_goes_beside_only_where_its_pull_request_is_quoted() {
        let (mut app, card, ask) = asking("");
        let folder = tempfile::tempdir().unwrap();
        let beside = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("beside"));
        let target = ReviewTarget {
            worktree: folder.path().to_owned(),
            ..ask.target
        };
        assert_eq!(app.chat_beside(card, folder.path()), Some(beside));
        app.workspace.focus(card).unwrap();
        let checks = "About 1 check that didn't pass, in the failed checks of pull request #7:\n\n```text\nCI / test: failed\n```\n\n";
        let to = |app: &mut Cagents, quote: &str| {
            let focused = app.workspace.focused();
            drop(app.put_lines_in_agents_chat(card, focused, quote.into(), target.clone(), &[]));
        };
        // A sent message leaves the box empty.
        let sent = |app: &mut Cagents, chat: CardId| {
            let runtime = chat_runtime_mut(app, chat);
            while runtime.change_quotes(|composer| composer.remove_quote(0)) {}
        };

        // Lines go there whatever it is about, which doesn't make it the chat
        // for the pull request.
        to(
            &mut app,
            "About src/a.rs:6, in pull request #7:\n\n```rs\nlet a;\n```\n\n",
        );
        assert_eq!(chat_runtime(&app, beside).composer.quotes().len(), 1);
        sent(&mut app, beside);
        app.workspace.focus(card).unwrap();

        let runtime = chat_runtime_mut(&mut app, beside);
        assert!(runtime.change_quotes(|composer| composer.quote(&THREAD.replace("#7", "#8"))));
        to(&mut app, THREAD);
        assert_eq!(chat_runtime(&app, beside).composer.quotes().len(), 1);
        assert_eq!(chats(&app), 2, "it began a chat of its own");

        // What follows joins it there.
        to(&mut app, checks);
        assert_eq!(chat_runtime(&app, beside).composer.quotes().len(), 1);
        assert_eq!(chats(&app), 2);
        let opened = app.workspace.focused().expect("the new chat is shown");
        assert_eq!(chat_runtime(&app, opened).composer.quotes().len(), 2);
        let said = |app: &Cagents, what: &str| {
            let notice = app.status.as_ref().expect("a notice");
            notice.message.starts_with(what)
        };
        assert!(said(&app, "The failed checks are in"));

        // Once they are sent its message box is empty, and it is still the
        // chat for the next.
        sent(&mut app, opened);
        app.workspace.focus(card).unwrap();
        to(&mut app, THREAD);
        assert_eq!(chat_runtime(&app, opened).composer.quotes().len(), 1);
        assert_eq!(chats(&app), 2);
        assert!(said(&app, "The discussion is in"));

        // Asking about another pull request on the same page meanwhile
        // doesn't lose it.
        sent(&mut app, opened);
        let eight = ReviewTarget {
            worktree: folder.path().to_owned(),
            ..review::target(8)
        };
        drop(app.apply_pull_request_review(card, ReviewAction::Open(eight.clone())));
        app.workspace.focus(card).unwrap();
        let checks = checks.replace("#7", "#8");
        drop(app.put_lines_in_agents_chat(card, Some(card), checks, eight, &[]));
        assert_eq!(chat_runtime(&app, beside).composer.quotes().len(), 2);
        drop(app.apply_pull_request_review(card, ReviewAction::Open(target.clone())));
        app.workspace.focus(card).unwrap();
        to(&mut app, THREAD);
        assert_eq!(chat_runtime(&app, opened).composer.quotes().len(), 1);
        assert_eq!(chat_runtime(&app, beside).composer.quotes().len(), 2);
        assert_eq!(chats(&app), 2);

        // Not so from another project.
        sent(&mut app, opened);
        app.workspace.focus(card).unwrap();
        let elsewhere = ReviewTarget {
            worktree: "/repo".into(),
            ..target.clone()
        };
        drop(app.put_lines_in_agents_chat(card, Some(card), THREAD.into(), elsewhere, &[]));
        assert!(chat_runtime(&app, opened).composer.quotes().is_empty());
        assert_eq!(chats(&app), 3);
    }

    #[test]
    fn a_discussion_joins_the_chat_begun_for_lines_of_its_pull_request() {
        const LINES: &str = "About src/a.rs:6, in pull request #7:\n\n```rs\nlet a;\n```\n\n";
        let (mut app, card, ask) = asking("");
        let folder = tempfile::tempdir().unwrap();
        let target = ReviewTarget {
            worktree: folder.path().to_owned(),
            ..ask.target
        };
        app.workspace.focus(card).unwrap();
        drop(app.put_lines_in_agents_chat(card, Some(card), LINES.into(), target.clone(), &[]));
        assert_eq!(chats(&app), 1);
        let begun = app.workspace.focused().expect("the new chat is shown");
        // A sent message leaves the box empty.
        let runtime = chat_runtime_mut(&mut app, begun);
        assert!(runtime.change_quotes(|composer| composer.remove_quote(0)));
        assert!(runtime.composer.quotes().is_empty());

        app.workspace.focus(card).unwrap();
        drop(app.put_lines_in_agents_chat(card, Some(card), THREAD.into(), target, &[]));
        let quotes = chat_runtime(&app, begun).composer.quotes();
        assert!(matches!(quotes, [quote] if quote.subject() == Quoted::Discussion));
        assert_eq!(chats(&app), 1);
    }

    #[test]
    fn a_discussion_goes_nowhere_once_the_person_left() {
        let (mut app, card, ask) = asking("");
        let folder = tempfile::tempdir().unwrap();
        let maker = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("maker"));
        let other = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("other"));
        let workers = [session(&app, maker)];
        app.workspace.focus(card).unwrap();
        let said = |app: &Cagents| {
            let notice = app.status.as_ref().expect("a notice");
            notice.message.to_string()
        };
        drop(app.ask_agent_about_quote(card, THREAD.into()));
        assert_eq!(
            said(&app),
            "Finding the chat that worked on this pull request…"
        );
        drop(app.workspace.focus(other));
        drop(app.put_lines_in_agents_chat(card, Some(card), THREAD.into(), ask.target, &workers));
        assert_eq!(app.workspace.focused(), Some(other));
        assert_eq!(chat_runtime(&app, maker).composer.text().trim(), "");
        assert_eq!(
            said(&app),
            "You left pull request #7 before its discussion was added to a chat. Ask again there."
        );
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get(&card) else {
            panic!("a pull request pane");
        };
        assert!(pane.asking_about.is_empty(), "it can be asked about again");
    }

    /// Whoever is on the next file by the time the chat is found keeps
    /// reading it.
    #[test]
    fn lines_of_a_pull_request_leave_whoever_read_on_where_they_are() {
        const LINES: &str = "About src/a.rs:6, in pull request #7:\n\n```rs\nlet a;\n```\n\n";
        let (mut app, card, ask) = asking("");
        let folder = tempfile::tempdir().unwrap();
        let maker = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("maker"));
        let workers = [session(&app, maker)];
        app.workspace.focus(card).unwrap();
        drop(app.ask_about_lines(card, LINES.into()));
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&card) else {
            panic!("a pull request pane");
        };
        // The page showed another file when they were asked about.
        pane.asking_about[0].file = Some("src/a.rs".into());
        let task =
            app.put_lines_in_agents_chat(card, Some(card), LINES.into(), ask.target, &workers);
        let executor = crate::app::tests::current_thread_runtime();
        let _entered = executor.enter();
        let after = crate::app::tests::ready_app_messages(task);
        assert!(
            !after
                .iter()
                .any(|message| matches!(message, Message::FocusCard(_))),
            "nothing takes the keyboard"
        );
        assert_eq!(app.workspace.focused(), Some(card));
        let written = chat_runtime(&app, maker).composer.text();
        assert_eq!(written.trim_end(), LINES.trim_end());
    }

    /// Whoever has gone to another pane isn't taken from it.
    #[test]
    fn a_question_stays_on_its_page_when_the_person_left_it() {
        let (mut app, card, ask) = asking("Why two reads?");
        let folder = tempfile::tempdir().unwrap();
        let maker = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("maker"));
        let other = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("other"));
        drop(app.workspace.focus(other));
        let workers = [session(&app, maker)];
        drop(app.put_in_agents_chat(card, ask.clone(), &workers));

        assert_eq!(app.workspace.focused(), Some(other));
        assert_eq!(chat_runtime(&app, maker).composer.text().trim(), "");
        assert_eq!(chats(&app), 2);
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get(&card) else {
            panic!("a pull request pane");
        };
        assert!(!pane.review.is_asking(&ask.target));

        // The words are still there to ask with.
        press(&mut app, card, discussion_ui::Action::AskAgent);
        drop(app.workspace.focus(card));
        drop(app.put_in_agents_chat(card, ask, &workers));
        let runtime = chat_runtime(&app, maker);
        assert!(runtime.composer.text().contains("Why two reads?"));
    }

    #[test]
    fn a_question_is_dropped_once_its_pull_request_is_closed() {
        let (mut app, card, ask) = asking("Why two reads?");
        drop(app.apply_pull_request_review(card, ReviewAction::Close));
        drop(app.put_in_agents_chat(card, ask, &[]));
        assert_eq!(chats(&app), 0);
    }
}
