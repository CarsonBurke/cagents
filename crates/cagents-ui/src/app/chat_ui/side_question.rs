//! `/btw`: a quick question asked beside the conversation.
//!
//! The provider answers it from the conversation's context, without tools,
//! while a turn keeps running, and the answer never enters the transcript.
//! So it is shown in a card docked on the composer rather than as a message,
//! and goes when the reader puts it away. Asking again while the card is open
//! carries the questions it already answered, as the CLI does; putting it
//! away forgets them.

use super::*;
use cosmic::iced::widget::markdown as rich;

/// The name the composer answers itself, whatever the provider lists.
pub(super) const COMMAND: &str = "btw";

/// What the slash menu says `/btw` does.
pub(super) const DESCRIPTION: &str = "Ask a quick question that stays out of the chat";

/// How long a question waits for its answer before the card says none is
/// coming. Claude Code gives up on one after ten minutes; this is the bound
/// for a provider that never says.
const ANSWER_DEADLINE: std::time::Duration = std::time::Duration::from_secs(12 * 60);

/// Codex has no published `/btw` timeout, so stop waiting sooner than Claude's
/// ten-minute limit.
const CODEX_ANSWER_DEADLINE: std::time::Duration = std::time::Duration::from_secs(3 * 60);

/// The tallest a question grows before it scrolls, so a long question never
/// pushes the answer out of the card.
const QUESTION_HEIGHT: f32 = 84.0;

/// The tallest an answer grows before it scrolls, so a long one leaves the
/// transcript in view.
const ANSWER_HEIGHT: f32 = 280.0;

fn answer_deadline(provider: Provider) -> std::time::Duration {
    match provider {
        Provider::Codex => CODEX_ANSWER_DEADLINE,
        _ => ANSWER_DEADLINE,
    }
}

/// The question a draft reading `/btw [question]` asks, which may be empty,
/// or `None` for any other draft.
pub(super) fn invocation(draft: &str) -> Option<&str> {
    let rest = draft.trim().strip_prefix(completion::COMMAND_SIGIL)?;
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    rest[..end]
        .eq_ignore_ascii_case(COMMAND)
        .then(|| rest[end..].trim())
}

/// The side questions open on a composer.
pub(super) struct Thread {
    /// Exchanges answered before the current one, oldest first.
    earlier: Vec<chat::SideExchange>,
    current: Exchange,
}

struct Exchange {
    id: String,
    question: String,
    state: State,
}

enum State {
    Asking,
    Answered {
        text: Arc<str>,
        markdown: Arc<[rich::Item]>,
        fences: crate::code_fence::Fences,
    },
    /// The provider said why it gave no answer.
    Failed(String),
    /// The card concluded no answer is coming, as the connection dropped,
    /// the provider stopped or the deadline passed. An answer that arrives
    /// after all still takes its place.
    Lost(String),
    /// Sending it was never confirmed. Its answer is still taken, and once
    /// nothing is left to give one, that is said instead.
    Unconfirmed(String),
}

impl Exchange {
    /// The draft that asked the question, and asks it again.
    fn draft(&self) -> String {
        format!("{}{COMMAND} {}", completion::COMMAND_SIGIL, self.question)
    }
}

impl Thread {
    /// Asks `question` after what `open` already answered, if anything.
    /// `open` stays as it is, so a question that can't be asked leaves the
    /// card showing what it did.
    fn ask(open: Option<&Self>, question: String) -> (Self, chat::SideQuestion) {
        let mut earlier = Vec::new();
        if let Some(open) = open {
            earlier.clone_from(&open.earlier);
            if let State::Answered { text, .. } = &open.current.state {
                earlier.push(chat::SideExchange {
                    question: open.current.question.clone(),
                    answer: text.to_string(),
                });
            }
        }
        // The newest exchanges are what a follow-up is most likely about.
        let excess = earlier
            .len()
            .saturating_sub(chat::SideQuestion::MAX_HISTORY);
        earlier.drain(..excess);
        while earlier
            .iter()
            .map(|exchange| exchange.question.len() + exchange.answer.len())
            .sum::<usize>()
            > chat::SideQuestion::MAX_HISTORY_BYTES
        {
            earlier.remove(0);
        }
        let id = uuid::Uuid::new_v4().to_string();
        let request = chat::SideQuestion {
            id: id.clone(),
            question: question.clone(),
            history: earlier.clone(),
        };
        let thread = Self {
            earlier,
            current: Exchange {
                id,
                question,
                state: State::Asking,
            },
        };
        (thread, request)
    }

    /// Takes `answer` if it is for the question still waiting. Any other
    /// window's question, or one this card has moved on from, is not.
    fn answer(&mut self, answer: chat::SideAnswer, theme: crate::settings::SyntaxTheme) -> bool {
        if answer.id != self.current.id
            || !matches!(
                self.current.state,
                State::Asking | State::Lost(_) | State::Unconfirmed(_)
            )
        {
            return false;
        }
        self.current.state = match answer.outcome {
            chat::SideOutcome::Answered(text) => {
                let markdown = crate::code_fence::parse(&text);
                let mut fences = crate::code_fence::Fences::default();
                fences.sync(theme, [&markdown]);
                State::Answered {
                    markdown,
                    fences,
                    text: text.into(),
                }
            }
            chat::SideOutcome::Failed(reason) => State::Failed(reason),
        };
        true
    }

    pub(super) fn sync_syntax_theme(&mut self, theme: crate::settings::SyntaxTheme) {
        if let State::Answered {
            markdown, fences, ..
        } = &mut self.current.state
        {
            fences.sync(theme, [&*markdown]);
        }
    }

    /// Settles a question still waiting that the provider refused.
    fn fail(&mut self, id: Option<&str>, reason: impl Into<String>) {
        if id.is_none_or(|id| id == self.current.id) && matches!(self.current.state, State::Asking)
        {
            self.current.state = State::Failed(reason.into());
        }
    }

    /// Settles a question still waiting that the card expects no answer to.
    fn lose(&mut self, id: Option<&str>, reason: impl Into<String>) {
        if id.is_none_or(|id| id == self.current.id) && matches!(self.current.state, State::Asking)
        {
            self.current.state = State::Lost(reason.into());
        }
    }

    /// Says that question `id` may not have been sent, while its answer is
    /// still looked for.
    fn unconfirm(&mut self, id: &str, reason: String) {
        if id == self.current.id && matches!(self.current.state, State::Asking) {
            self.current.state = State::Unconfirmed(reason);
        }
    }

    /// Settles the question once nothing is left to answer it, including one
    /// whose answer was still looked for though its sending wasn't confirmed.
    fn abandon(&mut self, reason: impl Into<String>) {
        if matches!(self.current.state, State::Asking | State::Unconfirmed(_)) {
            self.current.state = State::Lost(reason.into());
        }
    }

    /// Whether the question got no answer, as far as the card knows.
    fn is_unanswered(&self) -> bool {
        matches!(self.current.state, State::Failed(_) | State::Lost(_))
    }

    fn answer_text(&self) -> Option<Arc<str>> {
        match &self.current.state {
            State::Answered { text, .. } => Some(text.clone()),
            _ => None,
        }
    }
}

/// Whether a send that failed with `reason` may still have reached the
/// provider: its acknowledgement was lost, not refused.
fn unconfirmed(reason: &str) -> bool {
    // One whose conversation stopped meanwhile has no one left to answer it.
    chat::failure::unacknowledged(reason)
        && chat::failure::DeliveryOutcome::parse(reason).is_none_or(|outcome| outcome.notice)
}

impl Runtime {
    /// Why `question`, the draft's `/btw` question, can't be asked now, or
    /// `None` when it can. Enter and Send say it at the composer, and Send's
    /// tooltip before it is pressed.
    /// `fresh_available` is whether the pane may offer a fresh conversation
    /// in place of this one, which changes the way back it shows.
    pub(super) fn side_question_refusal(
        &self,
        question: &str,
        fresh_available: bool,
    ) -> Option<String> {
        let provider = self.session.launch.provider;
        let label = provider.label();
        // A provider with no way to answer one is said first, since waiting
        // or reopening would not help. Whether this version of it can is
        // known only once it is running and has said so.
        if self.is_draft() {
            Some("Send a first message, then ask a side question.".into())
        } else if self.start_blocked.is_some() || self.queued.is_some() {
            Some("Wait for your first message to send, then ask a side question.".into())
        } else if !chat::SideQuestion::native(provider) {
            Some(chat::SideQuestion::unavailable(provider))
        } else if self.snapshot.read_only_reason.is_some() {
            Some("This chat is read-only, so it can't answer a side question.".into())
        } else if self.reconnects_quietly() {
            // The pane shows no steps, as the chat is back in a moment.
            Some("This chat is reconnecting by itself. Ask again in a moment.".into())
        } else if (self.provider_stopped() && !self.can_send_after_idle_resume())
            || self.disconnected
        {
            let why = if self.provider_stopped() {
                format!("{label} isn't running, so it can't answer a side question.")
            } else {
                "This chat isn't connected, so it can't answer a side question.".into()
            };
            // The pane's way back is the way back, as for a message.
            Some(match self.way_back("ask again", fresh_available) {
                Some(step) => format!("{why} {step}"),
                None => format!("{why} The steps above say how to go on."),
            })
        } else if !self.snapshot.ready && !self.can_send_after_idle_resume() {
            Some(format!("{label} is still starting. Ask again in a moment."))
        } else if !self.snapshot.capabilities.side_questions {
            Some(chat::SideQuestion::unavailable(provider))
        } else if self
            .side_question
            .as_ref()
            .is_some_and(|thread| matches!(thread.current.state, State::Asking))
        {
            // A second question would take the card from the first.
            Some(format!(
                "{label} is still answering your last side question. Wait for the answer, or dismiss it, then ask again."
            ))
        } else if question.is_empty() {
            Some("Write a question after /btw.".into())
        } else if !self.attachments.is_empty() {
            Some("A side question can't carry attachments. Remove them, or send a message.".into())
        } else if self.attachment_inserts.count() > 0 {
            Some("Wait for the paste to finish, then ask again.".into())
        } else {
            None
        }
    }
}

impl Cagents {
    /// Asks the draft's `/btw` question, beside whatever the conversation is
    /// doing. Nothing is queued: the answer does not wait for a turn.
    ///
    /// Unlike a message, it goes before its leaving the composer is on disk,
    /// and nothing records it as on its way: no window after this one shows
    /// its answer, so one opened after a kill does better to have it to ask
    /// again.
    pub(super) fn ask_side_question(&mut self, target: Target) -> Task<Message> {
        let fresh_available = self.chat_offers_fresh_conversation(target.card);
        let starting = self.chat_start_refuses_sending(target.card);
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let draft = runtime.composer.text();
        let Some(question) = invocation(&draft) else {
            return Task::none();
        };
        if starting {
            let label = runtime.session.launch.provider.label();
            runtime.note_attempt(format!("{label} is still starting. Ask again in a moment."));
            return Task::none();
        }
        if let Some(refusal) = runtime.side_question_refusal(question, fresh_available) {
            runtime.note_attempt(refusal);
            return Task::none();
        }
        if runtime.can_send_after_idle_resume() {
            let revision = runtime.revision;
            return self.wake_parked_chat(
                target,
                IdleResumeAction::Submit {
                    revision,
                    mode: PromptMode::Send,
                },
            );
        }
        let Some(handle) = runtime.handle().cloned() else {
            runtime.note_attempt("This chat isn't connected. Ask again once it reconnects.");
            return Task::none();
        };
        let (thread, request) = Thread::ask(runtime.side_question.as_ref(), question.to_owned());
        if let Err(refusal) = request.validate() {
            runtime.note_attempt(refusal);
            return Task::none();
        }
        runtime.side_question = Some(thread);
        runtime.finish_history_walk_after_send(&[]);
        let id = request.id.clone();
        cosmic::task::future(async move {
            let result =
                tokio::task::spawn_blocking(move || handle.send(Command::SideQuestion(request)))
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|result| result);
            Message::ChatUi(Action::SideQuestionSent(target, id, result))
        })
    }

    /// The provider took the question, or said why not. Taken, its answer
    /// arrives on its own, or the card stops waiting at the deadline.
    pub(super) fn side_question_sent(
        &mut self,
        target: Target,
        id: String,
        result: Result<(), String>,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let deadline = answer_deadline(runtime.session.launch.provider);
        let provider = runtime.session.launch.provider.label();
        if runtime.side_question.is_none() {
            return Task::none();
        }
        match result {
            // The question may have reached the provider all the same, so
            // its answer is still taken if it comes.
            Err(reason) if unconfirmed(&reason) => {
                runtime.settle_side_question(|thread| {
                    thread.unconfirm(
                        &id,
                        format!("{provider} hasn't confirmed it got this question. If it answers, the answer shows here."),
                    );
                });
                Task::none()
            }
            Err(reason) => {
                runtime.settle_side_question(|thread| thread.fail(Some(&id), reason));
                Task::none()
            }
            Ok(()) => cosmic::task::future(async move {
                tokio::time::sleep(deadline).await;
                Message::ChatUi(Action::SideQuestionExpired(target, id))
            }),
        }
    }

    /// The deadline for question `id` passed; if it is still waiting, the
    /// card says no answer is coming.
    pub(super) fn side_question_expired(&mut self, target: Target, id: &str) {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return;
        };
        let provider = runtime.session.launch.provider.label();
        runtime.settle_side_question(|thread| {
            thread.lose(
                Some(id),
                format!("{provider} didn't answer in time. Try again."),
            );
        });
    }

    pub(super) fn side_answered(&mut self, target: Target, answer: chat::SideAnswer) {
        if let Some(runtime) = self.chat_runtime_mut(target) {
            let theme = runtime.syntax_theme;
            runtime.settle_side_question(|thread| {
                thread.answer(answer, theme);
            });
        }
    }

    /// Puts the card away, and the keyboard back in the composer.
    pub(super) fn dismiss_side_question(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if runtime.side_question.take().is_none() {
            return Task::none();
        }
        self.rest_after_answer_key(target.card);
        iced::widget::operation::focus(card_control_id(target.card, "chat-composer"))
            .map(cosmic::Action::App)
    }

    pub(super) fn copy_side_answer(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let Some((id, text)) = runtime.side_question.as_ref().and_then(|thread| {
            thread
                .answer_text()
                .map(|text| (thread.current.id.clone(), text))
        }) else {
            return Task::none();
        };
        let write = text_copy::write_shared_literal(text);
        let feedback = runtime.tell_copy(text_copy::CopyKey::SideAnswer(id), None);
        Task::batch([write, feedback])
    }

    /// The focused pane's side question, which an Escape nothing else took
    /// puts away.
    pub(in crate::app) fn focused_side_question(&self) -> Option<Target> {
        let card = self.workspace.focused()?;
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return None;
        };
        runtime.side_question.as_ref().map(|_| runtime.target)
    }
}

impl Runtime {
    /// Applies `settle` to the open side question. One that ends up without an
    /// answer is given back to be asked again, and withdrawn if its answer
    /// comes after all.
    fn settle_side_question(&mut self, settle: impl FnOnce(&mut Thread)) {
        let Some(thread) = &mut self.side_question else {
            return;
        };
        let was_unanswered = thread.is_unanswered();
        settle(thread);
        let unanswered = thread.is_unanswered();
        // An answer also withdraws an earlier copy given back, since the same
        // question may have been typed again.
        if unanswered == was_unanswered && thread.answer_text().is_none() {
            return;
        }
        let draft = thread.current.draft();
        if unanswered {
            self.give_back(draft);
        } else {
            self.withdraw_given_back(&draft);
        }
    }

    /// A question that will get no answer now that the connection is gone.
    pub(super) fn side_question_lost(&mut self) {
        self.settle_side_question(|thread| {
            thread.abandon(
                "The chat disconnected before the answer arrived. Ask again once it reconnects.",
            );
        });
    }

    /// A question that will get no answer because the provider stopped.
    pub(super) fn side_question_stopped(&mut self) {
        let provider = self.session.launch.provider.label();
        self.settle_side_question(|thread| {
            thread.abandon(format!("{provider} stopped before it answered."));
        });
    }

    /// The card docked on the composer: the question, then its answer, the
    /// wait for one, or why there is none.
    pub(super) fn side_question_view(&self) -> Option<Element<'_, Message>> {
        let thread = self.side_question.as_ref()?;
        let target = self.target;
        let provider = self.session.launch.provider.label();
        let mut header: Vec<Element<'_, Message>> = vec![
            design::caption("Side question · not added to the chat")
                .width(Length::Fill)
                .into(),
        ];
        if thread.answer_text().is_some() {
            let copied = self.copy_feedback.as_ref().is_some_and(|feedback| {
                matches!(&feedback.key, text_copy::CopyKey::SideAnswer(id) if id == &thread.current.id)
                    && feedback.refusal.is_none()
            });
            header.push(small_icon(
                if copied { Icon::Check } else { Icon::Copy },
                if copied { "Copied" } else { "Copy answer" },
                Action::CopySideAnswer(target),
            ));
        }
        header.push(small_icon(
            Icon::Close,
            crate::interaction::RichTip::new("Dismiss").shortcut("Escape"),
            Action::DismissSideQuestion(target),
        ));
        let body: Element<'_, Message> = match &thread.current.state {
            State::Asking => widget::row::with_children(vec![
                crate::ui_controls::activity_spinner(
                    f32::from(design::COMPACT_ICON_SIZE),
                    design::accent_color,
                ),
                design::caption(format!("{provider} is answering…")).into(),
            ])
            .spacing(step::GAP_S)
            .align_y(Alignment::Center)
            .into(),
            State::Answered {
                markdown, fences, ..
            } => widget::container(
                widget::scrollable(
                    crate::code_fence::view(
                        markdown,
                        design::markdown_settings(
                            &cosmic::theme::active(),
                            design::TEXT_TRANSCRIPT,
                        ),
                        fences,
                    )
                    .map(move |uri| action(Action::OpenSharedUrl(target, uri.as_str().into()))),
                )
                // A link at its edge keeps all of its outline.
                .overhang(design::BORDER_WIDTH)
                .width(Length::Fill),
            )
            .max_height(ANSWER_HEIGHT)
            .into(),
            State::Failed(reason) | State::Lost(reason) | State::Unconfirmed(reason) => {
                widget::row::with_children(vec![
                    crate::ui_controls::passive_icon(Icon::Warning, design::COMPACT_ICON_SIZE),
                    design::caption(reason.as_str())
                        .class(cosmic::theme::Text::Custom(design::warning_text))
                        .wrapping(iced::widget::text::Wrapping::Word)
                        .width(Length::Fill)
                        .into(),
                ])
                .spacing(step::GAP_S)
                .align_y(Alignment::Center)
                .into()
            }
        };
        let question: Element<'_, Message> = widget::container(
            widget::scrollable(
                design::transcript_name(thread.current.question.as_str())
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .width(Length::Fill),
            )
            .width(Length::Fill),
        )
        .max_height(QUESTION_HEIGHT)
        .into();
        let mut column: Vec<Element<'_, Message>> = vec![
            widget::row::with_children(header)
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center)
                .into(),
            question,
            body,
        ];
        if thread.is_unanswered() && self.history.waits_to_be_recalled(&thread.current.draft()) {
            column.push(
                design::caption("To ask it again, press Up at the start of the composer.")
                    .wrapping(iced::widget::text::Wrapping::Word)
                    .into(),
            );
        }
        // The composer below still sends to the conversation, which a reader
        // following up on the answer would not expect.
        if thread.answer_text().is_some() {
            column.push(
                design::caption(
                    "Ask a follow-up with /btw. Anything else you send goes to the chat.",
                )
                .wrapping(iced::widget::text::Wrapping::Word)
                .into(),
            );
        }
        Some(
            widget::container(widget::column::with_children(column).spacing(step::GAP_S))
                .id(card_control_id(target.card, "chat-side-question"))
                .width(Length::Fill)
                .padding(step::GAP_S)
                .class(design::surface(
                    Some(design::sunken),
                    [design::RADIUS_M, design::RADIUS_M, 0.0, 0.0],
                    false,
                ))
                .into(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answered(thread: &mut Thread, text: &str) {
        let id = thread.current.id.clone();
        assert!(thread.answer(
            chat::SideAnswer::answered(id, text),
            crate::settings::SyntaxTheme::default(),
        ));
    }

    #[test]
    fn only_btw_at_the_head_of_a_draft_is_a_side_question() {
        assert_eq!(invocation("/btw what changed?"), Some("what changed?"));
        assert_eq!(invocation("  /BTW   spaced  "), Some("spaced"));
        assert_eq!(invocation("/btw"), Some(""));
        assert_eq!(
            invocation("/btw\non the next line"),
            Some("on the next line")
        );
        assert_eq!(invocation("/btwx question"), None);
        assert_eq!(invocation("by the way /btw question"), None);
        assert_eq!(invocation("btw question"), None);
    }

    #[test]
    fn a_follow_up_carries_what_the_card_already_answered() {
        let (mut thread, first) = Thread::ask(None, "first".into());
        assert!(first.history.is_empty());
        answered(&mut thread, "one");
        let (mut thread, second) = Thread::ask(Some(&thread), "second".into());
        assert_eq!(
            second.history,
            vec![chat::SideExchange {
                question: "first".into(),
                answer: "one".into(),
            }]
        );
        // A question with no answer is not context for the next one.
        thread.fail(None, "lost");
        let (_, third) = Thread::ask(Some(&thread), "third".into());
        assert_eq!(third.history.len(), 1);
        assert!(third.validate().is_ok());
        // Asking leaves the open card as it was, for a question that can't
        // be asked.
        let (_, oversized) = Thread::ask(
            Some(&thread),
            "x".repeat(chat::SideQuestion::MAX_QUESTION + 1),
        );
        assert!(oversized.validate().is_err());
        assert!(matches!(thread.current.state, State::Failed(_)));
        assert_eq!(thread.earlier.len(), 1);
    }

    #[test]
    fn a_follow_up_keeps_the_newest_exchanges_within_the_bounds() {
        let mut thread = None;
        for index in 0..chat::SideQuestion::MAX_HISTORY + 3 {
            let (mut next, _) = Thread::ask(thread.as_ref(), format!("question {index}"));
            answered(&mut next, &"a".repeat(64 * 1024));
            thread = Some(next);
        }
        let (_, request) = Thread::ask(thread.as_ref(), "last".into());
        assert!(request.validate().is_ok());
        assert!(request.history.len() <= chat::SideQuestion::MAX_HISTORY);
        let newest = chat::SideQuestion::MAX_HISTORY + 2;
        assert_eq!(
            request
                .history
                .last()
                .map(|exchange| exchange.question.as_str()),
            Some(format!("question {newest}").as_str())
        );
    }

    #[test]
    fn an_answer_is_taken_once_and_only_for_the_question_waiting() {
        let theme = crate::settings::SyntaxTheme::default();
        let (mut thread, request) = Thread::ask(None, "question".into());
        assert!(!thread.answer(
            chat::SideAnswer::answered("another window", "theirs"),
            theme,
        ));
        assert!(thread.answer_text().is_none());
        assert!(thread.answer(
            chat::SideAnswer::answered(request.id.clone(), "**ours**"),
            theme,
        ));
        assert_eq!(thread.answer_text().as_deref(), Some("**ours**"));
        // A late refusal of the same question changes nothing.
        thread.fail(Some(&request.id), "late");
        assert!(!thread.answer(chat::SideAnswer::failed(request.id, "again"), theme));
        assert_eq!(thread.answer_text().as_deref(), Some("**ours**"));
    }

    #[test]
    fn an_answer_that_arrives_after_all_replaces_the_card_s_guess() {
        let theme = crate::settings::SyntaxTheme::default();
        let (mut thread, request) = Thread::ask(None, "question".into());
        thread.lose(None, "disconnected");
        assert!(matches!(thread.current.state, State::Lost(_)));
        assert!(thread.answer(
            chat::SideAnswer::answered(request.id.clone(), "late"),
            theme,
        ));
        assert_eq!(thread.answer_text().as_deref(), Some("late"));
        // A provider's own refusal is final.
        let (mut thread, request) = Thread::ask(None, "question".into());
        thread.fail(Some(&request.id), "refused");
        assert!(!thread.answer(chat::SideAnswer::answered(request.id, "late"), theme));
    }

    #[test]
    fn side_answer_code_blocks_follow_the_chat_syntax_theme() {
        use super::super::tests::{chat_runtime, live_chat_for_provider};
        use crate::agent::Provider;
        use crate::settings::{AppTheme, SyntaxTheme};

        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("btw-code"));
        let target = chat_runtime(&app, card).target;
        let (thread, request) = Thread::ask(None, "show me rust".into());
        let nord = SyntaxTheme::App(AppTheme::Nord);
        {
            let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
                unreachable!()
            };
            runtime.set_syntax_theme(nord);
            runtime.side_question = Some(thread);
        }
        let body = "Here it is:\n\n```rust\nfn main() {}\n```\n";
        app.side_answered(target, chat::SideAnswer::answered(request.id, body));

        let check_theme = |app: &Cagents, expected: SyntaxTheme| {
            let thread = chat_runtime(app, card).side_question.as_ref().unwrap();
            let State::Answered {
                markdown, fences, ..
            } = &thread.current.state
            else {
                panic!("expected answered side question");
            };
            let mut found = 0usize;
            crate::code_fence::code_blocks(markdown, &mut |_, _| found += 1);
            assert_eq!(found, 1, "fenced block should parse as code block");
            assert_eq!(fences.theme(), Some(expected));
        };
        check_theme(&app, nord);

        if let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) {
            runtime.set_syntax_theme(SyntaxTheme::InspiredGitHub);
        }
        check_theme(&app, SyntaxTheme::InspiredGitHub);
    }

    #[test]
    fn a_refused_question_says_why_in_the_card() {
        let (mut thread, request) = Thread::ask(None, "question".into());
        thread.fail(Some("an older question"), "not this one");
        assert!(matches!(thread.current.state, State::Asking));
        thread.fail(
            Some(&request.id),
            "Claude Code couldn't answer (Overloaded).",
        );
        assert!(
            matches!(&thread.current.state, State::Failed(reason) if reason.contains("Overloaded"))
        );
    }

    /// Escape in the message box puts the card away before it stops the turn
    /// the question was asked beside. Pressed twice, it doesn't do both.
    #[test]
    fn an_escape_that_dismissed_the_card_stops_nothing_pressed_again() {
        use super::super::tests::{chat_runtime, chat_runtime_mut, live_chat_for_provider};
        use crate::agent::Provider;
        use crate::app::tests::Keyboard;
        use keyboard::key::Named;

        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("btw-escape"));
        let runtime = chat_runtime_mut(&mut app, card);
        Arc::make_mut(&mut runtime.snapshot).busy = true;
        runtime.side_question = Some(Thread::ask(None, "why?".into()).0);
        drop(app.workspace.resize_viewport(1600.0));
        let composer = card_control_id(card, "chat-composer");
        let asks_for_a_stop = |window: &mut Keyboard<'_>| {
            let (messages, _) = window.deliver(Named::Escape);
            messages
                .iter()
                .any(|message| matches!(message, Message::ChatUi(Action::Interrupt(..))))
        };
        let mut window = Keyboard::new(&mut app);
        window.focus(&composer);
        window.press(Named::Escape);
        assert!(chat_runtime(window.app, card).side_question.is_none());
        assert_eq!(window.focused(), Some(composer));
        assert!(!asks_for_a_stop(&mut window), "it put the card away");

        chat_runtime(window.app, card).composer_rests.set(None);
        assert!(asks_for_a_stop(&mut window), "the next is one of its own");
    }

    /// Every reason a `/btw` can't be asked reaches the composer, those
    /// Send would only be disabled for included, and leaves the draft and the
    /// open card as they were.
    #[test]
    fn a_side_question_that_cannot_be_asked_says_why_at_the_composer() {
        use super::super::tests::{chat_runtime, live_chat_for_provider};
        use crate::agent::Provider;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let submit = |app: &mut Cagents, card: CardId, prepare: &dyn Fn(&mut Runtime)| {
            let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
                unreachable!()
            };
            prepare(runtime);
            runtime.drop_attempt_note();
            runtime.replace_draft(text_editor::Content::with_text("/btw why?"));
            let target = runtime.target;
            drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
            let runtime = chat_runtime(app, card);
            assert_eq!(runtime.composer.text().trim(), "/btw why?");
            runtime
                .composer_note()
                .map(str::to_owned)
                .unwrap_or_default()
        };
        // A provider with no way to answer one says so even once stopped.
        let omp = live_chat_for_provider(&mut app, Provider::Omp, Some("omp"));
        let note = submit(&mut app, omp, &|runtime| {
            Arc::make_mut(&mut runtime.snapshot).exited = true;
        });
        assert_eq!(note, "Oh My Pi doesn't support side questions.");

        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("btw"));
        fn snapshot(runtime: &mut Runtime) -> &mut chat::Snapshot {
            Arc::make_mut(&mut runtime.snapshot)
        }
        // What a stopped, read-only or starting conversation reports about
        // side questions is not yet its own, so the state is what's said.
        let cases: [(&dyn Fn(&mut Runtime), &str); 7] = [
            (
                &|runtime| {
                    let snapshot = snapshot(runtime);
                    snapshot.capabilities.side_questions = false;
                    snapshot.read_only_reason = Some("history".into());
                },
                "read-only",
            ),
            (
                &|runtime| {
                    let snapshot = snapshot(runtime);
                    snapshot.read_only_reason = None;
                    snapshot.exited = true;
                },
                "isn't running",
            ),
            (
                &|runtime| {
                    snapshot(runtime).exited = false;
                    runtime.disconnected = true;
                },
                "isn't connected",
            ),
            (
                &|runtime| {
                    runtime.disconnected = false;
                    runtime.resume_failed = true;
                    let snapshot = snapshot(runtime);
                    snapshot.ready = true;
                    snapshot.capabilities.side_questions = true;
                },
                "isn't running",
            ),
            (
                &|runtime| {
                    runtime.resume_failed = false;
                    let snapshot = snapshot(runtime);
                    snapshot.ready = false;
                    snapshot.capabilities.side_questions = false;
                },
                "still starting",
            ),
            (
                &|runtime| snapshot(runtime).ready = true,
                "This version of Claude Code can't answer side questions",
            ),
            (
                &|runtime| {
                    snapshot(runtime).capabilities.side_questions = true;
                    runtime.side_question = Some(Thread::ask(None, "first?".into()).0);
                },
                "still answering",
            ),
        ];
        for (prepare, said) in cases {
            let note = submit(&mut app, card, prepare);
            assert!(note.contains(said), "{said}: {note}");
        }
        let thread = chat_runtime(&app, card).side_question.as_ref().unwrap();
        assert_eq!(thread.current.question, "first?");
        assert!(matches!(thread.current.state, State::Asking));
    }

    /// A question whose sending was never acknowledged may still have
    /// reached the provider, so its answer is taken when it comes. One the
    /// provider refused is not waited for.
    #[test]
    fn an_unacknowledged_question_still_takes_its_answer() {
        use super::super::tests::{chat_runtime, live_chat_for_provider};
        use crate::agent::Provider;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("btw"));
        let ask = |app: &mut Cagents, sent: Result<(), String>| {
            let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
                unreachable!()
            };
            let snapshot = Arc::make_mut(&mut runtime.snapshot);
            snapshot.ready = true;
            snapshot.capabilities.side_questions = true;
            runtime.side_question = None;
            runtime.replace_draft(text_editor::Content::with_text("/btw why?"));
            let target = runtime.target;
            drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
            let id = chat_runtime(app, card)
                .side_question
                .as_ref()
                .expect("asked")
                .current
                .id
                .clone();
            // It is heard under a dialog opened while it was on its way.
            app.settings_ui.reset_confirm = true;
            drop(app.update(Message::ChatUi(Action::SideQuestionSent(
                target,
                id.clone(),
                sent,
            ))));
            app.settings_ui.reset_confirm = false;
            (target, id)
        };
        for unconfirmed in [
            chat::failure::REQUEST_UNACKNOWLEDGED,
            chat::failure::COMMAND_UNACKNOWLEDGED,
            chat::failure::delivery::UNACKNOWLEDGED_INPUT,
        ] {
            let (target, id) = ask(&mut app, Err(unconfirmed.into()));
            let thread = chat_runtime(&app, card).side_question.as_ref().unwrap();
            assert!(
                matches!(&thread.current.state, State::Unconfirmed(reason) if reason.contains("hasn't confirmed")),
                "{unconfirmed}"
            );
            app.side_answered(target, chat::SideAnswer::answered(id, "because"));
            let thread = chat_runtime(&app, card).side_question.as_ref().unwrap();
            assert_eq!(thread.answer_text().as_deref(), Some("because"));
        }
        // Once the agent has stopped, no answer is coming, and the card stops
        // waiting for one.
        let (_, _) = ask(
            &mut app,
            Err(chat::failure::COMMAND_UNACKNOWLEDGED.to_owned()),
        );
        if let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) {
            runtime.side_question_stopped();
        }
        let thread = chat_runtime(&app, card).side_question.as_ref().unwrap();
        assert!(
            matches!(&thread.current.state, State::Lost(reason) if reason == "Claude Code stopped before it answered.")
        );
        let (target, id) = ask(&mut app, Err("Claude Code refused it".into()));
        app.side_answered(target, chat::SideAnswer::answered(id, "late"));
        let thread = chat_runtime(&app, card).side_question.as_ref().unwrap();
        assert!(
            matches!(&thread.current.state, State::Failed(reason) if reason == "Claude Code refused it")
        );
    }

    /// A live chat that asked "why?" and holds `written` as its draft.
    fn asked(written: &str) -> (Cagents, CardId, Target, String) {
        use super::super::tests::live_app_for;
        let (mut app, card, target) = live_app_for(crate::agent::Provider::Claude, Some("btw"));
        let (thread, request) = Thread::ask(None, "why?".into());
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.side_question = Some(thread);
        runtime.replace_draft(text_editor::Content::with_text(written));
        (app, card, target, request.id)
    }

    /// A question that got no answer comes back to be asked again: to an
    /// empty composer, or by Up where something is being written.
    #[test]
    fn an_unanswered_question_comes_back_without_taking_a_draft_s_place() {
        for written in ["", "meanwhile"] {
            let (mut app, card, target, id) = asked(written);
            // Its sending unconfirmed, the question may still be answered.
            let unconfirmed = chat::failure::REQUEST_UNACKNOWLEDGED.to_owned();
            drop(app.side_question_sent(target, id.clone(), Err(unconfirmed)));
            let runtime = app.chat_runtime_mut(target).unwrap();
            assert_eq!(runtime.composer.text(), written);
            assert!(!runtime.history.waits_to_be_recalled("/btw why?"));

            runtime.side_question_lost();
            if !written.is_empty() {
                assert_eq!(runtime.composer.text(), written);
                assert!(runtime.history.waits_to_be_recalled("/btw why?"));
                runtime.recall(true);
            }
            assert_eq!(runtime.composer.text(), "/btw why?");
            // It is not the draft until it is edited, which then waits.
            assert_eq!(runtime.unsent_text(), written);
            super::super::tests::write(&mut app, card, "really, ");
            let runtime = app.chat_runtime_mut(target).unwrap();
            assert_eq!(runtime.unsent_text(), "really, /btw why?");
            assert!(!runtime.history.is_browsing());
            assert_eq!(
                runtime.unsent_drafts_text().contains("meanwhile"),
                !written.is_empty()
            );

            // Told once more that there is no answer, it doesn't come again.
            app.side_answered(target, chat::SideAnswer::failed(id, "refused"));
            let runtime = app.chat_runtime_mut(target).unwrap();
            assert_eq!(runtime.composer.text(), "really, /btw why?");
            assert!(!runtime.history.waits_to_be_recalled("/btw why?"));
        }
    }

    /// An answer that comes after all withdraws the question, wherever it
    /// waits, unless the reader has made something else of it.
    #[test]
    fn a_question_answered_after_all_is_withdrawn() {
        for (written, recalled, edit, left) in [
            ("", false, "", ""),
            ("meanwhile", false, "", "meanwhile"),
            ("meanwhile", true, "", "meanwhile"),
            ("", false, "so, ", "so, /btw why?"),
        ] {
            let (mut app, card, target, id) = asked(written);
            let runtime = app.chat_runtime_mut(target).unwrap();
            runtime.side_question_lost();
            if recalled {
                runtime.recall(true);
                assert_eq!(runtime.composer.text(), "/btw why?");
            }
            if !edit.is_empty() {
                super::super::tests::write(&mut app, card, edit);
            }
            app.side_answered(target, chat::SideAnswer::answered(id, "because"));
            let runtime = app.chat_runtime_mut(target).unwrap();
            assert_eq!(runtime.composer.text(), left);
            assert!(!runtime.history.is_browsing());
            assert!(!runtime.history.waits_to_be_recalled("/btw why?"));
        }
    }

    /// The question that came back is saved as the draft while there is no
    /// other, so it outlives the window, and never joined to what is written.
    #[test]
    fn a_question_that_came_back_is_saved_where_there_is_no_draft() {
        for (written, saved) in [
            ("", Some("/btw why?")),
            (" ", Some("/btw why?")),
            ("meanwhile", Some("meanwhile")),
        ] {
            let (mut app, card, target, id) = asked(written);
            let runtime = app.chat_runtime_mut(target).unwrap();
            runtime.side_question_lost();
            let draft =
                |app: &mut Cagents| app.persistent_workspace().chat_drafts.get(&card).cloned();
            assert_eq!(draft(&mut app).as_deref(), saved, "{written:?}");
            app.side_answered(target, chat::SideAnswer::answered(id, "because"));
            assert_ne!(draft(&mut app).as_deref(), Some("/btw why?"), "{written:?}");
        }
    }

    /// A message the provider still held when it stopped returns to the
    /// composer by itself, not joined to the question that came back too.
    #[test]
    fn a_question_and_a_queued_message_come_back_apart() {
        use super::super::tests::republish;
        let (mut app, _, target, _) = asked("");
        let runtime = app.chat_runtime_mut(target).unwrap();
        let handle = runtime.handle().unwrap().clone();
        republish(&handle, |snapshot| {
            let queued = chat::QueuedMessage::new("queued".into(), "Then run the tests".into());
            snapshot.queued_messages = vec![queued];
            snapshot.exited = true;
        });
        drop(app.handle_chat_ui(Action::Wake(target, Wake::Changed)));
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert_eq!(runtime.composer.text().trim(), "Then run the tests");
        assert!(runtime.history.waits_to_be_recalled("/btw why?"));
        runtime.recall(true);
        assert_eq!(runtime.composer.text(), "/btw why?");
        assert_eq!(runtime.unsent_text().trim(), "Then run the tests");
    }

    #[test]
    fn copy_side_answer_confirms_copy_and_uses_shorter_codex_deadline() {
        use iced::advanced::{Layout, layout, mouse, widget::Tree};

        assert!(answer_deadline(Provider::Codex) < answer_deadline(Provider::Claude));

        let (mut app, _, target, id) = asked("");
        app.side_answered(
            target,
            chat::SideAnswer::answered(id.clone(), "answer text"),
        );

        let labels = |app: &Cagents| -> Vec<String> {
            let runtime = app.chat_runtime(target).unwrap();
            let mut card = runtime.side_question_view().expect("side question card");
            let renderer = crate::app::tests::headless_renderer();
            let mut tree = Tree::new(card.as_widget());
            let node = card.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(480.0, 900.0)),
            );
            let a11y =
                card.as_widget()
                    .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
            a11y.root()
                .iter()
                .chain(a11y.children())
                .filter_map(|entry| entry.node().label().map(str::to_owned))
                .collect()
        };

        assert!(labels(&app).iter().any(|name| name == "Copy answer"));
        drop(app.copy_side_answer(target));
        let feedback = app
            .chat_runtime(target)
            .unwrap()
            .copy_feedback
            .as_ref()
            .expect("copy feedback recorded");
        assert_eq!(feedback.key, text_copy::CopyKey::SideAnswer(id));
        assert!(feedback.refusal.is_none());
        assert!(labels(&app).iter().any(|name| name == "Copied"));
    }

    #[test]
    fn long_side_question_height_is_capped_above_the_answer() {
        use iced::advanced::{layout, widget::Tree};

        let (mut app, _, target, _) = asked("");
        let long_question = (0..40)
            .map(|line| format!("Question line {line} with plenty of context"))
            .collect::<Vec<_>>()
            .join("\n");
        let (mut thread, request) = Thread::ask(None, long_question);
        answered(&mut thread, "Short answer.");
        app.chat_runtime_mut(target).unwrap().side_question = Some(thread);
        let _ = request;

        let runtime = app.chat_runtime(target).unwrap();
        let mut card = runtime.side_question_view().expect("side question card");
        let renderer = crate::app::tests::headless_renderer();
        let mut tree = Tree::new(card.as_widget());
        let node = card.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(480.0, 2000.0)),
        );
        // 40 lines uncapped would exceed 800 px; capped at QUESTION_HEIGHT (84 px)
        // plus header, short answer, and captions stays well below 300 px.
        assert!(
            node.size().height < 300.0,
            "expected capped card height, got {}",
            node.size().height
        );
    }
}
