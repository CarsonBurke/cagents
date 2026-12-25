//! Going through the candidates on their pull requests' pages: what is written
//! there is sent to the agent that made the pull request while the next one
//! opens, and comes back to where it was written if it didn't arrive. Where
//! nobody is known to have made it, a new chat in its worktree takes it up.
use super::request_failure::{self, Activity};
use super::work_ui::transport::{Context, Purpose};
use super::*;
use crate::agent::Provider;
use crate::agent_execution::{
    self, Accepted, Destination, Operation, Placement, Reply, Spec, Submit, Surface, Target,
    mailbox::{self, Handoff, Outgoing, To},
};
use crate::candidates::CommentOutcome;
use crate::control::ControlError;
use crate::pull_request_review::{
    Action as ReviewAction, AgentAsk, Answering, Triage, discussion_ui::Action as Discussion,
};
use crate::terminal_ipc::capabilities::Capability;
use crate::work::show::Shown;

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
        let new_chat = self.available_chat_provider().map(|provider| NewChat {
            provider,
            permission_mode: (self.new_chat_defaults().chosen_permission_mode(provider))
                .map(|mode| crate::chat::permission_mode::spec_mode(provider, mode).to_owned()),
            key: format!("cagents-pull-request-comment:{comment}"),
        });
        let context = Context::capture();
        cosmic::task::future(async move {
            let result =
                tokio::task::spawn_blocking(move || deliver(&context, asked, body, new_chat))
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

    /// What a key that no control took does in a pull request that was
    /// opened from the candidates.
    pub(super) fn candidate_key(&mut self, event: &keyboard::Event) -> Option<Task<Message>> {
        let card = self.workspace.focused()?;
        let Some(CardRuntime::PullRequests(pane)) = self.cards.get(&card) else {
            return None;
        };
        pane.from_candidates?;
        if !self.card_holds_keyboard(card) || self.pane_content_inputs_blocked(card) {
            return None;
        }
        let action = pane
            .review
            .triage_key(event, self.settings.chat_enter_sends)?;
        Some(self.handle_pull_request_review(card, action))
    }

    /// What a key on the tab of `card` does while the candidate it opened has
    /// no page yet, and so no box to have the keyboard.
    pub(super) fn candidate_tab_key(
        &self,
        card: CardId,
        event: &keyboard::Event,
    ) -> Option<ReviewAction> {
        let Some(CardRuntime::PullRequests(pane)) = self.cards.get(&card) else {
            return None;
        };
        pane.from_candidates?;
        if pane.review.triage_id().is_some() || pane.review.target().is_some() {
            return None;
        }
        pane.review
            .triage_key(event, self.settings.chat_enter_sends)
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

/// The chat to start with a comment nobody is known to have the work of.
struct NewChat {
    provider: Provider,
    /// The one the person chose for new chats.
    permission_mode: Option<String>,
    /// Starts it at most once, however often it is asked for.
    key: String,
}

/// Hands `body` to the session that has the work `asked` about, reopening its
/// conversation if it stopped, or else to `new_chat` in the work's worktree.
fn deliver(
    context: &Context,
    asked: crate::work::show::Asked,
    body: String,
    new_chat: Option<NewChat>,
) -> Result<(), CommentOutcome> {
    use CommentOutcome::NotSent;
    let failed = |error| request_failure::message(error, ACTIVITY, context.is_scoped());
    let shown = chat_ui::ask_about_pull_request::look_up(context, asked).map_err(NotSent)?;
    let connect = || {
        context
            .connect_for(false, Purpose::Mutation, ACTIVITY)
            .map_err(NotSent)
    };
    let Some(maker) = chat_ui::ask_about_pull_request::makers(&shown).next() else {
        let mut request = first_message(shown, body, new_chat).map_err(NotSent)?;
        let mut client = connect()?;
        // That daemon starts it in the person's mode, or the nearest stricter
        // one its policy allows.
        if client.supports(Capability::StartAgent)
            && let Destination::New(spec) = &mut request.destination
        {
            spec.permission_mode = None;
        }
        let answer = client.start_agent(context.authority(), request);
        return started(answer.map(|started| started.accepted), failed);
    };
    let mut client = connect()?;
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

/// The request for `new_chat` in the worktree of the work `shown`, with `body`
/// as its first message, or why there is none to make.
fn first_message(shown: Shown, body: String, new_chat: Option<NewChat>) -> Result<Submit, String> {
    // Its maker would get no word of what another agent is told meanwhile.
    if shown.reading {
        return Err(
            "cagents is still finding out which agent made it. Send it again in a moment.".into(),
        );
    }
    let (Some(project), Some(worktree)) = (shown.project, shown.worktree) else {
        return Err(
            "cagents doesn’t know which agent made it, and it isn’t checked out here for a new one."
                .into(),
        );
    };
    let Some(new_chat) = new_chat else {
        return Err("cagents doesn’t know which agent made it, and none is signed in here.".into());
    };
    Ok(Submit {
        name: None,
        destination: Destination::New(Spec {
            provider: new_chat.provider,
            account: None,
            target: Target {
                repository: project.repository.clone(),
                directory: worktree.clone(),
                placement: Some(Placement::Worktree {
                    repository: project.repository,
                    path: worktree,
                }),
            },
            surface: Surface::Chat,
            model: None,
            permission_mode: new_chat.permission_mode,
            reasoning_effort: None,
        }),
        prompt: body,
        idempotency_key: new_chat.key,
    })
}

/// What the daemon's answer to starting a chat with a comment says of it.
fn started(
    answer: Result<Accepted, ControlError>,
    failed: impl Fn(ControlError) -> String,
) -> Result<(), CommentOutcome> {
    let run = answer.map_err(|error| undelivered(error, failed))?.run;
    // Its provider never got it.
    if run.state == agent_execution::State::Failed && run.provider_key.is_none() {
        let why = (run.result.diagnostic).unwrap_or_else(|| "The new chat didn’t start.".into());
        return Err(CommentOutcome::NotSent(why));
    }
    Ok(())
}

/// What is known of a comment that `error` came of. Only an answer that surely
/// precedes the hand-over says it wasn't sent.
fn undelivered(error: ControlError, failed: impl Fn(ControlError) -> String) -> CommentOutcome {
    match error {
        error @ (ControlError::NotSent(_) | ControlError::Remote { .. }) => {
            CommentOutcome::NotSent(failed(error))
        }
        lost => CommentOutcome::Unsure(failed(lost)),
    }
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
        Err(error) => Err(undelivered(error, failed)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work::show::Place;

    fn new_chat() -> Option<NewChat> {
        Some(NewChat {
            provider: Provider::Claude,
            permission_mode: None,
            key: "key".into(),
        })
    }

    fn checked_out() -> Shown {
        Shown {
            project: Some(Place {
                repository: "/atlas/.git".into(),
                name: "atlas".into(),
                root: None,
            }),
            worktree: Some("/atlas/.worktrees/login".into()),
            ..Shown::default()
        }
    }

    /// Work whose agent nobody knows still has someone told what to change: a
    /// new chat in its worktree, with the comment as its first message.
    #[test]
    fn a_comment_on_work_of_no_known_agent_starts_a_chat_in_its_worktree() {
        let request = first_message(checked_out(), "Split this".into(), new_chat()).unwrap();
        request.validate_client().unwrap();
        assert_eq!(request.prompt, "Split this");
        assert_eq!(request.idempotency_key, "key");
        let Destination::New(spec) = request.destination else {
            panic!("a new agent");
        };
        assert_eq!(spec.target.directory, Path::new("/atlas/.worktrees/login"));
        assert_eq!(
            spec.target.placement,
            Some(Placement::Worktree {
                repository: "/atlas/.git".into(),
                path: "/atlas/.worktrees/login".into(),
            })
        );
    }

    /// The text goes back to its box, with the reason, wherever no chat can
    /// take it.
    #[test]
    fn a_comment_no_chat_can_take_says_why() {
        let refused = |shown, new_chat| {
            first_message(shown, "Split this".into(), new_chat).expect_err("nowhere to go")
        };
        let reading = Shown {
            reading: true,
            ..checked_out()
        };
        assert!(refused(reading, new_chat()).contains("still finding out"));
        let elsewhere = Shown {
            worktree: None,
            ..checked_out()
        };
        assert!(refused(elsewhere, new_chat()).contains("isn’t checked out here"));
        assert!(refused(checked_out(), None).contains("none is signed in"));
    }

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
