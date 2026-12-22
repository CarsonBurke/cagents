//! A chat about some of the board's work, whose draft quotes the comments the
//! person left on it. The daemon hears that an agent was given a comment only
//! once the conversation shows a message that carries it, so a draft that is
//! closed, a send that fails and a restart all leave it waiting.
use super::*;
use crate::{
    app::work_ui::transport,
    candidates::{items::ItemRequest, quoted},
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

    /// Tells the daemon which of the comments `card`'s draft quoted the
    /// conversation now shows as sent.
    pub(super) fn give_carried_comments(&mut self, card: CardId) -> Task<Message> {
        let Some(quoted) = self.durable.chat_draft_comments.get(&card) else {
            return Task::none();
        };
        match self.chat_ui.giving_comments.get(&card) {
            Some(Giving::Sent) => return Task::none(),
            Some(Giving::FailedAt(at)) if at.elapsed() < RETRY => return Task::none(),
            Some(Giving::FailedAt(_)) | None => {}
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return Task::none();
        };
        let snapshot = &runtime.snapshot;
        let mut sent = false;
        let comments: Vec<_> = user_messages(snapshot)
            .inspect(|_| sent = true)
            .flat_map(|(_, message)| quoted::carried(quoted, message))
            .collect();
        if comments.is_empty() {
            // What was sent first carries none of them, and nothing is still
            // on its way: the person took them out, so they wait.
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
            return Task::none();
        }
        let session = runtime.session.id;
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
