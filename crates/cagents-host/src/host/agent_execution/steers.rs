//! Prompts that reach an agent at work at its next step.
//!
//! What waits for a busy agent, its owner's prompts and the messages other
//! sessions sent it, goes into the turn under way where the provider says
//! whether it took it, several as one prompt, oldest first. Each stays a run
//! of its own, claimed before the provider sees it ([`Registry::claim_steer`])
//! and ended with the turn that took it. One that the provider refuses, as
//! once the turn is over, waits where it was and starts a turn as usual.
//!
//! What waits for the person, or for a turn of its own, keeps waiting, and so
//! does everything behind it: a question, a compaction or a stop, a usage
//! limit, the person's own queued words, a prompt given with other settings,
//! a command, a file, and what cagents itself says.
//!
//! [`Registry::claim_steer`]: crate::host::model::Registry::claim_steer

use super::{HostedSession, SharedHost, WorkAttempt, agent_gate, announce, mailbox, now};
use crate::{
    agent_execution::{
        Accepted, Agent, Destination, MAX_PROMPT_BYTES, MESSAGE_RUN_KEY,
        directory::UsageLimit,
        mailbox::{FramedPrompt, MAX_PENDING},
    },
    chat::runtime::{CourierEntry, Rejection},
    host::{
        chat::Availability,
        model::{Waiting, command_runs::COMMAND_RUN_KEY},
    },
    model::{AgentId, MessageId, RunId, TerminalId},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Condvar, Mutex, MutexGuard, TryLockError},
    time::Duration,
};

/// How long an interrupt waits to learn whether what was on its way into the
/// turn it stopped got there.
const ANSWERED_WITHIN: Duration = Duration::from_secs(2);
/// Between two prompts of one steer.
const BETWEEN: &str = "\n\n";

/// The steers whose answer is still to come, and what keeps new ones back.
#[derive(Default)]
pub(super) struct Steers {
    state: Mutex<State>,
    answered: Condvar,
}

#[derive(Default)]
struct State {
    pending: BTreeMap<RunId, Pending>,
    /// The agents being given a prompt that is to stop the turn under way, and
    /// not to go into it, by how many.
    stopping: BTreeMap<AgentId, usize>,
    /// When the settings of an agent at work changed. They apply from its next
    /// turn, which the prompts since are for. A daemon that starts meanwhile
    /// doesn't know, and may give the turn one of those.
    settings: BTreeMap<AgentId, u64>,
}

struct Pending {
    agent: AgentId,
    /// Its owner withdrew it: it ends unsent if the provider refuses it.
    withdrawn: bool,
}

/// Keeps steers from an agent while a prompt stops its turn.
pub(super) struct Stopping<'a> {
    steers: &'a Steers,
    agent: AgentId,
}

impl Drop for Stopping<'_> {
    fn drop(&mut self) {
        let mut state = self.steers.lock();
        if let Some(count) = state.stopping.get_mut(&self.agent) {
            *count -= 1;
            if *count == 0 {
                state.stopping.remove(&self.agent);
            }
        }
    }
}

impl Steers {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Nothing more goes into the turn `agent` is in while this is held.
    pub(super) fn stopping(&self, agent: AgentId) -> Stopping<'_> {
        *self.lock().stopping.entry(agent).or_default() += 1;
        Stopping {
            steers: self,
            agent,
        }
    }

    /// Notes that the provider of `agent` is about to be given `runs`. False
    /// where its turn is being stopped.
    fn begin(&self, agent: AgentId, runs: &[RunId]) -> bool {
        let mut state = self.lock();
        if state.stopping.contains_key(&agent) {
            return false;
        }
        for run in runs {
            let withdrawn = false;
            state.pending.insert(*run, Pending { agent, withdrawn });
        }
        true
    }

    /// The provider answered for `runs`. Returns those withdrawn meanwhile.
    fn end(&self, runs: &[RunId]) -> BTreeSet<RunId> {
        let mut state = self.lock();
        let withdrawn = runs
            .iter()
            .filter(|run| state.pending.remove(run).is_some_and(|run| run.withdrawn))
            .copied()
            .collect();
        drop(state);
        self.answered.notify_all();
        withdrawn
    }

    /// Whether the provider has yet to say that it took `run`; one its owner
    /// is to `withdraw` then ends if it did not. The caller holds the
    /// registry, so a refusal settles either before this or by it.
    pub(super) fn is_pending(&self, run: RunId, withdraw: bool) -> bool {
        self.lock().pending.get_mut(&run).is_some_and(|run| {
            run.withdrawn |= withdraw;
            true
        })
    }

    /// Waits, not long, until the provider of `agent` answered for everything
    /// it was given.
    pub(super) fn wait_answered(&self, agent: AgentId) {
        let state = self.lock();
        let _ = self
            .answered
            .wait_timeout_while(state, ANSWERED_WITHIN, |state| {
                state.pending.values().any(|run| run.agent == agent)
            });
    }

    /// Since when what `agent` is asked is for its next turn, where that is
    /// not the one that began at `turn_started`.
    fn settings_since(&self, agent: AgentId, turn_started: Option<u64>) -> Option<u64> {
        let mut state = self.lock();
        let changed = *state.settings.get(&agent)?;
        if turn_started.is_some_and(|started| started >= changed) {
            state.settings.remove(&agent);
            return None;
        }
        Some(changed)
    }
}

/// The settings of `agent` are about to change while it is at work.
pub(super) fn settings_changed(host: &SharedHost, agent: AgentId) {
    if let Some(courier) = host.services().mailbox() {
        courier.steers().lock().settings.insert(agent, now());
    }
}

/// Several prompts as the provider gets them.
enum Prompt {
    /// Frames the conversation knows by their recorded evidence.
    Framed(FramedPrompt),
    /// Sealed frames for a conversation without such records, or the words of
    /// one prompt as they were given.
    Text(String),
}

impl Prompt {
    fn len(&self) -> usize {
        match self {
            Self::Framed(prompt) => prompt.text.len(),
            Self::Text(text) => text.len(),
        }
    }

    fn append(&mut self, next: Self) {
        match (self, next) {
            (Self::Framed(prompt), Self::Framed(next)) => prompt.append(next),
            (Self::Text(prompt), Self::Text(next)) => {
                prompt.push_str(BETWEEN);
                prompt.push_str(&next);
            }
            _ => unreachable!("one conversation takes every frame in the same way"),
        }
    }
}

impl mailbox::Handle {
    /// Gives each agent at work the prompts that wait for it, where its turn
    /// takes them now. Whether to look again without an edge that says so.
    pub(super) fn steer_waiting(
        &self,
        host: &SharedHost,
        limits: &BTreeMap<TerminalId, UsageLimit>,
    ) -> bool {
        let unanswered = self.settle_unanswered(host);
        let agents = self.registry().agents_with_waiting_runs();
        let agents = agents.unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot read which prompts wait for agents at work");
            Vec::new()
        });
        for agent in agents {
            let steered = mailbox::with_control(host, || self.steer(host, &agent, limits));
            match steered {
                Some(Ok(())) => {}
                Some(Err(error)) => {
                    tracing::warn!(%error, agent = %agent.id, "cannot give an agent at work its waiting prompts");
                }
                None => break,
            }
        }
        unanswered
    }

    fn steer(
        &self,
        host: &SharedHost,
        agent: &Agent,
        limits: &BTreeMap<TerminalId, UsageLimit>,
    ) -> Result<(), String> {
        let Some(HostedSession::Chat(session)) = &agent.session else {
            return Ok(());
        };
        let Some((Availability::Running, handle)) =
            host.chat_presentation().availability_and_handle(session.id)
        else {
            return Ok(());
        };
        if !handle.steers_runs()
            || limits.contains_key(&session.id)
            || host.held_followups().is_held(session.id)
        {
            return Ok(());
        }
        let gate = agent_gate(host, agent.id);
        let dispatch = match gate.try_lock() {
            Ok(dispatch) => dispatch,
            Err(TryLockError::Poisoned(dispatch)) => dispatch.into_inner(),
            // Whatever has it can take long, and other agents wait for this.
            Err(TryLockError::WouldBlock) => {
                self.retry_delivery();
                return Ok(());
            }
        };
        if dispatch.is_some() {
            return Ok(());
        }
        let (waiting, turn_started) = {
            let registry = self.registry();
            let turn = registry.unfinished_agent_runs(agent.id)?;
            (
                registry.steerable_runs(agent.id)?,
                turn.first().and_then(|run| run.started_ms),
            )
        };
        let settings = self.steers().settings_since(agent.id, turn_started);
        let Some((runs, prompt)) = self.batch(host, agent, &handle, waiting, settings)? else {
            return Ok(());
        };
        let Some(work) = super::begin_courier_work(host, session.id, &handle) else {
            return Ok(());
        };
        let ids: Vec<RunId> = runs.iter().map(|run| run.id).collect();
        if !self.steers().begin(agent.id, &ids) {
            work.finish(false);
            return Ok(());
        }
        // Nothing of it is written before it is claimed, so a daemon that is
        // lost from here on never takes it for unsent.
        let claimed = self.registry().claim_steer(agent, &runs, now());
        if !matches!(claimed, Ok(true)) {
            self.steers().end(&ids);
            work.finish(false);
            return claimed.map(drop);
        }
        let begun = match (prompt, self.frames()) {
            (Prompt::Framed(prompt), Some(frames)) => mailbox::begin_recorded(
                frames,
                self.seal(),
                session.id,
                prompt,
                |text, evidence| handle.begin_run_steer(&ids, text, Some(evidence), Duration::ZERO),
            ),
            (Prompt::Framed(FramedPrompt { text, .. }) | Prompt::Text(text), _) => handle
                .begin_run_steer(&ids, text, None, Duration::ZERO)
                .map(|answer| (answer, None)),
        };
        let steered = Steered {
            session: session.id,
            runs: ids,
            work,
        };
        match begun {
            // The answer can take the provider as long as its current step.
            Ok((answer, recorded)) => {
                let courier = self.downgrade();
                let registry = self.shared_registry().clone();
                let host = Arc::downgrade(host);
                self.await_answer(answer, session.id, move |outcome| {
                    steered.settle(
                        courier.upgrade().as_ref(),
                        host.upgrade().as_ref(),
                        &registry,
                        outcome,
                        recorded,
                    );
                });
            }
            Err(rejection) => steered.settle(
                Some(self),
                Some(host),
                self.shared_registry(),
                Err(rejection),
                None,
            ),
        }
        Ok(())
    }

    /// As much of `waiting` as one prompt carries, from the first: up to one
    /// that is for a turn of its own. Words nobody framed go alone, so that
    /// the conversation shows them as what they are.
    fn batch(
        &self,
        host: &SharedHost,
        agent: &Agent,
        handle: &crate::chat::runtime::Handle,
        waiting: Vec<Waiting>,
        settings: Option<u64>,
    ) -> Result<Option<(Vec<crate::agent_execution::Run>, Prompt)>, String> {
        let framed = self.frames().is_some() && handle.accepts_mailbox_evidence();
        let mut together: Option<(Vec<_>, Prompt)> = None;
        for Waiting {
            run,
            request,
            attachments,
        } in waiting
        {
            if attachments
                || settings.is_some_and(|changed| run.accepted_ms >= changed)
                || !matches!(request.destination, Destination::Existing(_))
                || request.idempotency_key.starts_with(COMMAND_RUN_KEY)
            {
                break;
            }
            let accepted = Accepted {
                agent: agent.clone(),
                run,
                created: false,
            };
            let sealed = match request.idempotency_key.strip_prefix(MESSAGE_RUN_KEY) {
                Some(message) => {
                    if self.is_cagents_message(message)? {
                        break;
                    }
                    Some(request.prompt.clone())
                }
                None => super::owner_run_prompt(host, &accepted, &request, handle),
            };
            let (next, alone) = match sealed {
                Some(sealed) if framed => match self.seal().unseal_run(&sealed) {
                    Some(prompt) => (Prompt::Framed(prompt), false),
                    // Its own dispatch says what is wrong with it.
                    None => break,
                },
                Some(sealed) => (Prompt::Text(sealed), false),
                // The provider can read these as a command.
                None if request.prompt.trim_start().starts_with('/') => break,
                None => (Prompt::Text(request.prompt), true),
            };
            match &mut together {
                None => {
                    together = Some((vec![accepted.run], next));
                    if alone {
                        break;
                    }
                }
                Some((runs, prompt)) => {
                    if alone
                        || runs.len() == MAX_PENDING
                        || prompt.len() + BETWEEN.len() + next.len() > MAX_PROMPT_BYTES
                    {
                        break;
                    }
                    runs.push(accepted.run);
                    prompt.append(next);
                }
            }
        }
        Ok(together)
    }

    fn is_cagents_message(&self, id: &str) -> Result<bool, String> {
        let id: MessageId = id.parse().map_err(|_| "Invalid stored message ID")?;
        let message = self.registry().message(id)?;
        Ok(message.is_none_or(|message| message.from.is_cagents()))
    }

    /// Has the prompts of steers nobody heard the answer to wait again, where
    /// the conversation no longer has them. One it took or lost it reports
    /// itself. Whether some are still to be told of.
    fn settle_unanswered(&self, host: &SharedHost) -> bool {
        let unanswered = self.registry().unanswered_runs();
        let unanswered = unanswered.unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot read which steered prompts are unanswered");
            Vec::new()
        });
        let mut left = false;
        for (run, session) in unanswered {
            // Only a running conversation's record is a current one.
            let refused = host
                .chat_presentation()
                .availability_and_handle(session.id)
                .is_some_and(|(availability, handle)| {
                    availability == Availability::Running
                        && handle.retains_steered_runs()
                        && !handle.retained_runs().contains(&run)
                });
            if !refused {
                left = true;
                continue;
            }
            let mut registry = self.registry();
            if let Err(error) = registry.release_unanswered(run) {
                tracing::warn!(%error, %run, "cannot have a refused prompt wait again");
                registry.await_unanswered([run]);
                left = true;
            }
        }
        left
    }
}

/// Runs whose provider was given their prompts.
struct Steered {
    session: TerminalId,
    runs: Vec<RunId>,
    work: WorkAttempt,
}

impl Steered {
    /// Settles what the provider did not take. What it took, or may have, the
    /// conversation reports of each run. An interrupt can be waiting for this
    /// with the agent's gate, so it takes none.
    fn settle(
        self,
        courier: Option<&mailbox::Handle>,
        host: Option<&SharedHost>,
        registry: &super::SharedRegistry,
        outcome: Result<(), Rejection>,
        recorded: Option<[u8; 32]>,
    ) {
        let Self {
            session,
            runs,
            work,
        } = self;
        work.finish(!matches!(outcome, Err(Rejection::Refused(_))));
        let mut store = registry.lock().unwrap_or_else(|p| p.into_inner());
        let withdrawn = courier.map_or_else(BTreeSet::new, |courier| courier.steers().end(&runs));
        let ended = match outcome {
            Ok(()) => return,
            Err(Rejection::Unacknowledged(error)) => {
                tracing::warn!(%error, %session, "a conversation did not say whether it took prompts into its turn");
                store.await_unanswered(runs);
                return;
            }
            Err(Rejection::Refused(error)) => {
                tracing::debug!(%error, %session, "a conversation refused prompts for its turn");
                store.release_steer(&runs, &withdrawn, super::WITHDRAWN, now())
            }
        };
        let ended = ended.unwrap_or_else(|error| {
            tracing::error!(%error, %session, "cannot have refused prompts wait again");
            store.await_unanswered(runs);
            false
        });
        drop(store);
        let Some(courier) = courier else { return };
        if let Some(frames) = courier.frames() {
            mailbox::forget_refused(frames, session, recorded);
        }
        let Some(host) = host else { return };
        if ended {
            announce(host, registry);
        }
        let waits = host
            .chat_presentation()
            .handle(session)
            .is_none_or(|handle| mailbox::refusal_waits(&handle, CourierEntry::Steer));
        if waits {
            courier.wake();
        } else {
            courier.retry_delivery();
        }
    }
}
