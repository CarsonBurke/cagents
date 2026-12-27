//! Going through the candidates on their pull requests' pages: what is written
//! there is sent to the agent that made the pull request while the next one
//! opens, and comes back to where it was written if it didn't arrive.
use super::request_failure::{self, Activity};
use super::work_ui::transport::{Context, Purpose};
use super::*;
use crate::agent_execution::{
    Operation, Reply,
    mailbox::{self, Handoff, Outgoing, To},
};
use crate::candidates::CommentOutcome;
use crate::control::ControlError;
use crate::pull_request_review::{
    Action as ReviewAction, AgentAsk, Answering, Triage, discussion_ui::Action as Discussion,
};

const ACTIVITY: Activity = Activity::SendComment;

impl Cagents {
    /// Carries out what the person did on `card` as they go through the
    /// candidates.
    pub(super) fn triage_candidate(&mut self, card: CardId, triage: Triage) -> Task<Message> {
        match triage {
            Triage::Send(ask) => {
                if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) {
                    pane.goes_on = Some(true);
                }
                self.send_to_its_agent(ask)
            }
            Triage::GoOn { forward } => {
                // An emptied box is still being saved as empty.
                if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card)
                    && pane.review.is_saving_draft()
                {
                    pane.goes_on = Some(forward);
                    return Task::none();
                }
                self.step_pull_request(card, forward)
            }
            Triage::Back => self.open_candidates(None),
            Triage::DropComment(comment) => {
                self.candidates_ui.forget_comment(comment);
                self.save_unsent_text_soon()
            }
        }
    }

    /// Sends what `ask` says to the agent that made its pull request. It is
    /// saved first: the box it was written in is empty from here on.
    fn send_to_its_agent(&mut self, ask: AgentAsk) -> Task<Message> {
        let AgentAsk { target, text } = ask;
        let address = target.pull_request.url.to_string();
        let body = format!("{address}\n\n{}", text.trim());
        let comment = self.candidates_ui.send_comment(address, text);
        self.persist();
        let asked = chat_ui::ask_about_pull_request::whose_work(&target);
        let context = Context::capture();
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || deliver(&context, asked, body))
                .await
                .unwrap_or_else(|error| Err(CommentOutcome::Unsure(error.to_string())));
            Message::CommentAnswered { comment, result }
        })
    }

    /// Takes what came of a comment sent to an agent.
    pub(super) fn comment_answered(
        &mut self,
        comment: uuid::Uuid,
        result: Result<(), CommentOutcome>,
    ) -> Task<Message> {
        let mut tasks = Vec::new();
        if let Some(effect) = self.candidates_ui.comment_answered(comment, result) {
            tasks.push(self.candidates_effect(effect));
        }
        let panes: Vec<CardId> = (self.cards.iter())
            .filter(|(_, runtime)| matches!(runtime, CardRuntime::PullRequests(_)))
            .map(|(card, _)| *card)
            .collect();
        for card in panes {
            tasks.push(self.put_comment_back(card, false));
        }
        tasks.push(self.save_unsent_text_soon());
        Task::batch(tasks)
    }

    /// Puts a comment that surely didn't arrive back in the box of `card`, if
    /// that shows its pull request, unless the person just `emptied` it.
    fn put_comment_back(&mut self, card: CardId, emptied: bool) -> Task<Message> {
        let Some(CardRuntime::PullRequests(pane)) = self.cards.get(&card) else {
            return Task::none();
        };
        let Some((address, written)) = pane.review.answer() else {
            return Task::none();
        };
        let text = self
            .candidates_ui
            .text_to_put_back(address.as_str(), &written, emptied);
        text.map_or_else(Task::none, |text| {
            let put_back = Discussion::PutBack {
                comment: None,
                text,
            };
            self.apply_pull_request_review(card, ReviewAction::Discussion(put_back))
        })
    }

    /// Goes on with what waited for `card` to be ready: a comment to put back,
    /// the next pull request once the last draft is saved, or the keyboard
    /// once there is a box to give it to. `emptied` says whether what was just
    /// done could have emptied the box.
    pub(super) fn settle_candidate(&mut self, card: CardId, emptied: bool) -> Task<Message> {
        let returned = if self.candidates_ui.keeps_comments() {
            Task::batch([
                self.put_comment_back(card, emptied),
                self.save_unsent_text_soon(),
            ])
        } else {
            Task::none()
        };
        let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) else {
            return returned;
        };
        if !pane.review.is_saving_draft()
            && let Some(forward) = pane.goes_on.take()
        {
            return Task::batch([returned, self.step_pull_request(card, forward)]);
        }
        let answer = pane.review.triage_id().cloned();
        let Some(answer) = answer.filter(|_| std::mem::take(&mut pane.focus_answer)) else {
            return returned;
        };
        if self.workspace.focused() != Some(card) || !self.card_holds_keyboard(card) {
            return returned;
        }
        let focus = iced::widget::operation::focus(answer).map(cosmic::Action::App);
        Task::batch([returned, focus])
    }

    /// What a key that no control took does in a pull request or a branch
    /// that was opened from the candidates.
    pub(super) fn candidate_key(&mut self, event: &keyboard::Event) -> Option<Task<Message>> {
        let card = self.workspace.focused()?;
        let Some(CardRuntime::PullRequests(pane)) = self.cards.get(&card) else {
            return None;
        };
        if pane.branch.is_none() {
            pane.from_candidates?;
        }
        if !self.card_holds_keyboard(card) || self.pane_content_inputs_blocked(card) {
            return None;
        }
        if pane.branch.is_some() {
            return Some(self.branch_key(card, crate::candidates_ui::BranchPage::key(event)?));
        }
        let action = pane
            .review
            .triage_key(event, self.settings.chat_enter_sends)?;
        Some(self.handle_pull_request_review(card, action))
    }

    /// What a key on the tab of `card` does while the candidate it opened has
    /// no page yet, and so no box to have the keyboard. A branch never has
    /// one.
    pub(super) fn candidate_tab_key(
        &self,
        card: CardId,
        event: &keyboard::Event,
    ) -> Option<Message> {
        let Some(CardRuntime::PullRequests(pane)) = self.cards.get(&card) else {
            return None;
        };
        if pane.branch.is_some() {
            return Some(Message::BranchKey(
                card,
                crate::candidates_ui::BranchPage::key(event)?,
            ));
        }
        pane.from_candidates?;
        if pane.review.triage_id().is_some() || pane.review.target().is_some() {
            return None;
        }
        let action = pane
            .review
            .triage_key(event, self.settings.chat_enter_sends)?;
        Some(Message::PullRequestReview { card, action })
    }

    /// How `pane`'s comment box answers the pull request it shows.
    pub(super) fn answering(&self, pane: &PullRequestPane) -> Answering<'_> {
        let kept = pane.review.target().and_then(|target| {
            let address = target.pull_request.url.as_str();
            (self.candidates_ui.comment_to_return(address))
                .or_else(|| self.candidates_ui.unsure_comment(address))
        });
        Answering {
            list: (pane.from_candidates).map(|_| self.settings.chat_enter_sends),
            kept,
        }
    }
}

/// Hands `body` to the session that has the work `asked` about, reopening its
/// conversation if it stopped.
fn deliver(
    context: &Context,
    asked: crate::work::show::Asked,
    body: String,
) -> Result<(), CommentOutcome> {
    use CommentOutcome::NotSent;
    let failed = |error| request_failure::message(error, ACTIVITY, context.is_scoped());
    let maker = chat_ui::ask_about_pull_request::makers(context, asked)
        .map_err(NotSent)?
        .into_iter()
        .next()
        .ok_or_else(|| NotSent("cagents doesn’t know which agent made it.".to_owned()))?;
    let mut client = context
        .connect_for(false, Purpose::Mutation, ACTIVITY)
        .map_err(NotSent)?;
    // Nothing of the comment has been handed over yet, whatever comes of this.
    let reopened = client
        .agent(context.authority(), Operation::Resume(maker.to_string()))
        .map_err(|error| NotSent(failed(error)))?;
    let Reply::Resumed(reopened) = reopened else {
        return Err(NotSent(UNEXPECTED.to_owned()));
    };
    let outgoing = Outgoing {
        to: To::Session(reopened.session.to_string()),
        body,
        wait_ms: None,
    };
    outgoing.validate().map_err(NotSent)?;
    came_of(
        client.agent(context.authority(), Operation::Deliver(outgoing)),
        failed,
    )
}

const UNEXPECTED: &str = "The background service sent an unexpected answer.";

/// What the daemon's answer to handing a comment over says of it. A message
/// the daemon keeps for the agent has arrived: sent again, it is there twice.
fn came_of(
    answer: Result<Reply, ControlError>,
    failed: impl Fn(ControlError) -> String,
) -> Result<(), CommentOutcome> {
    match answer {
        Ok(Reply::Handed(handed)) => match handed.agent {
            // The agent may have read it by itself meanwhile.
            Some(Handoff::Unknown { reason, .. })
                if handed.delivery.sent.message.state != mailbox::State::Read =>
            {
                Err(CommentOutcome::Unsure(reason))
            }
            _ => Ok(()),
        },
        Ok(_) => Err(CommentOutcome::Unsure(UNEXPECTED.to_owned())),
        Err(error @ (ControlError::NotSent(_) | ControlError::Remote { .. })) => {
            Err(CommentOutcome::NotSent(failed(error)))
        }
        Err(lost) => Err(CommentOutcome::Unsure(failed(lost))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only an answer that surely precedes the hand-over says a comment wasn't
    /// sent, which is what offers to send it again.
    #[test]
    fn a_lost_answer_never_says_a_comment_was_not_sent() {
        let said = |error: ControlError| came_of(Err(error), |error| error.to_string());
        assert!(matches!(
            said(ControlError::ConnectionClosed),
            Err(CommentOutcome::Unsure(_))
        ));
        assert!(matches!(
            said(ControlError::NotSent(Box::new(
                ControlError::ConnectionClosed
            ))),
            Err(CommentOutcome::NotSent(_))
        ));
    }
}
