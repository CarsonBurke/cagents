//! Going through the candidates on their pull requests' pages: what is written
//! there is sent to the agent that made the pull request while the next one
//! opens, and comes back to where it was written if it didn't arrive. Where
//! nobody is known to have made it, or its agent was closed, a new chat in its
//! worktree takes it up.
use super::request_failure::{self, Activity};
use super::work_ui::transport::{Context, Purpose};
use super::*;
use crate::agent::Provider;
use crate::agent_execution::{
    self, Accepted, Agent, Destination, HostedSession, NO_CONVERSATION, Operation, Placement,
    Reply, Run, Spec, Start, Submit, Surface, Target, WAITS_FOR_SLOT,
    mailbox::{self, Handoff, Outgoing, To},
};
use crate::candidates::CommentOutcome;
use crate::control::{ControlClient, ControlError};
use crate::pull_request_review::{
    Action as ReviewAction, AgentAsk, Answering, Triage, discussion_ui::Action as Discussion,
};
use crate::terminal_ipc::capabilities::Capability;
use crate::work::show::Shown;
use std::sync::PoisonError;

const ACTIVITY: Activity = Activity::SendComment;

/// How long a chat has to take its comment up: the background service gives
/// its provider 30 s to be ready.
const STARTS_WITHIN: Duration = Duration::from_secs(40);
const LOOKS_EVERY: Duration = Duration::from_millis(300);

/// The chats that were started with a comment, because nobody was known to
/// have made its pull request, by address. What is written there next goes to
/// the same one, also after the window was closed, which saves their keys.
#[derive(Debug, Default)]
pub(super) struct Chats(HashMap<String, Arc<StartedChat>>);

/// The chat started for one pull request, if any.
#[derive(Debug, Default)]
struct StartedChat {
    /// Held while one is started, so that two comments sent together don't
    /// start two.
    starting: Mutex<()>,
    /// The key it was started under. The background service knows the agent
    /// from it, also where its answer was lost. Several, the likeliest first,
    /// where a window ended before it knew whether it started another. Never
    /// held for long, for the window reads them as it saves.
    keys: Mutex<Vec<String>>,
}

impl StartedChat {
    fn keys(&self) -> Vec<String> {
        (self.keys.lock().unwrap_or_else(PoisonError::into_inner)).clone()
    }

    fn set_key(&self, key: Option<String>) {
        *self.keys.lock().unwrap_or_else(PoisonError::into_inner) = key.into_iter().collect();
    }
}

impl Chats {
    /// Takes the `keys` a window saved. One that ended while a comment was
    /// being sent didn't save what that started: the background service knows
    /// the comment's key if it did start a chat, which it does only where
    /// there was none by an earlier key.
    pub(super) fn restore(
        mut keys: BTreeMap<String, Vec<String>>,
        comments: &[crate::candidates::SentComment],
    ) -> Self {
        for comment in comments {
            if comment.outcome == CommentOutcome::Sending {
                keys.entry(comment.pull_request.clone())
                    .or_default()
                    .insert(0, comment_key(comment.id));
            }
        }
        let started = |keys| {
            Arc::new(StartedChat {
                keys: Mutex::new(keys),
                ..StartedChat::default()
            })
        };
        Self(
            keys.into_iter()
                .map(|(address, keys)| (address, started(keys)))
                .collect(),
        )
    }

    /// The keys by pull request, for the window to save.
    pub(super) fn keys(&self) -> BTreeMap<String, Vec<String>> {
        (self.0.iter())
            .map(|(address, chat)| (address.clone(), chat.keys()))
            .filter(|(_, keys)| !keys.is_empty())
            .collect()
    }

    /// Lets go of the chats for pull requests that `seen` has merged or
    /// closed, but for one a comment is on its way to. Whether there was any.
    pub(super) fn forget_finished(
        &mut self,
        seen: &crate::pull_request_observations::Observations,
    ) -> bool {
        let kept = self.0.len();
        self.0.retain(|address, chat| {
            Arc::strong_count(chat) > 1
                || !crate::github::PullRequestKey::from_url(address)
                    .is_ok_and(|key| seen.has_finished(&key))
        });
        self.0.len() < kept
    }

    fn of(&mut self, address: &str) -> Arc<StartedChat> {
        Arc::clone(self.0.entry(address.to_owned()).or_default())
    }
}

/// The key the background service takes `comment` under, at most once.
fn comment_key(comment: uuid::Uuid) -> String {
    format!("cagents-pull-request-comment:{comment}")
}

/// Where a comment arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arrival {
    /// With the agent that has the work.
    ItsAgent,
    /// In a chat started with it, for the pull request of this number, which
    /// may have to wait for an agent slot.
    NewChat { number: u64, waits: bool },
}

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
        let AgentAsk { target, text, .. } = ask;
        let address = target.pull_request.url.to_string();
        let body = format!("{address}\n\n{}", text.trim());
        let started = self.comment_chats.of(&address);
        let comment = self.candidates_ui.send_comment(address, text);
        self.persist();
        let asked = chat_ui::ask_about_pull_request::whose_work(&target);
        let new_chat = self.available_chat_provider().map(|provider| NewChat {
            provider,
            permission_mode: (self.new_chat_defaults().chosen_permission_mode(provider))
                .map(|mode| crate::chat::permission_mode::spec_mode(provider, mode).to_owned()),
        });
        let key = comment_key(comment);
        let number = target.pull_request.number;
        let context = Context::capture();
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                deliver(&context, asked, body, new_chat, key, &started, number)
            })
            .await
            .unwrap_or_else(|error| Err(CommentOutcome::Unsure(error.to_string())));
            Message::CommentAnswered { comment, result }
        })
    }

    /// Takes what came of a comment sent to an agent.
    pub(super) fn comment_answered(
        &mut self,
        comment: uuid::Uuid,
        result: Result<Arrival, CommentOutcome>,
    ) -> Task<Message> {
        let mut tasks = Vec::new();
        if let Ok(Arrival::NewChat { number, waits }) = result {
            let said = if waits {
                format!(
                    "A new chat for your comment on pull request #{number} will start once an agent slot is free"
                )
            } else {
                format!("Your comment on pull request #{number} started a new chat in its worktree")
            };
            self.status = Some(TransientNotice::success(Raised::Asked, said));
        }
        let result = result.map(|_| ());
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

/// The chat to start with a comment nobody is known to have the work of.
struct NewChat {
    provider: Provider,
    /// The one the person chose for new chats.
    permission_mode: Option<String>,
}

/// Hands `body` to the session that has the work `asked` about, reopening its
/// conversation if it stopped. Where nobody is known to have it, or everyone
/// who had it was closed, that is the agent `started` for an earlier comment,
/// or else `new_chat` in the work's worktree. Under `key` the background
/// service takes `body` at most once.
fn deliver(
    context: &Context,
    asked: crate::work::show::Asked,
    body: String,
    new_chat: Option<NewChat>,
    key: String,
    started: &StartedChat,
    number: u64,
) -> Result<Arrival, CommentOutcome> {
    use CommentOutcome::NotSent;
    let shown = chat_ui::ask_about_pull_request::show_work(context, asked).map_err(NotSent)?;
    let connect = || {
        context
            .connect_for(false, Purpose::Mutation, ACTIVITY)
            .map_err(NotSent)
    };
    let mut whose = NOBODY_KNOWN;
    for maker in chat_ui::ask_about_pull_request::makers(&shown) {
        let mut client = connect()?;
        if let Some(session) = reopen(context, &mut client, maker.to_string())? {
            return hand_over(context, &mut client, session, body);
        }
        whose = CLOSED;
    }
    let _starting = (started.starting.lock()).unwrap_or_else(PoisonError::into_inner);
    let mut earlier = None;
    for key in started.keys() {
        earlier = started_under(context, &mut connect()?, &key)?;
        if earlier.is_some() {
            started.set_key(Some(key));
            break;
        }
    }
    if let Some(agent) = earlier {
        // The person went on with it in a terminal.
        if matches!(agent.session, Some(HostedSession::Terminal(_))) {
            let mut client = connect()?;
            let Some(session) = reopen(context, &mut client, agent.id.to_string())? else {
                return Err(NotSent(CLOSED_MEANWHILE.to_owned()));
            };
            return hand_over(context, &mut client, session, body);
        }
        let request = Submit {
            name: None,
            destination: Destination::Existing(agent.id),
            prompt: body,
            idempotency_key: key,
        };
        return ask(context, connect, request).map(|_| Arrival::ItsAgent);
    }
    let request = first_message(shown, whose, body, new_chat, key.clone()).map_err(NotSent)?;
    let outcome = ask(context, connect, request);
    // One whose start isn't known may still have the comment.
    started.set_key((!matches!(outcome, Err(NotSent(_)))).then_some(key));
    outcome.map(|waits| Arrival::NewChat { number, waits })
}

/// The agent the background service started under `key`, while it is open.
/// Nothing of the next comment has been handed over yet.
fn started_under(
    context: &Context,
    client: &mut ControlClient,
    key: &str,
) -> Result<Option<Agent>, CommentOutcome> {
    // An older one can't tell.
    if !client.continues_saved_conversations() {
        return Ok(None);
    }
    let failed = |error| CommentOutcome::NotSent(failure(context, error));
    let kept = match client.agent(context.authority(), Operation::Submitted(key.to_owned())) {
        Ok(Reply::Submitted(kept)) => kept.map(|kept| kept.accepted.agent),
        Ok(_) => return Err(CommentOutcome::NotSent(UNEXPECTED.to_owned())),
        Err(error) => return Err(failed(error)),
    };
    let Some(agent) = kept.filter(|agent| !agent.closed) else {
        return Ok(None);
    };
    match client.agent(context.authority(), Operation::Status(agent.id)) {
        // It takes no more until the person has looked at what it did.
        Ok(Reply::Status { run, .. }) if run.state == agent_execution::State::Interrupted => {
            Err(CommentOutcome::NotSent(CUT_OFF.to_owned()))
        }
        Ok(Reply::Status { agent, .. }) => Ok(Some(agent)),
        Ok(_) => Err(CommentOutcome::NotSent(UNEXPECTED.to_owned())),
        Err(error) => Err(failed(error)),
    }
}

fn failure(context: &Context, error: ControlError) -> String {
    request_failure::message(error, ACTIVITY, context.is_scoped())
}

/// The session of `agent`, its conversation reopened if it had stopped, or
/// `None` once it was closed, which leaves nothing to reopen.
/// Nothing of the comment has been handed over yet, whatever comes of this.
fn reopen(
    context: &Context,
    client: &mut ControlClient,
    agent: String,
) -> Result<Option<String>, CommentOutcome> {
    match client.agent(context.authority(), Operation::Resume(agent)) {
        Ok(Reply::Resumed(reopened)) => Ok(Some(reopened.session.to_string())),
        Ok(_) => Err(CommentOutcome::NotSent(UNEXPECTED.to_owned())),
        Err(error) if was_closed(&error) => Ok(None),
        Err(error) => Err(CommentOutcome::NotSent(failure(context, error))),
    }
}

/// Whether a conversation can't be reopened because none is left.
fn was_closed(error: &ControlError) -> bool {
    matches!(error, ControlError::Remote { message, .. } if message.starts_with(NO_CONVERSATION))
}

fn hand_over(
    context: &Context,
    client: &mut ControlClient,
    session: String,
    body: String,
) -> Result<Arrival, CommentOutcome> {
    let outgoing = Outgoing {
        to: To::Session(session),
        body,
        wait_ms: None,
    };
    outgoing.validate().map_err(CommentOutcome::NotSent)?;
    came_of(
        client.agent(context.authority(), Operation::Deliver(outgoing)),
        |error| failure(context, error),
    )?;
    Ok(Arrival::ItsAgent)
}

/// Has a new or an open agent take up what `request` says, and answers once
/// its provider has it, or whether it waits for an agent slot first.
fn ask(
    context: &Context,
    connect: impl Fn() -> Result<ControlClient, CommentOutcome>,
    mut request: Submit,
) -> Result<bool, CommentOutcome> {
    let mut client = connect()?;
    // That daemon starts it in the person's mode, or the nearest stricter one
    // its policy allows.
    if client.supports(Capability::StartAgent)
        && let Destination::New(spec) = &mut request.destination
    {
        spec.permission_mode = None;
    }
    let failed = |error: ControlError| failure(context, error);
    let key = request.idempotency_key.clone();
    let follows_up = matches!(request.destination, Destination::Existing(_));
    let answer = if follows_up {
        let prompt = Operation::Prompt {
            request,
            interrupt: false,
        };
        match client.agent(context.authority(), prompt) {
            Ok(Reply::Prompted { accepted, start }) => {
                if matches!(start, Start::Queued { .. }) {
                    return Ok(waits_for_slot(&accepted.run));
                }
                Ok(accepted)
            }
            Ok(_) => return Err(CommentOutcome::Unsure(UNEXPECTED.to_owned())),
            Err(error) => Err(error),
        }
    } else {
        (client.start_agent(context.authority(), request)).map(|started| started.accepted)
    };
    let accepted = match answer {
        Ok(accepted) => accepted,
        Err(error @ ControlError::NotSent(_)) => return Err(undelivered(error, failed)),
        // It can also fail after it took the request on.
        Err(error) => {
            client = match connect() {
                Ok(client) => client,
                Err(_) => return Err(CommentOutcome::Unsure(failed(error))),
            };
            let kept = client.agent(context.authority(), Operation::Submitted(key));
            let accepted = accepted_anyway(error, kept, failed)?;
            // It goes once what the agent is doing is done.
            if follows_up && accepted.run.state == agent_execution::State::Accepted {
                return Ok(waits_for_slot(&accepted.run));
            }
            accepted
        }
    };
    let deadline = Instant::now() + STARTS_WITHIN;
    let run = accepted.run.id;
    taken_up(accepted.run, || {
        if Instant::now() >= deadline {
            return Err("The agent hasn’t taken it up yet.".to_owned());
        }
        std::thread::sleep(LOOKS_EVERY);
        match client.agent(context.authority(), Operation::Run(run)) {
            Ok(Reply::Status { run, .. }) => Ok(run),
            Ok(_) => Err(UNEXPECTED.to_owned()),
            Err(error) => Err(failed(error)),
        }
    })
}

/// What the daemon has of a request that `error` came of, from what it `kept`
/// under the request's key.
fn accepted_anyway(
    error: ControlError,
    kept: Result<Reply, ControlError>,
    failed: impl Fn(ControlError) -> String,
) -> Result<Accepted, CommentOutcome> {
    match kept {
        Ok(Reply::Submitted(Some(submitted))) => Ok(submitted.accepted),
        // After a lost answer it may still be on its way there.
        Ok(Reply::Submitted(None)) => Err(undelivered(error, failed)),
        Ok(_) | Err(_) => Err(CommentOutcome::Unsure(failed(error))),
    }
}

/// Whether `run` goes by itself once an agent slot is free.
fn waits_for_slot(run: &Run) -> bool {
    run.result.diagnostic.as_deref() == Some(WAITS_FOR_SLOT)
}

/// What came of the message `run` started with, once that is known, and
/// whether it waits for an agent slot. `next` reads the run again, or says why
/// it no longer can.
fn taken_up(
    mut run: Run,
    mut next: impl FnMut() -> Result<Run, String>,
) -> Result<bool, CommentOutcome> {
    use agent_execution::State;
    loop {
        if run.provider_key.is_some() {
            return Ok(false);
        }
        if waits_for_slot(&run) {
            return Ok(true);
        }
        let why = |run: Run, otherwise: &str| {
            (run.result.diagnostic).unwrap_or_else(|| otherwise.to_owned())
        };
        match run.state {
            State::Failed | State::Cancelled => {
                let why = why(run, "The agent didn’t start.");
                return Err(CommentOutcome::NotSent(why));
            }
            State::Interrupted => {
                let why = why(run, "The agent was cut off as it started.");
                return Err(CommentOutcome::Unsure(why));
            }
            State::Succeeded => return Ok(false),
            State::Accepted | State::Running | State::Waiting => {
                run = next().map_err(CommentOutcome::Unsure)?;
            }
        }
    }
}

/// The request for `new_chat` in the worktree of the work `shown`, with `body`
/// as its first message, or why there is none to make. `whose` says why its
/// maker doesn't get it.
fn first_message(
    shown: Shown,
    whose: &str,
    body: String,
    new_chat: Option<NewChat>,
    key: String,
) -> Result<Submit, String> {
    // Its maker would get no word of what another agent is told meanwhile.
    if shown.reading {
        return Err(
            "cagents is still finding out which agent made this pull request. Send it again in a moment.".into(),
        );
    }
    let (Some(project), Some(worktree)) = (shown.project, shown.worktree) else {
        return Err(format!(
            "{whose}, and its branch has no worktree here to start a new chat in."
        ));
    };
    let Some(new_chat) = new_chat else {
        return Err(format!(
            "{whose}, and no agent is available to start a new chat. Check Accounts."
        ));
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
        idempotency_key: key,
    })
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

const NOBODY_KNOWN: &str = "cagents doesn’t know which agent made this pull request";
const CLOSED: &str = "The agent that made this pull request is closed";
const CLOSED_MEANWHILE: &str =
    "The agent that has this pull request was closed just now. Send this again to start another.";
const CUT_OFF: &str = "The chat started for this pull request was cut off before it was done. Write to it there, or close it and send this again to start another.";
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

    /// The next comment on a pull request goes to the chat that an earlier one
    /// started, also once the window was closed and opened again.
    #[test]
    fn a_window_that_comes_back_knows_the_chats_its_comments_started() {
        const ONE: &str = "https://github.com/o/r/pull/1";
        const TWO: &str = "https://github.com/o/r/pull/2";
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.comment_chats.of(ONE).set_key(Some("first".into()));
        // Nothing was started for this one yet, as far as anybody was told.
        let sent = app
            .candidates_ui
            .send_comment(TWO.into(), "Split it".into());
        let again = (app.candidates_ui).send_comment(ONE.into(), "And this".into());
        drop(app.comment_chats.of(TWO));
        let saved = app.unsent_text();
        assert_eq!(
            saved.comment_chats,
            [(ONE.into(), vec!["first".into()])].into()
        );

        let mut back = crate::app::tests::context_inspector_test_app(false);
        back.restore_unsent_text(saved);
        assert_eq!(
            back.unsent_text().comment_chats,
            [
                // It may have started another, had the first been closed.
                (ONE.into(), vec![comment_key(again), "first".into()]),
                (TWO.into(), vec![comment_key(sent)]),
            ]
            .into()
        );
    }

    /// Nobody comments there to have more done, so nothing is kept for good.
    #[test]
    fn the_chat_of_a_finished_pull_request_is_forgotten() {
        for (state, kept) in [("OPEN", true), ("CLOSED", false), ("MERGED", false)] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let mut found = crate::pull_request_review::test_support::pull_request(1);
            found.state = crate::github::RemoteValue(state.into());
            let chat = app.comment_chats.of(found.url.as_str());
            chat.set_key(Some("first".into()));
            drop(chat);
            let read = Some(crate::work::Read::new("me", 1));
            app.observe_pull_requests(|seen| seen.take_listed([(&found, read)]));
            assert_eq!(!app.comment_chats.keys().is_empty(), kept, "{state}");
        }
    }

    /// Work whose agent nobody knows still has someone told what to change: a
    /// new chat in its worktree, with the comment as its first message.
    #[test]
    fn a_comment_on_work_of_no_known_agent_starts_a_chat_in_its_worktree() {
        let request = first_message(
            checked_out(),
            CLOSED,
            "Split this".into(),
            new_chat(),
            "key".into(),
        )
        .unwrap();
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
            first_message(shown, CLOSED, "Split this".into(), new_chat, "key".into())
                .expect_err("nowhere to go")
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
        let nowhere = refused(elsewhere, new_chat());
        assert!(nowhere.starts_with(CLOSED) && nowhere.contains("no worktree here"));
        assert!(refused(checked_out(), None).contains("Check Accounts"));
    }

    /// Only an agent with nothing left to reopen gives way to a new chat: any
    /// other refusal is for the person to read.
    #[test]
    fn only_a_closed_agent_gives_its_comment_to_a_new_chat() {
        let refused = |message: &str| ControlError::Remote {
            code: crate::terminal_ipc::ProtocolErrorCode::InvalidRequest,
            message: message.to_owned(),
            retryable: false,
        };
        assert!(was_closed(&refused(&format!(
            "{NO_CONVERSATION} 0a1b2c3d; `cagents resume`"
        ))));
        assert!(!was_closed(&refused("The device is asleep")));
        assert!(!was_closed(&ControlError::ConnectionClosed));
    }

    fn run(state: agent_execution::State, diagnostic: Option<&str>) -> Run {
        Run {
            id: crate::model::RunId::new(),
            agent: crate::model::AgentId::new(),
            state,
            revision: 1,
            accepted_ms: 1,
            started_ms: None,
            finished_ms: None,
            provider_key: None,
            result: agent_execution::ResultSummary {
                diagnostic: diagnostic.map(str::to_owned),
                ..Default::default()
            },
        }
    }

    /// A chat that was accepted can still fail to start. Its comment has then
    /// reached nobody, and goes back to the person.
    #[test]
    fn a_new_chat_has_its_comment_once_its_provider_does() {
        use agent_execution::State;
        let accepted = || run(State::Accepted, None);
        let had = Run {
            provider_key: Some("turn".into()),
            ..run(State::Running, None)
        };
        let mut reads = vec![had, accepted()];
        assert_eq!(taken_up(accepted(), || Ok(reads.pop().unwrap())), Ok(false));
        assert!(reads.is_empty(), "looked until it was known");

        let ended = |state| taken_up(accepted(), || Ok(run(state, Some("Not signed in."))));
        let not_sent = Err(CommentOutcome::NotSent("Not signed in.".into()));
        assert_eq!(ended(State::Failed), not_sent);
        assert_eq!(ended(State::Cancelled), not_sent);
        let unsure = Err(CommentOutcome::Unsure("Not signed in.".into()));
        assert_eq!(ended(State::Interrupted), unsure);

        let lost = taken_up(accepted(), || Err("Lost.".into()));
        assert_eq!(lost, Err(CommentOutcome::Unsure("Lost.".into())));
        let waits = run(State::Accepted, Some(WAITS_FOR_SLOT));
        let waits = taken_up(waits, || panic!("it goes by itself"));
        assert_eq!(waits, Ok(true));
    }

    /// A failure only surely leaves a comment unsent if it is a refusal, and
    /// the daemon kept nothing of the request.
    #[test]
    fn a_failed_request_that_was_kept_anyway_is_not_called_unsent() {
        let refused = || ControlError::NotSent(Box::new(ControlError::ConnectionClosed));
        let said = |error, kept| accepted_anyway(error, kept, |error| error.to_string());
        assert!(matches!(
            said(refused(), Ok(Reply::Submitted(None))),
            Err(CommentOutcome::NotSent(_))
        ));
        assert!(matches!(
            said(refused(), Err(ControlError::ConnectionClosed)),
            Err(CommentOutcome::Unsure(_))
        ));
        assert!(matches!(
            said(ControlError::ConnectionClosed, Ok(Reply::Submitted(None))),
            Err(CommentOutcome::Unsure(_))
        ));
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
