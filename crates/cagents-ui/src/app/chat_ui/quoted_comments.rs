//! A chat about some of the board's work, whose draft quotes the comments the
//! person left on it. The daemon hears that an agent was given a comment only
//! once the conversation shows a message that carries it, so a draft that is
//! closed, a send that fails and a restart all leave it waiting.
use super::*;
use crate::{
    app::work_ui::transport,
    candidates::{
        items::{GivenComment, ItemRequest},
        quoted,
    },
    model::TerminalId,
};

/// How long after the daemon could not be told before it is told again.
const RETRY: Duration = Duration::from_secs(30);

/// Telling the daemon which comments a conversation was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Giving {
    Sent,
    FailedAt(Instant),
}

impl Cagents {
    /// Opens a new conversation in `directory` with `text` as its draft and
    /// the caret after it. `quoted` is what of the text quotes comments.
    pub(in crate::app) fn open_quoting_chat(
        &mut self,
        directory: PathBuf,
        text: &str,
        quoted: Vec<quoted::QuotedItem>,
    ) -> Task<Message> {
        let (card, task) =
            self.open_new_native_chat(self.preferred_chat_provider(), Some(directory), false);
        let Some(CardRuntime::Chat(runtime)) = card.and_then(|card| self.cards.get_mut(&card))
        else {
            return task;
        };
        let card = runtime.target.card;
        let mut composer = text_editor::Content::with_text(text);
        composer.perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
        runtime.replace_draft(composer);
        if !quoted.is_empty() {
            Arc::make_mut(&mut self.durable)
                .chat_draft_comments
                .insert(card, quoted);
        }
        self.persist();
        task
    }

    /// Which of the comments `card`'s draft quoted the conversation now shows
    /// as sent, for the daemon to be told of, and the session that has them.
    fn carried_comments(&mut self, card: CardId) -> Option<(Vec<GivenComment>, TerminalId)> {
        let quoted = self.durable.chat_draft_comments.get(&card)?;
        match self.chat_ui.giving_comments.get(&card) {
            Some(Giving::Sent) => return None,
            Some(Giving::FailedAt(at)) if at.elapsed() < RETRY => return None,
            Some(Giving::FailedAt(_)) | None => {}
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return None;
        };
        let snapshot = &runtime.snapshot;
        let mut sent = false;
        let comments: Vec<_> = user_messages(snapshot)
            .inspect(|_| sent = true)
            .flat_map(|(_, message)| quoted::carried(quoted, message))
            .collect();
        if !comments.is_empty() {
            return Some((comments, runtime.session.id));
        }
        // What was sent first carries none of them, and nothing is still on
        // its way: the person took them out, so they wait.
        if sent
            && !snapshot.has_earlier
            && !snapshot.busy
            && runtime.queued.is_none()
            && runtime.commands.is_idle()
            && runtime.commands.unconfirmed().is_empty()
        {
            self.forget_quoted_comments(card);
            self.persist();
        }
        None
    }

    /// Tells the daemon which of the comments `card`'s draft quoted an agent
    /// has now.
    pub(super) fn give_carried_comments(&mut self, card: CardId) -> Task<Message> {
        let Some((comments, session)) = self.carried_comments(card) else {
            return Task::none();
        };
        self.chat_ui.giving_comments.insert(card, Giving::Sent);
        let context = transport::Context::capture();
        cosmic::task::future(async move {
            let given = tokio::task::spawn_blocking(move || {
                let mut client = context
                    .connect_for(
                        false,
                        transport::Purpose::Mutation,
                        request_failure::Activity::ChangeCandidates,
                    )
                    .map_err(|error| error.to_string())?;
                // A daemon too old to keep comments has none to be told of.
                client
                    .candidate_items(
                        context.authority(),
                        ItemRequest::Give {
                            comments,
                            session: Some(session),
                        },
                    )
                    .map(drop)
                    .map_err(|error| error.to_string())
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()));
            Message::ChatUi(Action::CommentsGiven(card, given))
        })
    }

    pub(super) fn comments_given(&mut self, card: CardId, given: Result<(), String>) {
        match given {
            Ok(()) => {
                self.forget_quoted_comments(card);
                self.persist();
            }
            Err(error) => {
                // They wait until it is told, which costs nothing but a
                // second look at them.
                tracing::warn!(%error, "could not record which comments an agent was given");
                self.chat_ui
                    .giving_comments
                    .insert(card, Giving::FailedAt(Instant::now()));
            }
        }
    }

    /// Lets go of what `card`'s draft quoted.
    pub(super) fn forget_quoted_comments(&mut self, card: CardId) {
        self.chat_ui.giving_comments.remove(&card);
        if self.durable.chat_draft_comments.contains_key(&card) {
            Arc::make_mut(&mut self.durable)
                .chat_draft_comments
                .remove(&card);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        attach_start, chat_runtime, chat_runtime_mut, fixture_handle, submit, write,
    };
    use super::*;
    use crate::candidates::items::{Comment, ItemRecord, ItemRef};
    use uuid::Uuid;

    fn about(number: u32, comments: &[(u128, &str)]) -> (ItemRef, ItemRecord) {
        let item = ItemRef {
            project: "/app/.git".into(),
            key: crate::work::ItemKey::Branch(format!("fix-{number}")),
            pull_request: Some(format!("https://github.com/me/app/pull/{number}")),
            worktree: None,
        };
        let comments = comments
            .iter()
            .map(|(id, text)| Comment {
                id: Uuid::from_u128(*id),
                at_unix_ms: 1,
                text: (*text).into(),
                revision: 2,
                place: None,
                earlier_pull_request: None,
                given: None,
            })
            .collect();
        (
            item,
            ItemRecord {
                comments,
                ..ItemRecord::default()
            },
        )
    }

    /// A window with a chat opened about two pull requests with a comment
    /// each.
    fn asking(directory: &Path) -> (Cagents, CardId) {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let (text, quoted) =
            quoted::draft(&[about(7, &[(1, "Sort these")]), about(8, &[(2, "Too long")])]);
        drop(app.open_quoting_chat(directory.to_owned(), &text, quoted));
        let card = app.workspace.focused().unwrap();
        assert!(chat_runtime(&app, card).is_draft(), "nothing is sent yet");
        (app, card)
    }

    /// The conversation as it shows once the provider has `said`.
    fn show(app: &mut Cagents, card: CardId, said: &[&str]) {
        let mut snapshot = (*fixture_handle(app, card, Some("asked")).snapshot()).clone();
        snapshot.generation = chat_runtime(app, card).snapshot.generation + 1;
        snapshot.items = said
            .iter()
            .enumerate()
            .map(|(index, text)| {
                Arc::new(chat::Item {
                    id: format!("u-{index}").into(),
                    role: chat::Role::User,
                    at: None,
                    started_at: None,
                    content: ItemContent::Text {
                        text: (*text).into(),
                        thinking: false,
                        phase: chat::Phase::Final,
                    },
                })
            })
            .collect();
        super::super::show_chat_snapshot_for_test(app, card, snapshot);
    }

    fn given(app: &mut Cagents, card: CardId) -> Option<Vec<u128>> {
        app.carried_comments(card).map(|(comments, session)| {
            assert_eq!(session, chat_runtime(app, card).session.id);
            assert!(comments.iter().all(|comment| comment.revision == 2));
            comments
                .iter()
                .map(|comment| comment.id.as_u128())
                .collect()
        })
    }

    /// The person's words go after the links and comments, and all of it is
    /// the message, which is what counts as giving the comments.
    #[test]
    fn comments_are_given_once_the_conversation_shows_them() {
        let project = tempfile::tempdir().unwrap();
        let (mut app, card) = asking(project.path());
        assert_eq!(
            chat_runtime(&app, card).session.launch.working_directory,
            project.path()
        );
        write(&mut app, card, "Fix these.");
        let message = chat_runtime(&app, card).composer.text();
        assert!(message.starts_with("- https://github.com/me/app/pull/7\n"));
        assert!(message.trim_end().ends_with("  > Too long\n\nFix these."));
        assert_eq!(given(&mut app, card), None, "a draft gives nothing");

        submit(&mut app, card);
        assert_eq!(given(&mut app, card), None, "nor does pressing Send");
        attach_start(&mut app, card, Some("asked"));
        assert_eq!(given(&mut app, card), None, "nor does the agent starting");

        show(&mut app, card, &[&message]);
        assert_eq!(given(&mut app, card), Some(vec![1, 2]));
        drop(app.give_carried_comments(card));
        assert_eq!(given(&mut app, card), None, "it is being told");

        // The daemon could not be told, so it is told again later.
        app.comments_given(card, Err("Restarting".into()));
        assert_eq!(given(&mut app, card), None);
        assert!(app.durable.chat_draft_comments.contains_key(&card));
        app.chat_ui.giving_comments.insert(
            card,
            Giving::FailedAt(Instant::now().checked_sub(RETRY).unwrap()),
        );
        assert_eq!(given(&mut app, card), Some(vec![1, 2]));
        app.comments_given(card, Ok(()));
        assert!(app.durable.chat_draft_comments.is_empty());
        assert_eq!(given(&mut app, card), None);
    }

    #[test]
    fn a_comment_taken_out_of_the_draft_waits() {
        let project = tempfile::tempdir().unwrap();
        for (kept, carries) in [
            (
                "- https://github.com/me/app/pull/8\n  Comment:\n  > Too long\n",
                Some(vec![2]),
            ),
            ("Never mind the comments", None),
        ] {
            let (mut app, card) = asking(project.path());
            chat_runtime_mut(&mut app, card).replace_draft(text_editor::Content::with_text(kept));
            submit(&mut app, card);
            attach_start(&mut app, card, Some("asked"));
            // Still on its way, so what it carries isn't known.
            assert_eq!(given(&mut app, card), None);
            assert!(app.durable.chat_draft_comments.contains_key(&card));

            show(&mut app, card, &[kept]);
            let runtime = chat_runtime_mut(&mut app, card);
            preparation::drain_fixture(runtime);
            assert_eq!(given(&mut app, card), carries);
        }
    }
}
