//! What the reader writes in the composer while a plan waits for their answer.
//!
//! A plan has no text box of its own: what is written once it is there asks
//! for changes to it. What was in the composer before, or came back to it
//! since, was meant as a message and stays one, which the composer says, with
//! a way to ask for changes with it instead.

use super::commands::Outgoing;
use super::request_card::{Card, refusal};
use super::*;
use crate::app::decision_inbox::AnswerRejection;

/// What the composer is for while a plan waits.
pub(super) const ASK_FOR_CHANGES: &str = "Ask for changes to the plan";

impl Runtime {
    /// The plan waiting for an answer that can say what to change in it.
    fn revisable_plan(&self) -> Option<&Card> {
        self.request_cards.in_order().find(|card| {
            card.request.kind == chat::RequestKind::Plan
                && !card.request.fields.is_empty()
                && refusal(&card.request).is_some()
                && !self.commands.answering(&card.request.id)
        })
    }

    /// The plan the composer would send changes to.
    pub(super) fn plan_to_change(&self) -> Option<&Card> {
        self.revisable_plan()
            .filter(|plan| self.composer_is_untouched() || self.draft_plan == Some(plan.serial))
    }

    /// Whether a plan waits while the composer holds a message, which was not
    /// written about it.
    pub(super) fn message_beside_plan(&self) -> bool {
        self.revisable_plan().is_some() && self.plan_to_change().is_none()
    }

    /// Whether the reader has written what should change in `plan`.
    pub(super) fn revises(&self, plan: &Card) -> bool {
        self.composer_has_draft()
            && self
                .plan_to_change()
                .is_some_and(|changed| changed.serial == plan.serial)
    }

    /// Has what is written next in an empty composer ask for changes to the
    /// plan that waits, if one does.
    pub(super) fn aim_empty_draft(&mut self) {
        if !self.composer_has_draft() {
            // What is written next is another message than the one that a
            // failed start gave back.
            self.unsent_by_start = None;
        }
        if self.composer_is_untouched() {
            self.aim_draft_at_plan();
        }
    }

    /// Has the draft ask for changes to the plan that waits.
    pub(super) fn aim_draft_at_plan(&mut self) {
        self.draft_plan = self.revisable_plan().map(|plan| plan.serial);
    }

    /// Puts changes to the plan `request` that were not taken back in the
    /// composer, ahead of what was written since. They still ask for changes
    /// if that plan waits again, unless a message was written since.
    pub(super) fn return_plan_changes(&mut self, request: &str, changes: Outgoing) {
        let aim = self
            .revisable_plan()
            .filter(|plan| plan.request.id == request && self.composer_is_untouched())
            .map(|plan| plan.serial);
        self.restore_outgoing(vec![changes]);
        self.draft_plan = aim;
    }
}

impl Cagents {
    /// Answers the plan that waits with the changes written in the composer,
    /// or `None` when the composer holds something else: a message, or a
    /// command cagents answers itself. One the provider runs says nothing of
    /// the plan, and stays in the composer until that is answered.
    pub(super) fn send_plan_changes(&mut self, target: Target) -> Option<Task<Message>> {
        let runtime = self.chat_runtime(target)?;
        let plan = runtime.plan_to_change()?.request.clone();
        let text = runtime.composer.text();
        if resume_invocation(&text).is_some() {
            return None;
        }
        match slash_invocation(&text, &runtime.snapshot) {
            Some(SlashInvocation::Permissions | SlashInvocation::PermissionsArguments) => {
                return None;
            }
            Some(SlashInvocation::Command(_) | SlashInvocation::Compact) => {
                return Some(self.decline_send(
                    target,
                    SendRefusal::SubmissionRejected,
                    "Answer the plan first, then use this command.",
                ));
            }
            None => {}
        }
        if !runtime.composer_has_draft() {
            return Some(Task::none());
        }
        let context = runtime.answer_context();
        let submission = AnswerSubmission {
            target,
            host: context.host,
            session: context.session,
            action: refusal(&plan)?.id.clone(),
            request: plan,
        };
        let text = text.trim_end().to_owned();
        let attachments = runtime.attachments.clone();
        // A plan without its parts comes from a daemon that can't take files
        // with an answer to it.
        if submission.request.subject.is_none() && !attachments.is_empty() {
            return Some(self.decline_send(
                target,
                SendRefusal::SubmissionRejected,
                "The cagents running this chat is too old to take files with changes to a plan. \
                 Remove them, or update it.",
            ));
        }
        if let Err(rejection) = self.validate_answer_submission(&submission) {
            let (reason, note) = match rejection {
                AnswerRejection::Settling => (
                    SendRefusal::SubmissionRejected,
                    "The plan changed a moment ago. Look at it, then send your changes.",
                ),
                AnswerRejection::RequestChanged => (
                    SendRefusal::TurnChanged,
                    "This plan no longer waits for an answer. What you wrote is kept.",
                ),
                _ => (
                    SendRefusal::CommandNotAdmitted,
                    "The plan couldn’t be answered. What you wrote is kept.",
                ),
            };
            return Some(self.decline_send(target, reason, note));
        }
        let AnswerSubmission {
            request: plan,
            action,
            ..
        } = submission;
        let request_id = plan.id.clone();
        let command = if attachments.is_empty() {
            let mut text = Some(text);
            Command::Answer {
                request_id,
                action,
                answers: plan
                    .fields
                    .iter()
                    .map(|field| chat::Answer {
                        field: field.id.clone(),
                        values: text.take().into_iter().collect(),
                    })
                    .collect(),
            }
        } else {
            Command::RevisePlan {
                request_id,
                text,
                attachments,
            }
        };
        let sent =
            self.enqueue_chat_command(target, command, Carrying::Draft, None, LatestReader::Follow);
        Some(sent.unwrap_or_else(|| {
            self.decline_send(
                target,
                SendRefusal::CommandNotAdmitted,
                "The plan couldn’t be answered. What you wrote is kept.",
            )
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{chat_runtime, live_app_for, settle};
    use super::*;

    fn plan(id: &str, text: &str) -> chat::Request {
        chat::Request {
            kind: chat::RequestKind::Plan,
            id: id.into(),
            title: "Claude proposed a plan".into(),
            description: text.into(),
            fields: vec![chat::Field {
                id: "feedback".into(),
                label: "What should change?".into(),
                description: String::new(),
                choices: Vec::new(),
                multiple: false,
                secret: false,
                initial: String::new(),
                choices_only: false,
            }],
            actions: ["approve:manual", "approve:acceptEdits", "deny"]
                .map(|id| chat::Choice {
                    id: id.into(),
                    label: id.into(),
                    description: String::new(),
                })
                .to_vec(),
            subject: Some(Box::new(chat::Subject {
                allows: Some("approve:manual".into()),
                refuses: Some("deny".into()),
                ..chat::Subject::default()
            })),
        }
    }

    /// A live chat, with what its pending requests are set to.
    struct Chat {
        app: Cagents,
        card: CardId,
        target: Target,
    }

    impl Chat {
        fn new() -> Self {
            let (app, card, target) = live_app_for(Provider::Claude, Some("plan-changes"));
            Self { app, card, target }
        }

        fn asks(&mut self, requests: Vec<chat::Request>) {
            let mut snapshot = (*self.runtime().snapshot).clone();
            snapshot.generation += 1;
            snapshot.requests = requests;
            show_chat_snapshot_for_test(&mut self.app, self.card, snapshot);
        }

        fn runtime(&self) -> &Runtime {
            chat_runtime(&self.app, self.card)
        }

        fn does(&mut self, action: Action) {
            drop(self.app.update(Message::ChatUi(action)));
        }

        fn types(&mut self, text: &str) {
            let paste = text_editor::Edit::Paste(Arc::new(text.into()));
            self.does(Action::Composer(
                self.target,
                text_editor::Action::Edit(paste),
            ));
        }

        fn sends(&mut self) {
            self.does(Action::Submit(self.target, PromptMode::Send));
        }

        /// What the composer holds and what it would do with it.
        fn draft(&self) -> (String, bool, bool) {
            let runtime = self.runtime();
            (
                runtime.composer.text().trim_end().to_owned(),
                runtime.plan_to_change().is_some(),
                runtime.message_beside_plan(),
            )
        }
    }

    #[test]
    fn what_is_written_once_a_plan_waits_turns_it_down_with_the_changes() {
        let mut chat = Chat::new();
        chat.asks(vec![plan("plan", "# One")]);
        assert_eq!(chat.draft(), (String::new(), true, false));
        // With nothing written there is nothing to send, and Enter in an
        // empty box answers no plan.
        chat.sends();
        assert!(chat.runtime().commands.is_idle());

        chat.types("Smaller steps\nwith tests");
        assert_eq!(
            chat.draft(),
            ("Smaller steps\nwith tests".into(), true, false)
        );
        let runtime = chat.runtime();
        assert!(runtime.revises(runtime.request_cards.get("plan").unwrap()));
        chat.sends();
        assert_eq!(chat.draft().0, "");
        let pending = chat.runtime().commands.in_flight().unwrap();
        assert_eq!(
            pending.answer(),
            Some(&Command::Answer {
                request_id: "plan".into(),
                action: "deny".into(),
                answers: vec![chat::Answer {
                    field: "feedback".into(),
                    values: vec!["Smaller steps\nwith tests".into()],
                }],
            })
        );
        // While that is on its way the composer is for messages again.
        assert!(chat.runtime().plan_to_change().is_none());
    }

    /// A command says nothing of the plan, so it doesn't turn it down. Other
    /// words that begin with a slash do.
    #[test]
    fn a_command_does_not_answer_the_plan() {
        for (text, command) in [
            ("/compact", true),
            ("/review the parser", true),
            ("/src/parser.rs stays as it is", false),
        ] {
            let mut chat = Chat::new();
            let mut snapshot = (*chat.runtime().snapshot).clone();
            snapshot.generation += 1;
            snapshot.capabilities.compact = true;
            snapshot.commands.push(chat::SlashCommand {
                name: "review".into(),
                description: String::new(),
            });
            show_chat_snapshot_for_test(&mut chat.app, chat.card, snapshot);
            chat.asks(vec![plan("plan", "# One")]);
            chat.types(text);
            chat.sends();
            let runtime = chat.runtime();
            assert_eq!(runtime.commands.answering("plan"), !command, "{text}");
            assert_eq!(runtime.commands.is_idle(), command, "{text}");
            if command {
                assert!(runtime.composer_note().unwrap().contains("the plan first"));
            }
            let kept = if command { text } else { "" };
            assert_eq!(chat.draft().0, kept);
        }
    }

    #[test]
    fn changes_carry_the_files_beside_them() {
        let mut chat = Chat::new();
        chat.asks(vec![plan("plan", "# One")]);
        let file = Attachment::file("sketch.png");
        chat.app
            .chat_runtime_mut(chat.target)
            .unwrap()
            .attachments
            .push(file.clone());
        chat.app
            .chat_runtime_mut(chat.target)
            .unwrap()
            .aim_draft_at_plan();
        chat.types("Like this");
        chat.sends();
        let pending = chat.runtime().commands.in_flight().unwrap();
        assert_eq!(
            pending.answer(),
            Some(&Command::RevisePlan {
                request_id: "plan".into(),
                text: "Like this".into(),
                attachments: vec![file],
            })
        );
        assert!(chat.runtime().attachments.is_empty());
    }

    #[test]
    fn files_wait_when_the_plans_daemon_cannot_take_them() {
        let mut chat = Chat::new();
        chat.asks(vec![chat::Request {
            subject: None,
            ..plan("plan", "# One")
        }]);
        chat.types("Like this");
        let runtime = chat.app.chat_runtime_mut(chat.target).unwrap();
        runtime.attachments.push(Attachment::file("sketch.png"));
        chat.sends();
        let runtime = chat.runtime();
        assert!(runtime.commands.is_idle());
        assert_eq!(runtime.attachments.len(), 1);
        assert_eq!(chat.draft(), ("Like this".into(), true, false));
    }

    #[test]
    fn a_draft_from_before_the_plan_stays_a_message_until_the_reader_says_otherwise() {
        let mut chat = Chat::new();
        chat.types("Also update the docs");
        chat.asks(vec![plan("plan", "# One")]);
        assert_eq!(chat.draft(), ("Also update the docs".into(), false, true));
        // Writing on doesn't turn it into something else.
        chat.types(", please");
        assert!(chat.runtime().message_beside_plan());
        let runtime = chat.runtime();
        assert!(!runtime.revises(runtime.request_cards.get("plan").unwrap()));

        chat.does(Action::AskForChangesWithDraft(chat.target));
        assert_eq!(
            chat.draft(),
            ("Also update the docs, please".into(), true, false)
        );
        // The other way round: a new plan was not what this was about.
        chat.asks(vec![plan("next", "# Two")]);
        assert!(chat.runtime().message_beside_plan());
        // Nor was one that took over the first one's request.
        chat.does(Action::AskForChangesWithDraft(chat.target));
        assert!(chat.runtime().plan_to_change().is_some());
        chat.asks(vec![plan("next", "# Three")]);
        assert!(chat.runtime().message_beside_plan());
    }

    #[test]
    fn a_message_beside_a_plan_does_not_answer_it() {
        let mut chat = Chat::new();
        chat.types("Also update the docs");
        chat.asks(vec![plan("plan", "# One")]);
        chat.sends();
        let runtime = chat.runtime();
        assert!(
            runtime
                .commands
                .in_flight()
                .is_none_or(|pending| pending.request.is_none())
        );
        assert!(!runtime.commands.answering("plan"));
    }

    #[test]
    fn changes_not_taken_come_back_to_the_composer() {
        let mut chat = Chat::new();
        chat.asks(vec![plan("plan", "# One")]);
        chat.types("Smaller steps");
        chat.sends();
        settle(
            &mut chat.app,
            chat.card,
            Err("Claude is not answering".into()),
        );
        assert_eq!(chat.draft(), ("Smaller steps".into(), true, false));
        assert_eq!(
            chat.runtime().error.as_deref(),
            Some("Claude is not answering")
        );

        // A message written in the meantime is not sent as part of them.
        chat.sends();
        chat.types("Then the docs");
        settle(
            &mut chat.app,
            chat.card,
            Err("Claude is not answering".into()),
        );
        let (text, changes, message) = chat.draft();
        assert_eq!(text, "Smaller steps\nThen the docs");
        assert!(!changes && message);
    }

    #[test]
    fn changes_wait_while_the_plan_is_new() {
        let mut chat = Chat::new();
        chat.asks(vec![plan("plan", "# One")]);
        chat.types("Smaller steps");
        chat.app
            .chat_runtime_mut(chat.target)
            .unwrap()
            .request_cards
            .settle(Duration::from_secs(60));
        chat.sends();
        assert!(chat.runtime().commands.is_idle());
        assert_eq!(chat.draft(), ("Smaller steps".into(), true, false));
        assert!(chat.runtime().composer_note().is_some());
    }

    #[test]
    fn walking_the_history_keeps_what_the_draft_was_about() {
        let mut chat = Chat::new();
        chat.asks(vec![plan("plan", "# One")]);
        // The snapshot shown fills the history from its own conversation.
        chat.app
            .chat_runtime_mut(chat.target)
            .unwrap()
            .history
            .seed_texts(&["An earlier prompt"]);
        chat.types("Smaller steps");
        chat.does(Action::HistoryOlder(chat.target));
        let (text, changes, message) = chat.draft();
        assert_eq!(text, "An earlier prompt");
        assert!(!changes && message, "a recalled prompt was a message");
        chat.does(Action::HistoryNewer(chat.target));
        assert_eq!(chat.draft(), ("Smaller steps".into(), true, false));
    }

    /// A plan that came while a file waited for its device is what the empty
    /// message box is about once the file is discarded.
    #[test]
    fn what_is_written_after_discarding_a_file_asks_for_changes() {
        let mut chat = Chat::new();
        chat.app.leave_attachment_unsent(chat.card);
        chat.asks(vec![plan("plan", "# One")]);
        assert_eq!(chat.draft(), (String::new(), false, true));
        chat.does(Action::DiscardUnsentAttachments(chat.target));
        chat.types("Smaller steps");
        assert_eq!(chat.draft(), ("Smaller steps".into(), true, false));
    }

    /// A question from a pull request's page joins what is written without
    /// making it something else.
    #[test]
    fn what_is_added_to_a_draft_leaves_what_it_was_about() {
        let mut chat = Chat::new();
        chat.asks(vec![plan("plan", "# One")]);
        chat.types("Smaller steps");
        chat.app.add_to_draft(chat.card, "And this?");
        assert_eq!(
            chat.draft(),
            ("Smaller steps\n\nAnd this?".into(), true, false)
        );

        let mut chat = Chat::new();
        chat.types("Also update the docs");
        chat.asks(vec![plan("plan", "# One")]);
        chat.app.add_to_draft(chat.card, "And this?");
        assert_eq!(
            chat.draft(),
            ("Also update the docs\n\nAnd this?".into(), false, true)
        );
    }
}
