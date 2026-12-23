//! What the reader writes in the composer while a plan waits for their answer.
//!
//! A plan has no text box of its own: what is written once it is there asks
//! for changes to it. What was in the composer before, or came back to it
//! since, was meant as a message and stays one, which the composer says, with
//! a way to ask for changes with it instead.

use super::commands::Outgoing;
use super::request_card::Card;
use super::*;
use crate::app::decision_inbox::AnswerRejection;

/// What the composer is for while a plan waits.
pub(super) const ASK_FOR_CHANGES: &str = "Ask for changes to the plan";

/// The answer that turns `plan` down, which is how changes to it are asked
/// for.
fn refusal(plan: &chat::Request) -> Option<&chat::Choice> {
    let refuses = plan
        .subject
        .as_ref()
        .and_then(|subject| subject.refuses.as_ref());
    plan.actions.iter().find(|choice| match refuses {
        Some(refuses) => &choice.id == refuses,
        None => chat::declines(&choice.id),
    })
}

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
        if self.composer_is_untouched() {
            self.aim_draft_at_plan();
        }
    }

    /// Has the draft ask for changes to the plan that waits.
    pub(super) fn aim_draft_at_plan(&mut self) {
        self.draft_plan = self.revisable_plan().map(|plan| plan.serial);
    }

    /// Puts changes to a plan that were not taken back in the composer, ahead
    /// of what was written since. They still ask for changes, unless what was
    /// written since is a message.
    pub(super) fn return_plan_changes(&mut self, changes: Outgoing) {
        let aim = self.draft_plan;
        self.restore_outgoing(vec![changes]);
        self.draft_plan = aim;
    }
}

impl Cagents {
    /// Answers the plan that waits with the changes written in the composer,
    /// or `None` when the composer holds something else: a message, or a
    /// command cagents answers itself.
    pub(super) fn send_plan_changes(&mut self, target: Target) -> Option<Task<Message>> {
        let runtime = self.chat_runtime(target)?;
        let plan = runtime.plan_to_change()?.request.clone();
        let text = runtime.composer.text();
        if resume_invocation(&text).is_some()
            || matches!(
                slash_invocation(&text, &runtime.snapshot),
                Some(SlashInvocation::Permissions | SlashInvocation::PermissionsArguments)
            )
        {
            return None;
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
            session,
            request: plan,
            action,
            ..
        } = submission;
        let request_id = plan.id.clone();
        let command = if attachments.is_empty() {
            let mut text = Some(text);
            Command::Answer {
                request_id: request_id.clone(),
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
                request_id: request_id.clone(),
                text,
                attachments,
            }
        };
        Some(
            match self.enqueue_chat_command(
                target,
                command,
                Carrying::Draft,
                None,
                LatestReader::Follow,
            ) {
                Some(sent) => {
                    self.decision_inbox.note_answer_sent(session, &request_id);
                    sent
                }
                None => self.decline_send(
                    target,
                    SendRefusal::CommandNotAdmitted,
                    "The plan couldn’t be answered. What you wrote is kept.",
                ),
            },
        )
    }
}
