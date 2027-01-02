//! A reply the provider ended with an error, and the one press that gets it
//! going again.
//!
//! What failed may have edited files or run commands first, so Try again then
//! asks the agent to look at what it did and carry on. Only a message the
//! agent did nothing for is sent again as it was. One refused before it
//! reached the conversation is not one of these: it goes back to the
//! composer.
use super::*;
use chat::failure::FailureKind;

/// What Try again asks of a conversation that holds the reader's message.
const CONTINUE: &str = "Your last turn stopped on an error before it finished. Check what you had already done, then carry on from where you left off.";

/// What Try again asks where the agent may have dropped the message along
/// with the turn it failed. The message follows, so the agent has it either
/// way and knows it is no new request.
const CONTINUE_WITH_MESSAGE: &str = "Your last turn stopped before it finished, and you may no longer have the message it was answering. Check what you had already done for it, then carry on without repeating that work. The message was:";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct FailedReply {
    /// Whether the agent did anything for the message before it failed.
    pub(super) worked: bool,
    /// What Try again can ask, if anything.
    pub(super) request: Option<Request>,
    /// Whether the message is among the loaded rows.
    pub(super) loaded: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Request {
    /// Nothing was done for the message, so it can be answered as it was.
    SendAgain,
    Continue,
    /// ACP drops a refused prompt from what the agent remembers, and an
    /// error answer doesn't say whether the agent kept it.
    ContinueWithMessage,
}

impl Runtime {
    /// The reader's last message, when its reply is what failed last.
    pub(super) fn failed_reply(&self) -> Option<FailedReply> {
        self.settled()
            .then(|| self.failed_reply_at_rest())
            .flatten()
    }

    /// [`Self::failed_reply`], also where another message is about to follow.
    fn failed_reply_at_rest(&self) -> Option<FailedReply> {
        if self.is_draft()
            || self.selected_subagent.is_some()
            || !self.rested()
            || !self.composer_available(false)
            || self.snapshot.read_only_reason.is_some()
            || self.auth_error().is_some()
            || self.unanswered_at_rest().is_some()
            // A later message may have arrived; its own row asks about it.
            // One marked lost has its own row too, and holds nothing back.
            || !self.commands.unconfirmed().iter().all(|message| message.outgoing.lost)
        {
            return None;
        }
        let provider = self.session.launch.provider;
        let outcome = self.finished_outcome();
        if matches!(
            outcome,
            view::TurnOutcome::Stopped | view::TurnOutcome::Unknown
        ) {
            return None;
        }
        let said_failed = outcome == view::TurnOutcome::Failed;
        // The outcome can be missing: an older daemon reported only the error
        // the transcript ends on.
        let ended_on_error = self
            .last_rendered()
            .is_some_and(|item| chat::failure::provider_error_text(provider, item).is_some());
        if !said_failed && !ended_on_error {
            return None;
        }
        let mut reported = false;
        let mut worked = false;
        for (index, item) in self.snapshot.items.iter().enumerate().rev() {
            if item.role == chat::Role::User
                && !matches!(item.content, ItemContent::Delivery { .. })
            {
                if self.steered(index) {
                    worked = true;
                    continue;
                }
                let message = self.last_message();
                // A failed compaction left the conversation as it was.
                if message
                    .as_ref()
                    .and_then(|message| message.text.trim_start().strip_prefix('/'))
                    .and_then(|command| command.split_whitespace().next())
                    == Some(chat::compose::COMPACT_COMMAND)
                {
                    return None;
                }
                let request = if provider.speaks_acp() {
                    self.unkept_messages().map(|unkept| {
                        // Sent again already, it is one message still.
                        let first = &unkept[0];
                        if !worked && unkept.iter().all(|other| other == first) {
                            Request::SendAgain
                        } else {
                            Request::ContinueWithMessage
                        }
                    })
                } else if !worked && reported && message.is_some() {
                    Some(Request::SendAgain)
                } else if reported || provider == Provider::Claude {
                    Some(Request::Continue)
                } else {
                    // Codex and Oh My Pi write what failed a turn into the
                    // conversation, after the message it was answering.
                    // Without it there, the message was refused before it
                    // arrived, and the one here is an older one.
                    return None;
                };
                return Some(FailedReply {
                    worked,
                    request,
                    loaded: true,
                });
            }
            // Codex compacts in a turn of its own, or before it records the
            // message, so the message here may be one it has answered.
            if chat::is_unfinished_compaction(item) {
                return None;
            }
            if chat::failure::provider_error_text(provider, item).is_some() {
                reported = true;
            } else if turn::renders(&item.content) && !chat::is_retry_notice(item) {
                worked = true;
            }
        }
        // The message is further back than what is loaded. All since then is
        // work on it, which is what the agent is asked to carry on from. ACP
        // may have dropped the message, so there the reader says it again.
        let answers_it = self.snapshot.has_earlier && !self.snapshot.has_later && worked;
        (answers_it && (reported || provider == Provider::Claude)).then(|| FailedReply {
            worked,
            request: (!provider.speaks_acp()).then_some(Request::Continue),
            loaded: false,
        })
    }

    /// The last item the transcript draws, other than one saying that a
    /// provider was trying again: what became of that is said after it, or
    /// before it by a history read again since.
    fn last_rendered(&self) -> Option<&Arc<chat::Item>> {
        self.snapshot
            .items
            .iter()
            .rev()
            .find(|item| turn::renders(&item.content) && !chat::is_retry_notice(item))
    }

    /// [`Self::failed_reply`], where `incident` is what ended it and trying
    /// again can answer it. A usage limit, a missing sign-in or a program
    /// that stopped has its own way on, whatever else was reported with it.
    pub(super) fn failed_reply_of(&self, incident: &failure::Incident) -> Option<FailedReply> {
        let mut closing = None;
        for reported in &self.failure_ui.incidents {
            if self.ends_with(reported) {
                if !matches!(
                    reported.kind,
                    None | Some(
                        FailureKind::Capacity
                            | FailureKind::Connection
                            | FailureKind::Interrupted
                            | FailureKind::Blocked
                    )
                ) {
                    return None;
                }
                // What the conversation says ended the turn comes before an
                // error reported beside it.
                closing.get_or_insert(&reported.key);
            }
        }
        // One of them holds the control; the others say what they are.
        (closing == Some(&incident.key))
            .then(|| self.failed_reply())
            .flatten()
    }

    /// Whether `incident`'s notice is how the transcript ends, so that a
    /// caption saying the turn finished with an error would say it twice.
    pub(super) fn ends_with(&self, incident: &failure::Incident) -> bool {
        incident.child_scope.is_none()
            // The line above the composer says the limit, at the same end.
            && (!incident.active_recovery || incident.limits())
            && self
                .turns
                .last()
                .is_some_and(|turn| incident.anchor.as_ref() == Some(&turn.key))
            && (incident.reported_by_provider()
                && self
                    .snapshot
                    .error
                    .as_deref()
                    .is_some_and(|error| !chat::failure::is_notice(error))
                || self
                    .last_rendered()
                    .is_some_and(|item| {
                        chat::failure::provider_error_text(self.session.launch.provider, item)
                            .is_some()
                            && incident.reported_in(&item.id)
                    }))
    }

    /// Whether a failure's notice already says how the settled turn ended.
    pub(super) fn failure_closes(&self) -> bool {
        self.selected_subagent.is_none()
            && !matches!(
                self.finished_outcome(),
                view::TurnOutcome::Stopped | view::TurnOutcome::Unknown
            )
            && self
                .failure_ui
                .incidents
                .iter()
                .any(|incident| self.ends_with(incident))
    }

    /// When the reply stopped, whether what it had done is kept, and what to
    /// do: `advice` is the failure's own.
    pub(super) fn failed_reply_text(&self, failed: FailedReply, advice: &str) -> Option<String> {
        let stopped = self
            .finished_stamp
            .as_ref()
            .map(|stamp| format!("Stopped {}.", stamp.when));
        let next = if !self.composer_is_untouched() {
            "Send what you've written to continue."
        } else if failed.request.is_some() {
            advice
        } else if failed.loaded {
            "Your message's attachments aren't kept, so write it again to continue."
        } else {
            "Write what to do next to continue."
        };
        let sentences: Vec<&str> = stopped
            .as_deref()
            .into_iter()
            .chain(failed.worked.then_some("Its work so far is kept."))
            .chain((!next.is_empty()).then_some(next))
            .collect();
        (!sentences.is_empty()).then(|| sentences.join(" "))
    }

    /// Whether Try again is offered: never where it would set aside a draft.
    pub(super) fn offers_try_again(&self, failed: FailedReply) -> bool {
        failed.request.is_some() && self.composer_is_untouched()
    }

    /// The press that gets a failed reply going again.
    pub(super) fn try_again_button(
        &self,
        failed: FailedReply,
    ) -> Option<Element<'static, Message>> {
        self.offers_try_again(failed).then(|| {
            crate::ui_controls::button::primary(CommonAction::TryAgain.label())
                .description(match failed.request {
                    Some(Request::SendAgain) => "Sends your last message again",
                    _ => "Asks the agent to check what it did, then carry on",
                })
                .id(card_control_id(self.target.card, "try-again"))
                .on_press(action(Action::TryAgain(self.target)))
                .into()
        })
    }

    /// The card for a reply that failed without saying why, which no notice
    /// in the transcript stands for.
    pub(super) fn unexplained_failure(&self) -> Option<FailedReply> {
        self.settled()
            .then(|| self.unexplained_failure_at_rest())
            .flatten()
    }

    /// [`Self::unexplained_failure`], also where another message is about to
    /// follow.
    pub(super) fn unexplained_failure_at_rest(&self) -> Option<FailedReply> {
        // Nor is it one while the chat goes on by itself after a usage limit.
        if self.failure_closes() || self.goes_on_after_limit() {
            return None;
        }
        self.failed_reply_at_rest()
    }

    pub(super) fn unexplained_heading(&self) -> String {
        let provider = self.session.launch.provider.label();
        format!("{provider} stopped without saying why")
    }

    pub(super) fn unexplained_failure_card(&self) -> Option<Element<'static, Message>> {
        let failed = self.unexplained_failure()?;
        Some(
            self.failure_card(
                crate::ui_controls::passive_icon(Icon::Warning, design::LEADING_ICON_SIZE),
                self.unexplained_heading(),
                self.failed_reply_text(failed, "")
                    .map(failure::card_text)
                    .into_iter()
                    .collect(),
                self.try_again_button(failed).into_iter().collect(),
                None,
            ),
        )
    }

    /// What a failed reply's card draws that its incident does not hold.
    pub(super) fn failed_reply_key(&self) -> Option<(FailedReply, bool, Option<&str>)> {
        self.failed_reply().map(|failed| {
            (
                failed,
                self.composer_is_untouched(),
                self.finished_stamp
                    .as_ref()
                    .map(|stamp| stamp.when.as_str()),
            )
        })
    }

    fn try_again_prompt(&self, request: Request) -> Option<cagents_ui_composer::history::Prompt> {
        match request {
            Request::SendAgain => self.last_message(),
            Request::Continue => Some(cagents_ui_composer::history::Prompt {
                text: CONTINUE.into(),
                attachments: Vec::new(),
            }),
            Request::ContinueWithMessage => {
                let mut prompts = self.unkept_messages()?.into_iter();
                let mut prompt = prompts.next()?;
                // Tried again already: the message is in there.
                if !prompt.text.starts_with(CONTINUE_WITH_MESSAGE) {
                    prompt.text = format!("{CONTINUE_WITH_MESSAGE}\n\n{}", prompt.text);
                }
                for later in prompts {
                    prompt.text.push_str("\n\n");
                    prompt.text.push_str(&later.text);
                    prompt.attachments.extend(later.attachments);
                }
                Some(prompt)
            }
        }
    }

    /// What an agent that may have dropped its last turn may no longer have:
    /// each message the turn was answering, and what the reader added while
    /// it worked, as the composer would send it again. Messages the agent
    /// never did anything for go along with the one after them. `None` when
    /// the conversation no longer has all of one.
    fn unkept_messages(&self) -> Option<Vec<cagents_ui_composer::history::Prompt>> {
        let provider = self.session.launch.provider;
        let mut prompts = Vec::new();
        let mut opened = false;
        for (index, item) in self.snapshot.items.iter().enumerate().rev() {
            if item.role == chat::Role::User
                && !matches!(item.content, ItemContent::Delivery { .. })
            {
                let prompt =
                    cagents_ui_composer::history::last_sent(provider, std::slice::from_ref(item))?;
                let holds_earlier = prompt.text.starts_with(CONTINUE_WITH_MESSAGE);
                prompts.push(prompt);
                if holds_earlier {
                    break;
                }
                opened |= !self.steered(index);
            } else if opened && turn::renders(&item.content) {
                break;
            }
        }
        prompts.reverse();
        (!prompts.is_empty()).then_some(prompts)
    }
}

impl Cagents {
    /// Sends what Try again asks for, as a message of the reader's, so that it
    /// is routed, queued or refused as theirs are, and a refusal leaves it in
    /// the composer.
    pub(super) fn try_reply_again(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        // Pressed twice, or once the reply has gone on: nothing is asked
        // that the first press, or the reader, hasn't already.
        let Some(prompt) = runtime
            .failed_reply()
            .filter(|failed| runtime.offers_try_again(*failed))
            .and_then(|failed| runtime.try_again_prompt(failed.request?))
        else {
            return Task::none();
        };
        runtime.replace_attachments(prompt.attachments);
        runtime.replace_edited_draft(text_editor::Content::with_text(&prompt.text));
        let sent = self.handle_chat_ui_inner(Action::Submit(target, PromptMode::Send));
        Task::batch([sent, self.key_goes_to_composer(target.card)])
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{button_bounds, laid_out};
    use super::super::tests::{
        chat_runtime, history_app_for, item, presentation_text, publish, text, visible_text,
    };
    use super::*;

    const OVERLOADED: &str = "API Error: 529 overloaded_error";
    /// What Codex says of the same.
    const AT_CAPACITY: &str = "Selected model is at capacity. Please try a different model.";

    fn asked(id: &str, body: &str) -> Arc<chat::Item> {
        item(format!("{id}:0"), chat::Role::User, text(body))
    }

    fn error(provider: Provider, id: &str, body: &str) -> Arc<chat::Item> {
        let mut said = (*item(id, chat::Role::Assistant, text(body))).clone();
        assert!(chat::failure::mark_provider_error(provider, &mut said));
        Arc::new(said)
    }

    /// The row about reaching the model again, under a provider's `prefix`.
    fn retry(prefix: &str, summary: &str) -> Arc<chat::Item> {
        item(
            format!("{prefix}1"),
            chat::Role::System,
            ItemContent::Delivery {
                kind: chat::DeliveryKind::Notice,
                from: String::new(),
                sender: String::new(),
                summary: summary.into(),
                body: String::new(),
            },
        )
    }

    fn work() -> Arc<chat::Item> {
        presentation_text("work", "I renamed the file.")
    }

    /// A settled chat whose last turn the provider says failed.
    fn failed(
        provider: Provider,
        items: Vec<Arc<chat::Item>>,
        reported: Option<&str>,
    ) -> (Cagents, CardId, Target, Arc<ClientHandle>) {
        let (mut app, card, target, handle) = history_app_for(provider);
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.has_earlier = false;
            snapshot.turn_generation = 1;
            snapshot.items = items;
            snapshot.detail = chat::TURN_FAILED.into();
            snapshot.error = reported.map(str::to_owned);
            snapshot.finished_at = chat::now_ms();
        });
        (app, card, target, handle)
    }

    /// Whether the chat's one failure card offers to try again.
    fn offers(app: &Cagents, card: CardId) -> bool {
        let runtime = chat_runtime(app, card);
        let mut cards: Vec<_> = runtime
            .failure_ui
            .incidents
            .iter()
            .filter(|incident| runtime.failed_reply_of(incident).is_some())
            .map(|incident| runtime.failure_notice(incident, None).0)
            .chain(runtime.unexplained_failure_card())
            .collect();
        assert!(cards.len() <= 1, "one failure is said once");
        let Some(notice) = cards.first_mut() else {
            return false;
        };
        let renderer = crate::app::tests::headless_renderer();
        let (tree, node) = laid_out(notice, &renderer, iced::Size::new(640.0, 400.0));
        let nodes = notice.as_widget().a11y_nodes(
            iced::advanced::Layout::new(&node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        button_bounds(&nodes, "Try again").is_some()
    }

    fn sent(app: &Cagents, card: CardId) -> Vec<String> {
        chat_runtime(app, card)
            .commands
            .outgoing()
            .map(|outgoing| outgoing.prompt.text().to_owned())
            .collect()
    }

    #[test]
    fn a_failed_reply_is_said_once_with_when() {
        let (app, card, ..) = failed(
            Provider::Claude,
            vec![
                asked("ask", "Tidy the notes"),
                work(),
                error(Provider::Claude, "error", OVERLOADED),
            ],
            Some(OVERLOADED),
        );
        let said = visible_text(&app, card).join("\n");
        assert_eq!(said.matches("temporarily at capacity").count(), 1, "{said}");
        assert_eq!(said.matches("Stopped ").count(), 1, "{said}");
        assert!(!said.contains("Finished"), "{said}");
        assert!(!said.contains("Failed "), "{said}");
        assert!(offers(&app, card));
        assert_eq!(chat_runtime(&app, card).closing(), None);
    }

    #[test]
    fn trying_again_repeats_the_message_only_when_nothing_was_done_for_it() {
        for provider in [Provider::Claude, Provider::Codex, Provider::Omp] {
            for worked in [false, true] {
                let mut items = vec![asked("ask", "Tidy the notes")];
                items.extend(worked.then(work));
                items.push(error(provider, "error", OVERLOADED));
                let (mut app, card, target, _) = failed(provider, items, None);
                let (request, asks) = if worked {
                    (Request::Continue, CONTINUE)
                } else {
                    (Request::SendAgain, "Tidy the notes")
                };
                assert_eq!(
                    chat_runtime(&app, card).failed_reply(),
                    Some(FailedReply {
                        worked,
                        request: Some(request),
                        loaded: true,
                    }),
                    "{provider:?}"
                );
                drop(app.handle_chat_ui(Action::TryAgain(target)));
                // The second press finds the first one's request on its way.
                drop(app.handle_chat_ui(Action::TryAgain(target)));
                assert_eq!(sent(&app, card), [asks], "{provider:?}");
                assert!(chat_runtime(&app, card).composer_is_untouched());
            }
        }
    }

    /// A message lost with the turn has a row of its own; one that may still
    /// arrive has the reader wait for it.
    #[test]
    fn a_message_lost_with_the_turn_leaves_it_to_try_again() {
        for lost in [true, false] {
            let (mut app, card, target, _) =
                failed(Provider::Claude, vec![asked("ask", "Tidy the notes")], None);
            app.chat_runtime_mut(target)
                .unwrap()
                .commands
                .restore_unconfirmed(vec![crate::model::UnconfirmedMessage {
                    text: "And sort them".into(),
                    attachments: Vec::new(),
                    mode: chat::PromptMode::Steer,
                    distinct: true,
                    sending: crate::model::MessageSending {
                        key: chat::DeliveryKey::new_v4(),
                        service: None,
                        lost,
                    },
                    earlier: Vec::new(),
                }]);
            assert_eq!(chat_runtime(&app, card).failed_reply().is_some(), lost);
        }
    }

    #[test]
    fn a_key_that_tries_again_leaves_the_keyboard_in_the_message_box() {
        let items = vec![
            asked("ask", "Tidy the notes"),
            error(Provider::Claude, "error", OVERLOADED),
        ];
        let (mut app, card, target, _) = failed(Provider::Claude, items, None);
        drop(app.workspace.resize_viewport(1600.0));
        let again = app.handle_chat_ui(Action::TryAgain(target));
        assert!(chat_runtime(&app, card).composer_keys_rest());
        let composer = card_control_id(card, "chat-composer");
        assert!(crate::app::tests::task_focuses(again, &composer).0);
    }

    /// Sent again and refused again, it stays the one message.
    #[test]
    fn a_dropped_message_nothing_was_done_for_is_sent_as_it_was() {
        let (mut app, card, target, _) = failed(
            Provider::Muse,
            vec![
                asked("ask", "Tidy the notes"),
                asked("again", "Tidy the notes"),
            ],
            Some("Muse declined to continue."),
        );
        drop(app.handle_chat_ui(Action::TryAgain(target)));
        assert_eq!(sent(&app, card), ["Tidy the notes"]);
    }

    /// These agents may have dropped the message with the turn, so it goes
    /// along, under words that say it is no new request.
    #[test]
    fn trying_again_quotes_a_message_the_agent_may_have_dropped() {
        for provider in [Provider::Muse, Provider::Antigravity] {
            let refusal = format!("{} declined to continue.", provider.label());
            let (mut app, card, target, handle) = failed(
                provider,
                vec![asked("ask", "Tidy the notes"), work()],
                Some(&refusal),
            );
            let said = visible_text(&app, card).join("\n");
            assert_eq!(said.matches(&refusal).count(), 1, "{said}");
            assert!(!said.contains("Finished with error"), "{said}");
            assert!(offers(&app, card), "{provider:?}");
            let request = format!("{CONTINUE_WITH_MESSAGE}\n\nTidy the notes");
            // Refused once more: the request is not wrapped in another.
            publish(&mut app, target, &handle, |snapshot| {
                snapshot.items.push(asked("again", &request));
            });
            drop(app.handle_chat_ui(Action::TryAgain(target)));
            assert_eq!(sent(&app, card), [request], "{provider:?}");
        }
    }

    #[test]
    fn a_message_added_to_the_failed_turn_is_quoted_with_the_first() {
        let steer = item(
            "more:0",
            chat::Role::User,
            ItemContent::Text {
                text: "And sort them".into(),
                thinking: false,
                phase: chat::Phase::Steer,
            },
        );
        let (mut app, card, target, _) = failed(
            Provider::Muse,
            vec![asked("ask", "Tidy the notes"), work(), steer],
            Some("Muse declined to continue."),
        );
        drop(app.handle_chat_ui(Action::TryAgain(target)));
        assert_eq!(
            sent(&app, card),
            [format!(
                "{CONTINUE_WITH_MESSAGE}\n\nTidy the notes\n\nAnd sort them"
            )]
        );
    }

    /// A message in several parts, or sent after one that came to nothing,
    /// is asked about whole; what was answered before it is not.
    #[test]
    fn every_message_that_came_to_nothing_is_quoted() {
        let (mut app, card, target, _) = failed(
            Provider::Muse,
            vec![
                asked("old", "Say hello"),
                work(),
                asked("ask", "Tidy the notes"),
                asked("more", "And sort them"),
            ],
            Some("Muse declined to continue."),
        );
        drop(app.handle_chat_ui(Action::TryAgain(target)));
        assert_eq!(
            sent(&app, card),
            [format!(
                "{CONTINUE_WITH_MESSAGE}\n\nTidy the notes\n\nAnd sort them"
            )]
        );
    }

    #[test]
    fn a_draft_is_never_set_aside() {
        let (mut app, card, target, _) = failed(
            Provider::Claude,
            vec![
                asked("ask", "Tidy the notes"),
                error(Provider::Claude, "error", OVERLOADED),
            ],
            Some(OVERLOADED),
        );
        app.chat_runtime_mut(target)
            .unwrap()
            .replace_draft(text_editor::Content::with_text("Something else"));
        assert!(!offers(&app, card));
        drop(app.handle_chat_ui(Action::TryAgain(target)));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.composer.text().trim(), "Something else");
        assert!(sent(&app, card).is_empty());
        let said = visible_text(&app, card).join("\n");
        assert!(
            said.contains("Send what you've written to continue."),
            "{said}"
        );
    }

    /// A file its device didn't receive is for the reader's own next message.
    #[test]
    fn a_file_waiting_for_its_device_does_not_go_with_try_again() {
        let (mut app, card, target, _) = failed(
            Provider::Claude,
            vec![
                asked("ask", "Tidy the notes"),
                error(Provider::Claude, "error", OVERLOADED),
            ],
            Some(OVERLOADED),
        );
        assert!(offers(&app, card));
        app.leave_attachment_unsent(card);
        assert!(!offers(&app, card));
        drop(app.handle_chat_ui(Action::TryAgain(target)));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.attachment_inserts.unsent.is_some());
        assert_eq!(runtime.composer.text().trim(), "");
        assert!(sent(&app, card).is_empty());
        let said = visible_text(&app, card).join("\n");
        assert!(
            said.contains("Send what you've written to continue."),
            "{said}"
        );
    }

    /// The message went back to the composer, and the turn before it was
    /// answered.
    #[test]
    fn a_message_refused_before_it_arrived_is_not_a_failed_reply() {
        for provider in [Provider::Codex, Provider::Omp] {
            let (app, card, ..) = failed(
                provider,
                vec![asked("ask", "Tidy the notes"), work()],
                Some(OVERLOADED),
            );
            assert_eq!(
                chat_runtime(&app, card).failed_reply(),
                None,
                "{provider:?}"
            );
            assert!(!offers(&app, card));
        }
    }

    /// A Codex chat whose turn failed with `reported`, as the daemon publishes
    /// it: at rest on Codex's error first, then with how the turn ended.
    /// `standing` is the conversation's error by now.
    fn failed_codex(
        mut items: Vec<Arc<chat::Item>>,
        reported: &str,
        standing: &str,
    ) -> (Cagents, CardId, Target) {
        let (mut app, card, target, handle) = history_app_for(Provider::Codex);
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.has_earlier = false;
            snapshot.turn_generation = 1;
            snapshot.items = items.clone();
            snapshot.detail = "Codex reported a system error".into();
            snapshot.finished_at = chat::now_ms();
        });
        assert!(!offers(&app, card));
        items.push(error(Provider::Codex, "codex-error:turn", reported));
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.items = items;
            snapshot.detail = chat::TURN_FAILED.into();
            snapshot.error = Some(standing.into());
        });
        (app, card, target)
    }

    #[test]
    fn a_failed_codex_reply_can_be_tried_again() {
        let lost = || retry(chat::CODEX_RETRY_PREFIX, "Lost the connection");
        for (done, asks) in [
            (vec![], "Tidy the notes"),
            (vec![lost()], "Tidy the notes"),
            (vec![work(), lost()], CONTINUE),
        ] {
            let mut items = vec![asked("ask", "Tidy the notes")];
            items.extend(done);
            let (mut app, card, target) = failed_codex(items, AT_CAPACITY, AT_CAPACITY);
            assert!(offers(&app, card));
            let said = visible_text(&app, card).join("\n");
            assert_eq!(
                said.matches("Codex is temporarily at capacity").count(),
                1,
                "{said}"
            );
            assert!(said.contains("Stopped "), "{said}");
            assert_eq!(
                said.contains("Its work so far is kept."),
                asks == CONTINUE,
                "{said}"
            );
            drop(app.handle_chat_ui(Action::TryAgain(target)));
            drop(app.handle_chat_ui(Action::TryAgain(target)));
            assert_eq!(sent(&app, card), [asks]);
        }
    }

    const BLOCKED: &str = "stream disconnected before completion: Request blocked.";

    /// The error as a history read again while the chat was open left it: a
    /// second time, ahead of the outage that led to it.
    #[test]
    fn a_failure_ahead_of_its_outage_still_closes_the_turn() {
        let lost = retry(chat::CODEX_RETRY_PREFIX, "Lost the connection");
        for reported in [BLOCKED, "An error nobody has seen before"] {
            let items = vec![
                asked("ask", "Tidy the notes"),
                work(),
                error(Provider::Codex, "failed", reported),
                lost.clone(),
            ];
            let (app, card, ..) = failed(Provider::Codex, items, None);
            assert!(offers(&app, card), "{reported}");
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.closing(), None, "{reported}");
            let turn = runtime.turns.last().unwrap();
            let [(before, _)] = runtime.placed_turn_notices(turn)[..] else {
                panic!("one notice");
            };
            assert_eq!(before, runtime.turn_row_count(turn), "after all of it");
        }
    }

    #[test]
    fn a_refusal_that_gives_its_reason_says_it_on_the_card() {
        let flagged = "This request has been flagged for possible cybersecurity risk.";
        for (reported, given) in [(BLOCKED, false), (flagged, true)] {
            let items = vec![
                asked("ask", "Tidy the notes"),
                work(),
                error(Provider::Codex, "failed", reported),
            ];
            let (app, card, ..) = failed(Provider::Codex, items, Some(reported));
            let said = visible_text(&app, card).join("\n");
            assert!(said.contains("Codex's service refused to answer"), "{said}");
            assert_eq!(said.matches(reported).count(), usize::from(given), "{said}");
        }
    }

    #[test]
    fn an_error_of_unknown_wording_is_named_plainly_with_its_words_under_details() {
        let said = "Unhandled frame 0x1f in decoder";
        for (provider, heading) in [
            (Provider::Codex, "Codex stopped with an error"),
            (Provider::Omp, "Oh My Pi stopped with an error"),
        ] {
            let items = vec![
                asked("ask", "Tidy the notes"),
                work(),
                error(provider, "failed", said),
            ];
            let (mut app, card, target, _) = failed(provider, items, Some(said));
            let shown = visible_text(&app, card).join("\n");
            assert_eq!(shown.matches(heading).count(), 1, "{shown}");
            assert!(!shown.contains(said), "{shown}");
            assert!(shown.contains("Its work so far is kept."), "{shown}");
            let key = chat_runtime(&app, card).failure_ui.incidents[0].key.clone();
            drop(app.handle_chat_ui(Action::ToggleFailure(target, key.clone())));
            let details = chat_runtime(&app, card).failure_details(&key).unwrap();
            assert!(details.contains(said));
        }
    }

    /// A long turn pushes the message it answers out of the loaded rows, as
    /// it does in a chat opened again later.
    #[test]
    fn a_long_turn_can_be_tried_again_without_its_message_loaded() {
        for provider in [Provider::Claude, Provider::Codex, Provider::Omp] {
            let items = vec![work(), error(provider, "failed", BLOCKED)];
            let (mut app, card, target, handle) = failed(provider, items, None);
            assert!(!offers(&app, card), "nothing says there is a message");
            publish(&mut app, target, &handle, |snapshot| {
                snapshot.has_earlier = true;
            });
            assert!(offers(&app, card), "{provider:?}");
            let said = visible_text(&app, card).join("\n");
            assert_eq!(
                said.matches("service refused to answer").count(),
                1,
                "{said}"
            );
            drop(app.handle_chat_ui(Action::TryAgain(target)));
            assert_eq!(sent(&app, card), [CONTINUE]);
        }
        // The agent may have dropped a message nobody here can quote.
        let items = vec![work(), error(Provider::Muse, "failed", BLOCKED)];
        let (mut app, card, target, handle) = failed(Provider::Muse, items, None);
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.has_earlier = true;
        });
        assert!(!offers(&app, card));
        let said = visible_text(&app, card).join("\n");
        assert!(
            said.contains("Write what to do next to continue."),
            "{said}"
        );
    }

    /// The transcript's item, the snapshot's error and the note kept of it
    /// are one failure, also where the message they concern isn't loaded.
    #[test]
    fn a_long_turns_failure_stays_one_once_another_message_follows() {
        for provider in [Provider::Claude, Provider::Codex, Provider::Omp] {
            let (mut app, card, target, handle) = {
                let more = presentation_text("more", "Now the other notes.");
                failed(provider, vec![work(), more], None)
            };
            publish(&mut app, target, &handle, |snapshot| {
                snapshot.has_earlier = true;
                snapshot.items.push(error(provider, "failed", BLOCKED));
                snapshot.error = Some(BLOCKED.into());
            });
            assert!(offers(&app, card), "{provider:?}");
            let said = visible_text(&app, card).join("\n");
            assert_eq!(
                said.matches("service refused to answer").count(),
                1,
                "{said}"
            );
            publish(&mut app, target, &handle, |snapshot| {
                // The oldest loaded row makes room.
                snapshot.items.remove(0);
                snapshot.items.push(asked("next", "Go on"));
                snapshot.items.push(presentation_text("done", "Done."));
                snapshot.error = None;
            });
            let said = visible_text(&app, card).join("\n");
            assert_eq!(
                said.matches("service refused to answer").count(),
                1,
                "{said}"
            );
            assert_eq!(chat_runtime(&app, card).failure_ui.incidents.len(), 1);
        }
    }

    #[test]
    fn a_failure_with_messages_since_is_one_line_of_the_record() {
        let items = vec![
            asked("ask", "Tidy the notes"),
            work(),
            error(Provider::Codex, "failed", BLOCKED),
        ];
        let (mut app, card, target, handle) = failed(Provider::Codex, items, Some(BLOCKED));
        assert!(offers(&app, card));
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.items.push(asked("next", "Go on"));
            snapshot.items.push(presentation_text("done", "Done."));
            snapshot.detail.clear();
            snapshot.error = None;
            snapshot.finished_at = snapshot.finished_at.map(|at| at + 1);
        });
        assert!(!offers(&app, card));
        let runtime = chat_runtime(&app, card);
        let [incident] = &runtime.failure_ui.incidents[..] else {
            panic!("one notice");
        };
        assert!(!incident.current());
        assert!(!runtime.failure_notice(incident, None).1, "a line");
        let said = visible_text(&app, card).join("\n");
        assert_eq!(
            said.matches("service refused to answer").count(),
            1,
            "{said}"
        );
        assert!(!said.contains("Stopped "), "{said}");
    }

    /// Errors about something else, which replace the one that ended the turn.
    const UNRELATED: [&str; 2] = [
        "Turn off fast mode before selecting a Codex model that does not support it",
        "Codex could not stop the subagent: it is gone",
    ];

    #[test]
    fn an_unrelated_codex_error_does_not_take_over_a_failed_reply() {
        for standing in UNRELATED {
            let items = vec![asked("ask", "Tidy the notes")];
            let (app, card, _) = failed_codex(items, AT_CAPACITY, standing);
            assert!(offers(&app, card), "{standing}");
            let runtime = chat_runtime(&app, card);
            let holder = runtime
                .failure_ui
                .incidents
                .iter()
                .find(|incident| runtime.failed_reply_of(incident).is_some())
                .unwrap();
            assert!(holder.reported_in("codex-error:turn"), "{standing}");
        }
    }

    #[test]
    fn a_codex_limit_or_sign_in_keeps_its_own_way_on() {
        let limit = chat::failure::codex_error_report(
            chat::failure::CodexErrorCode::UsageLimit,
            "You've hit your usage limit. Try again later.".into(),
        );
        let sign_in = chat::failure::codex_error_report(
            chat::failure::CodexErrorCode::Unauthorized,
            "Your session has ended.".into(),
        );
        for reported in [limit.as_str(), sign_in.as_str()] {
            for standing in [reported, UNRELATED[0], UNRELATED[1]] {
                let items = vec![asked("ask", "Tidy the notes")];
                let (app, card, _) = failed_codex(items, reported, standing);
                assert!(!offers(&app, card), "{reported} {standing}");
            }
        }
    }

    /// The conversation holds no report of a failure, so whatever stands as
    /// its error, the message in it was answered or stopped.
    #[test]
    fn a_codex_error_that_did_not_end_the_reply_offers_nothing() {
        let refused = format!("{}{AT_CAPACITY}", chat::CODEX_REFUSED_PREFIX);
        for detail in ["", chat::TURN_INTERRUPTED, chat::TURN_FAILED] {
            for error in [refused.as_str(), AT_CAPACITY, UNRELATED[0], UNRELATED[1]] {
                let (mut app, card, target, handle) = history_app_for(Provider::Codex);
                publish(&mut app, target, &handle, |snapshot| {
                    snapshot.has_earlier = false;
                    snapshot.turn_generation = 1;
                    snapshot.items = vec![asked("ask", "Tidy the notes"), work()];
                    snapshot.detail = detail.into();
                    snapshot.error = Some(error.into());
                    snapshot.finished_at = chat::now_ms();
                });
                assert!(!offers(&app, card), "{detail:?} {error}");
            }
        }
    }

    /// Codex compacts before it records the reader's message, so what is here
    /// may have been answered.
    #[test]
    fn a_codex_compaction_that_failed_is_not_a_failed_reply() {
        for (status, offered) in [
            (chat::ToolStatus::Stopped, false),
            (chat::ToolStatus::Succeeded, true),
        ] {
            let compaction = item(
                "compaction",
                chat::Role::Assistant,
                ItemContent::Tool {
                    name: chat::COMPACT_CONTEXT.into(),
                    input: String::new(),
                    output: String::new(),
                    status,
                },
            );
            let lost = retry(chat::CODEX_RETRY_PREFIX, "Lost the connection");
            let items = vec![asked("ask", "Tidy the notes"), work(), compaction, lost];
            let (app, card, _) = failed_codex(items, AT_CAPACITY, AT_CAPACITY);
            assert_eq!(offers(&app, card), offered, "{status:?}");
        }
    }

    #[test]
    fn a_retry_oh_my_pi_reports_is_not_work() {
        let (mut app, card, target, _) = failed(
            Provider::Omp,
            vec![
                asked("ask", "Tidy the notes"),
                retry(
                    chat::OMP_RETRY_PREFIX,
                    "The model didn't answer · retry 2 of 5",
                ),
                error(Provider::Omp, "error", OVERLOADED),
            ],
            None,
        );
        drop(app.handle_chat_ui(Action::TryAgain(target)));
        assert_eq!(sent(&app, card), ["Tidy the notes"]);
    }

    #[test]
    fn failures_with_their_own_way_on_do_not_offer_another() {
        for report in [
            "Claude AI usage limit reached",
            "Your credit balance is too low",
            chat::failure::PROVIDER_OUT_OF_MEMORY,
        ] {
            let Some(failure) = chat::failure::Failure::parse(Provider::Claude, report) else {
                continue;
            };
            let (app, card, ..) = failed(
                Provider::Claude,
                vec![
                    asked("ask", "Tidy the notes"),
                    error(Provider::Claude, "error", report),
                ],
                Some(report),
            );
            assert!(!offers(&app, card), "{:?}", failure.kind);
            assert_eq!(chat_runtime(&app, card).closing(), None, "{report}");
        }
    }

    #[test]
    fn a_failure_without_a_reason_still_offers_a_way_on() {
        let (app, card, ..) = failed(
            Provider::Claude,
            vec![asked("ask", "Tidy the notes"), work()],
            None,
        );
        let said = visible_text(&app, card).join("\n");
        assert!(said.contains("stopped without saying why"), "{said}");
        assert!(!said.contains("Failed "), "{said}");
        assert!(offers(&app, card));
    }

    #[test]
    fn a_stop_or_an_answer_since_leaves_nothing_to_try_again() {
        let (mut app, card, target, handle) = failed(
            Provider::Claude,
            vec![
                asked("ask", "Tidy the notes"),
                error(Provider::Claude, "error", OVERLOADED),
            ],
            Some(OVERLOADED),
        );
        assert!(offers(&app, card));
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.detail = chat::TURN_INTERRUPTED.into();
            snapshot.error = None;
            snapshot.finished_at = snapshot.finished_at.map(|at| at + 1);
        });
        assert_eq!(chat_runtime(&app, card).failed_reply(), None);
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.detail.clear();
            snapshot.items.push(asked("next", "Go on"));
            snapshot.items.push(presentation_text("done", "Done."));
            snapshot.finished_at = snapshot.finished_at.map(|at| at + 1);
        });
        assert_eq!(chat_runtime(&app, card).failed_reply(), None);
        assert!(chat_runtime(&app, card).closing().is_some());
    }
}
