//! Carries a conversation on under another account when the one it runs on is
//! used up during a turn.
//!
//! The courier judges on each pass which conversations a usage limit stops.
//! One that nobody chose an account for goes on under another account with
//! room: its process ends, a successor opens the same conversation there, and
//! one prompt asks it to finish what it was stopped in. The move runs on its
//! own thread, one at a time, since a provider takes seconds to start.
//!
//! The person always comes first. An interrupt or a close ends the
//! continuation, a message they send takes the move back or the place of the
//! prompt, and an account they chose is kept. What follows from that:
//!
//! - A stop is carried on once, while it is recent. The prompt is sent once,
//!   and one whose outcome is unknown is not sent again.
//! - A conversation doesn't return to an account it left before that account
//!   is back, so it can't go round between accounts that are used up.
//! - Of a conversation, nothing here is saved. A daemon that ends during a
//!   move leaves one the person can resume, never one that starts by itself.
//!
//! A conversation that keeps its account goes on elsewhere only where the
//! person [asks](continue_on) for it, and then keeps the account they chose.
//! That is the same move otherwise.
//!
//! An agent's run that a limit stops is [held](super::super::model::HeldRun)
//! in the registry instead, since its owner waits for how it ends. Once the
//! conversation can go on, the run is sent on as the same run. Where it can't,
//! the run fails with the limit that stopped it, and its owner is told at once.

use super::{
    EXECUTION_CLIENT, SharedHost, account_selection, announce, mailbox, now, registry, resume,
};
use crate::{
    account::{
        Account, AccountId,
        routing::{Hold, Selected},
    },
    agent::Provider,
    agent_execution::{Lineage, directory::UsageLimit},
    chat::{self, Command, runtime},
    host::{chat::Availability, model::HeldRun},
    model::{RunId, TerminalId},
    moment::{Calendar, timestamp_ms},
    terminal_ipc::{ProtocolErrorCode, ServerResponse, named::ChatContinueOnReply},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};

/// How old a stop may be and still be carried on. After longer, starting work
/// again by itself would surprise the person more than it helps them.
const RECENT: Duration = Duration::from_secs(10 * 60);
/// How long commands the agent left running in the background may still
/// finish before the move ends them.
const BACKGROUND_WORK: Duration = Duration::from_secs(3 * 60);
/// How soon to look again at a stop that could not be carried on yet.
const RETRY: Duration = Duration::from_secs(15);
/// How soon to look for an account again when none has room.
const RECHECK: Duration = Duration::from_secs(60);
/// How many moves of one stop may be refused before it is left as it is.
const ATTEMPTS: u8 = 4;
/// How long an account whose reset is unknown counts as used up.
const UNKNOWN_RESET: Duration = Duration::from_secs(60 * 60);
/// How long the move waits to be admitted before the original closes.
const PATIENCE: Duration = Duration::from_secs(35);
/// How long the successor's provider has to become ready, and to confirm the
/// settings the conversation had.
const READY: Duration = Duration::from_secs(20);
const CONFIRM: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(50);
/// How soon to look again at an agent whose run hasn't settled yet.
const SETTLING: Duration = Duration::from_secs(1);
/// How long a close waits for the move it interrupts: what a provider may take
/// to open the conversation, and then to be ready.
const CLOSE_WAIT: Duration = Duration::from_secs(60);
/// How long the person's own choice waits for another conversation's move.
const TURN_TO_MOVE: Duration = Duration::from_secs(30);

/// Why the person can't ask for a conversation's move again yet.
const ON_ITS_WAY: &str = "This conversation is already changing accounts.";

/// Why a conversation takes no message in a mode it wasn't in before.
const MODE_NOT_RESTORED: &str = "This conversation's permission mode could not be set after it changed accounts. Choose a permission mode, then send again.";
/// Why a conversation takes no settings while it is about to be given the ones
/// it had.
pub(in crate::host) const SETTINGS_ON_THE_WAY: &str =
    "The conversation is changing accounts. Change its settings once it has.";

#[derive(Default)]
pub(super) struct Continuations {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The stops being followed, by the conversation each stopped.
    stops: BTreeMap<TerminalId, Stop>,
    /// The turn up to which the person ended each conversation's work.
    ended: BTreeMap<TerminalId, Turn>,
    /// The turn each conversation was in, or was in last, when the person
    /// last wrote to it, and when that was. A later turn is their own.
    written: BTreeMap<TerminalId, (Turn, u64)>,
    /// The accounts each conversation left, and when each is back.
    left: BTreeMap<Lineage, BTreeMap<AccountId, u64>>,
    /// The permission mode each conversation, by its ID with its provider,
    /// had when its process closed, or was given since, until the next process
    /// has it. That starts in the mode the conversation was launched with,
    /// which can allow more.
    modes: BTreeMap<String, String>,
    /// The conversations the person asks to go on elsewhere, until each is
    /// answered, and whether they wrote to it since.
    pressed: BTreeMap<TerminalId, bool>,
    moving: Option<Moving>,
}

/// A turn of a conversation, in the process that ran it: a process counts its
/// own turns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Turn {
    instance: uuid::Uuid,
    number: u64,
}

impl Turn {
    /// The turn `chat` is in, or was in last.
    fn of(host: &SharedHost, chat: TerminalId) -> Option<Self> {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state.chats.get(&chat)?;
        Some(Self {
            instance: record.execution_instance(),
            number: record.handle().turn_generation(),
        })
    }

    /// Whether ending the work up to `self` ends `turn`.
    fn ends(&self, turn: &Self) -> bool {
        self.instance == turn.instance && self.number >= turn.number
    }
}

/// One turn a usage limit stopped.
#[derive(Clone, Copy)]
struct Stop {
    turn: Turn,
    at: u64,
    /// When the other accounts' usage was last read again for it.
    refreshed: Option<u64>,
    attempts: u8,
    next: Next,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Next {
    /// Look at it at this time, or on the next pass.
    Look(Option<u64>),
    /// Carried on, or left as it is.
    Settled,
}

struct Moving {
    source: TerminalId,
    /// The turn it carries on, for when the original's process is gone.
    turn: Turn,
    /// The process it goes on in, from just before that one starts. A window
    /// shows it before it was asked to go on.
    successor: Option<TerminalId>,
    /// The person closed the conversation, so neither process is to stay.
    closed: bool,
    /// A close that didn't wait for the move left it to end the process the
    /// conversation arrives in.
    ends: bool,
    /// The person wrote to the conversation, so it is asked nothing else.
    wrote: bool,
    done: Arc<Done>,
}

impl Moving {
    fn of(source: TerminalId, turn: Turn, done: &Arc<Done>) -> Self {
        Self {
            source,
            turn,
            successor: None,
            closed: false,
            ends: false,
            wrote: false,
            done: Arc::clone(done),
        }
    }

    fn carries(&self, chat: TerminalId) -> bool {
        self.source == chat || self.successor == Some(chat)
    }

    /// Whether `instance` is the process the conversation leaves. The next one
    /// can have the same ID.
    fn leaves(&self, instance: uuid::Uuid) -> bool {
        self.turn.instance == instance
    }
}

/// How the person ends a conversation's work.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ending {
    Interrupt,
    /// The close waits for a move, then ends the process it arrived in.
    Close,
    /// The move ends that process.
    CloseThere,
}

/// The end of a move, for a close that waits for it.
#[derive(Default)]
pub(in crate::host) struct Done {
    /// The conversation's process once the move has ended: `Some(None)` where
    /// it is still the original.
    ended: Mutex<Option<Option<chat::Session>>>,
    changed: Condvar,
}

impl Done {
    fn end(&self, successor: Option<chat::Session>) {
        *self.ended.lock().unwrap_or_else(|p| p.into_inner()) = Some(successor);
        self.changed.notify_all();
    }

    /// The process the conversation moved to, once the move has ended. `None`
    /// where it did not move.
    pub(in crate::host) fn wait(&self) -> Result<Option<chat::Session>, String> {
        let ended = self.ended.lock().unwrap_or_else(|p| p.into_inner());
        let (ended, _) = self
            .changed
            .wait_timeout_while(ended, CLOSE_WAIT, |ended| ended.is_none())
            .unwrap_or_else(|p| p.into_inner());
        ended.clone().ok_or_else(|| {
            "The conversation is still moving to another account. Try again when it has.".into()
        })
    }
}

/// What to do about a stop now.
enum Verdict {
    /// Nothing: this conversation stays where it is.
    Leave,
    /// Look again at this time, or at the next edge.
    Wait(Option<u64>),
    Move,
}

fn after(now: u64, wait: Duration) -> u64 {
    now.saturating_add(wait.as_millis() as u64)
}

impl Continuations {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether a conversation is on its way to another account, from before
    /// its original ends until it was asked to go on.
    pub(super) fn moving(&self) -> bool {
        self.state().moving.is_some()
    }

    /// The person ended the work of `chat` up to `turn`, or up to the turn a
    /// move carries on where its process is already gone. Returns the move
    /// the conversation is on its way with, if it is.
    fn end(&self, chat: TerminalId, turn: Option<Turn>, how: Ending) -> Option<Arc<Done>> {
        let mut state = self.state();
        let moving = state
            .moving
            .as_mut()
            .filter(|moving| moving.carries(chat))
            .map(|moving| {
                moving.closed |= how != Ending::Interrupt;
                moving.ends |= how == Ending::CloseThere;
                (moving.source, moving.turn, Arc::clone(&moving.done))
            });
        if let Some(turn) = turn {
            state.ended.insert(chat, turn);
        }
        let (source, carried, done) = moving?;
        // The move looks here before it asks for more, whichever of the two
        // processes the person ended.
        if source != chat || turn.is_none() {
            state.ended.insert(source, carried);
        }
        Some(done)
    }

    /// The person writes to `chat`. Returns whether it is on its way to
    /// another account, which it then doesn't leave its own for, or where it
    /// is asked nothing before they are answered.
    fn write(&self, chat: TerminalId, turn: Option<Turn>) -> bool {
        let mut state = self.state();
        if let Some(turn) = turn {
            state.written.insert(chat, (turn, now()));
        }
        if let Some(wrote) = state.pressed.get_mut(&chat) {
            *wrote = true;
        }
        state
            .moving
            .as_mut()
            .filter(|moving| moving.carries(chat))
            .map(|moving| moving.wrote = true)
            .is_some()
    }

    /// The next process of `conversation` is owed `mode`, or nothing.
    fn owe(&self, conversation: &str, mode: Option<&String>) {
        let mut state = self.state();
        match mode {
            Some(mode) => state.modes.insert(conversation.into(), mode.clone()),
            None => state.modes.remove(conversation),
        };
    }

    fn has_ended(&self, chat: TerminalId, turn: &Turn) -> bool {
        self.state()
            .ended
            .get(&chat)
            .is_some_and(|ended| ended.ends(turn))
    }

    /// A run in `chat` ended at the limit in `turn`. Its owner was told so and
    /// decides what comes next, so nothing up to there is carried on, however
    /// the stop is seen from now on. The person's own press isn't held up by
    /// that.
    fn leave(&self, chat: TerminalId, turn: Turn) {
        let mut state = self.state();
        if state.pressed.contains_key(&chat) {
            return;
        }
        if state
            .ended
            .get(&chat)
            .is_none_or(|ended| !ended.ends(&turn))
        {
            state.ended.insert(chat, turn);
        }
    }

    /// The last turn in `chat` that was not the person's own, for a run that
    /// stopped there at `stopped_ms`.
    fn last_turn_of_run(
        &self,
        host: &SharedHost,
        chat: TerminalId,
        stopped_ms: u64,
    ) -> Option<Turn> {
        let written = self.state().written.get(&chat).copied();
        written
            .filter(|(_, at)| *at >= stopped_ms)
            .map(|(turn, _)| turn)
            .or_else(|| Turn::of(host, chat))
    }

    /// Takes one step for each conversation `limits` says a usage limit
    /// stops. Returns when to look again.
    pub(super) fn step(
        &self,
        courier: &mailbox::Handle,
        host: &SharedHost,
        limits: &BTreeMap<TerminalId, UsageLimit>,
        now: u64,
    ) -> Option<u64> {
        let mut held = match held_runs(host) {
            Ok(held) => held,
            Err(error) => {
                tracing::warn!(%error, "cannot read the agent runs a usage limit stopped");
                return Some(after(now, RETRY));
            }
        };
        let open = self.follow(host, limits, now);
        if self.moving() {
            return None;
        }
        let mut due = self.settle_held(host, &mut held, limits, now);
        for (chat, stop) in open {
            let Some(limit) = limits.get(&chat) else {
                continue;
            };
            let run = held.get(&chat).map(|held| held.run);
            if run.is_none() && self.has_ended(chat, &stop.turn) {
                // The run it was ended at the limit just now.
                self.settle(chat, stop.turn, Next::Settled);
                continue;
            }
            let next = match self.judge(courier, host, chat, stop, run, now) {
                Ok(Verdict::Leave) => Next::Settled,
                Ok(Verdict::Wait(until)) => Next::Look(until),
                Ok(Verdict::Move) => {
                    if self.start(courier, host, chat, stop, run, limit) {
                        // Its end wakes the courier for the others.
                        return None;
                    }
                    Next::Look(Some(after(now, RETRY)))
                }
                Err(error) => {
                    tracing::warn!(%chat, %error, "cannot tell whether a limited conversation can go on under another account");
                    Next::Look(Some(after(now, RETRY)))
                }
            };
            self.settle(chat, stop.turn, next);
            if next == Next::Settled
                && let Some(run) = run
            {
                self.leave(chat, stop.turn);
                if !give_up(host, run) {
                    due = sooner(due, after(now, RETRY));
                }
            }
            if let Next::Look(Some(at)) = next {
                due = sooner(due, at);
            }
        }
        due
    }

    /// Decides the held runs whose conversation no limit stops any more, or
    /// has another process than the one it stopped in, or whose stop was
    /// already left as it is, and leaves in `held` those still undecided.
    /// Returns when to look again.
    fn settle_held(
        &self,
        host: &SharedHost,
        held: &mut BTreeMap<TerminalId, HeldRun>,
        limits: &BTreeMap<TerminalId, UsageLimit>,
        now: u64,
    ) -> Option<u64> {
        let mut due: Option<u64> = None;
        held.retain(|chat, held| {
            let settled = self
                .state()
                .stops
                .get(chat)
                .map(|stop| stop.next == Next::Settled);
            let handle = host
                .chat_presentation()
                .handle(*chat)
                .filter(|handle| !handle.is_completed());
            // Too old to start by itself, or a person took the agent over or
            // reopened its conversation, which may have other settings now.
            let until = after(held.stopped_ms, RECENT);
            let next = match (settled, handle) {
                _ if !held.may_go_on || now > until || held.session != *chat => None,
                // Followed, and looked at below.
                (Some(false), Some(_)) => Some(u64::MAX),
                (None, Some(handle)) => {
                    // The run and the limit are read apart, so one just
                    // stopped may show no limit yet.
                    let sure = after(held.stopped_ms, RETRY);
                    if limits.contains_key(chat) {
                        Some(u64::MAX)
                    } else if now < sure {
                        Some(sure)
                    } else if handle.takes_courier() {
                        if !go_on(host, held.run, *chat, chat::CONTINUE_PAST_LIMIT) {
                            due = sooner(due, after(now, RETRY));
                        }
                        return false;
                    } else {
                        Some(u64::MAX)
                    }
                }
                _ => None,
            };
            let Some(next) = next else {
                if let Some(turn) = self.last_turn_of_run(host, *chat, held.stopped_ms) {
                    self.leave(*chat, turn);
                }
                if !give_up(host, held.run) {
                    due = sooner(due, after(now, RETRY));
                }
                return false;
            };
            // One still undecided when it is too old ends then.
            due = sooner(due, next.min(until.saturating_add(1)));
            true
        });
        due
    }

    /// Brings the followed stops up to date with `limits`, and returns those
    /// to look at now. None while a conversation is moving.
    fn follow(
        &self,
        host: &SharedHost,
        limits: &BTreeMap<TerminalId, UsageLimit>,
        now: u64,
    ) -> Vec<(TerminalId, Stop)> {
        let presentation = host.chat_presentation();
        let stopped: Vec<_> = limits
            .keys()
            .filter_map(|id| {
                let (provider, handle) = presentation.provider_and_handle(*id)?;
                matches!(provider, Provider::Claude | Provider::Codex).then_some((
                    *id,
                    Turn::of(host, *id)?,
                    handle.finished_at()?,
                ))
            })
            .collect();
        let mut state = self.state();
        if state.moving.is_some() {
            return Vec::new();
        }
        state
            .ended
            .retain(|id, _| presentation.handle(*id).is_some());
        state
            .written
            .retain(|id, _| presentation.handle(*id).is_some());
        for accounts in state.left.values_mut() {
            accounts.retain(|_, back| *back > now);
        }
        state.left.retain(|_, accounts| !accounts.is_empty());
        let current: BTreeSet<_> = stopped.iter().map(|(id, ..)| *id).collect();
        state.stops.retain(|id, _| current.contains(id));
        let mut open = Vec::new();
        for (id, turn, at) in stopped {
            let ended = state.ended.get(&id).is_some_and(|ended| ended.ends(&turn));
            let stop = state
                .stops
                .entry(id)
                .and_modify(|stop| {
                    if (stop.turn, stop.at) != (turn, at) {
                        *stop = Stop::new(turn, at);
                    }
                })
                .or_insert_with(|| Stop::new(turn, at));
            if ended || now.saturating_sub(at) > RECENT.as_millis() as u64 {
                stop.next = Next::Settled;
            }
            if stop.next != Next::Settled {
                open.push((id, *stop));
            }
        }
        open
    }

    fn settle(&self, chat: TerminalId, turn: Turn, next: Next) {
        if let Some(stop) = self
            .state()
            .stops
            .get_mut(&chat)
            .filter(|stop| stop.turn == turn)
        {
            stop.next = next;
        }
    }

    /// Whether `stop` is one to carry on, and whether it can be now.
    fn judge(
        &self,
        courier: &mailbox::Handle,
        host: &SharedHost,
        chat: TerminalId,
        stop: Stop,
        run: Option<RunId>,
        now: u64,
    ) -> Result<Verdict, String> {
        if let Next::Look(Some(at)) = stop.next
            && at > now
        {
            return Ok(Verdict::Wait(Some(at)));
        }
        let Some((availability, handle)) = host.chat_presentation().availability_and_handle(chat)
        else {
            return Ok(Verdict::Leave);
        };
        if availability != Availability::Running
            || handle.is_read_only_history()
            || handle.confirmed_session_id().is_none()
        {
            return Ok(Verdict::Leave);
        }
        // A run it refused is sent its own prompt.
        if run.is_none() && refused_before_it_began(handle.failure().as_deref()) {
            return Ok(Verdict::Leave);
        }
        let session = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            let Some(record) = state.chats.get(&chat) else {
                return Ok(Verdict::Leave);
            };
            if record.paired_terminal.is_some() || record.returning_terminal() {
                // It runs in a terminal too, which keeps the account it has.
                return Ok(Verdict::Leave);
            }
            if state.chat_spawning.contains_key(&chat) || state.chat_handoffs.contains_key(&chat) {
                return Ok(Verdict::Wait(Some(after(now, RETRY))));
            }
            record.current_session()
        };
        if session.launch.session_id.is_none() {
            return Ok(Verdict::Leave);
        }
        {
            let registry = registry(host)?;
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(agent) = registry.agent_for_session(chat)?
                && !agent.closed
                && !registry.agent_is_interactive(agent.id)?
                && run.is_none()
            {
                // Its owner follows its runs, which a prompt outside them
                // would leave behind. The registry holds the run that can go
                // on once its provider's report of the stop has settled,
                // which may have been since `run` was read.
                return Ok(
                    if registry.agent_has_unsettled_work(agent.id)?
                        || registry.agent_waits_at_limit(agent.id)?
                    {
                        Verdict::Wait(Some(after(now, SETTLING)))
                    } else {
                        Verdict::Leave
                    },
                );
            }
        }
        if account_selection::hold(host, &session)? == Hold::Pinned {
            return Ok(Verdict::Leave);
        }
        if !handle.stops_schedule()
            && handle
                .schedule_pending_until()
                .is_some_and(|until| until > now)
        {
            // Its provider keeps the schedule in the process a move closes.
            // One cagents keeps follows the conversation.
            return Ok(Verdict::Leave);
        }
        if mailbox::defers_for_update(host) {
            // The release of the update wakes the courier.
            return Ok(Verdict::Wait(None));
        }
        if !handle.takes_courier() || !handle.requests().is_empty() {
            // A message the person queued goes first, and a question waits
            // for its answer. Either ends in an edge.
            return Ok(Verdict::Wait(None));
        }
        if !handle.background_subagents().is_empty()
            || handle.background_tasks().is_some_and(|tasks| tasks > 0)
                && now < after(stop.at, BACKGROUND_WORK)
        {
            return Ok(Verdict::Wait(Some(after(now, RETRY))));
        }
        if host.held_followups().is_held(chat)
            && let Some(until) = courier.yields(chat, now)
        {
            return Ok(Verdict::Wait(Some(until)));
        }
        Ok(Verdict::Move)
    }

    /// Takes the one move there can be at a time. False while there is one.
    fn claim(&self, moving: Moving) -> bool {
        let mut state = self.state();
        let free = state.moving.is_none();
        if free {
            state.moving = Some(moving);
        }
        free
    }

    /// Moves `chat` on a thread of its own. False where none could be
    /// started. Where the person's own move came first, this one waits for
    /// the end of that, which wakes the courier as its own would.
    fn start(
        &self,
        courier: &mailbox::Handle,
        host: &SharedHost,
        chat: TerminalId,
        stop: Stop,
        run: Option<RunId>,
        limit: &UsageLimit,
    ) -> bool {
        let done = Arc::new(Done::default());
        if !self.claim(Moving::of(chat, stop.turn, &done)) {
            return true;
        }
        let (courier, host, limit) = (courier.clone(), Arc::clone(host), limit.clone());
        let ended = Arc::clone(&done);
        let worker = std::thread::Builder::new()
            .name("account-continue".into())
            .spawn(move || {
                let attempt = Attempt {
                    host: &host,
                    continuations: courier.continuations(),
                    chat,
                    stop,
                    run,
                    limit: &limit,
                    pick: None,
                };
                attempt.carry(&ended);
                courier.wake();
            });
        if let Err(error) = worker {
            tracing::warn!(%chat, %error, "cannot move a limited conversation to another account");
            self.state().moving = None;
            done.end(None);
            return false;
        }
        true
    }

    /// The person asks for `chat` to go on elsewhere. What they ended of it
    /// before doesn't count for that, and what they do from here on does.
    /// `None` where it is on its way already.
    fn press(&self, chat: TerminalId) -> Option<Press<'_>> {
        let mut state = self.state();
        if state.pressed.contains_key(&chat)
            || state
                .moving
                .as_ref()
                .is_some_and(|moving| moving.carries(chat))
        {
            return None;
        }
        state.pressed.insert(chat, false);
        Some(Press {
            continuations: self,
            chat,
            ended: state.ended.remove(&chat),
        })
    }

    /// Ends the move. Returns whether a close left the conversation's next
    /// process to it. One that comes later finds that process itself.
    fn finish(&self, chat: TerminalId, stop: Stop, outcome: &Outcome) -> bool {
        let mut state = self.state();
        let closes = state.moving.take().is_some_and(|moving| moving.ends);
        if let Some(followed) = state
            .stops
            .get_mut(&chat)
            .filter(|followed| followed.turn == stop.turn)
        {
            followed.next = outcome.next;
            followed.refreshed = outcome.refreshed.or(followed.refreshed);
            followed.attempts += u8::from(outcome.refused);
            if followed.attempts >= ATTEMPTS {
                followed.next = Next::Settled;
            }
        }
        closes
    }
}

/// One press of the person's, until it is answered.
struct Press<'a> {
    continuations: &'a Continuations,
    chat: TerminalId,
    /// What they had ended before it, which counts again after it.
    ended: Option<Turn>,
}

impl Press<'_> {
    /// Takes the move of the conversation, which `turn` stopped, once no
    /// other one is moving. False where the person did something else with it
    /// meanwhile.
    fn reserve(&self, turn: Turn, done: &Arc<Done>) -> Result<bool, String> {
        let until = Instant::now() + TURN_TO_MOVE;
        loop {
            {
                let mut state = self.continuations.state();
                let ended = state.ended.get(&self.chat);
                if ended.is_some_and(|ended| ended.ends(&turn)) || state.pressed[&self.chat] {
                    return Ok(false);
                }
                match &state.moving {
                    None => {
                        state.moving = Some(Moving::of(self.chat, turn, done));
                        return Ok(true);
                    }
                    Some(moving) if moving.carries(self.chat) => return Err(ON_ITS_WAY.into()),
                    Some(_) => {}
                }
            }
            if Instant::now() >= until {
                return Err(
                    "Another conversation is changing accounts. Try again in a moment.".into(),
                );
            }
            std::thread::sleep(POLL);
        }
    }
}

impl Drop for Press<'_> {
    fn drop(&mut self) {
        let mut state = self.continuations.state();
        state.pressed.remove(&self.chat);
        if let Some(ended) = self.ended {
            state.ended.entry(self.chat).or_insert(ended);
        }
    }
}

impl Stop {
    fn new(turn: Turn, at: u64) -> Self {
        Self {
            turn,
            at,
            refreshed: None,
            attempts: 0,
            next: Next::Look(None),
        }
    }
}

/// How an attempt to carry a conversation on ended.
struct Outcome {
    next: Next,
    /// When the other accounts' usage was read again, if it was.
    refreshed: Option<u64>,
    /// Whether the move was refused before it changed anything.
    refused: bool,
    /// The process that now runs the conversation, where it moved.
    successor: Option<chat::Session>,
    end: End,
}

/// Where a conversation was left, for the person who asked for its move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// Where it was.
    Stayed,
    /// Where it was, since the other account has no room.
    NoRoom,
    /// Where it was, in another process: the other account couldn't run it.
    Reopened,
    /// Nowhere: the other account couldn't run it, and then its own didn't.
    Stopped,
    /// On the other account, asked nothing.
    Moved,
    /// On the other account, asked to go on.
    Asked,
}

impl Outcome {
    fn left(next: Next) -> Self {
        Self {
            next,
            refreshed: None,
            refused: false,
            successor: None,
            end: End::Stayed,
        }
    }

    fn refused() -> Self {
        Self {
            refused: true,
            ..Self::left(Next::Look(Some(after(now(), RETRY))))
        }
    }
}

/// One attempt to carry `chat` on, on its own thread.
struct Attempt<'a> {
    host: &'a SharedHost,
    continuations: &'a Continuations,
    chat: TerminalId,
    stop: Stop,
    /// The held run whose turn the limit stopped, where it was an agent's.
    run: Option<RunId>,
    limit: &'a UsageLimit,
    /// What the person asked for, where the move is theirs.
    pick: Option<Pick<'a>>,
}

/// The person's choice of where a conversation goes on.
#[derive(Clone, Copy)]
struct Pick<'a> {
    account: &'a AccountId,
    /// Whether its provider refused the turn before it began, so there is
    /// nothing in the conversation to go on with.
    unsent: bool,
}

/// The account a conversation goes on under.
struct Choice {
    account: Account,
    left: AccountId,
    /// What to tell the reader.
    notice: String,
    reservation: account_selection::ReservationGuard,
}

/// The settings a conversation keeps when it moves.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Kept {
    model: Option<String>,
    reasoning: Option<String>,
    permission_mode: Option<String>,
}

impl Kept {
    fn of(snapshot: &chat::Snapshot) -> Self {
        Self {
            model: snapshot.selected_model.clone(),
            reasoning: snapshot.reasoning.clone(),
            permission_mode: snapshot.permission_mode.clone(),
        }
    }

    /// What `shown` still has to be told to match, in the order a provider
    /// takes it.
    fn commands(&self, shown: &Self) -> Vec<Command> {
        let mut commands = Vec::new();
        if (&self.model, &self.reasoning) != (&shown.model, &shown.reasoning)
            && let Some(model) = &self.model
        {
            commands.push(Command::SetModel {
                model: model.clone(),
                reasoning: self.reasoning.clone(),
            });
        }
        if self.permission_mode != shown.permission_mode
            && let Some(mode) = &self.permission_mode
        {
            commands.push(Command::SetPermissionMode { mode: mode.clone() });
        }
        commands
    }
}

impl Attempt<'_> {
    /// Makes the attempt and ends the move it reserved, then tells `ended`.
    /// Returns where the conversation was left, or `None` where that is what
    /// the person did meanwhile.
    fn carry(&self, ended: &Done) -> Option<End> {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.run()))
            .unwrap_or_else(|_| Outcome::left(Next::Settled));
        if outcome.next == Next::Settled
            && let Some(run) = self.run
        {
            // Before the next look, which would send a run still held on from
            // wherever its conversation is by then.
            self.continuations.leave(self.chat, self.stop.turn);
            give_up(self.host, run);
        }
        let yielded = self.ended() || self.wrote();
        let closes = self.continuations.finish(self.chat, self.stop, &outcome);
        if closes && let Some(successor) = &outcome.successor {
            close_arrived(self.host, successor);
        }
        ended.end(outcome.successor);
        (outcome.end == End::Asked || !yielded).then_some(outcome.end)
    }

    fn ended(&self) -> bool {
        // Whoever ends an agent's work ends the run that waits.
        self.continuations.has_ended(self.chat, &self.stop.turn)
            || self.run.is_some_and(|run| !may_go_on(self.host, run))
    }

    /// What the person did about the conversation while it moves.
    fn during(&self, did: impl Fn(&Moving) -> bool) -> bool {
        self.continuations.state().moving.as_ref().is_some_and(did)
    }

    fn wrote(&self) -> bool {
        self.during(|moving| moving.wrote)
    }

    fn run(&self) -> Outcome {
        let chat = self.chat;
        let source = {
            let state = self.host.lock().unwrap_or_else(|p| p.into_inner());
            match state.chats.get(&chat) {
                Some(record) => (record.current_session(), record.handle()),
                None => return Outcome::left(Next::Settled),
            }
        };
        let (source, original) = source;
        let Some(snapshot) = original.snapshot(None) else {
            return Outcome::refused();
        };
        let kept = Kept::of(&snapshot);
        let mut refreshed = None;
        let choice = match self.choose(&source, &kept, &mut refreshed) {
            Ok(Some(choice)) => choice,
            Ok(None) => {
                // A run's owner may be waiting for it, and can do more about
                // it than wait for an account to have room.
                let next = if self.run.is_some() {
                    Next::Settled
                } else {
                    Next::Look(Some(after(now(), RECHECK)))
                };
                return Outcome {
                    refreshed,
                    end: End::NoRoom,
                    ..Outcome::left(next)
                };
            }
            Err(error) => {
                tracing::warn!(%chat, %error, "cannot choose another account for a limited conversation");
                return Outcome {
                    refreshed,
                    ..Outcome::refused()
                };
            }
        };
        if self.ended() || self.wrote() {
            return Outcome::left(Next::Settled);
        }
        if self.pick.is_some() {
            // The person directs it from here on, as where they write to it.
            // Only now, since a conversation that stays is still its owner's.
            match mailbox::with_control(self.host, || super::ownership::take_over(self.host, chat))
            {
                Some(Ok(())) => {}
                Some(Err(error)) => {
                    tracing::warn!(%chat, %error, "cannot take a limited agent over to move it");
                    return Outcome::refused();
                }
                None => return Outcome::refused(),
            }
            // Its owner's run ends here, and doesn't go along.
            match held_runs(self.host) {
                Ok(held) => {
                    if let Some(held) = held.get(&chat) {
                        give_up(self.host, held.run);
                    }
                }
                Err(error) => {
                    tracing::warn!(%chat, %error, "cannot read the run a usage limit holds");
                }
            }
        }
        let mut outcome = self.move_to(&source, &original, choice, &kept);
        outcome.refreshed = refreshed;
        outcome
    }

    /// The account to go on under. Where what is known of the others shows
    /// none with room, reads their usage once for each stop, and once more
    /// for each reset that has passed since.
    fn choose(
        &self,
        source: &chat::Session,
        kept: &Kept,
        refreshed: &mut Option<u64>,
    ) -> Result<Option<Choice>, String> {
        let provider = source.launch.provider;
        let model = super::settings::normalize_recorded_model(provider, kept.model.clone());
        let effort = kept.reasoning.as_deref();
        let lineage = self.lineage()?;
        loop {
            let accounts = account_selection::AccountSelection::installation()?.for_conversation();
            let Some(current) = accounts.running(self.host, source) else {
                return Ok(None);
            };
            let mut left: BTreeSet<_> = self
                .continuations
                .state()
                .left
                .get(&lineage)
                .into_iter()
                .flat_map(|accounts| accounts.keys().cloned())
                .collect();
            if let Some(pick) = &self.pick {
                left = accounts.but(pick.account);
            }
            left.insert(current.id());
            let reservations = Arc::clone(self.host.account_reservations());
            let mut routing = account_selection::Routing::lock(&reservations);
            let accounts = accounts.with_load(self.host, &mut routing);
            if let Some(Selected {
                account, decision, ..
            }) = accounts.select_elsewhere(provider, &left, model.as_deref(), effort)
            {
                let notice = notice(
                    accounts.label(&account),
                    accounts.label(&current),
                    self.limit.resets_at,
                    &Calendar::now(),
                );
                let reservation = routing.reserve(
                    &account,
                    accounts.proposal().autonomous,
                    accounts.now(),
                    decision,
                );
                return Ok(Some(Choice {
                    account,
                    left: current.id(),
                    notice,
                    reservation,
                }));
            }
            drop(routing);
            if refreshed.is_some() {
                return Ok(None);
            }
            let Some(refresh) =
                accounts.prepare_refresh_elsewhere(self.host, provider, &left, self.stop.refreshed)
            else {
                return Ok(None);
            };
            *refreshed = Some(accounts.now());
            refresh.run(self.host).map_err(|error| error.message)?;
        }
    }

    fn lineage(&self) -> Result<Lineage, String> {
        Ok(registry(self.host)?
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session_lineage(self.chat)?
            .unwrap_or(Lineage(self.chat)))
    }

    /// Closes the conversation's process and opens it again under `choice`,
    /// then asks it to go on.
    fn move_to(
        &self,
        source: &chat::Session,
        original: &runtime::Handle,
        choice: Choice,
        kept: &Kept,
    ) -> Outcome {
        let chat = self.chat;
        let lineage = match self.lineage() {
            Ok(lineage) => lineage,
            Err(error) => {
                tracing::warn!(%chat, %error, "cannot read a limited conversation's lineage");
                return Outcome::refused();
            }
        };
        let mut replacement = source.account_successor();
        if self.pick.is_some() && account_selection::hold(self.host, source) != Ok(Hold::Preferred)
        {
            // It stays where the person put it, as it did where it was.
            Hold::Pinned.record(&mut replacement.launch.recipe);
        } else if Hold::recorded(&replacement.launch.recipe).is_none() {
            // Its account told that nobody had chosen one. The next can't.
            Hold::Preferred.record(&mut replacement.launch.recipe);
        }
        if let Err(error) = choice.account.bind_launch(&mut replacement.launch.recipe) {
            tracing::warn!(%chat, %error, "cannot bind a limited conversation to another account");
            return Outcome::left(Next::Settled);
        }
        if !chat::is_account_recovery(source, &replacement) {
            tracing::warn!(%chat, "a limited conversation can't keep its launch settings under another account");
            return Outcome::left(Next::Settled);
        }
        let ended_commands = original.background_tasks().unwrap_or(0);
        let successor = replacement.id;
        // Mail for the conversation waits for the prompt that carries it on,
        // as it would for the person's own message.
        let _first = First::hold(self.host, successor);
        if let Some(moving) = &mut self.continuations.state().moving {
            moving.successor = Some(successor);
        }
        let started = match self.recover(source, original, replacement, kept) {
            Ok(started) => started,
            Err(outcome) => return *outcome,
        };
        choice.reservation.bind_chat(successor);
        {
            let back = self
                .limit
                .resets_at
                .and_then(|at| u64::try_from(at).ok())
                .map_or_else(|| after(now(), UNKNOWN_RESET), |at| at.saturating_mul(1000));
            self.continuations
                .state()
                .left
                .entry(lineage)
                .or_default()
                .insert(choice.left, back);
        }
        match registry(self.host) {
            Ok(registry) => {
                resume::save_pane(self.host, &registry, source, &started);
                announce(self.host, &registry);
            }
            Err(error) => {
                tracing::warn!(%chat, %error, "a moved conversation's pane still names its stopped process");
            }
        }
        if self.during(|moving| moving.closed) {
            // Nothing is asked of it, so it needs no settings.
            return Outcome {
                successor: Some(started),
                end: End::Moved,
                ..Outcome::left(Next::Settled)
            };
        }
        let prompt = (!self.pick.is_some_and(|pick| pick.unsent))
            .then(|| chat::continue_on_account(&choice.notice, ended_commands));
        let end = match self.ask(&started, kept, prompt) {
            Ok(true) => {
                tracing::info!(%chat, successor = %started.id, "carried a conversation on under another account");
                End::Asked
            }
            Ok(false) => {
                tracing::info!(%chat, successor = %started.id, "a moved conversation was not asked to go on: the person came first, or it has nothing to go on with");
                End::Moved
            }
            Err(error) => {
                tracing::warn!(%chat, successor = %started.id, %error, "a moved conversation could not be asked to go on");
                End::Moved
            }
        };
        Outcome {
            successor: Some(started),
            end,
            ..Outcome::left(Next::Settled)
        }
    }

    fn recover(
        &self,
        source: &chat::Session,
        original: &runtime::Handle,
        replacement: chat::Session,
        kept: &Kept,
    ) -> Result<chat::Session, Box<Outcome>> {
        let chat = self.chat;
        let gate = Arc::clone(
            &self
                .host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .control_gate,
        );
        let Some(shared) = gate.shared_or_exit() else {
            return Err(Outcome::left(Next::Settled).into());
        };
        if crate::host::client::ensure_control_open(self.host).is_err()
            || mailbox::defers_for_update(self.host)
        {
            return Err(Outcome::left(Next::Look(Some(after(now(), RETRY)))).into());
        }
        // The original closes only as it is now: at rest after the turn that
        // was stopped, with nothing sent to it since. One whose settings
        // changed while an account was chosen is looked at again with those.
        let Some(snapshot) = original.snapshot(None) else {
            return Err(Outcome::refused().into());
        };
        let generation = snapshot.generation;
        if Turn::of(self.host, chat) != Some(self.stop.turn)
            || !original.takes_courier()
            || Kept::of(&snapshot) != *kept
        {
            return Err(Outcome::left(Next::Look(None)).into());
        }
        // Called under the control gate's own lock, where the registry can't be
        // read. A held run that ended without its conversation is left alone
        // when the time comes to send it on.
        let withdrawn = || self.continuations.has_ended(chat, &self.stop.turn) || self.wrote();
        // From before a process that starts in the launch's mode can be
        // reached, nothing begins a turn in that mode.
        let conversation = source.launch.session_id.as_deref().unwrap_or_default();
        self.continuations
            .owe(conversation, kept.permission_mode.as_ref());
        let recovered = super::super::chat::recover_account(
            self.host,
            EXECUTION_CLIENT,
            source.clone(),
            replacement,
            Some(super::super::chat::AutomaticSwitch {
                generation,
                shared: Some(shared),
                until: Instant::now() + PATIENCE,
                withdrawn: &withdrawn,
                chosen: self.pick.is_some(),
            }),
            original.execution_environment(),
        );
        let failure = match recovered {
            Ok(ServerResponse::ChatAttached { session, .. }) => return Ok(session),
            Ok(_) => "The daemon did not attach the moved conversation".to_owned(),
            Err(failure) => {
                if !original.is_completed() {
                    self.continuations.owe(conversation, None);
                    if withdrawn() {
                        return Err(Outcome::left(Next::Settled).into());
                    }
                    if failure.code != ProtocolErrorCode::NotAdmitted {
                        tracing::info!(%chat, error = %failure.message, "a limited conversation could not move to another account yet");
                    }
                    return Err(Outcome::refused().into());
                }
                failure.message
            }
        };
        tracing::warn!(%chat, error = %failure, "a limited conversation stopped on its way to another account; reopening it where it was");
        if self.during(|moving| moving.closed) {
            return Err(Outcome::left(Next::Settled).into());
        }
        if let Some(run) = self.run {
            // The queue behind it, or its owner's next prompt, reopens it.
            give_up(self.host, run);
            return Err(Outcome::left(Next::Settled).into());
        }
        // The switch gave its admission up when it failed.
        let reopened = mailbox::with_control(self.host, || {
            resume::reopen(self.host, source, resume::Basis::Prompt)
        })
        .unwrap_or_else(|| Err("the daemon is closing or updating".into()));
        match reopened {
            Ok(reopened) => {
                let session = reopened.session;
                if let Some(moving) = &mut self.continuations.state().moving {
                    moving.successor = Some(session.id);
                }
                if let Err(error) = self
                    .handle(&session)
                    .and_then(|handle| self.restore(&session, &handle, kept))
                {
                    tracing::warn!(%chat, successor = %session.id, %error, "a reopened conversation doesn't have the settings it had");
                }
                Err(Box::new(Outcome {
                    successor: Some(session),
                    end: End::Reopened,
                    ..Outcome::left(Next::Settled)
                }))
            }
            Err(error) => {
                tracing::warn!(%chat, %error, "a limited conversation could not be reopened after its move failed");
                Err(Box::new(Outcome {
                    end: End::Stopped,
                    ..Outcome::left(Next::Settled)
                }))
            }
        }
    }

    fn handle(&self, session: &chat::Session) -> Result<runtime::Handle, String> {
        self.host
            .chat_presentation()
            .handle(session.id)
            .ok_or_else(|| "the conversation is no longer hosted".into())
    }

    /// Gives `started` the settings its conversation had. Until it has the
    /// permission mode, it still owes that one.
    fn restore(
        &self,
        started: &chat::Session,
        handle: &runtime::Handle,
        kept: &Kept,
    ) -> Result<(), String> {
        let ready = until(READY, handle, |snapshot| snapshot.ready)
            .ok_or("its provider did not become ready")?;
        let commands = kept.commands(&Kept::of(&ready));
        if !commands.is_empty() {
            for command in commands {
                handle.try_command(command).map_err(String::from)?;
            }
            until(CONFIRM, handle, |snapshot| {
                kept.commands(&Kept::of(snapshot)).is_empty()
            })
            .ok_or("its provider did not confirm the settings the conversation had")?;
        }
        if let Some(conversation) = &started.launch.session_id {
            self.continuations.owe(conversation, None);
        }
        Ok(())
    }

    /// Sends `prompt`, if any, to the moved conversation once it has the
    /// settings it had, unless the person has ended it or written first.
    fn ask(
        &self,
        started: &chat::Session,
        kept: &Kept,
        prompt: Option<String>,
    ) -> Result<bool, String> {
        let handle = self.handle(started)?;
        let turn = handle.turn_generation();
        self.restore(started, &handle, kept)?;
        let Some(prompt) = prompt else {
            return Ok(false);
        };
        // An update that began meanwhile waits for this move to end.
        mailbox::with_open_control(self.host, || {
            if self.ended() || self.wrote() || handle.turn_generation() != turn {
                return Ok(false);
            }
            if let Some(run) = self.run {
                // The courier sends it, as it does any run in the queue.
                return registry(self.host)?
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .carry_on_held_run(run, started.id, &prompt);
            }
            super::submit_work(Some(self.host), started.id, &handle, || {
                handle.try_courier_prompt(prompt, runtime::CourierEntry::Prompt)
            })
            .map_err(String::from)?;
            // An interrupt between the look above and the prompt reached the
            // process before there was a turn to interrupt.
            if self.ended() {
                handle
                    .try_command(Command::Interrupt)
                    .map_err(String::from)?;
            }
            Ok(true)
        })
        .unwrap_or_else(|| Err("the daemon is closing".into()))
    }
}

/// Moves `chat`, which a usage limit stopped, to `account`, as the person
/// asked, and has it go on with its turn there. Returns once it was asked to,
/// or once it is known that it won't be.
pub(in crate::host) fn continue_on(
    host: &SharedHost,
    chat: TerminalId,
    account: &AccountId,
) -> ChatContinueOnReply {
    asked_to_continue_on(host, chat, account).unwrap_or_else(ChatContinueOnReply::Stayed)
}

/// [`continue_on`], or why the conversation isn't on `account`.
fn asked_to_continue_on(
    host: &SharedHost,
    chat: TerminalId,
    account: &AccountId,
) -> Result<ChatContinueOnReply, String> {
    let courier = host
        .services()
        .mailbox()
        .ok_or("cagents can't move conversations now. Restart cagents, then try again.")?;
    let press = courier.continuations().press(chat).ok_or(ON_ITS_WAY)?;
    let gone = "This conversation isn't open any more. Reopen it, then try again.";
    let turn = Turn::of(host, chat).ok_or(gone)?;
    let (provider, handle) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state.chats.get(&chat).ok_or(gone)?;
        (record.session().launch.provider, record.handle())
    };
    // The process it left has the same failure. Only where it went can move.
    if handle.is_completed() {
        return Err(gone.into());
    }
    let limit = super::current_chat_limit(provider, &handle);
    let unsent = refused_before_it_began(handle.failure().as_deref());
    if limit.is_none() && !unsent {
        return Err(
            "This conversation isn't stopped at a usage limit any more. Send a message to go on."
                .into(),
        );
    }
    let limit = limit.unwrap_or_else(|| UsageLimit {
        summary: String::new(),
        reset: None,
        resets_at: None,
    });
    stays_for(host, chat, &handle)?;
    let done = Arc::new(Done::default());
    if !press.reserve(turn, &done)? {
        return Ok(ChatContinueOnReply::Withdrawn);
    }
    let attempt = Attempt {
        host,
        continuations: courier.continuations(),
        chat,
        stop: Stop::new(turn, handle.finished_at().unwrap_or_else(now)),
        run: None,
        limit: &limit,
        pick: Some(Pick { account, unsent }),
    };
    let end = attempt.carry(&done);
    drop(press);
    // For the moves that waited for this one.
    courier.wake();
    let stayed = match end {
        None => return Ok(ChatContinueOnReply::Withdrawn),
        Some(End::Asked) => return Ok(ChatContinueOnReply::Continued),
        Some(End::Moved) => return Ok(ChatContinueOnReply::Moved),
        // It has something else to do by now, such as a message that waited
        // for it.
        Some(End::Stayed) if Turn::of(host, chat).is_some_and(|now| now != turn) => {
            return Ok(ChatContinueOnReply::Withdrawn);
        }
        Some(End::Stayed) => {
            "The conversation couldn't move to that account now. It is still where it was. Try again in a moment."
        }
        Some(End::NoRoom) => {
            "That account has no usage left right now. The conversation stays where it is."
        }
        Some(End::Reopened) => {
            "That account couldn't open the conversation, so it was reopened where it was. Send a message to go on."
        }
        Some(End::Stopped) => {
            "That account couldn't open the conversation, and it has stopped. Resume it to go on."
        }
    };
    Err(stayed.into())
}

/// Refuses the person's move of `chat` where it would end or lose work, and
/// says what to do about it.
fn stays_for(host: &SharedHost, chat: TerminalId, handle: &runtime::Handle) -> Result<(), String> {
    let refusal = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state
            .chats
            .get(&chat)
            .ok_or("This conversation isn't open any more. Reopen it, then try again.")?;
        let launch = record.current_session().launch;
        if !matches!(launch.provider, Provider::Claude | Provider::Codex) {
            Some("This provider's conversations can't change accounts.")
        } else if record.paired_terminal.is_some() || record.returning_terminal() {
            Some(
                "This conversation is also open in a terminal, which keeps its account. Close that terminal, then try again.",
            )
        } else if state.chat_spawning.contains_key(&chat) || state.chat_handoffs.contains_key(&chat)
        {
            Some("This conversation is still starting. Try again in a moment.")
        } else if launch.session_id.is_none() {
            Some("This conversation has nothing saved to continue yet. Send a message instead.")
        } else {
            None
        }
    };
    let refusal = refusal.or_else(|| {
        if !handle.requests().is_empty() {
            Some("This conversation is waiting for your answer. Answer it first.")
        } else if !handle.background_subagents().is_empty() {
            Some("A subagent is still working here. Try again once it finishes, so its work isn't lost.")
        } else if !handle.takes_courier() {
            Some("This conversation is working or has a message waiting. Try again once it stops.")
        } else if !handle.stops_schedule()
            && handle
                .schedule_pending_until()
                .is_some_and(|until| until > now())
        {
            Some("This conversation's provider has something scheduled in it, which moving it would cancel. Cancel that first, or wait for it.")
        } else {
            None
        }
    });
    refusal.map_or(Ok(()), |refusal| Err(refusal.into()))
}

/// The runs a usage limit stopped, by the conversation each was in. Only an
/// agent with a conversation has one held.
fn held_runs(host: &SharedHost) -> Result<BTreeMap<TerminalId, HeldRun>, String> {
    Ok(registry(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .held_agent_runs()?
        .into_iter()
        .filter_map(|held| Some((held.agent.session.as_ref()?.id(), held)))
        .collect())
}

/// Ends every run held at a usage limit where no courier could be started, now
/// and from here on, since nothing would decide how one goes on.
pub(in crate::host) fn without_courier(host: &SharedHost) {
    host.services().fail_mailbox();
    give_up_undecided(host);
}

/// Ends the held runs once no courier will decide them. One that can't be
/// recorded as ended is tried again at the next change an agent announces.
pub(super) fn give_up_undecided(host: &SharedHost) {
    if !host.services().mailbox_failed() {
        return;
    }
    match held_runs(host) {
        Ok(held) => {
            for held in held.values() {
                give_up(host, held.run);
            }
        }
        Err(error) => {
            tracing::warn!(%error, "cannot read the agent runs a usage limit stopped");
        }
    }
}

fn may_go_on(host: &SharedHost, run: RunId) -> bool {
    registry(host).is_ok_and(|registry| {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .held_run_may_go_on(run)
            .unwrap_or(false)
    })
}

/// The earlier of `due`, if anything is, and `at`.
fn sooner(due: Option<u64>, at: u64) -> Option<u64> {
    Some(due.map_or(at, |due| due.min(at)))
}

/// Fails the held `run` with the limit that stopped it. False where that
/// could not be recorded.
fn give_up(host: &SharedHost, run: RunId) -> bool {
    change(host, run, |registry| registry.give_up_held_run(run, now()))
}

/// Has the held `run` go on in `chat` with `prompt`. False where that could
/// not be recorded.
fn go_on(host: &SharedHost, run: RunId, chat: TerminalId, prompt: &str) -> bool {
    change(host, run, |registry| {
        registry.carry_on_held_run(run, chat, prompt)
    })
}

/// Tells everyone watching the agents, the courier included, of a held run
/// that `settle` changed. False where it failed to.
fn change(
    host: &SharedHost,
    run: RunId,
    settle: impl FnOnce(&mut super::super::model::Registry) -> Result<bool, String>,
) -> bool {
    let changed = registry(host).and_then(|registry| {
        let changed = settle(&mut registry.lock().unwrap_or_else(|p| p.into_inner()))?;
        if changed {
            announce(host, &registry);
        }
        Ok(changed)
    });
    match changed {
        Ok(true) => {
            if let Some(courier) = host.services().mailbox() {
                courier.wake();
            }
            true
        }
        Ok(false) => true,
        Err(error) => {
            tracing::warn!(%run, %error, "cannot settle an agent run a usage limit stopped");
            false
        }
    }
}

/// Whether the provider refused the turn that ended in `failure` before it
/// began. The conversation doesn't have its message then, so there is nothing
/// in it to go on with. The person still sees the message, to send it again.
fn refused_before_it_began(failure: Option<&str>) -> bool {
    failure.is_some_and(|failure| failure.starts_with(chat::CODEX_REFUSED_PREFIX))
}

/// The person interrupts `chat`, so what it was doing stays stopped.
pub(in crate::host) fn interrupted(host: &SharedHost, chat: TerminalId) {
    if let Some(courier) = host.services().mailbox() {
        courier
            .continuations()
            .end(chat, Turn::of(host, chat), Ending::Interrupt);
    }
}

/// The person closes `chat`. Returns the move to wait for before the close, if
/// the conversation is on its way to another account.
pub(in crate::host) fn closed(host: &SharedHost, chat: TerminalId) -> Option<Arc<Done>> {
    let courier = host.services().mailbox()?;
    courier
        .continuations()
        .end(chat, Turn::of(host, chat), Ending::Close)
}

/// The person closes `chat` and doesn't wait for a move it is on, which then
/// closes the process it arrives in. Returns whether it is on one.
pub(in crate::host) fn closed_wherever(host: &SharedHost, chat: TerminalId) -> bool {
    host.services().mailbox().is_some_and(|courier| {
        courier
            .continuations()
            .end(chat, Turn::of(host, chat), Ending::CloseThere)
            .is_some()
    })
}

/// Closes `session`, where a conversation arrived that was closed on its way.
fn close_arrived(host: &SharedHost, session: &chat::Session) {
    let closed: Result<(), String> = mailbox::with_open_control(host, || {
        let target = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            let Some(record) = state.chats.get(&session.id) else {
                return Ok(());
            };
            super::super::chat::CloseTarget::for_execution(&state, record, session)
        }
        .map_err(|error| error.message)?;
        super::super::chat::close_captured(host, target).map_err(|error| error.message)?;
        super::super::schedules::closed(host, session.id);
        Ok(())
    })
    .unwrap_or_else(|| Err("the daemon is closing".into()));
    if let Err(error) = closed {
        tracing::warn!(successor = %session.id, %error, "a conversation closed on its way to another account still runs there");
    }
}

/// The person writes to `chat`. Returns whether it was on its way to another
/// account by itself, which is then taken back while it can be.
pub(in crate::host) fn wrote(host: &SharedHost, chat: TerminalId) -> bool {
    host.services()
        .mailbox()
        .is_some_and(|courier| courier.continuations().write(chat, Turn::of(host, chat)))
}

/// Whether `chat` is where a conversation goes on, not yet given the settings
/// it had before.
pub(in crate::host) fn arriving(host: &SharedHost, chat: TerminalId) -> bool {
    host.services().mailbox().is_some_and(|courier| {
        courier
            .continuations()
            .state()
            .moving
            .as_ref()
            .is_some_and(|moving| moving.successor == Some(chat))
    })
}

/// The permission mode `chat` had before its process closed for another
/// account, where the one it runs in now doesn't have it.
pub(super) fn owed_mode(
    host: &SharedHost,
    chat: TerminalId,
    handle: &runtime::Handle,
) -> Option<String> {
    let courier = host.services().mailbox()?;
    let continuations = courier.continuations();
    if continuations.state().modes.is_empty() {
        return None;
    }
    let (conversation, instance) = conversation(host, chat)?;
    let shown = handle.permission_mode();
    let mut state = continuations.state();
    if state
        .moving
        .as_ref()
        .is_some_and(|moving| moving.leaves(instance))
    {
        return None;
    }
    let mode = state.modes.get(&conversation)?;
    if shown.as_ref() != Some(mode) {
        return Some(mode.clone());
    }
    // It may change from here on.
    if state.moving.is_none() {
        state.modes.remove(&conversation);
        drop(state);
        courier.wake();
    }
    None
}

/// Waits until `chat` has the permission mode it had before it changed
/// accounts, and asks for that once more where the move could not set it.
pub(super) fn restored(
    host: &SharedHost,
    chat: TerminalId,
    handle: &runtime::Handle,
    until: Instant,
) -> Result<(), runtime::Rejection> {
    let mut asked = false;
    while !handle.is_completed()
        && let Some(mode) = owed_mode(host, chat, handle)
    {
        if Instant::now() >= until {
            return Err(runtime::Rejection::Refused(MODE_NOT_RESTORED.into()));
        }
        if !asked && handle.is_ready() && !arriving(host, chat) {
            asked = handle
                .try_command(Command::SetPermissionMode { mode })
                .is_ok();
        }
        std::thread::sleep(POLL);
    }
    Ok(())
}

/// The person chose the permission mode of `chat`, which takes the place of
/// the one it had before it changed accounts. Its provider can refuse this one
/// too, so it is owed until the process has it.
pub(in crate::host) fn mode_chosen(
    host: &SharedHost,
    chat: TerminalId,
    handle: &runtime::Handle,
    mode: String,
) {
    let Some(courier) = host.services().mailbox() else {
        return;
    };
    let continuations = courier.continuations();
    if continuations.state().modes.is_empty() {
        return;
    }
    let Some((conversation, instance)) = conversation(host, chat) else {
        return;
    };
    let mut state = continuations.state();
    // A move reads the mode itself just before it closes the original.
    if state.moving.as_ref().is_some_and(|it| it.leaves(instance)) {
        return;
    }
    let Some(owed) = state.modes.get_mut(&conversation) else {
        return;
    };
    owed.clone_from(&mode);
    drop(state);
    // Mail that waits for the mode goes out once the process has it, which
    // nothing else tells the courier.
    let (host, handle) = (Arc::downgrade(host), handle.clone());
    let waiting = std::thread::Builder::new()
        .name("chat-mode".into())
        .spawn(move || {
            let given = until(CONFIRM, &handle, |snapshot| {
                snapshot.permission_mode.as_ref() == Some(&mode)
            });
            if given.is_some()
                && let Some(host) = host.upgrade()
            {
                mailbox::wake(&host);
            }
        });
    if let Err(error) = waiting {
        tracing::warn!(%chat, %error, "mail that waits for a permission mode goes out later");
    }
}

/// The ID `chat`'s conversation has with its provider, and the process it
/// runs in.
fn conversation(host: &SharedHost, chat: TerminalId) -> Option<(String, uuid::Uuid)> {
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    let record = state.chats.get(&chat)?;
    Some((
        record.current_session().launch.session_id?,
        record.execution_instance(),
    ))
}

/// Whether a conversation is on its way to another account.
pub(in crate::host) fn moving(host: &SharedHost) -> bool {
    host.services()
        .mailbox()
        .is_some_and(|courier| courier.continuations().moving())
}

/// The first snapshot of `handle` within `wait` that `wanted` holds for.
fn until(
    wait: Duration,
    handle: &runtime::Handle,
    wanted: impl Fn(&chat::Snapshot) -> bool,
) -> Option<chat::Snapshot> {
    let deadline = Instant::now() + wait;
    loop {
        let snapshot = handle.snapshot(None)?;
        if snapshot.exited || handle.is_completed() {
            return None;
        }
        if wanted(&snapshot) {
            return Some(snapshot);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(POLL);
    }
}

/// Holds mail back from a conversation that is about to be asked to go on, as
/// a window does while it has the person's follow-ups for one.
struct First<'a>(&'a SharedHost, TerminalId);

impl<'a> First<'a> {
    fn hold(host: &'a SharedHost, chat: TerminalId) -> Self {
        host.held_followups().set_held(chat, EXECUTION_CLIENT, true);
        Self(host, chat)
    }
}

impl Drop for First<'_> {
    fn drop(&mut self) {
        self.0
            .held_followups()
            .set_held(self.1, EXECUTION_CLIENT, false);
    }
}

/// The line that says what happened: where the conversation goes on, and until
/// when the account it left is out. The conversation's provider receives it,
/// so it names accounts only as the reader named them, never by their e-mail.
fn notice(to: Option<&str>, from: Option<&str>, back: Option<i64>, calendar: &Calendar) -> String {
    let to = to.unwrap_or("another account");
    let from = from.unwrap_or("The last one");
    let until = back
        .and_then(|at| u64::try_from(at).ok())
        .and_then(|at| timestamp_ms(at.saturating_mul(1000)))
        .and_then(|at| calendar.until(at));
    match until {
        Some(until) => format!("Continued on {to}. {from} is out until {until}."),
        None => format!("Continued on {to}. {from} is out."),
    }
}

#[cfg(test)]
#[path = "continuation_tests.rs"]
mod tests;
