//! Asking an agent about the pull request a page shows: what the person wrote
//! goes in the message box of the chat that worked on it, or of a new one,
//! beneath the pull request's address. They send it from there.
use super::*;
use crate::{
    app::{
        request_failure::Activity,
        work_ui::transport::{Context, Purpose},
    },
    chat::quotation::Quoted,
    pull_request_review::{
        Action as ReviewAction, AgentAsk, IssueAsk, ReviewTarget, discussion_ui, issues,
    },
    repository_widget::AskedLines,
    work::show::{Asked, Shown, Subject},
};

/// How long a question waits to hear whose work it is about before it goes
/// where it would with no one known.
const LOOKUP: Duration = Duration::from_secs(3);

/// Canonical key for a pull request in this window's remembered PR-chat table,
/// matching [`GitHubRepoKey::same_repository`] together with the PR number.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct PullRequestChatKey {
    host: String,
    port: Option<u16>,
    owner: String,
    name: String,
    number: u64,
}

impl PullRequestChatKey {
    fn of(target: &ReviewTarget) -> Self {
        Self::numbered(&target.repository, target.pull_request.number)
    }

    /// An issue's key too: GitHub numbers both together.
    fn numbered(repository: &GitHubRepoKey, number: u64) -> Self {
        Self {
            host: repository.host.to_ascii_lowercase(),
            port: repository.port,
            owner: repository.owner.to_ascii_lowercase(),
            name: repository.name.to_ascii_lowercase(),
            number,
        }
    }
}

impl Cagents {
    /// Looks up, off the UI thread, whose work the pull request is, for
    /// [`Self::put_in_agents_chat`].
    pub(in crate::app) fn ask_agent_about(&self, card: CardId, ask: AgentAsk) -> Task<Message> {
        let elsewhere = self.card_elsewhere_device(card).is_some();
        let work = (!elsewhere).then(|| pull_request_work(pull_request(&ask.target)));
        cosmic::task::future(async move {
            let PullRequestWork { workers, worktree } = match work {
                Some(work) => work.await,
                None => PullRequestWork::default(),
            };
            Message::AgentAsked {
                card,
                ask: Box::new(ask),
                workers,
                worktree,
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
        let elsewhere = self.card_elsewhere_device(card).is_some();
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
        let work = (!elsewhere).then(|| pull_request_work(pull_request(&target)));
        cosmic::task::future(async move {
            let PullRequestWork { workers, worktree } = match work {
                Some(work) => work.await,
                None => PullRequestWork::default(),
            };
            Message::LinesAsked {
                card,
                focused,
                quote,
                target: Box::new(target),
                workers,
                worktree,
            }
        })
    }

    /// Puts `quote` in the chat [`Self::chat_working_on`] the pull request, in
    /// the chat this window opened for it while that chat stays open and can
    /// take a message, in a chat [`Self::chat_beside`] `card` when `worktree`
    /// names the pull request's own checked-out worktree (or `card` is on
    /// another device), or else in a new one, and a notice says which when it
    /// isn't the first and nothing else is on its way. Whoever went to another
    /// pane since is not taken from it, and whoever went on to another file
    /// there keeps reading it. Nothing is sent.
    pub(in crate::app) fn put_lines_in_agents_chat(
        &mut self,
        card: CardId,
        focused: Option<CardId>,
        quote: String,
        target: ReviewTarget,
        workers: &[TerminalId],
        worktree: Option<PathBuf>,
    ) -> Task<Message> {
        let (mut still_there, mut read_on, mut waiting) = (false, false, false);
        if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) {
            read_on = ask_about_lines::take_asked(&mut pane.asking_about, &quote)
                .is_some_and(|asked| asked.file.as_deref() != pane.runtime.selected_path());
            waiting = !pane.asking_about.is_empty();
            still_there = pane.review.target().is_some_and(|shown| {
                shown.repository.same_repository(&target.repository)
                    && shown.pull_request.number == target.pull_request.number
            });
        }
        if !waiting {
            self.resolve_notice(NoticeKey::AskedLines(card));
        }
        let key = PullRequestChatKey::of(&target);
        let working = self.chat_working_on(&target, workers);
        let found = working.is_some();
        let chat =
            working.or_else(|| self.chat_opened_or_beside(card, &target, worktree.as_deref()));
        let to = chat.as_ref().map(|(chat, _)| *chat);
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
        if let Some(chat) = to.filter(|_| read_on) {
            return self.quote_out_of_the_way(card, chat, quote);
        }
        let Some((chat, session)) = chat else {
            if let Some(device) = self.card_elsewhere_device(card) {
                self.refuse_elsewhere(device);
                return Task::none();
            }
            let directory = worktree.unwrap_or(target.worktree);
            let (chat, opened) = self.draft_new_chat_at(directory, &quote);
            if let Some(chat) = chat {
                self.remember_pull_request_chat(key, chat);
                self.say_where_quoted(card, chat, &quote, "a new chat".to_owned());
            }
            return opened;
        };
        self.quote_in_open_chat(chat, &session, quote, (!found).then_some(card))
    }

    /// The open chat to route a pull request's questions or quoted lines to:
    /// first one [`Self::chat_working_on`] it, else the chat this window opened
    /// for it while that chat is still open and can take a message, else a chat
    /// [`Self::chat_beside`] `card` when `worktree` names the pull request's
    /// own checked-out worktree (or `card` belongs to another device, where
    /// primary work lookup does not apply and a local draft cannot open).
    fn pull_request_chat(
        &self,
        card: CardId,
        target: &ReviewTarget,
        workers: &[TerminalId],
        worktree: Option<&Path>,
    ) -> Option<(CardId, chat::Session)> {
        self.chat_working_on(target, workers)
            .or_else(|| self.chat_opened_or_beside(card, target, worktree))
    }

    /// The chat of [`Self::pull_request_chat`] when none is known to have
    /// worked on it.
    fn chat_opened_or_beside(
        &self,
        card: CardId,
        target: &ReviewTarget,
        worktree: Option<&Path>,
    ) -> Option<(CardId, chat::Session)> {
        let remembered = self.remembered_pull_request_chat(&PullRequestChatKey::of(target));
        remembered.or_else(|| {
            let directory = worktree.or_else(|| {
                self.card_elsewhere(card)
                    .then_some(target.worktree.as_path())
            })?;
            let beside = self.chat_beside(card, directory)?;
            self.find_open_chat(beside)
        })
    }

    /// The chat this window opened for `key`, while it is still open and can
    /// take a message.
    fn remembered_pull_request_chat(
        &self,
        key: &PullRequestChatKey,
    ) -> Option<(CardId, chat::Session)> {
        let chat = *self.chat_ui.pull_request_chats.get(key)?;
        self.find_open_chat(chat)
    }

    /// Remembers `chat` as the chat this window opened for `key`, pruning any
    /// entries whose cards are no longer open.
    fn remember_pull_request_chat(&mut self, key: PullRequestChatKey, chat: CardId) {
        let cards = &self.durable.cards;
        self.chat_ui.pull_request_chats.retain(|_, remembered| {
            cards
                .iter()
                .any(|card| card.id == *remembered && card.existence.is_open())
        });
        self.chat_ui.pull_request_chats.insert(key, chat);
    }

    /// The first chat of `workers` that is open in this window and can take a
    /// message, or else one that works on the pull request's branch.
    fn chat_working_on(
        &self,
        target: &ReviewTarget,
        workers: &[TerminalId],
    ) -> Option<(CardId, chat::Session)> {
        // One it doesn't name may have the branch checked out, or a subagent
        // or an agent that made it. Such an agent has a chat of its own, so
        // the chat that started it is asked only while the daemon names nobody.
        self.open_chat_of(workers).or_else(|| {
            let now = crate::live_read::now_ms();
            self.open_chats()
                .filter_map(|(chat, session)| {
                    let (relation, by_agent) = self.pull_request_memory.works_on(
                        session.id,
                        &target.repository,
                        target.pull_request.number,
                        now,
                    )?;
                    (!by_agent || workers.is_empty()).then_some((
                        (by_agent, relation),
                        chat,
                        session,
                    ))
                })
                .min_by_key(|(how, ..)| *how)
                .map(|(_, chat, session)| (chat, session.clone()))
        })
    }

    /// Puts `ask` in the chat [`Self::chat_working_on`] the pull request, in
    /// the chat this window opened for it while that chat stays open and can
    /// take a message, in a chat [`Self::chat_beside`] `card` when `worktree`
    /// names the pull request's own checked-out worktree (or `card` is on
    /// another device), or else in a new one, unless the page has gone on to
    /// something else since. The page keeps it if the person went to another
    /// pane meanwhile. Nothing is sent.
    pub(in crate::app) fn put_in_agents_chat(
        &mut self,
        card: CardId,
        ask: AgentAsk,
        workers: &[TerminalId],
        worktree: Option<PathBuf>,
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
        let AgentAsk {
            target,
            text,
            about,
        } = ask;
        let address = target
            .repository
            .pull_request_url(target.pull_request.number);
        let message = match about {
            Some(quote) => format!("{address}\n\n{quote}\n{text}"),
            None => format!("{address}\n\n{text}"),
        };
        let key = PullRequestChatKey::of(&target);
        let chat = self.pull_request_chat(card, &target, workers, worktree.as_deref());
        let (handed, shown) = match chat {
            Some((chat, session)) => self.write_in_open_chat(chat, &session, &message),
            None => {
                if let Some(device) = self.card_elsewhere_device(card) {
                    self.refuse_elsewhere(device);
                    (false, Task::none())
                } else {
                    let directory = worktree.unwrap_or(target.worktree);
                    let (chat, opened) = self.draft_new_chat_at(directory, &message);
                    if let Some(chat) = chat {
                        self.remember_pull_request_chat(key, chat);
                    }
                    (chat.is_some(), opened)
                }
            }
        };
        let answered = discussion_ui::Action::HandedOver(handed.then_some(text));
        let answered = self.apply_pull_request_review(card, ReviewAction::Discussion(answered));
        Task::batch([answered, shown])
    }

    /// Puts `ask` in the chat this window opened for the issue while that chat
    /// stays open and can take a message, or else in a new one in the
    /// project's checkout. Nothing is sent.
    pub(in crate::app) fn ask_agent_about_issue(
        &mut self,
        card: CardId,
        ask: IssueAsk,
    ) -> Task<Message> {
        let IssueAsk {
            repository,
            number,
            url,
            worktree,
            text,
        } = ask;
        let message = format!("{url}\n\n{text}");
        let key = PullRequestChatKey::numbered(&repository, number);
        let elsewhere = self.card_elsewhere_device(card);
        let chat = self.remembered_pull_request_chat(&key).or_else(|| {
            elsewhere?;
            let beside = self.chat_beside(card, &worktree)?;
            self.find_open_chat(beside)
        });
        let (handed, shown) = match (chat, elsewhere) {
            (Some((chat, session)), _) => self.write_in_open_chat(chat, &session, &message),
            (None, Some(device)) => {
                self.refuse_elsewhere(device);
                (false, Task::none())
            }
            (None, None) => {
                let (chat, opened) = self.draft_new_chat_at(worktree, &message);
                if let Some(chat) = chat {
                    self.remember_pull_request_chat(key, chat);
                }
                (chat.is_some(), opened)
            }
        };
        if !handed {
            return shown;
        }
        let answered = ReviewAction::Issues(issues::Action::HandedOver { issue: url, text });
        Task::batch([self.apply_pull_request_review(card, answered), shown])
    }

    /// Shows the open `chat` with `message` after what is written there, and
    /// says whether it could.
    fn write_in_open_chat(
        &mut self,
        chat: CardId,
        session: &chat::Session,
        message: &str,
    ) -> (bool, Task<Message>) {
        let (revealed, shown) = if self.workspace.card(chat).is_some() {
            (true, cosmic::task::message(Message::FocusCard(chat)))
        } else {
            self.reveal_conversation_card(chat, session)
        };
        if revealed {
            self.add_to_draft(chat, message);
        } else {
            self.report_conversation_scope_refusal();
        }
        (revealed, shown)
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

/// Asks whose work the pull request `target` is.
pub(in crate::app) fn whose_work(target: &ReviewTarget) -> Asked {
    Asked {
        scope: crate::work::Scope::All,
        subject: pull_request(target),
    }
}

fn pull_request(target: &ReviewTarget) -> Subject {
    Subject::PullRequest {
        repository: Some(target.repository.clone()),
        number: target.pull_request.number,
    }
}

#[derive(Default)]
struct PullRequestWork {
    workers: Vec<TerminalId>,
    worktree: Option<PathBuf>,
}

/// The sessions that made the changes of `subject` and still remember them,
/// or none if that isn't known soon.
pub(super) fn workers_on(subject: Subject) -> impl Future<Output = Vec<TerminalId>> + Send {
    lookup_work(subject, |shown| makers(&shown).collect())
}

/// Whose work a pull request is and which worktree holds it, or neither if
/// that isn't known soon.
fn pull_request_work(subject: Subject) -> impl Future<Output = PullRequestWork> + Send {
    let remote = crate::device::is_remote();
    lookup_work(subject, move |shown| work_from_shown(shown, remote))
}

fn lookup_work<T>(
    subject: Subject,
    extract: impl FnOnce(Shown) -> T + Send + 'static,
) -> impl Future<Output = T> + Send
where
    T: Default + Send + 'static,
{
    let context = Context::capture();
    let asked = Asked {
        scope: crate::work::Scope::All,
        subject,
    };
    async move {
        let lookup = tokio::task::spawn_blocking(move || show_work(&context, asked).map(extract));
        tokio::time::timeout(LOOKUP, lookup)
            .await
            .map_err(|elapsed| elapsed.to_string())
            .and_then(|joined| joined.unwrap_or_else(|error| Err(error.to_string())))
            .unwrap_or_else(|error| {
                // Another chat can answer just as well.
                tracing::debug!(%error, "could not look up whose work a question is about");
                T::default()
            })
    }
}

/// Asks the daemon who worked on `asked` and where it is checked out: nothing
/// where it predates being asked.
pub(in crate::app) fn show_work(context: &Context, asked: Asked) -> Result<Shown, String> {
    // With no daemon running there is no agent to ask either.
    let mut client = context.connect_for(false, Purpose::Read, Activity::ViewCandidates)?;
    Ok(client
        .work_show(context.authority(), asked, LOOKUP)
        .map_err(|error| error.to_string())?
        .unwrap_or_default())
}

/// The sessions that made the changes `shown` and still remember them, the
/// one that has the work now first.
pub(in crate::app) fn makers(shown: &Shown) -> impl Iterator<Item = TerminalId> + '_ {
    shown
        .holder
        .iter()
        // One that only reviewed or merged it knows less than its maker.
        .chain(shown.others.iter().filter(|worker| worker.relation.holds()))
        .filter(|worker| !worker.moved_on)
        .map(|worker| worker.session)
}

/// The sessions working on or occupying a pull request's worktree, together
/// with that worktree when it can host a new chat.
fn work_from_shown(shown: Shown, remote: bool) -> PullRequestWork {
    let mut workers: Vec<_> = makers(&shown).collect();
    workers.extend(shown.present.into_iter().map(|occupant| occupant.session));
    let worktree =
        (shown.worktree).filter(|path| !path.as_os_str().is_empty() && (remote || path.is_dir()));
    PullRequestWork { workers, worktree }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{chat_runtime, chat_runtime_mut, draft_chat_in, live_chat_in, write};
    use super::*;
    use crate::app::tests::{pull_request_test_app, task_focuses};
    use crate::pull_request_review::test_support as review;
    use crate::work::{
        ConversationPullRequest, ConversationPullRequests, Relation, TranscriptCoverage,
        holders::Contributor,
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
            about: None,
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
        drop(app.put_in_agents_chat(card, ask.clone(), &workers, None));

        let asked = format!("First this.\n\n{ABOUT}\n\nWhy two reads?");
        let runtime = chat_runtime(&app, maker);
        assert_eq!(runtime.composer.text().trim_end(), asked);
        assert!(runtime.commands.is_idle(), "nothing is sent");
        assert_eq!(chat_runtime(&app, other).composer.text().trim(), "");
        assert_eq!(chats(&app), 2);

        // The same press answered again puts nothing more there.
        drop(app.put_in_agents_chat(card, ask, &workers, None));
        let runtime = chat_runtime(&app, maker);
        assert_eq!(runtime.composer.text().trim_end(), asked);
    }

    /// A chat's list with the pull request `ask` is about.
    fn listed(
        ask: &AgentAsk,
        relation: Relation,
        by_subagent: bool,
        current_branch: bool,
    ) -> ConversationPullRequests {
        ConversationPullRequests {
            issues: Vec::new(),
            generated_at_unix_ms: crate::live_read::now_ms(),
            repository: Some(ask.target.repository.clone()),
            pull_requests: vec![ConversationPullRequest {
                repository: ask.target.repository.clone(),
                number: 7,
                relation,
                by_subagent,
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
        }
    }

    /// The daemon records what a chat's subagent did some time after, and until
    /// then names nobody. Once it names someone, a chat that may only have
    /// started them isn't asked.
    #[test]
    fn a_question_waits_in_the_chat_whose_subagent_made_the_pull_request() {
        for (workers, asked) in [(vec![], true), (vec![TerminalId::new()], false)] {
            let (mut app, card, ask) = asking("Why two reads?");
            let folder = tempfile::tempdir().unwrap();
            let lead = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("lead"));
            let made = listed(&ask, Relation::Created, true, false);
            let session = session(&app, lead);
            assert!(app.pull_request_memory.remember(session, &made));
            drop(app.workspace.focus(card));
            drop(app.put_in_agents_chat(card, ask, &workers, None));

            let written = chat_runtime(&app, lead).composer.text();
            assert_eq!(written.contains("Why two reads?"), asked, "{written:?}");
            assert_eq!(chats(&app), if asked { 1 } else { 2 });
        }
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
            let listed = listed(&ask, Relation::Mentioned, false, current_branch);
            let chat = session(&app, chat);
            assert!(app.pull_request_memory.remember(chat, &listed));
        }
        drop(app.workspace.focus(card));
        drop(app.put_in_agents_chat(card, ask, &[TerminalId::new()], None));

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
        drop(app.put_in_agents_chat(card, ask, &[TerminalId::new()], None));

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
        drop(app.put_lines_in_agents_chat(card, Some(card), LINES.into(), target, &workers, None));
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
        drop(app.put_lines_in_agents_chat(card, Some(card), more, ask.target, &workers, None));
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
        drop(app.put_lines_in_agents_chat(
            card,
            Some(card),
            LINES.into(),
            ask.target,
            &workers,
            None,
        ));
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
        drop(app.put_lines_in_agents_chat(
            card,
            Some(card),
            LINES.into(),
            ask.target,
            &workers,
            None,
        ));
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
        drop(app.put_lines_in_agents_chat(
            card,
            Some(card),
            THREAD.into(),
            ask.target,
            &workers,
            None,
        ));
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
        drop(app.put_lines_in_agents_chat(
            card,
            Some(card),
            CHECKS.into(),
            ask.target,
            &workers,
            None,
        ));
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

    /// The chat last used in the same folder can be about anything, so what is
    /// asked begins a chat of its own, and what follows joins it.
    #[test]
    fn whatever_is_asked_next_joins_the_chat_begun_for_its_pull_request() {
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
            drop(app.put_lines_in_agents_chat(
                card,
                focused,
                quote.into(),
                target.clone(),
                &[],
                None,
            ));
        };
        let said = |app: &Cagents, what: &str| {
            let notice = app.status.as_ref().expect("a notice");
            notice.message.starts_with(what)
        };

        to(&mut app, THREAD);
        assert!(said(&app, "The discussion is in"));
        to(
            &mut app,
            "About src/a.rs:6, in pull request #7:\n\n```rs\nlet a;\n```\n\n",
        );
        to(&mut app, checks);
        assert!(said(&app, "The failed checks are in"));
        assert_eq!(chats(&app), 2);
        assert!(chat_runtime(&app, beside).composer.quotes().is_empty());
        let opened = app.workspace.focused().expect("the new chat is shown");
        assert_eq!(chat_runtime(&app, opened).composer.quotes().len(), 3);

        // Sending empties its message box, and it is still the chat for the
        // next, also after another pull request on the same page.
        let runtime = chat_runtime_mut(&mut app, opened);
        while runtime.change_quotes(|composer| composer.remove_quote(0)) {}
        let eight = ReviewTarget {
            worktree: folder.path().to_owned(),
            ..review::target(8)
        };
        drop(app.apply_pull_request_review(card, ReviewAction::Open(eight.clone())));
        app.workspace.focus(card).unwrap();
        let other = checks.replace("#7", "#8");
        drop(app.put_lines_in_agents_chat(card, Some(card), other, eight, &[], None));
        assert_eq!(chats(&app), 3);
        assert!(chat_runtime(&app, opened).composer.quotes().is_empty());
        drop(app.apply_pull_request_review(card, ReviewAction::Open(target.clone())));
        app.workspace.focus(card).unwrap();
        to(&mut app, THREAD);
        assert_eq!(chat_runtime(&app, opened).composer.quotes().len(), 1);
        assert_eq!(chats(&app), 3);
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
        drop(app.put_lines_in_agents_chat(
            card,
            Some(card),
            THREAD.into(),
            ask.target,
            &workers,
            None,
        ));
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
        let task = app.put_lines_in_agents_chat(
            card,
            Some(card),
            LINES.into(),
            ask.target,
            &workers,
            None,
        );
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
        drop(app.put_in_agents_chat(card, ask.clone(), &workers, None));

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
        drop(app.put_in_agents_chat(card, ask, &workers, None));
        let runtime = chat_runtime(&app, maker);
        assert!(runtime.composer.text().contains("Why two reads?"));
    }

    #[test]
    fn a_question_is_dropped_once_its_pull_request_is_closed() {
        let (mut app, card, ask) = asking("Why two reads?");
        drop(app.apply_pull_request_review(card, ReviewAction::Close));
        drop(app.put_in_agents_chat(card, ask, &[], None));
        assert_eq!(chats(&app), 0);
    }

    /// An unrelated chat open in the repository's checkout beside a pull
    /// request pane is not given lines quoted from that pull request.
    #[test]
    fn lines_do_not_hijack_an_unrelated_chat_in_the_main_checkout() {
        const LINES: &str = "About src/a.rs:6, in pull request #7:\n\n```rs\nlet a;\n```\n\n";
        let (mut app, card, mut ask) = asking("");
        let repo = tempfile::tempdir().unwrap();
        ask.target.worktree = repo.path().to_owned();
        let unrelated = live_chat_in(&mut app, Provider::Claude, repo.path(), Some("unrelated"));
        app.workspace.focus(card).unwrap();
        assert_eq!(app.chat_beside(card, &ask.target.worktree), Some(unrelated));

        let workers = [TerminalId::new()];
        drop(app.put_lines_in_agents_chat(
            card,
            Some(card),
            LINES.into(),
            ask.target,
            &workers,
            None,
        ));

        assert_eq!(chat_runtime(&app, unrelated).composer.text().trim(), "");
        assert_eq!(chats(&app), 2);
        let opened = app.workspace.focused().expect("the new chat is shown");
        assert!(opened != card && opened != unrelated);
        let runtime = chat_runtime(&app, opened);
        assert!(runtime.is_draft(), "nothing is started");
        assert_eq!(runtime.session.launch.recipe.working_directory, repo.path());
        assert_eq!(runtime.composer.text().trim_end(), LINES.trim_end());
    }

    /// Repository owner and name casing differences do not stop quoted lines
    /// from reaching the chat that has the pull request's branch checked out.
    #[test]
    fn lines_match_repository_case_insensitively() {
        const LINES: &str = "About src/a.rs:6, in pull request #7:\n\n```rs\nlet a;\n```\n\n";
        let (mut app, card, mut ask) = asking("");
        let folder = tempfile::tempdir().unwrap();
        let maker = live_chat_in(&mut app, Provider::Claude, folder.path(), Some("maker"));
        let listed = ConversationPullRequests {
            issues: Vec::new(),
            generated_at_unix_ms: crate::live_read::now_ms(),
            repository: Some(ask.target.repository.clone()),
            pull_requests: vec![ConversationPullRequest {
                repository: ask.target.repository.clone(),
                number: 7,
                relation: Relation::Mentioned,
                by_subagent: false,
                current_branch: true,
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
        assert!(
            app.pull_request_memory
                .remember(session(&app, maker), &listed)
        );

        ask.target.repository = GitHubRepoKey::new("GitHub.com", None, "O", "R").unwrap();
        app.workspace.focus(card).unwrap();
        drop(app.put_lines_in_agents_chat(card, Some(card), LINES.into(), ask.target, &[], None));

        assert_eq!(
            chat_runtime(&app, maker).composer.text().trim_end(),
            LINES.trim_end()
        );
        assert_eq!(chats(&app), 1);
    }

    fn contributor(session: TerminalId, relation: Relation, moved_on: bool) -> Contributor {
        Contributor {
            session,
            lineage: crate::agent_execution::Lineage(session),
            provider: Some(Provider::Claude),
            title: None,
            state: crate::work::holders::Standing::Idle,
            account: None,
            limit: None,
            cache: None,
            relation,
            first_at_unix_ms: 1,
            last_at_unix_ms: 2,
            by_subagent: false,
            moved_on,
        }
    }

    fn occupant(session: TerminalId) -> crate::work::show::Occupant {
        crate::work::show::Occupant {
            session,
            lineage: crate::agent_execution::Lineage(session),
            provider: Some(Provider::Claude),
            title: None,
            state: crate::work::holders::Standing::Working,
        }
    }

    /// A pull request with a checked-out local worktree keeps its contributors
    /// and occupants in priority order, and drafts new chats in that worktree.
    #[test]
    fn pull_request_work_uses_present_worktree_and_occupants() {
        let holder = TerminalId::new();
        let other_maker = TerminalId::new();
        let moved_on = TerminalId::new();
        let reviewer = TerminalId::new();
        let present = TerminalId::new();
        let pr_worktree = tempfile::tempdir().unwrap();
        let shown = Shown {
            worktree: Some(pr_worktree.path().to_owned()),
            holder: Some(contributor(holder, Relation::Created, false)),
            others: vec![
                contributor(other_maker, Relation::Pushed, false),
                contributor(moved_on, Relation::Edited, true),
                contributor(reviewer, Relation::Reviewed, false),
            ],
            present: vec![occupant(present)],
            ..Shown::default()
        };

        let work = work_from_shown(shown, false);
        assert_eq!(work.workers, [holder, other_maker, present]);
        assert_eq!(work.worktree.as_deref(), Some(pr_worktree.path()));

        // When none of those sessions is open, drafting a new chat starts it in
        // the pull request's checked-out worktree instead of the main checkout.
        let (mut app, card, ask) = asking("Why two reads?");
        drop(app.workspace.focus(card));
        drop(app.put_in_agents_chat(card, ask, &work.workers, work.worktree));
        let opened = app.workspace.focused().expect("the new chat is shown");
        assert_ne!(opened, card);
        let runtime = chat_runtime(&app, opened);
        assert!(runtime.is_draft(), "nothing is started");
        assert_eq!(
            runtime.session.launch.recipe.working_directory,
            pr_worktree.path()
        );
    }

    /// A missing local worktree falls back to the repository checkout, while a
    /// remote window keeps the path reported by the remote daemon.
    #[test]
    fn pull_request_work_filters_missing_local_worktree_but_keeps_remote_path() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("removed-worktree");
        let shown = Shown {
            worktree: Some(missing.clone()),
            ..Shown::default()
        };
        assert_eq!(work_from_shown(shown.clone(), false).worktree, None);
        assert_eq!(
            work_from_shown(shown, true).worktree.as_deref(),
            Some(missing.as_path())
        );

        let empty = Shown {
            worktree: Some(PathBuf::new()),
            ..Shown::default()
        };
        assert_eq!(work_from_shown(empty, true).worktree, None);
    }

    /// An open occupant sitting in the pull request's worktree receives quoted
    /// lines even before it has edited or pushed the branch.
    #[test]
    fn lines_route_to_an_open_occupant_of_the_pull_request_worktree() {
        const LINES: &str = "About src/a.rs:6, in pull request #7:\n\n```rs\nlet a;\n```\n\n";
        let (mut app, card, ask) = asking("");
        let pr_worktree = tempfile::tempdir().unwrap();
        let present = live_chat_in(&mut app, Provider::Claude, pr_worktree.path(), Some("new"));
        let shown = Shown {
            worktree: Some(pr_worktree.path().to_owned()),
            present: vec![occupant(session(&app, present))],
            ..Shown::default()
        };
        let work = work_from_shown(shown, false);
        app.workspace.focus(card).unwrap();
        drop(app.put_lines_in_agents_chat(
            card,
            Some(card),
            LINES.into(),
            ask.target,
            &work.workers,
            work.worktree,
        ));

        assert_eq!(
            chat_runtime(&app, present).composer.text().trim_end(),
            LINES.trim_end()
        );
        assert_eq!(chats(&app), 1);
    }

    /// Two quotes in sequence without workers reuse the draft chat opened for
    /// the pull request, leaving an unrelated chat beside it untouched, and a
    /// third quote while the reader moved on to another file goes there out of
    /// the way.
    #[test]
    fn two_quotes_in_sequence_without_workers_share_one_draft_chat() {
        const FIRST: &str = "About src/a.rs:6, in pull request #7:\n\n```rs\nlet a;\n```\n\n";
        const SECOND: &str = "About src/a.rs:12, in pull request #7:\n\n```rs\nlet b;\n```\n\n";
        const THIRD: &str = "About src/b.rs:3, in pull request #7:\n\n```rs\nlet c;\n```\n\n";
        let (mut app, card, mut ask) = asking("");
        let repo = tempfile::tempdir().unwrap();
        ask.target.worktree = repo.path().to_owned();
        let unrelated = live_chat_in(&mut app, Provider::Claude, repo.path(), Some("unrelated"));
        app.workspace.focus(card).unwrap();
        assert_eq!(app.chat_beside(card, &ask.target.worktree), Some(unrelated));

        drop(app.put_lines_in_agents_chat(
            card,
            Some(card),
            FIRST.into(),
            ask.target.clone(),
            &[],
            None,
        ));
        let opened = app.workspace.focused().expect("the new draft is shown");
        assert!(opened != card && opened != unrelated);
        assert_eq!(chats(&app), 2);
        assert_eq!(chat_runtime(&app, unrelated).composer.text().trim(), "");

        // Returning to the pull request and quoting again lands in the same draft.
        app.workspace.focus(card).unwrap();
        drop(app.put_lines_in_agents_chat(
            card,
            Some(card),
            SECOND.into(),
            ask.target.clone(),
            &[],
            None,
        ));
        assert_eq!(chats(&app), 2);
        assert_eq!(chat_runtime(&app, unrelated).composer.text().trim(), "");
        let runtime = chat_runtime(&app, opened);
        assert!(runtime.is_draft(), "nothing is started");
        assert_eq!(runtime.composer.quotes().len(), 2);
        let written = runtime.composer.text();
        assert!(written.contains("a.rs:6") && written.contains("a.rs:12"));

        // Reading on to another file while the next lookup is in flight keeps
        // the reader on the pull request and quotes out of the way into the
        // same draft.
        app.workspace.focus(card).unwrap();
        drop(app.ask_about_lines(card, THIRD.into()));
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&card) else {
            panic!("a pull request pane");
        };
        pane.asking_about[0].file = Some("src/b.rs".into());
        let task =
            app.put_lines_in_agents_chat(card, Some(card), THIRD.into(), ask.target, &[], None);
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
        assert_eq!(chats(&app), 2);
        assert_eq!(chat_runtime(&app, unrelated).composer.text().trim(), "");
        assert_eq!(chat_runtime(&app, opened).composer.quotes().len(), 3);
        assert!(
            app.status
                .as_ref()
                .is_some_and(|notice| notice.message.starts_with("The lines are in"))
        );
    }

    /// Two quotes looked up at once without workers both land in the single
    /// draft chat opened by the first, rather than discarding the second as
    /// having left the pull request.
    #[test]
    fn two_quotes_in_flight_without_workers_share_one_draft_chat() {
        const FIRST: &str = "About src/a.rs:6, in pull request #7:\n\n```rs\nlet a;\n```\n\n";
        const SECOND: &str = "About src/a.rs:12, in pull request #7:\n\n```rs\nlet b;\n```\n\n";
        let (mut app, card, mut ask) = asking("");
        let repo = tempfile::tempdir().unwrap();
        ask.target.worktree = repo.path().to_owned();
        let unrelated = live_chat_in(&mut app, Provider::Claude, repo.path(), Some("unrelated"));
        app.workspace.focus(card).unwrap();
        assert_eq!(app.chat_beside(card, &ask.target.worktree), Some(unrelated));

        drop(app.ask_about_lines(card, FIRST.into()));
        drop(app.ask_about_lines(card, SECOND.into()));
        assert!(app.notice_stands(NoticeKey::AskedLines(card)));

        drop(app.put_lines_in_agents_chat(
            card,
            Some(card),
            FIRST.into(),
            ask.target.clone(),
            &[],
            None,
        ));
        let opened = app.workspace.focused().expect("the new draft is shown");
        assert!(opened != card && opened != unrelated);
        assert!(
            app.notice_stands(NoticeKey::AskedLines(card)),
            "the second lookup is still in flight"
        );
        let said = |app: &Cagents| {
            let notice = app.status.as_ref().expect("a notice");
            notice.message.starts_with("The lines are in")
        };
        assert!(!said(&app), "nothing hides that the second is on its way");

        // The first lookup focused the new draft; the second lookup still
        // routes into it because `to` includes the remembered draft chat.
        drop(app.put_lines_in_agents_chat(card, Some(card), SECOND.into(), ask.target, &[], None));
        assert!(
            said(&app),
            "the second quote is not discarded with a left-PR warning"
        );
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get(&card) else {
            panic!("a pull request pane");
        };
        assert!(pane.asking_about.is_empty());
        assert_eq!(chats(&app), 2);
        assert_eq!(chat_runtime(&app, unrelated).composer.text().trim(), "");
        let runtime = chat_runtime(&app, opened);
        assert!(runtime.is_draft(), "nothing is started");
        assert_eq!(runtime.composer.quotes().len(), 2);
        let written = runtime.composer.text();
        assert!(written.contains("a.rs:6") && written.contains("a.rs:12"));

        app.workspace.focus(card).unwrap();
        drop(app.ask_about_lines(card, FIRST.into()));
        assert!(!said(&app), "it isn't about the next one");
    }

    #[test]
    fn an_issue_begins_one_chat_which_is_asked_again() {
        let (mut app, card, ask) = asking("");
        let repo = tempfile::tempdir().unwrap();
        let issue = |text: &str| IssueAsk {
            repository: ask.target.repository.clone(),
            number: 9,
            url: "https://github.com/o/r/issues/9".into(),
            worktree: repo.path().to_owned(),
            text: text.into(),
        };
        drop(app.ask_agent_about_issue(card, issue("Why twice?")));
        let chat = app.workspace.focused().expect("a chat opens");
        assert_ne!(chat, card);
        assert!(chat_runtime(&app, chat).is_draft(), "nothing is started");
        let before = chats(&app);
        app.workspace.focus(card).unwrap();
        drop(app.ask_agent_about_issue(card, issue("And once?")));
        assert_eq!(chats(&app), before);
        assert_eq!(
            chat_runtime(&app, chat).composer.text().trim_end(),
            "https://github.com/o/r/issues/9\n\nWhy twice?\n\nhttps://github.com/o/r/issues/9\n\nAnd once?"
        );
    }

    /// Remembered PR chats match repository spelling case-insensitively and
    /// fall back to opening a fresh draft when the remembered chat can no
    /// longer take messages or has been closed.
    #[test]
    fn remembered_pull_request_chat_matches_case_insensitively_and_replaces_unusable_draft() {
        const FIRST: &str = "About src/a.rs:6, in pull request #7:\n\n```rs\nlet a;\n```\n\n";
        const SECOND: &str = "About src/a.rs:12, in pull request #7:\n\n```rs\nlet b;\n```\n\n";
        const THIRD: &str = "About src/a.rs:18, in pull request #7:\n\n```rs\nlet c;\n```\n\n";
        const FOURTH: &str = "About src/a.rs:24, in pull request #7:\n\n```rs\nlet d;\n```\n\n";
        let (mut app, card, mut ask) = asking("");
        let repo = tempfile::tempdir().unwrap();
        ask.target.worktree = repo.path().to_owned();
        let unrelated = live_chat_in(&mut app, Provider::Claude, repo.path(), Some("unrelated"));
        app.workspace.focus(card).unwrap();

        drop(app.put_lines_in_agents_chat(
            card,
            Some(card),
            FIRST.into(),
            ask.target.clone(),
            &[],
            None,
        ));
        let first_draft = app.workspace.focused().expect("the first draft is shown");
        assert!(first_draft != card && first_draft != unrelated);

        // Mixed repository casing still finds the remembered draft.
        let mut mixed_target = ask.target.clone();
        mixed_target.repository = GitHubRepoKey::new("GitHub.com", None, "O", "R").unwrap();
        app.workspace.focus(card).unwrap();
        drop(app.put_lines_in_agents_chat(
            card,
            Some(card),
            SECOND.into(),
            mixed_target,
            &[],
            None,
        ));
        assert_eq!(chats(&app), 2);
        assert_eq!(chat_runtime(&app, first_draft).composer.quotes().len(), 2);
        assert_eq!(chat_runtime(&app, unrelated).composer.text().trim(), "");

        // Once the remembered chat cannot take messages, a fresh draft opens.
        chat_runtime_mut(&mut app, first_draft).closed_elsewhere = true;
        assert!(!app.takes_messages(first_draft));
        app.workspace.focus(card).unwrap();
        drop(app.put_lines_in_agents_chat(
            card,
            Some(card),
            THIRD.into(),
            ask.target.clone(),
            &[],
            None,
        ));
        let second_draft = app.workspace.focused().expect("a replacement draft opens");
        assert!(second_draft != card && second_draft != unrelated && second_draft != first_draft);
        assert_eq!(
            chat_runtime(&app, second_draft).composer.text().trim_end(),
            THIRD.trim_end()
        );
        assert_eq!(chat_runtime(&app, unrelated).composer.text().trim(), "");

        // Once the remembered chat is closed, it is forgotten and a fresh draft opens.
        assert!(app.remove_chat_card(second_draft, None).is_some());
        assert!(!app.card_state(second_draft).unwrap().existence.is_open());
        assert!(
            !app.chat_ui
                .pull_request_chats
                .values()
                .any(|remembered| *remembered == second_draft)
        );
        app.workspace.focus(card).unwrap();
        drop(app.put_lines_in_agents_chat(card, Some(card), FOURTH.into(), ask.target, &[], None));
        let third_draft = app
            .workspace
            .focused()
            .expect("a new draft opens after close");
        assert!(
            third_draft != card
                && third_draft != unrelated
                && third_draft != first_draft
                && third_draft != second_draft
        );
        assert_eq!(
            chat_runtime(&app, third_draft).composer.text().trim_end(),
            FOURTH.trim_end()
        );
        assert_eq!(chat_runtime(&app, unrelated).composer.text().trim(), "");
    }

    /// When the pull request has its own checked-out worktree, quoted lines
    /// route to an existing chat beside the pull request pane in that worktree
    /// (such as an unstarted draft), leaving an unrelated chat in the main
    /// checkout untouched and opening no new chat.
    #[test]
    fn lines_route_to_a_chat_beside_in_the_pull_request_worktree() {
        const LINES: &str = "About src/a.rs:6, in pull request #7:\n\n```rs\nlet a;\n```\n\n";
        let (mut app, card, mut ask) = asking("");
        let repo = tempfile::tempdir().unwrap();
        let pr_worktree = repo.path().join(".worktrees/pr-7");
        std::fs::create_dir_all(&pr_worktree).unwrap();
        ask.target.worktree = repo.path().to_owned();
        let unrelated = live_chat_in(&mut app, Provider::Claude, repo.path(), Some("unrelated"));
        let beside = draft_chat_in(&mut app, Provider::Claude, &pr_worktree);
        // Known once both are open: a chat in a worktree that is listed already
        // would open that worktree's own view, without the pull request.
        app.known_worktree_roots
            .extend([repo.path().to_owned(), pr_worktree.clone()]);
        app.workspace.focus(card).unwrap();
        assert_eq!(app.chat_beside(card, repo.path()), Some(unrelated));
        assert_eq!(app.chat_beside(card, &pr_worktree), Some(beside));

        let shown = Shown {
            worktree: Some(pr_worktree.clone()),
            ..Shown::default()
        };
        let work = work_from_shown(shown, false);
        assert!(work.workers.is_empty());
        assert_eq!(work.worktree.as_deref(), Some(pr_worktree.as_path()));

        drop(app.put_lines_in_agents_chat(
            card,
            Some(card),
            LINES.into(),
            ask.target,
            &work.workers,
            work.worktree,
        ));

        assert_eq!(
            chat_runtime(&app, beside).composer.text().trim_end(),
            LINES.trim_end()
        );
        assert_eq!(chat_runtime(&app, unrelated).composer.text().trim(), "");
        assert_eq!(chats(&app), 2);
    }

    /// A discussion question routes to an existing chat beside the pull request
    /// pane when the lookup resolves the pull request's own worktree, leaving
    /// an unrelated chat in the main checkout untouched.
    #[test]
    fn a_question_routes_to_a_chat_beside_in_the_pull_request_worktree() {
        let (mut app, card, mut ask) = asking("Why two reads?");
        let repo = tempfile::tempdir().unwrap();
        let pr_worktree = repo.path().join(".worktrees/pr-7");
        std::fs::create_dir_all(&pr_worktree).unwrap();
        ask.target.worktree = repo.path().to_owned();
        let unrelated = live_chat_in(&mut app, Provider::Claude, repo.path(), Some("unrelated"));
        let beside = draft_chat_in(&mut app, Provider::Claude, &pr_worktree);
        // Known once both are open: a chat in a worktree that is listed already
        // would open that worktree's own view, without the pull request.
        app.known_worktree_roots
            .extend([repo.path().to_owned(), pr_worktree.clone()]);
        app.workspace.focus(card).unwrap();

        drop(app.put_in_agents_chat(card, ask, &[], Some(pr_worktree)));

        assert_eq!(
            chat_runtime(&app, beside).composer.text().trim_end(),
            format!("{ABOUT}\n\nWhy two reads?")
        );
        assert_eq!(chat_runtime(&app, unrelated).composer.text().trim(), "");
        assert_eq!(chats(&app), 2);
    }

    /// A pull request pane on another device quotes into a chat beside it on
    /// that same device in the repository's checkout, ignoring primary chats,
    /// and refuses to draft a local chat when no such chat is open.
    #[test]
    fn elsewhere_pull_request_lines_use_a_chat_beside_on_that_device_or_refuse() {
        use crate::app::device_keys::{away, place_card_on};

        const FIRST: &str = "About src/a.rs:6, in pull request #7:\n\n```rs\nlet a;\n```\n\n";
        const SECOND: &str = "About src/a.rs:12, in pull request #7:\n\n```rs\nlet b;\n```\n\n";
        let (mut app, card, mut ask) = asking("");
        let repo = tempfile::tempdir().unwrap();
        ask.target.worktree = repo.path().to_owned();
        let primary = live_chat_in(&mut app, Provider::Claude, repo.path(), Some("primary"));
        let remote = live_chat_in(&mut app, Provider::Claude, repo.path(), Some("remote"));
        place_card_on(&mut app, card, away());
        place_card_on(&mut app, remote, away());
        app.workspace.focus(card).unwrap();
        assert_eq!(app.chat_beside(card, &ask.target.worktree), Some(remote));

        drop(app.put_lines_in_agents_chat(
            card,
            Some(card),
            FIRST.into(),
            ask.target.clone(),
            &[],
            None,
        ));
        assert_eq!(
            chat_runtime(&app, remote).composer.text().trim_end(),
            FIRST.trim_end()
        );
        assert_eq!(chat_runtime(&app, primary).composer.text().trim(), "");
        assert_eq!(chats(&app), 2);
        assert!(
            app.status
                .as_ref()
                .is_some_and(|notice| notice.message.starts_with("The lines are in")),
            "it isn't known to have worked on this, so its name is said"
        );

        // Without an open chat beside it on that device, the window refuses
        // instead of hijacking the primary chat or drafting a local one.
        chat_runtime_mut(&mut app, remote).closed_elsewhere = true;
        assert_eq!(app.chat_beside(card, &ask.target.worktree), None);
        app.workspace.focus(card).unwrap();
        drop(app.put_lines_in_agents_chat(card, Some(card), SECOND.into(), ask.target, &[], None));
        assert_eq!(chat_runtime(&app, primary).composer.text().trim(), "");
        assert_eq!(chats(&app), 2);
        assert_eq!(
            app.status.as_ref().map(|notice| notice.message.as_str()),
            Some(crate::app::device_refusals::elsewhere_notice(away()).as_str())
        );
    }
}
