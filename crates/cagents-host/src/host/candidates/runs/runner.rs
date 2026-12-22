//! Starts the conversations of the runs, and follows each until it is done
//! with its items.
//!
//! What was decided is in the store before anything acts on it, and an agent
//! is asked for by a key that is the part's own. So a daemon that is stopped
//! at any moment leaves a next one that knows what is left to do and starts
//! nothing a second time.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use uuid::Uuid;

use crate::{
    agent::ActivityState,
    agent_execution::{
        AcceptanceError, Accepted, Authority, Destination, HostedSession, Origin,
        concurrency::LimitReached, truncate,
    },
    candidates::runs::{Conversation, ItemState, Makers, PartState},
    host::{
        agent_execution::{self, Launching, SharedRegistry, mailbox},
        client, control_gate,
        state::{HostLock, SharedHost},
        wake::Wake,
        work,
    },
    terminal_ipc::ProtocolError,
};

use super::{
    super::{
        Handle as Candidates,
        items::now_ms,
        run_store::{OpenPart, PartId},
    },
    progress, run_key, submission, words,
};

/// How soon it looks again after something went wrong.
const RETRY: Duration = Duration::from_secs(30);
/// How soon it looks again while a part is unfinished. What it follows wakes
/// it, except for the folders that parts wait for.
const FOLLOW: Duration = Duration::from_secs(15);
/// How soon it looks again when a daemon about to exit has the control gate.
const HELD_BACK: Duration = Duration::from_millis(250);
/// The shortest time between two looks, as agents at work wake it often.
const REST: Duration = Duration::from_millis(250);
/// How many conversations are being started at a time, over all runs.
const MAX_STARTING: usize = 4;
/// How long after asking an agent to stop it is asked again.
const STOP_AGAIN: Duration = Duration::from_secs(5);
/// How soon a part nobody had allowance for is tried again, whatever the
/// provider said, as another account can have been added.
const TRY_ALLOWANCE_AGAIN: Duration = Duration::from_secs(10 * 60);
/// How much of what an agent said last is kept.
const MAX_LAST_MESSAGE: usize = 32 * 1024;

const FOLDER_GONE: &str = "Its folder is no longer there";
const AFTER_UPDATE: &str = "Starts after the cagents update";
const AT_WORK: &str = "An agent is still at work on it";
const ASKING: &str = "An agent there is waiting for you";
const LOST_TRACK: &str = "cagents no longer has a record of its agent";

pub(in crate::host) fn start(host: &SharedHost) -> Result<Watching, String> {
    let handle = Handle(Arc::new(Inner {
        host: Arc::downgrade(host),
        watching: AtomicBool::new(true),
        wake: Wake::default(),
    }));
    let owner = handle.clone();
    let thread = std::thread::Builder::new()
        .name("candidate-runs".into())
        .spawn(move || owner.run())
        .map_err(|error| error.to_string())?;
    host.services().set_candidate_runs(Some(handle.clone()));
    Ok(Watching {
        handle,
        thread: Some(thread),
    })
}

/// Tells it that an agent or its conversation may have moved on. Nothing
/// while no part is unfinished.
pub(in crate::host) fn wake(host: &SharedHost) {
    if let Some(handle) = host
        .services()
        .candidate_runs()
        .filter(|handle| handle.0.watching.load(Ordering::Acquire))
    {
        handle.0.wake.notify();
    }
}

/// Tells it that a run was added or stopped.
pub(super) fn runs_changed(host: &SharedHost) {
    if let Some(handle) = host.services().candidate_runs() {
        handle.0.wake.notify();
    }
}

/// Owns the thread; dropping it stops the thread.
pub(in crate::host) struct Watching {
    handle: Handle,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Watching {
    fn drop(&mut self) {
        if let Some(host) = self.handle.0.host.upgrade() {
            host.services()
                .clear_candidate_runs_if(|handle| Arc::ptr_eq(&handle.0, &self.handle.0));
        }
        self.handle.0.wake.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Inner {
    host: Weak<HostLock>,
    /// Whether any part was unfinished at the last look; lets every agent's
    /// wakes cost nothing while none is.
    watching: AtomicBool,
    wake: Wake,
}

#[derive(Clone)]
pub(in crate::host) struct Handle(Arc<Inner>);

/// What is remembered from one look to the next. Losing it only has some
/// things done sooner than needed.
#[derive(Default)]
struct Memory {
    /// When an agent was last asked to stop.
    asked_to_stop: HashMap<PartId, Instant>,
    /// When allowance was last looked for in vain.
    without_allowance: HashMap<PartId, Instant>,
}

impl Handle {
    fn run(&self) {
        let mut memory = Memory::default();
        loop {
            let Some(observed) = self.0.wake.generation() else {
                return;
            };
            let Some(host) = self.0.host.upgrade() else {
                return;
            };
            let next = self.look(&host, &mut memory).unwrap_or_else(|error| {
                tracing::warn!(%error, "could not see to the prompts run on candidates");
                Some(RETRY)
            });
            drop(host);
            if !self.0.wake.wait(observed, next) || !self.0.wake.rest(REST) {
                return;
            }
        }
    }

    fn look(&self, host: &SharedHost, memory: &mut Memory) -> Result<Option<Duration>, String> {
        // Never wait behind shutdown's writer, which may be joining this
        // thread.
        let Some(admitted) = host.control_gate().try_shared() else {
            return Ok(Some(HELD_BACK));
        };
        if client::ensure_control_open(host).is_err() || mailbox::refuses_for_update(host) {
            return Ok(Some(RETRY));
        }
        let Some(candidates) = host.services().candidates() else {
            return Ok(None);
        };
        let open = candidates.store().open_parts()?;
        self.0.watching.store(!open.is_empty(), Ordering::Release);
        if open.is_empty() {
            *memory = Memory::default();
            return Ok(None);
        }
        let ids: HashSet<PartId> = open.iter().map(|open| open.id).collect();
        memory.asked_to_stop.retain(|id, _| ids.contains(id));
        memory.without_allowance.retain(|id, _| ids.contains(id));

        let mut look = Look {
            host,
            registry: agent_execution::registry(host)?,
            candidates,
            admitted: Some(admitted),
            memory,
        };
        look.see_to(open).map(Some)
    }
}

/// One look at the unfinished parts.
struct Look<'a> {
    host: &'a SharedHost,
    registry: SharedRegistry,
    candidates: Candidates,
    /// Let go of only while a provider is asked for its usage.
    admitted: Option<control_gate::Shared<'a>>,
    memory: &'a mut Memory,
}

/// Why an agent was not started.
enum Unstarted {
    Refused(AcceptanceError),
    /// The daemon is about to exit. The part is left as it is for the next.
    Later,
}

impl From<AcceptanceError> for Unstarted {
    fn from(error: AcceptanceError) -> Self {
        Self::Refused(error)
    }
}

impl Look<'_> {
    /// Brings every part up to date, starts what can start, and says when to
    /// look again.
    fn see_to(&mut self, mut open: Vec<OpenPart>) -> Result<Duration, String> {
        for open in &mut open {
            self.follow(open)?;
        }
        open.retain(|open| !open.part.state.is_final());
        let waits = |open: &OpenPart| open.agent_run.is_none() && !open.stopped;
        if !open.iter().any(waits) {
            return Ok(FOLLOW);
        }
        let held = mailbox::defers_for_update(self.host);
        let busy = work::busy_folders(self.host);
        let mut starting = open
            .iter()
            .filter(|open| open.agent_run.is_some() && open.part.state == PartState::Starting)
            .count();
        let mut makers = Makers::default();
        let mut spent: HashMap<Uuid, PartState> = HashMap::new();
        for open in &mut open {
            if waits(open) {
                let next = if held {
                    Some(waiting(AFTER_UPDATE))
                } else if let Some(reason) = blocked(open, &makers, &busy) {
                    Some(waiting(reason))
                } else if let Some(state) = spent.get(&open.run) {
                    // It would start the same way as the one that couldn't.
                    self.memory
                        .without_allowance
                        .insert(open.id, Instant::now());
                    Some(state.clone())
                } else if self.waits_for_allowance(open) {
                    None
                } else if starting >= MAX_STARTING {
                    Some(PartState::Waiting { reason: None })
                } else if let Some(limit) = self.at_limit()? {
                    Some(waiting(&for_a_slot(&limit)))
                } else {
                    if !self.start(open)? {
                        return Ok(HELD_BACK);
                    }
                    if open.agent_run.is_some() {
                        starting += 1;
                    } else if matches!(open.part.state, PartState::OutOfUsage { .. }) {
                        spent.insert(open.run, open.part.state.clone());
                    }
                    None
                };
                if let Some(state) = next {
                    self.set(open, state)?;
                }
            }
            makers.add(&open.part);
        }
        Ok(FOLLOW)
    }

    /// Finds out where a part stands that was being started or has an agent,
    /// and stops that when the person stopped its run.
    fn follow(&mut self, open: &mut OpenPart) -> Result<(), String> {
        let Some(id) = open.agent_run else {
            if open.part.state == PartState::Starting {
                // Whatever interrupted that, it may have been too late.
                match self.accepted_before(open)? {
                    Some(accepted) => self.adopt(open, &accepted)?,
                    None => self.set(open, PartState::Waiting { reason: None })?,
                }
            }
            return Ok(());
        };
        let found = {
            let registry = self.registry.lock().unwrap_or_else(|p| p.into_inner());
            match registry.find_agent_run(id)? {
                Some(run) => {
                    let agent = registry.agent(run.agent)?;
                    let ended = agent.closed || registry.agent_process_ended(agent.id)?;
                    let theirs = registry.agent_is_interactive(agent.id)?;
                    Some((run, agent, ended, theirs))
                }
                None => None,
            }
        };
        let Some((run, agent, ended, theirs)) = found else {
            let at_unix_ms = now_ms();
            let reason = Some(LOST_TRACK.into());
            return self.set(open, PartState::Failed { at_unix_ms, reason });
        };
        let session = agent.session.as_ref();
        let handle = match session {
            Some(HostedSession::Chat(session)) if !ended => {
                self.host.chat_presentation().live_chat_handle(session)
            }
            _ => None,
        };
        let conversation = match &handle {
            _ if ended => progress::Conversation::Ended,
            None => progress::Conversation::Unseen,
            Some(handle) => match handle.activity() {
                ActivityState::Working => progress::Conversation::Working,
                state if state.waits_on_user() => progress::Conversation::NeedsYou,
                _ => {
                    let scheduled = handle.schedule_pending_until();
                    progress::Conversation::Resting {
                        may_go_on: handle.background_tasks().is_some_and(|tasks| tasks > 0)
                            || scheduled.is_some_and(|until| until > now_ms()),
                        finished_ms: handle.finished_at(),
                        failure: handle.failure(),
                    }
                }
            },
        };
        let state = progress::state(&run, &conversation, open.stopped, theirs, now_ms());
        let session = session.map(HostedSession::id);
        let mut next = open.clone();
        if let Some(conversation) = &mut next.part.conversation {
            conversation.session = session.or(conversation.session);
        }
        let is_done = matches!(state, PartState::Done { .. });
        next.part.set_state(state);
        let mut last_message = None;
        if is_done {
            let went_on = progress::has_gone_on(&run, &conversation);
            let result = Some(run.result.text).filter(|text| !text.trim().is_empty());
            last_message = if went_on || result.is_none() {
                session
                    .and_then(|session| agent_execution::last_reply(self.host, session))
                    .or(result)
            } else {
                result
            };
            if let Some(message) = &mut last_message {
                tell_apart(&mut next, message);
                truncate(message, MAX_LAST_MESSAGE);
            }
        }
        if next != *open {
            self.candidates
                .store()
                .update_part(&next, last_message.as_deref())?;
            self.candidates.notify_if_changed(self.host);
            *open = next;
        }
        if open.stopped && !open.part.state.is_final() {
            self.stop(open, agent.id);
        }
        Ok(())
    }

    fn stop(&mut self, open: &OpenPart, agent: crate::model::AgentId) {
        let Some(run) = open.agent_run else {
            return;
        };
        let asked = self.memory.asked_to_stop.get(&open.id);
        if asked.is_some_and(|asked| asked.elapsed() < STOP_AGAIN) {
            return;
        }
        // One that is still being started may take this only the next time.
        if let Err(error) = agent_execution::stop_work(self.host, agent, run) {
            tracing::debug!(%error, %run, "could not stop an agent of a run yet");
        }
        self.memory.asked_to_stop.insert(open.id, Instant::now());
    }

    fn waits_for_allowance(&self, open: &OpenPart) -> bool {
        let PartState::OutOfUsage { until_unix_ms, .. } = open.part.state else {
            return false;
        };
        let tried = self.memory.without_allowance.get(&open.id);
        let Some(tried) = tried.map(Instant::elapsed) else {
            return false;
        };
        // There can be some a little later than was said.
        let is_due = until_unix_ms.is_some_and(|until| until <= now_ms());
        tried < if is_due { RETRY } else { TRY_ALLOWANCE_AGAIN }
    }

    /// Why no agent can be started for the person now, if that is so.
    fn at_limit(&self) -> Result<Option<LimitReached>, String> {
        self.registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .person_at_limit()
    }

    /// Starts the conversation of a part. False when the daemon is about to
    /// exit, with the part left for the next one.
    fn start(&mut self, open: &mut OpenPart) -> Result<bool, String> {
        let (request, list) = {
            let mut store = self.candidates.store();
            // It can have been stopped since this look began.
            if !store.claim_part(open.id)? {
                open.stopped = true;
                return Ok(true);
            }
            store.part_request(open.id)?
        };
        open.part.set_state(PartState::Starting);
        self.candidates.notify_if_changed(self.host);
        if !open.opening.directory.is_dir() {
            self.set(open, not_started(FOLDER_GONE))?;
            return Ok(true);
        }
        let submit = submission(&request, &open.opening, &list, run_key(open.run, open.id));
        let Destination::New(spec) = &submit.destination else {
            unreachable!("a part begins a new conversation");
        };
        let launching = Launching {
            title: open.opening.title.as_deref(),
            needs_allowance: true,
        };
        let host = self.host;
        let admitted = &mut self.admitted;
        let started = agent_execution::spawn_as(
            host,
            &Authority::default(),
            &submit,
            spec,
            launching,
            |refresh| {
                // Shutdown and updates can go on while a provider answers.
                drop(admitted.take());
                let refreshed = refresh.run(host);
                *admitted = host.control_gate().try_shared();
                let is_open = refreshed.and_then(|()| client::ensure_control_open(host));
                match (admitted.is_some(), is_open) {
                    (true, Ok(())) => Ok(()),
                    (_, is_open) => {
                        let error = is_open.err().map(|error: ProtocolError| error.message);
                        tracing::debug!(?error, "left starting an agent of a run for later");
                        Err(Unstarted::Later)
                    }
                }
            },
        );
        let refusal = match started {
            Ok(accepted) => {
                self.adopt(open, &accepted)?;
                return Ok(true);
            }
            Err(Unstarted::Later) => return Ok(false),
            Err(Unstarted::Refused(refusal)) => refusal,
        };
        let state = match refusal {
            AcceptanceError::UpdateInProgress => waiting(AFTER_UPDATE),
            AcceptanceError::LimitReached(limit) => waiting(&for_a_slot(&limit)),
            AcceptanceError::StoreBusy(_) => PartState::Waiting { reason: None },
            AcceptanceError::NoAllowance {
                account,
                until_unix_ms,
            } => {
                self.memory
                    .without_allowance
                    .insert(open.id, Instant::now());
                PartState::OutOfUsage {
                    account,
                    until_unix_ms,
                }
            }
            AcceptanceError::Invalid(reason) | AcceptanceError::MailboxFull(reason) => {
                // It can have gone wrong after the agent was accepted.
                if let Some(accepted) = self.accepted_before(open)? {
                    self.adopt(open, &accepted)?;
                    return Ok(true);
                }
                not_started(&reason)
            }
        };
        self.set(open, state)?;
        Ok(true)
    }

    /// The agent an earlier attempt started for the part, by whichever daemon.
    fn accepted_before(&self, open: &OpenPart) -> Result<Option<Accepted>, String> {
        let registry = self.registry.lock().unwrap_or_else(|p| p.into_inner());
        let key = run_key(open.run, open.id);
        match registry.submitted_request(&Origin::User, &key)? {
            Some(submit) => registry.previous_agent_acceptance(&Origin::User, &submit),
            None => Ok(None),
        }
    }

    fn adopt(&self, open: &mut OpenPart, accepted: &Accepted) -> Result<(), String> {
        let agent = &accepted.agent;
        open.agent_run = Some(accepted.run.id);
        open.part.conversation = Some(Conversation {
            session: agent.session.as_ref().map(HostedSession::id),
            agent: Some(agent.id),
            provider: agent.spec.provider,
            account: agent.spec.account.clone(),
            continued: false,
        });
        open.part.set_state(PartState::Starting);
        self.save(open)
    }

    fn set(&self, open: &mut OpenPart, state: PartState) -> Result<(), String> {
        if open.part.state == state {
            return Ok(());
        }
        open.part.set_state(state);
        self.save(open)
    }

    fn save(&self, open: &OpenPart) -> Result<(), String> {
        self.candidates.store().update_part(open, None)?;
        self.candidates.notify_if_changed(self.host);
        Ok(())
    }
}

/// Keeps with each item what the agent's last message says of it.
fn tell_apart(open: &mut OpenPart, message: &str) {
    let folders = open.opening.items.iter().map(|item| item.folder.as_deref());
    let items: Vec<_> = open
        .part
        .items
        .iter()
        .map(|it| &it.item)
        .zip(folders)
        .collect();
    let about = words::about(message, &items);
    for (item, about) in open.part.items.iter_mut().zip(about) {
        if let ItemState::Back { words, .. } = &mut item.state
            && words.is_none()
        {
            *words = about;
        }
    }
}

/// Why the part can't start yet for the others that are on its items.
fn blocked(
    open: &OpenPart,
    makers: &Makers,
    busy: &[(PathBuf, ActivityState)],
) -> Option<&'static str> {
    if open
        .part
        .items
        .iter()
        .any(|it| makers.of(&it.item, None).is_some())
    {
        return Some(AT_WORK);
    }
    // Those in a project's main checkout may well not be at work on what is
    // checked out there.
    let folders = open.opening.items.iter().filter(|item| item.linked);
    let folders = folders.filter_map(|item| item.folder.as_deref());
    folders
        .filter_map(|folder| {
            let folder = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_owned());
            busy.iter().find(|(busy, _)| busy.starts_with(&folder))
        })
        .map(|(_, state)| {
            if state.waits_on_user() {
                ASKING
            } else {
                AT_WORK
            }
        })
        .next()
}

fn waiting(reason: &str) -> PartState {
    PartState::Waiting {
        reason: Some(reason.into()),
    }
}

fn not_started(reason: &str) -> PartState {
    PartState::NotStarted {
        reason: reason.into(),
    }
}

fn for_a_slot(limit: &LimitReached) -> String {
    match limit.limit {
        1 => "Starts when the agent at work is done".into(),
        limit => format!("Starts when one of the {limit} agents at work is done"),
    }
}
