//! Sends the problems of a pull request back to the agent that holds it, for
//! work the person handed over: a conflict, a failed check, or a review that
//! asks for changes.
//!
//! Work is handed over when the person gives a new agent its task; what that
//! agent starts, however deep, belongs to it. Nothing else counts, and a pull
//! request whose holder is in any doubt is left alone. The agent is told as
//! cagents, never as the person, by the mailbox every message goes through,
//! once it and those that started it have been at rest for a moment. Whatever
//! the agent may do it may do as before: a message carries no settings.
//!
//! One thread decides about every pull request in turn, from what the Work
//! board read of it, and asks GitHub again before it sends. What was sent is
//! in [`super::store`], so neither a restart nor a second look repeats it.

use super::{
    super::{
        agent_execution::{self, SharedRegistry, mailbox},
        model::Registry,
        notifications,
        state::SharedHost,
        unfinished,
    },
    Handle, Signal,
    holders::Sessions,
    now_unix_ms,
    store::{Sending, Told},
};
use crate::{
    agent_execution::{
        Agent, HostedSession, Lineage, Origin,
        mailbox::{Message, Party, State as MessageState},
    },
    github::{BaseChecks, GitHubService, Numbered, Objection, OnBase, PullRequest, PullRequestKey},
    model::{AgentId, MessageId},
    repository::ProcessExecutor,
    work::{
        Scope,
        holders::{SendBack, SentBack, Standing},
    },
};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::PathBuf,
    sync::{Mutex, MutexGuard},
    time::{Duration, Instant},
};

mod decide;
#[cfg(test)]
mod tests;

use decide::{Problem, body, decide, quotable, reading};

/// Changes that arrive together are looked at once.
const FLOOR: Duration = Duration::from_secs(10);
/// How long an agent is at rest before it has finished, in milliseconds: one
/// between two steps rests for less, and its last push is read by then.
const QUIET: u64 = 30_000;
/// How far apart agents are told of conflicts in one repository, in
/// milliseconds: one landing can put every open branch in conflict.
const SPREAD: u64 = 2 * 60 * 1_000;
/// How soon what could not be read or sent is tried again.
const RETRY: Duration = Duration::from_secs(60);
/// How long what GitHub said of a base branch's checks stands, and how soon a
/// problem nobody could be told of is looked at again.
const AGAIN: Duration = Duration::from_secs(5 * 60);
/// How soon an agent that could not be reopened is tried again.
const REOPEN: Duration = Duration::from_secs(30 * 60);
/// How long GitHub may take to answer.
const TIMEOUT: Duration = Duration::from_secs(20);
/// How long sends are remembered, in milliseconds.
const KEPT: u64 = 180 * 24 * 60 * 60 * 1_000;
/// How many agents may have started one another. More is a damaged record.
const DEEPEST: usize = 32;

/// What the service shares with the thread.
#[derive(Default)]
pub(super) struct Shared {
    pub(super) signal: Signal,
    shown: Mutex<Shown>,
}

/// What rows say, by project and pull request.
type Shown = BTreeMap<(PathBuf, u64), SendBack>;

impl Shared {
    fn shown(&self) -> MutexGuard<'_, Shown> {
        self.shown.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl Handle {
    /// The person gave `agent` its task.
    pub(in crate::host) fn handed_over(&self, agent: AgentId) {
        self.store(|store| store.hand_over(agent, now_unix_ms()));
        self.0.send_back.signal.notify();
    }

    /// Every agent a person gave its task, or `None` when that can't be read.
    pub(in crate::host) fn agents_handed_over(&self) -> Option<BTreeSet<AgentId>> {
        self.store(|store| store.handed_over())
    }

    /// What became of the problems of the pull requests in `scope`.
    pub(in crate::host) fn sent_back(
        &self,
        host: &SharedHost,
        scope: &Scope,
    ) -> Result<Vec<SentBack>, String> {
        if self.0.send_back.shown().is_empty() {
            return Ok(Vec::new());
        }
        let (projects, _) = self.known(host, scope)?;
        Ok(self
            .0
            .send_back
            .shown()
            .iter()
            .filter(|((shown, _), _)| projects.iter().any(|project| project.repository == *shown))
            .map(|((project, number), state)| SentBack {
                project: project.clone(),
                number: *number,
                state: state.clone(),
            })
            .collect())
    }

    pub(super) fn send_back_loop(&self) {
        if !self.0.holders.saved {
            return;
        }
        let mut watcher = Watcher::new(
            GitHubService::system("gh"),
            notifications::send_problems_back,
        );
        let signal = &self.0.send_back.signal;
        while let Some(observed) = signal.observe() {
            let Some(host) = self.0.host.upgrade() else {
                break;
            };
            let started = Instant::now();
            let wait = super::super::service::attempt("Sending problems back", || {
                watcher.pass(self, &host, now_unix_ms())
            })
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "problems with pull requests are not sent back for now");
                Some(RETRY)
            });
            drop(host);
            signal.wait_for_change(observed, wait);
            signal.pause_until(started + FLOOR);
        }
    }

    fn publish_sends(&self, shown: Shown) {
        let mut before = self.0.send_back.shown();
        if *before == shown {
            return;
        }
        *before = shown;
        drop(before);
        self.0.holders.tell_again();
    }
}

/// An open pull request that belongs to work the person handed over.
struct Candidate {
    project: PathBuf,
    key: PullRequestKey,
    pull_request: PullRequest,
    /// When GitHub last said what `pull_request` is.
    read_at_unix_ms: u64,
    /// The agent that holds it, the one that started that, and so on up to
    /// the one the person gave the work to.
    chain: Vec<(Lineage, Agent)>,
}

impl Candidate {
    /// What its sends are written down under.
    fn name(&self) -> String {
        self.key.canonical()
    }
}

/// Whether a pull request's agent can be told something.
#[derive(Debug, PartialEq)]
enum Readiness {
    /// It and those above it have been at rest since.
    Ready {
        since_unix_ms: u64,
    },
    /// Not yet: until then, or until something happens.
    Wait(Option<u64>),
    NeedsYou(SendBack),
}

/// What became of an attempt to send.
enum Attempt {
    Sent,
    /// It has to be looked at again.
    Later,
    NeedsYou(SendBack),
}

/// State only the thread touches.
struct Watcher<E> {
    github: GitHubService<E>,
    enabled: fn() -> Result<bool, String>,
    started: bool,
    /// Since when each agent has been seen at rest.
    at_rest: HashMap<Lineage, u64>,
    /// The reviews that ask for changes, with when the pull request was last
    /// updated as they were read. `None` when they could not be.
    reviews: HashMap<String, (String, Instant, Option<Vec<Objection>>)>,
    /// How checks fare on the base of a pull request, by both.
    bases: HashMap<(String, String), (Instant, Option<BaseChecks>)>,
    /// Since when what a pull request's agent was told has waited for one that
    /// ended.
    unheard: HashMap<String, u64>,
    /// Sends that came to nothing.
    tried: HashMap<String, Tried>,
    /// Messages the mailbox can't read, which the log names once.
    unreadable: BTreeSet<MessageId>,
}

struct Tried {
    /// When it may be tried again.
    until: Instant,
    /// What the row says until then, if the agent could not be reopened.
    shown: Option<SendBack>,
}

impl<E: ProcessExecutor> Watcher<E> {
    fn new(github: GitHubService<E>, enabled: fn() -> Result<bool, String>) -> Self {
        Self {
            github,
            enabled,
            started: false,
            at_rest: HashMap::new(),
            reviews: HashMap::new(),
            bases: HashMap::new(),
            unheard: HashMap::new(),
            tried: HashMap::new(),
            unreadable: BTreeSet::new(),
        }
    }

    /// Looks at every pull request once. Returns how long nothing more is to
    /// be done unless something happens: for ever, for `None`.
    fn pass(
        &mut self,
        work: &Handle,
        host: &SharedHost,
        now_unix_ms: u64,
    ) -> Result<Option<Duration>, String> {
        let in_doubt = self.settle_sends(work, host)?;
        let handed_over = if (self.enabled)()? {
            work.store(|store| store.handed_over())
                .ok_or("what was handed over could not be read")?
        } else {
            BTreeSet::new()
        };
        if handed_over.is_empty() {
            self.at_rest.clear();
            work.publish_sends(Shown::new());
            return Ok(None);
        }
        // Until then the holder may be an earlier one.
        if work.0.holders.is_reading() {
            return Ok(Some(RETRY));
        }
        if !self.started {
            self.started = true;
            work.store(|store| store.forget_sends(now_unix_ms.saturating_sub(KEPT)));
        }
        let registry = agent_execution::registry(host)?;
        let mut candidates = candidates(work, host, &registry, &handed_over)?;
        candidates.retain(|candidate| !in_doubt.contains(&candidate.name()));
        let names: BTreeSet<_> = candidates.iter().map(Candidate::name).collect();
        self.reviews.retain(|name, _| names.contains(name));
        self.bases.retain(|(name, _), _| names.contains(name));
        self.unheard.retain(|name, _| names.contains(name));
        self.tried.retain(|name, _| names.contains(name));
        let names: Vec<_> = names.into_iter().collect();
        let told = work
            .store(|store| store.told(&names))
            .ok_or("what was sent back could not be read")?;
        let agents = candidates.iter().flat_map(|candidate| &candidate.chain);
        let sessions = Sessions::read(host, agents.clone().map(|(lineage, _)| *lineage))?;
        self.at_rest
            .retain(|lineage, _| agents.clone().any(|(known, _)| known == lineage));
        self.note_rest(host, &registry, &sessions, agents, now_unix_ms)?;
        let mut shown = Shown::new();
        let mut next = None;
        for candidate in &candidates {
            if work.0.send_back.signal.observe().is_none() {
                return Ok(None);
            }
            let told = told
                .get(&candidate.name())
                .map(Vec::as_slice)
                .unwrap_or_default();
            let (state, again) = self.consider(
                work,
                host,
                &registry,
                &sessions,
                candidate,
                told,
                now_unix_ms,
            )?;
            if let Some(state) = state {
                let row = (candidate.project.clone(), candidate.key.number);
                shown.insert(row, state);
            }
            next = [next, again].into_iter().flatten().min();
        }
        work.publish_sends(shown);
        Ok(next)
    }

    /// Finds out what became of sends that were written down and then cut
    /// short, as by a restart. One the mailbox has was sent. Any other told
    /// nobody, so it is taken back, and its problem decided about like any
    /// other from there. Returns the pull requests of those the mailbox can't
    /// say either of, about which nothing is sent.
    fn settle_sends(
        &mut self,
        work: &Handle,
        host: &SharedHost,
    ) -> Result<BTreeSet<String>, String> {
        let left = work
            .store(|store| store.unposted())
            .ok_or("what was not posted could not be read")?;
        let mut in_doubt = BTreeSet::new();
        if left.is_empty() {
            return Ok(in_doubt);
        }
        let registry = agent_execution::registry(host)?;
        for (message, pull_request) in left {
            let kept = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .message(message);
            let kept = match kept {
                Ok(kept) => kept.is_some(),
                Err(error) => {
                    if self.unreadable.insert(message) {
                        tracing::warn!(%error, %message, %pull_request, "a message can't be read, so nothing more is sent about its pull request");
                    }
                    in_doubt.insert(pull_request);
                    continue;
                }
            };
            work.store(|store| {
                if kept {
                    store.posted(message)
                } else {
                    store.withdraw(message)
                }
            })
            .ok_or("what became of a send could not be written down")?;
        }
        Ok(in_doubt)
    }

    /// Decides about one pull request and tells its agent what it is to be
    /// told. Returns what its row says and when to look again.
    fn consider(
        &mut self,
        work: &Handle,
        host: &SharedHost,
        registry: &SharedRegistry,
        sessions: &Sessions<'_>,
        candidate: &Candidate,
        told: &[Told],
        now_unix_ms: u64,
    ) -> Result<(Option<SendBack>, Option<Duration>), String> {
        let pull_request = &candidate.pull_request;
        let (head, base) = (&pull_request.head_ref_oid, &pull_request.base_ref_name);
        if head.is_empty() {
            return Ok((None, None));
        }
        let objections = self.objections(work, candidate);
        let mut read = reading(pull_request, objections.as_deref());
        // A listing from before the agent was told, as an earlier daemon can
        // have left, doesn't show that what it was told of is gone.
        read.gone.retain(|gone| {
            told.iter()
                .filter(|told| !told.settled && told.cause == *gone)
                .map(|told| told.at_unix_ms)
                .max()
                .is_some_and(|told_at| told_at < candidate.read_at_unix_ms)
        });
        if !read.gone.is_empty() {
            work.store(|store| store.settle(&candidate.name(), &read.gone));
        }
        let mut again = None;
        let on_base = self.leave_out_failures_of_base(work, candidate, told, &mut read.problems);
        if read
            .problems
            .iter()
            .any(|problem| !matches!(problem, Problem::Review { .. }))
            || on_base.is_some()
        {
            // The base may pass again, and GitHub may have changed its mind.
            again = Some(AGAIN);
        }
        if read.problems.is_empty() {
            return Ok((on_base, again));
        }
        let readiness = self.readiness(host, registry, sessions, &candidate.chain, now_unix_ms)?;
        let settled = matches!(readiness, Readiness::Ready { since_unix_ms }
            if candidate.read_at_unix_ms > since_unix_ms);
        let step = decide(&read.problems, told, head, base, settled, now_unix_ms);
        let unheard = if step.shown == Some(SendBack::Sent) {
            self.unheard_at(registry, sessions, candidate, told, now_unix_ms)?
        } else {
            None
        };
        let shown = match (&readiness, step.shown) {
            // Told, it will not get to it.
            (Readiness::NeedsYou(why), Some(SendBack::Sent)) => Some(why.clone()),
            (_, Some(SendBack::Sent)) if unheard.is_some_and(|at| at <= now_unix_ms) => {
                Some(SendBack::AgentCutOff)
            }
            (_, shown) => shown.or(on_base),
        };
        let wait = |until: u64| Duration::from_millis(until.saturating_sub(now_unix_ms));
        if let Some(at) = unheard.filter(|at| *at > now_unix_ms) {
            again = Some(again.map_or(wait(at), |again: Duration| again.min(wait(at))));
        }
        let soonest = |at: Duration| Some(again.map_or(at, |again: Duration| again.min(at)));
        if step.send.is_empty() {
            return Ok((
                shown,
                match readiness {
                    Readiness::Wait(Some(until)) => soonest(wait(until)),
                    _ => again,
                },
            ));
        }
        match readiness {
            Readiness::NeedsYou(why) => return Ok((Some(why), again)),
            Readiness::Wait(until) => {
                return Ok((shown, soonest(until.map_or(AGAIN, wait))));
            }
            Readiness::Ready { .. } => {}
        }
        if step.send.contains(&Problem::Conflict) {
            let repository = candidate.key.repository.gh_selector();
            let last = work
                .store(|store| store.last_conflict_sent(&repository))
                .ok_or("when a conflict was last sent could not be read")?;
            if let Some(until) = last
                .map(|last| last + SPREAD)
                .filter(|at| *at > now_unix_ms)
            {
                return Ok((shown, soonest(wait(until))));
            }
        }
        let name = candidate.name();
        let ended = candidate
            .chain
            .first()
            .is_some_and(|(holder, _)| sessions.standing_of(*holder) == Standing::Exited);
        if let Some(tried) = self.tried.get(&name)
            // The person may have reopened it since.
            && (ended || tried.shown.is_none())
            && let Some(left) = tried.until.checked_duration_since(Instant::now())
        {
            return Ok((tried.shown.clone().or(shown), soonest(left)));
        }
        self.tried.insert(
            name.clone(),
            Tried {
                until: Instant::now() + RETRY,
                shown: None,
            },
        );
        match self.send(work, host, registry, candidate, &step.send, now_unix_ms) {
            Ok(Attempt::Sent) => {
                self.tried.remove(&name);
                // It is about to be at work.
                for (lineage, _) in &candidate.chain {
                    self.at_rest.remove(lineage);
                }
                Ok((Some(SendBack::Sent), again))
            }
            Ok(Attempt::NeedsYou(why)) => {
                let tried = Tried {
                    until: Instant::now() + REOPEN,
                    shown: Some(why.clone()),
                };
                self.tried.insert(name, tried);
                Ok((Some(why), soonest(REOPEN)))
            }
            Ok(Attempt::Later) => Ok((shown, soonest(RETRY))),
            Err(error) => {
                tracing::warn!(%error, pull_request = %name, "a problem could not be sent back");
                Ok((shown, soonest(RETRY)))
            }
        }
    }

    /// From when on it counts as said to nobody that the holder of `candidate`
    /// was `told` something at its commit: the message still waits, and the
    /// agent ended. One a person talks to takes messages only while it runs,
    /// so only the person can have it read this one. One that is only being
    /// attached to again, as after a restart, is back sooner.
    fn unheard_at(
        &mut self,
        registry: &SharedRegistry,
        sessions: &Sessions<'_>,
        candidate: &Candidate,
        told: &[Told],
        now_unix_ms: u64,
    ) -> Result<Option<u64>, String> {
        let name = candidate.name();
        let Some((holder, agent)) = candidate.chain.first() else {
            return Ok(None);
        };
        let waits = sessions.standing_of(*holder) == Standing::Exited && {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            !registry.takes_messages_as_runs(agent)?
                && told
                    .iter()
                    .filter(|told| told.head == candidate.pull_request.head_ref_oid)
                    .filter_map(|told| told.message.parse::<MessageId>().ok())
                    .any(|message| {
                        matches!(registry.message(message), Ok(Some(message))
                            if message.state == MessageState::Pending)
                    })
        };
        if !waits {
            self.unheard.remove(&name);
            return Ok(None);
        }
        let since = *self.unheard.entry(name).or_insert(now_unix_ms);
        Ok(Some(since.saturating_add(QUIET)))
    }

    /// The reviews that ask for changes, read when the pull request changed.
    fn objections(&mut self, work: &Handle, candidate: &Candidate) -> Option<Vec<Objection>> {
        let updated = &candidate.pull_request.updated_at;
        if let Some((at, read, objections)) = self.reviews.get(&candidate.name())
            && at == updated
            && (objections.is_some() || read.elapsed() < RETRY)
        {
            return objections.clone();
        }
        let objections = self
            .github
            .objections(&candidate.key, &work.0.cancellation)
            .inspect_err(|error| tracing::debug!(%error, "reviews could not be read"))
            .ok();
        self.reviews.insert(
            candidate.name(),
            (updated.clone(), Instant::now(), objections.clone()),
        );
        objections
    }

    /// Takes the checks the agent was not told of from `problems` where they
    /// fail without its changes too, or where nothing says whether they do.
    /// Returns what a row says of the first that does.
    fn leave_out_failures_of_base(
        &mut self,
        work: &Handle,
        candidate: &Candidate,
        told: &[Told],
        problems: &mut BTreeSet<Problem>,
    ) -> Option<SendBack> {
        let head = &candidate.pull_request.head_ref_oid;
        let base = &candidate.pull_request.base_ref_name;
        let untold = |problem: &Problem| {
            matches!(problem, Problem::Check { .. })
                && !told
                    .iter()
                    .any(|told| told.cause == problem.key() && told.head == *head)
        };
        if !problems.iter().any(untold) {
            return None;
        }
        let known = (candidate.name(), base.clone());
        if self
            .bases
            .get(&known)
            .is_none_or(|(read, _)| read.elapsed() >= AGAIN)
        {
            let checks = self
                .github
                .base_checks(&candidate.key, base, &work.0.cancellation)
                .inspect_err(|error| tracing::debug!(%error, "the base's checks were not read"))
                .ok();
            self.bases.insert(known.clone(), (Instant::now(), checks));
        }
        let checks = self.bases.get(&known)?.1.as_ref();
        let mut shown = None;
        problems.retain(|problem| {
            let Problem::Check { workflow, name } = problem else {
                return true;
            };
            if !untold(problem) {
                return true;
            }
            match checks.map(|checks| checks.of(workflow, name)) {
                Some(OnBase::Passes | OnBase::Never) => true,
                Some(OnBase::Fails) => {
                    shown.get_or_insert_with(|| SendBack::FailsOnBase {
                        check: quotable(name),
                        base: quotable(base),
                    });
                    false
                }
                Some(OnBase::Unknown) | None => false,
            }
        });
        shown
    }

    /// Notes which of `agents` have finished what they were doing, and since
    /// when. Those that are gone do nothing.
    fn note_rest<'a>(
        &mut self,
        host: &SharedHost,
        registry: &SharedRegistry,
        sessions: &Sessions<'_>,
        agents: impl Iterator<Item = &'a (Lineage, Agent)>,
        now_unix_ms: u64,
    ) -> Result<(), String> {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        // What someone else wrote to one goes first.
        let waiting = registry.pending_message_lineages_including_exact()?;
        for (lineage, agent) in agents {
            let standing = sessions.standing_apart_from_request(*lineage);
            let held = |session: &HostedSession| host.held_followups().is_held(session.id());
            let rests = agent.closed
                || standing == Standing::Closed
                || matches!(
                    standing,
                    Standing::Idle
                        | Standing::Scheduled
                        | Standing::Exited
                        // What it is told is its next try.
                        | Standing::Failed
                        | Standing::Crashed
                        | Standing::CutOff
                ) && !sessions.is_silent(*lineage)
                    && !waiting.contains(lineage)
                    && !agent.session.as_ref().is_some_and(held)
                    && registry.unfinished_agent_runs(agent.id)?.is_empty();
            if rests {
                self.at_rest.entry(*lineage).or_insert(now_unix_ms);
            } else {
                self.at_rest.remove(lineage);
            }
        }
        Ok(())
    }

    /// Whether the first of `chain` can be told something: it and every agent
    /// above it have finished.
    fn readiness(
        &self,
        host: &SharedHost,
        registry: &SharedRegistry,
        sessions: &Sessions<'_>,
        chain: &[(Lineage, Agent)],
        now_unix_ms: u64,
    ) -> Result<Readiness, String> {
        let [(holder, agent), ..] = chain else {
            return Ok(Readiness::Wait(None));
        };
        // One this daemon still has a record of may have been put away too.
        let is_closed = |registry: &Registry, lineage: Lineage, agent: &Agent| {
            Ok::<_, String>(
                sessions.standing_of(lineage) == Standing::Closed
                    || registry.was_put_away(agent)?,
            )
        };
        let holder_is_closed = {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            is_closed(&registry, *holder, agent)?
        };
        let session = match &agent.session {
            _ if holder_is_closed => {
                return Ok(Readiness::NeedsYou(SendBack::AgentClosed));
            }
            Some(HostedSession::Chat(session)) => session.id,
            Some(HostedSession::Terminal(_)) => {
                return Ok(Readiness::NeedsYou(SendBack::AgentInTerminal));
            }
            None => return Ok(Readiness::Wait(None)),
        };
        let is_unverified = {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            // One that works again can report to those above it, and so set
            // to work one the person stopped. A closed one stays closed.
            for (lineage, agent) in chain {
                let Some(session) = &agent.session else {
                    continue;
                };
                if is_closed(&registry, *lineage, agent)? {
                    continue;
                }
                match unfinished::is_halted(host, &registry, session.id())? {
                    Some(false) => {}
                    Some(true) => return Ok(Readiness::NeedsYou(SendBack::AgentStopped)),
                    None => return Ok(Readiness::Wait(None)),
                }
            }
            registry.agent_has_unverified_run(agent.id)?
        };
        if is_unverified {
            return Ok(Readiness::NeedsYou(SendBack::AgentCutOff));
        }
        // An older helper would show the message as the person's.
        let shows_sender = host
            .chat_presentation()
            .handle(session)
            .is_none_or(|chat| !chat.provider_running() || chat.accepts_cagents_frames());
        let all_rest = chain
            .iter()
            .all(|(lineage, _)| self.at_rest.contains_key(lineage));
        if !shows_sender || !all_rest {
            return Ok(Readiness::Wait(None));
        }
        let since_unix_ms = chain
            .iter()
            .filter_map(|(lineage, _)| self.at_rest.get(lineage).copied())
            .max()
            .unwrap_or(now_unix_ms);
        let ready = since_unix_ms.saturating_add(QUIET);
        Ok(if now_unix_ms < ready {
            Readiness::Wait(Some(ready))
        } else {
            Readiness::Ready { since_unix_ms }
        })
    }

    /// Tells the agent of those of `problems` GitHub still has, at the same
    /// commit, if the agent is still at rest.
    fn send(
        &mut self,
        work: &Handle,
        host: &SharedHost,
        registry: &SharedRegistry,
        candidate: &Candidate,
        problems: &BTreeSet<Problem>,
        now_unix_ms: u64,
    ) -> Result<Attempt, String> {
        let key = &candidate.key;
        let cancellation = &work.0.cancellation;
        let (answers, failure) = self.github.view_numbered_with_checks(
            &key.repository,
            &[key.number],
            TIMEOUT,
            cancellation,
        );
        if let Some(failure) = failure {
            return Err(failure.to_string());
        }
        let Some(Numbered::PullRequest(now)) = answers.into_iter().next() else {
            return Ok(Attempt::Later);
        };
        let head = &candidate.pull_request.head_ref_oid;
        if now.state.0 != "OPEN" || now.head_ref_oid != *head {
            return Ok(Attempt::Later);
        }
        let objections = if problems
            .iter()
            .any(|one| matches!(one, Problem::Review { .. }))
        {
            let read = self.github.objections(key, cancellation);
            Some(read.map_err(|error| error.to_string())?)
        } else {
            None
        };
        let still = reading(&now, objections.as_deref()).problems;
        let problems: BTreeSet<_> = problems.intersection(&still).cloned().collect();
        if problems.is_empty() {
            return Ok(Attempt::Later);
        }

        let Some(&(holder, _)) = candidate.chain.first() else {
            return Ok(Attempt::Later);
        };
        // GitHub took its time: the agent may have begun something since, and
        // the person may have turned this off.
        if !(self.enabled)()? {
            return Ok(Attempt::Later);
        }
        let handed_over = work
            .store(|store| store.handed_over())
            .ok_or("what was handed over could not be read")?;
        let agents = chain(
            &registry.lock().unwrap_or_else(|p| p.into_inner()),
            &handed_over,
            holder,
        )?;
        let Some((agents, (recipient, agent))) = agents
            .as_deref()
            .and_then(|agents| Some((agents, agents.first()?)))
        else {
            return Ok(Attempt::Later);
        };
        let sessions = Sessions::read(host, agents.iter().map(|(lineage, _)| *lineage))?;
        self.note_rest(host, registry, &sessions, agents.iter(), now_unix_ms)?;
        match self.readiness(host, registry, &sessions, agents, now_unix_ms)? {
            Readiness::Ready { .. } => {}
            Readiness::Wait(_) => return Ok(Attempt::Later),
            Readiness::NeedsYou(why) => return Ok(Attempt::NeedsYou(why)),
        }
        let message = Message {
            id: message_id(&candidate.name(), head, &problems),
            from: Party::cagents(),
            to: Party {
                lineage: Some(*recipient),
                ..Party::user()
            },
            reply_to: None,
            body: body(&problems, key, head, &now.base_ref_name),
            wait_until_ms: None,
            state: MessageState::Pending,
            created_ms: now_unix_ms,
        };
        let sending = Sending {
            message: message.id,
            pull_request: candidate.name(),
            repository: key.repository.gh_selector(),
            head: head.clone(),
            causes: problems.iter().map(Problem::key).collect(),
            at_unix_ms: now_unix_ms,
        };
        let takes_runs = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .takes_messages_as_runs(agent)?;
        // An update holds new work, and what is sent now would start some.
        mailbox::with_control(host, || -> Result<Attempt, String> {
            // One a person talks to takes messages only while it runs.
            if sessions.standing_of(*recipient) == Standing::Exited
                && !takes_runs
                && let Err(error) = agent_execution::reopen_ended(host, agent)
            {
                tracing::info!(%error, agent = %agent.id, "an agent was not reopened");
                return Ok(Attempt::NeedsYou(SendBack::AgentCutOff));
            }
            let begun = work
                .store(|store| store.begin_send(&sending))
                .ok_or("a send could not be written down")?;
            if begun {
                post(work, host, registry, &message)?;
            }
            Ok(Attempt::Sent)
        })
        .unwrap_or(Ok(Attempt::Later))
    }
}

/// Posts `message`, which was written down, unless the mailbox has it already.
fn post(
    work: &Handle,
    host: &SharedHost,
    registry: &SharedRegistry,
    message: &Message,
) -> Result<(), String> {
    registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .keep_message_once(message)
        .map_err(|error| error.to_string())?;
    work.store(|store| store.posted(message.id));
    mailbox::wake(host);
    Ok(())
}

/// The ID of the message that tells of `problems` at `head`: the same however
/// often it is made, so that the mailbox keeps it once.
fn message_id(pull_request: &str, head: &str, problems: &BTreeSet<Problem>) -> MessageId {
    let mut hash = Sha256::new();
    let keys = problems.iter().map(Problem::key);
    for part in [pull_request.to_owned(), head.to_owned()]
        .into_iter()
        .chain(keys)
    {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part);
    }
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hash.finalize()[..16]);
    MessageId::from_uuid(uuid::Builder::from_custom_bytes(bytes).into_uuid())
}

/// The open pull requests to look after: no drafts, and only those whose
/// holder is certain and works on something the person handed over.
fn candidates(
    work: &Handle,
    host: &SharedHost,
    registry: &SharedRegistry,
    handed_over: &BTreeSet<AgentId>,
) -> Result<Vec<Candidate>, String> {
    let (projects, known) = work.known(host, &Scope::All)?;
    let mut candidates = Vec::new();
    for project in projects {
        let Some((known, snapshot)) = known
            .get(&project.repository)
            .and_then(|known| Some((known, known.snapshot.as_deref()?)))
        else {
            continue;
        };
        let open: Vec<_> = known
            .listed()
            .filter(|pull_request| pull_request.state.0 == "OPEN" && !pull_request.is_draft)
            .collect();
        let holders = work.surely_held(host, &project.repository, known, &open)?;
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        for (pull_request, holder) in open.into_iter().zip(holders) {
            let Some(chain) = holder
                .map(|holder| chain(&registry, handed_over, holder))
                .transpose()?
                .flatten()
            else {
                continue;
            };
            let Ok(key) = PullRequestKey::new(snapshot.repository.clone(), pull_request.number)
            else {
                continue;
            };
            candidates.push(Candidate {
                project: project.repository.clone(),
                key,
                read_at_unix_ms: snapshot
                    .read_of(pull_request)
                    .map(|read| read.at_unix_ms)
                    .unwrap_or_default(),
                pull_request: pull_request.clone(),
                chain,
            });
        }
    }
    Ok(candidates)
}

/// The agent of `lineage` and each that started the one before it, up to the
/// first the person gave its task. `None` when there is none.
fn chain(
    registry: &Registry,
    handed_over: &BTreeSet<AgentId>,
    lineage: Lineage,
) -> Result<Option<Vec<(Lineage, Agent)>>, String> {
    let mut chain = Vec::new();
    let mut next = lineage;
    while chain.len() < DEEPEST {
        let Some(agent) = registry.agent_of_lineage(next)? else {
            return Ok(None);
        };
        let (id, origin) = (agent.id, agent.origin.clone());
        chain.push((next, agent));
        if handed_over.contains(&id) {
            return Ok(Some(chain));
        }
        let Origin::Child { parent } = origin else {
            return Ok(None);
        };
        next = parent;
    }
    Ok(None)
}
