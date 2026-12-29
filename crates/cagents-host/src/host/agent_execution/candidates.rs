//! Candidate actions that need an authenticated or hosted session.

use super::{SharedHost, caller, registry};
use crate::host::candidates::{Reviewer, SentFeedback};
use crate::host::chat::Availability;
use crate::host::model::Registry;
use crate::host::unfinished::{Stops, Who};
use crate::{
    account::AccountId,
    agent::{ActivityState, Provider},
    agent_execution::{
        Accepted, Authority, Destination, Lineage, Origin, Placement, Spec, State, Submit, Surface,
        Target,
        mailbox::{Message, Outgoing, Party, To},
    },
    candidates::{
        Activity, Author, AuthorIdentity, Candidate, CandidateId, FeedbackDelivery, ListRow,
        SessionStatus,
    },
    model::{ChannelId, MessageId, TerminalId},
    new_agents::Defaults,
};
use std::{collections::HashMap, hash::Hash, path::PathBuf};
use uuid::Uuid;

pub(in crate::host) fn author(
    host: &SharedHost,
    authority: &Authority,
) -> Result<Option<Author>, String> {
    if authority.token().is_none() {
        return Ok(None);
    }
    let (origin, session) = caller(host, authority)?;
    let (Origin::Child { parent }, Some(session)) = (origin, session) else {
        return Err("This action needs the authority of a session hosted on this daemon".into());
    };
    if super::presenter::person_in(authority, session) {
        return Ok(None);
    }
    let transcript_item = super::transcript::latest_item(host, session).or_else(|| {
        let handle = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chats
            .get(&session)?
            .handle()
            .clone();
        let snapshot = handle.newest().ok()?;
        snapshot.items.last().map(|item| item.id.clone())
    });
    let live = super::directory::live_session(host, session);
    let registry = registry(host)?;
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let identity = live.map(|live| AuthorIdentity {
        title: live.shown_name(&registry),
        provider: live.provider,
    });
    let saved_channel = registry
        .session_channels(&[session])?
        .remove(&session)
        .map(|channel| channel.id);
    let channel = match saved_channel {
        Some(channel) => Some(channel),
        None => registry
            .lineage_agent(parent)?
            .and_then(|agent| agent.channel()),
    };
    Ok(Some(Author {
        session,
        lineage: parent,
        channel,
        transcript_item,
        identity,
    }))
}

pub(in crate::host) fn author_directory(
    host: &SharedHost,
    session: TerminalId,
) -> Result<PathBuf, String> {
    if let Some(directory) = host.chat_presentation().working_directory(session) {
        return Ok(directory);
    }
    host.presentation()
        .hosted_terminal(session)
        .map(|(directory, ..)| directory)
        .ok_or_else(|| "The authoring session has ended".into())
}

pub(in crate::host) fn statuses(
    host: &SharedHost,
    ids: impl Iterator<Item = TerminalId>,
) -> HashMap<TerminalId, SessionStatus> {
    ids.map(|id| {
        let status = if session_surface(host, id).is_some() {
            SessionStatus::Running
        } else {
            SessionStatus::Ended
        };
        (id, status)
    })
    .collect()
}

/// Candidate activity is computed per hosted session, independently of the
/// number of candidates in a page. A waiting agent wins over a working peer.
#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::host) struct Roster {
    sessions: HashMap<TerminalId, AuthorIdentity>,
    lineages: HashMap<Lineage, TerminalId>,
    by_lineage: HashMap<Lineage, Activity>,
    by_worktree: HashMap<PathBuf, Activity>,
}

impl Roster {
    pub(in crate::host) fn read(host: &SharedHost) -> Self {
        let live = super::live_sessions(host);
        let (lineages, mut names) = registry(host).map_or_else(
            |_| Default::default(),
            |registry| {
                let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
                let names: HashMap<_, _> = live
                    .iter()
                    .filter_map(|entry| Some((entry.id, entry.shown_name(&registry)?)))
                    .collect();
                let lineages = registry
                    .session_lineages(live.iter().map(|entry| entry.id))
                    .unwrap_or_default();
                (lineages, names)
            },
        );
        let mut roster = Self::default();
        let mut worktrees = HashMap::new();
        for entry in live {
            let lineage = lineages
                .get(&entry.id)
                .copied()
                .unwrap_or(Lineage(entry.id));
            roster.sessions.insert(
                entry.id,
                AuthorIdentity {
                    title: names.remove(&entry.id),
                    provider: entry.provider,
                },
            );
            roster.lineages.entry(lineage).or_insert(entry.id);
            let Some(activity) = activity(entry.state) else {
                continue;
            };
            note_activity(&mut roster.by_lineage, lineage, activity);
            let worktree = worktrees
                .entry(entry.directory)
                .or_insert_with_key(|directory| {
                    crate::project_location::place_among(directory, &[]).worktree
                });
            if let Some(worktree) = worktree {
                note_activity(&mut roster.by_worktree, worktree.clone(), activity);
            }
        }
        roster
    }

    pub(in crate::host) fn project(&self, row: &mut ListRow) {
        let (live, activity) = self.facts(&row.candidate);
        row.candidate.session_ended = row.candidate.author.is_some() && live.is_none();
        if row.author_identity.is_none() {
            // Candidates filed before we stored names can still show their live author.
            row.author_identity = live.cloned();
        }
        row.activity = activity;
    }

    pub(in crate::host) fn differs_for(&self, previous: &Self, candidates: &[Candidate]) -> bool {
        candidates
            .iter()
            .any(|candidate| self.facts(candidate) != previous.facts(candidate))
    }

    fn facts(&self, candidate: &Candidate) -> (Option<&AuthorIdentity>, Option<Activity>) {
        let live = candidate.author.as_ref().and_then(|author| {
            self.sessions.get(&author.session).or_else(|| {
                self.lineages
                    .get(&author.lineage)
                    .and_then(|id| self.sessions.get(id))
            })
        });
        let author_activity = candidate
            .author
            .as_ref()
            .and_then(|author| self.by_lineage.get(&author.lineage));
        let checkout = (!candidate.worktree_gone)
            .then(|| self.by_worktree.get(&candidate.worktree))
            .flatten();
        let activity = [author_activity, checkout]
            .into_iter()
            .flatten()
            .copied()
            .max_by_key(|activity| *activity == Activity::Waiting);
        (live, activity)
    }
}

fn activity(state: ActivityState) -> Option<Activity> {
    if state.waits_on_user() {
        Some(Activity::Waiting)
    } else {
        state.goes_on().then_some(Activity::Working)
    }
}

fn note_activity<K: Eq + Hash>(activities: &mut HashMap<K, Activity>, key: K, activity: Activity) {
    let previous = activities.entry(key).or_insert(activity);
    if activity == Activity::Waiting {
        *previous = activity;
    }
}

/// The session that now runs the authoring agent: the original, or the one
/// that resumed its conversation after a daemon restart or a reopen.
pub(in crate::host) fn live_author(host: &SharedHost, author: &Author) -> Option<TerminalId> {
    let registry = registry(host).ok();
    let store = registry
        .as_ref()
        .map(|registry| registry.lock().unwrap_or_else(|p| p.into_inner()));
    let succession = store
        .as_ref()
        .and_then(|store| store.lineage_succession(author.lineage).ok())
        .unwrap_or_default();
    author_target(host, author, succession).map(|(id, _)| id)
}

fn author_target(
    host: &SharedHost,
    author: &Author,
    succession: Vec<TerminalId>,
) -> Option<(TerminalId, Surface)> {
    std::iter::once(author.session)
        .chain(succession)
        .find_map(|id| session_surface(host, id).map(|surface| (id, surface)))
}

fn session_surface(host: &SharedHost, id: TerminalId) -> Option<Surface> {
    if host.chat_presentation().contains(id) {
        return (host.chat_presentation().availability(id) != Availability::Exited)
            .then_some(Surface::Chat);
    }
    host.presentation()
        .worker_handle(id)
        .is_some_and(|handle| !handle.is_completed())
        .then_some(Surface::Terminal)
}

/// Feedback as an agent gets it.
#[derive(Debug, Clone)]
pub(in crate::host) struct FeedbackText {
    pub text: String,
    /// What cagents used to write under a line that named the candidate.
    pub body: String,
}

impl FeedbackText {
    /// The name of the title among the data that ends the text.
    pub const TITLE: &'static str = "candidate";

    /// Feedback that is nothing but `text`.
    #[cfg(test)]
    pub fn plain(text: &str) -> Self {
        Self {
            text: text.into(),
            body: text.into(),
        }
    }

    /// Whether `delivered` under this feedback's ID is this feedback. The
    /// title may have been edited since; the ID, which the store binds to
    /// this candidate and feedback, already identifies the rest.
    fn is(&self, delivered: &str) -> bool {
        // A title is on one line of its own, so this finds the line even if
        // the feedback or the title has the same text.
        let title = format!("\n  \"{}\": ", Self::TITLE);
        let untitled = |text: &str| text.rfind(&title).map(|at| text[..at].to_owned());
        delivered == self.text
            || untitled(delivered).is_some_and(|text| untitled(&self.text) == Some(text))
            || crate::chat::asked::earlier_feedback(delivered)
                .and_then(|rest| rest.split_once("\n\n"))
                .is_some_and(|(_, body)| body == self.body)
    }
}

/// Leaves the feedback with the authoring session, as the person's own words
/// or as a message from the agent it is `by`.
pub(in crate::host) fn deliver_author(
    host: &SharedHost,
    author: &Author,
    by: Option<Reviewer>,
    feedback_id: Uuid,
    text: &FeedbackText,
) -> Result<FeedbackDelivery, String> {
    let message_id = MessageId::from_uuid(feedback_id);
    if let Some(delivery) = previous_author_feedback(host, author, by, message_id, text)? {
        return Ok(delivery);
    }
    let outgoing = Outgoing {
        to: To::Session(author.session.to_string()),
        body: text.text.clone(),
        wait_ms: None,
    };
    outgoing.validate()?;
    let stops = crate::host::unfinished::stops(host);
    let sender = by.and_then(|agent| super::directory::live_session(host, agent.session));
    let registry = registry(host)?;
    let from = by.map_or_else(Party::user, |agent| Party {
        lineage: Some(agent.lineage),
        session: Some(agent.session),
        title: sender.and_then(|live| {
            live.shown_name(&registry.lock().unwrap_or_else(|p| p.into_inner()))
                .filter(|title| !title.is_empty())
        }),
        device: None,
    });
    let message = Message {
        id: message_id,
        from,
        to: Party {
            lineage: Some(author.lineage),
            session: Some(author.session),
            title: None,
            device: None,
        },
        reply_to: None,
        body: outgoing.body,
        wait_until_ms: None,
        state: crate::agent_execution::mailbox::State::Pending,
        created_ms: super::now(),
    };
    {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        let lineage = store
            .session_lineage(author.session)?
            .unwrap_or(Lineage(author.session));
        if lineage != author.lineage {
            return Err("The authoring session's lineage has changed".into());
        }
    }
    if super::mailbox::refuses_for_update(host) {
        return Err(
            "The daemon is installing an update. Try sending feedback again when it finishes."
                .into(),
        );
    }
    // Keep recipient selection and posting on the same side of a managed
    // successor's adoption, which also takes the registry lock.
    let mut store = registry.lock().unwrap_or_else(|p| p.into_inner());
    let Some((session, surface)) =
        author_target(host, author, store.lineage_succession(author.lineage)?)
    else {
        return Err(
            "The authoring session has stopped. Resume it, or send the feedback to a new session."
                .into(),
        );
    };
    let wrote = match by {
        None => Some((session, Who::Person)),
        Some(_) => super::mailbox::writes(&store, &starter(by), &message.from, author.lineage)?,
    };
    if by.is_none() && surface == Surface::Chat {
        // A native conversation takes the person's text as their own prompt.
        store.post_exact_user_message(&message, session)?;
    } else {
        // A terminal agent reads its inbox, as with `cagents send`, and an
        // agent's message says whose it is wherever it arrives.
        store.post_message(&message)?;
    }
    drop(store);
    if let Some((session, who)) = wrote {
        if who == Who::Person {
            host.services().written().note(host, session);
        }
        crate::host::unfinished::wrote(host, session, who, stops);
    }
    super::mailbox::wake(host);
    Ok(FeedbackDelivery::Sent {
        message: message.id,
    })
}

/// An idempotent handoff may already have posted its message before the
/// daemon saved the candidate's receipt.
pub(in crate::host) fn previous_author_feedback(
    host: &SharedHost,
    author: &Author,
    by: Option<Reviewer>,
    id: MessageId,
    text: &FeedbackText,
) -> Result<Option<FeedbackDelivery>, String> {
    let registry = registry(host)?;
    let found = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        previous_author_feedback_in(&store, author, by, id, text)?
    };
    let Some((delivery, heal_halt)) = found else {
        return Ok(None);
    };
    // A crash between posting a pending message and clearing its halt leaves
    // the pre-restart halt standing, and what the person wrote not noted. Heal
    // only pre-restart halts, after releasing the registry lock.
    if let Some((session, who)) = heal_halt {
        if who == Who::Person {
            host.services().written().note(host, session);
        }
        crate::host::unfinished::wrote(host, session, who, Stops::default());
        super::mailbox::wake(host);
    }
    Ok(Some(delivery))
}

fn previous_author_feedback_in(
    store: &Registry,
    author: &Author,
    by: Option<Reviewer>,
    id: MessageId,
    text: &FeedbackText,
) -> Result<Option<(FeedbackDelivery, Option<(TerminalId, Who)>)>, String> {
    let Some(posted) = store.message(id)? else {
        return Ok(None);
    };
    if posted.from.lineage != by.map(|agent| agent.lineage)
        || posted.from.device.is_some()
        || posted.to.lineage != Some(author.lineage)
        || !text.is(&posted.body)
    {
        let reason = "This feedback ID already belongs to another message".into();
        return Ok(Some((FeedbackDelivery::Failed(reason), None)));
    }
    let heal_halt = if posted.state == crate::agent_execution::mailbox::State::Pending {
        super::mailbox::writes(store, &starter(by), &posted.from, author.lineage)?
    } else {
        None
    };
    Ok(Some((FeedbackDelivery::Sent { message: id }, heal_halt)))
}

fn feedback_key(candidate: CandidateId, feedback_id: Uuid) -> String {
    format!("cagents-candidate-feedback:{candidate}:{feedback_id}")
}

/// What has become by now of feedback accepted for a new agent. Its run can
/// wait for a slot long after it was accepted, and end without ever starting.
/// `None` where the registry has no such run.
pub(in crate::host) fn new_feedback(
    store: &Registry,
    candidate: CandidateId,
    by: Option<Reviewer>,
    feedback_id: Uuid,
) -> Result<Option<FeedbackDelivery>, String> {
    Ok(store
        .submitted(&starter(by), &feedback_key(candidate, feedback_id))?
        .map(|submitted| delivery(submitted.accepted)))
}

/// Who the session started for feedback belongs to.
fn starter(by: Option<Reviewer>) -> Origin {
    by.map_or(Origin::User, |agent| Origin::Child {
        parent: agent.lineage,
    })
}

/// The sender may retry after the daemon accepted a run, even if the worktree,
/// installed providers or configured accounts have since changed.
pub(in crate::host) fn previous_new_feedback(
    host: &SharedHost,
    candidate: &Candidate,
    by: Option<Reviewer>,
    feedback_id: Uuid,
    text: &FeedbackText,
    provider: Option<Provider>,
    account: Option<&AccountId>,
) -> Result<Option<FeedbackDelivery>, String> {
    let registry = registry(host)?;
    let store = registry.lock().unwrap_or_else(|p| p.into_inner());
    let origin = starter(by);
    let project = store.project_of_repository(&candidate.project)?;
    let project = project.as_ref().unwrap_or(&candidate.project);
    let Some(request) =
        store.submitted_request(&origin, &feedback_key(candidate.id, feedback_id))?
    else {
        return Ok(None);
    };
    if !text.is(&request.prompt)
        || !matches!(&request.destination, Destination::New(spec)
            if spec.target.directory == candidate.worktree
                && spec.target.repository == *project
                && spec.target.channel().is_some()
                && provider.is_none_or(|provider| spec.provider == provider)
                && account.is_none_or(|account| spec.account.as_ref() == Some(account)))
    {
        return Ok(Some(FeedbackDelivery::Failed(
            "The feedback ID already identifies another agent request".into(),
        )));
    }
    Ok(store
        .previous_agent_acceptance(&origin, &request)?
        .map(delivery))
}

pub(in crate::host) fn deliver_new(
    host: &SharedHost,
    candidate: &Candidate,
    channel: ChannelId,
    sent: &SentFeedback<'_>,
    text: &FeedbackText,
    provider: Option<Provider>,
    account: Option<AccountId>,
) -> Result<FeedbackDelivery, String> {
    let project = registry(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .project_of_repository(&candidate.project)?;
    let spec = Spec {
        provider: choose_provider(host, candidate, provider, account.as_ref())?,
        account: account.clone(),
        target: Target {
            repository: project.unwrap_or_else(|| candidate.project.clone()),
            directory: candidate.worktree.clone(),
            placement: Some(Placement::Channel(channel)),
        },
        surface: Surface::Chat,
        model: None,
        permission_mode: None,
        reasoning_effort: None,
    };
    let request = Submit {
        name: None,
        destination: Destination::New(spec.clone()),
        prompt: text.text.clone(),
        idempotency_key: feedback_key(candidate.id, sent.id),
    };
    // An agent's is its own, within its permission mode.
    let person = Authority::default();
    let authority = if sent.by.is_some() {
        sent.authority
    } else {
        &person
    };
    match super::start_new(host, authority, &request, &spec, super::Unnamed::Chosen) {
        Ok(started) => Ok(delivery(started.accepted)),
        // Durable acceptance can precede a dispatch error. Keep its receipt
        // so a retry never starts a second session for the same feedback.
        Err(error) => previous_new_feedback(
            host,
            candidate,
            sent.by,
            sent.id,
            text,
            provider,
            account.as_ref(),
        )?
        .ok_or_else(|| error.into()),
    }
}

fn delivery(accepted: Accepted) -> FeedbackDelivery {
    let Accepted { agent, run, .. } = accepted;
    let unsent = run.provider_key.is_none()
        && match run.state {
            // A run fails without a start only before its prompt goes out.
            State::Failed => true,
            // One stopped or lost may have been given the feedback just before,
            // if it had a chat to give it to.
            State::Cancelled | State::Interrupted => agent.session.is_none(),
            _ => false,
        };
    if unsent {
        FeedbackDelivery::FailedToStart {
            agent: agent.id,
            reason: run
                .result
                .diagnostic
                // Whoever shows the reason says that it didn't start.
                .map(|said| match said.strip_prefix("Not started: ") {
                    Some(why) => why.to_owned(),
                    None => said,
                })
                .or_else(|| (!run.result.text.is_empty()).then_some(run.result.text))
                .unwrap_or_else(|| {
                    if agent.closed {
                        "The agent was closed before it started".into()
                    } else {
                        "The feedback session failed to start".into()
                    }
                }),
        }
    } else {
        FeedbackDelivery::Started {
            agent: agent.id,
            session: agent.session.as_ref().map(|session| session.id()),
        }
    }
}

pub(super) fn choose_provider(
    host: &SharedHost,
    candidate: &Candidate,
    provider: Option<Provider>,
    account: Option<&AccountId>,
) -> Result<Provider, String> {
    let account_provider = account
        .map(|account| {
            account.as_str().parse::<AccountId>()?;
            let (name, _) = account
                .as_str()
                .split_once('/')
                .ok_or("Invalid account ID")?;
            Provider::ALL
                .into_iter()
                .find(|provider| provider.executable() == name)
                .ok_or_else(|| "The selected account has no supported provider".to_owned())
        })
        .transpose()?;
    if let Some(provider) = provider {
        if account_provider.is_some_and(|account_provider| account_provider != provider) {
            return Err("The selected account belongs to another provider".into());
        }
        return Ok(provider);
    }
    if let Some(provider) = account_provider {
        return Ok(provider);
    }
    let author_provider = candidate.author.as_ref().and_then(|author| {
        host.chat_presentation()
            .provider(author.session)
            .or_else(|| {
                host.presentation()
                    .worker_handle(author.session)?
                    .agent_activity()
                    .map(|activity| activity.provider)
            })
    });
    let settings = super::starting::settings()?;
    let computer = crate::device_service::computer(&settings);
    // The author's, while it can start a chat and no default is set.
    let provider = Defaults::elsewhere(&settings)
        .harness(author_provider, |provider| computer.standing(provider))
        .provider;
    provider.ok_or_else(|| {
        "No enabled native provider is installed. Choose a provider for the feedback session."
            .into()
    })
}

#[cfg(test)]
mod tests {
    use super::FeedbackText;
    use crate::prompt_data::Prompt;

    fn feedback(title: &str, body: &str) -> FeedbackText {
        let mut prompt = Prompt::new(format!("Context: c.\n\n{body}"));
        prompt.data([(FeedbackText::TITLE, title.into())]);
        FeedbackText {
            text: prompt.finish(),
            body: body.into(),
        }
    }

    #[test]
    fn a_retry_is_the_same_feedback_under_a_renamed_title_but_not_with_other_text() {
        let sent = feedback("Old", "Add a test");
        assert!(sent.is(&sent.text));
        assert!(feedback("New", "Add a test").is(&sent.text));
        assert!(!feedback("Old", "Add two tests").is(&sent.text));
        assert!(!feedback("Old", "Add a test\n\nAnd a comment").is(&sent.text));
        assert!(!sent.is("Add a test"));
        assert!(!sent.is(""));
    }

    #[test]
    fn a_retry_knows_feedback_that_an_earlier_version_delivered() {
        for candidate in ["\"Old\" (c)", "2b1f9f0e-54a5-4a34-9c0c-0c7f3a8f6d11"] {
            let sent = format!("Feedback on candidate {candidate}\n\nAdd a test\n\nAnd a comment");
            assert!(feedback("New", "Add a test\n\nAnd a comment").is(&sent));
            assert!(!feedback("Old", "Add a test").is(&sent));
        }
    }
}
