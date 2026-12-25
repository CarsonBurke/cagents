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
//! - A stop is carried on once. The prompt is sent once, and one whose outcome
//!   is unknown is not sent again.
//! - A conversation doesn't return to an account it left before that account
//!   is back, so it can't go round between accounts that are used up.
//!
//! A person can also [choose](continue_on) where a stopped conversation goes on.
//! That is the same move, for one that keeps its account too, which then keeps
//! the one they chose. An account that has to sign in again is left only that
//! way.
//!
//! What is to go on is [saved](super::super::model::LimitWait) before anything
//! is done about it. Where no account has room it [waits](waits) for one, over
//! a restart of the daemon or the computer too.
//!
//! An agent's run that a limit stops is [held](super::super::model::HeldRun)
//! in the registry, since its owner waits for how it ends. It goes on, as the
//! same run, with its conversation. Where that can't go on, the run fails with
//! the limit that stopped it, and its owner is told at once.

use super::{
    ClientId, EXECUTION_CLIENT, SharedHost,
    account_selection::{self, AccountSelection, Lack},
    announce, consoles, mailbox, now, owed_modes, registry, resume,
};
use crate::{
    account::{
        Account, AccountId,
        registry::Choosable,
        routing::{CapacityScore, Hold, Reach, Selected},
    },
    agent::Provider,
    agent_execution::{
        Agent, Authority, HostedSession, Lineage, State as RunState, Update, directory::UsageLimit,
        permission::allows_no_more,
    },
    chat::{self, Command, runtime},
    host::{
        chat::Availability,
        model::{
            Cause, HeldRun, KeptSettings as Kept, LimitWait, Moved, Registry, Unsaid, WaitPhase,
            WaitsFor,
        },
        state::LinedUp,
        unfinished::{self, Who},
    },
    model::{AgentId, RunId, TerminalId},
    moment::{Calendar, timestamp_ms},
    terminal_ipc::{
        ProtocolError, ProtocolErrorCode, ServerResponse,
        named::{ChatContinueOnReply, LastMessage, Unsaved},
    },
    update::in_flight::ResumePoint,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};

mod automation;
pub(in crate::host) mod network;
mod waits;
pub(in crate::host) use automation::{Routed, route};
use waits::{After, Begin, Followed};
pub(in crate::host) use waits::{
    choosing_mode, folders_waited_in, plan, saved_limit, settings_chosen, waits_for_usage,
    waits_for_usage_until,
};

/// What a run says that was to go on under an account the person archived.
const ACCOUNT_ARCHIVED: &str = "Its account was archived, and it couldn't go on under another. Restore the account or choose another one.";
/// As [`ACCOUNT_ARCHIVED`], where another may have room but its project chose
/// that one.
const PROJECT_ACCOUNT_ARCHIVED: &str = "Its account was archived, and its project used only that one. Restore the account, or choose another one for the project.";
/// As [`ACCOUNT_ARCHIVED`], where nothing is left of the account to restore.
const ACCOUNT_GONE: &str =
    "Its account was removed, so it can't go on by itself. Choose another account for it.";
/// How old a stop may be and still be carried on where nobody was told that
/// it will be. After longer, starting work again by itself would surprise the
/// person more than it helps them.
const RECENT: Duration = Duration::from_secs(10 * 60);
/// How long commands the agent left running in the background may still
/// finish before the move ends them.
const BACKGROUND_WORK: Duration = Duration::from_secs(3 * 60);
/// How soon to look again at a stop that could not be carried on yet.
const RETRY: Duration = Duration::from_secs(15);
/// How soon to look for an account again when none has room.
const RECHECK: Duration = Duration::from_secs(60);
/// How many attempts of one stop may be refused before it is left as it is.
/// An agent's owner waits for its run and nobody else tries, so that gets
/// more.
const ATTEMPTS: u8 = 4;
const RUN_ATTEMPTS: u8 = 10;
/// How many of them a stop gets, with the `run` it stopped, if any.
const fn attempts(run: Option<RunId>) -> u8 {
    if run.is_some() {
        RUN_ATTEMPTS
    } else {
        ATTEMPTS
    }
}
/// The longest pause between two of them.
const LONGEST_RETRY: Duration = Duration::from_secs(5 * 60);
/// How long an account whose reset is unknown counts as used up.
const UNKNOWN_RESET: Duration = Duration::from_secs(60 * 60);
/// A reset due within this is waited for, rather than trying an account that
/// only an old reading shows to have room.
const NEAR_RESET: Duration = Duration::from_secs(30 * 60);
/// How long the move waits to be admitted before the original closes.
const PATIENCE: Duration = Duration::from_secs(35);
/// How long the successor's provider has to become ready, and to confirm the
/// settings the conversation had.
const READY: Duration = Duration::from_secs(20);
const CONFIRM: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(50);
/// How often the modes of the agents at work are read. One in a helper is asked
/// for its whole snapshot, so not on each pass.
const MODES: Duration = Duration::from_secs(30);
/// How soon to look again at an agent whose run hasn't settled yet.
const SETTLING: Duration = Duration::from_secs(1);
/// How long a close waits for the move it interrupts: what a provider may take
/// to open the conversation, and then to be ready.
const CLOSE_WAIT: Duration = Duration::from_secs(60);
/// How long the person's own choice waits for another conversation's move.
const TURN_TO_MOVE: Duration = Duration::from_secs(30);
/// How often the person's own choice is tried where the conversation changed
/// while it was carried out, as one does that was just opened again, or whose
/// subagents were stopped for the move.
const TRIES: u8 = 3;
/// How long the request to go on waits for a window to send what the person
/// lined up, once nothing else keeps it. One that can't send it, as one whose
/// person has to act first, doesn't keep the work stopped for good.
const FOLLOW_UP_FIRST: Duration = Duration::from_secs(5 * 60);

/// What the person is told where they chose an account for a conversation.
const NOT_OPEN: &str = "This chat isn't open any more. Open it again, then try again.";
const WORKS_AGAIN: &str = "The account this chat is on works again. Send a message to go on.";
const COULD_NOT_MOVE: &str = "The chat didn't move to that account. Try again in a moment.";
const HISTORY_DIFFERS: &str =
    "That account has this chat with different messages, so the chat stays where it is.";
/// Added where they took an agent over for a move that then failed.
const TAKEN_OVER: &str =
    "What started this agent no longer follows it, so what it does next is up to you.";

/// Why a conversation takes no message in a mode it wasn't in before.
const MODE_NOT_RESTORED: &str = "This conversation's permission mode could not be set after it changed accounts. Choose a permission mode, then send again.";
/// Why a conversation takes no settings while it is about to be given the ones
/// it had.
pub(in crate::host) const SETTINGS_ON_THE_WAY: &str =
    "The conversation is starting again. Change its settings once it has.";
/// Why a permission mode is refused that a later start wouldn't know of.
const MODE_NOT_SAVED: &str =
    "The permission mode could not be saved, so it stays as it was. Choose it again.";
/// Why a send stays on the account whose usage is out.
const SWITCH_MODE_NOT_SAVED: &str = "The permission mode of this chat could not be saved, so the chat stays on its account. Send again to try once more.";

#[derive(Default)]
pub(in crate::host) struct Continuations {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The stops being followed, by the conversation each stopped.
    stops: BTreeMap<TerminalId, Stop>,
    /// The turn up to which the person ended each conversation's work.
    ended: BTreeMap<TerminalId, Ended>,
    /// The turn each conversation was in, or was in last, each time the
    /// person wrote to it lately, and when that was. A later turn is their
    /// own.
    written: BTreeMap<TerminalId, Vec<(Turn, u64)>>,
    moving: Option<Moving>,
    /// The conversations the person asks to have go on under an account they
    /// chose, by the process they asked it of, until that is done. Whether
    /// they stopped, closed or wrote to it since.
    pressed: BTreeMap<TerminalId, bool>,
    /// The process each moved conversation runs in, by the ones it had
    /// before. A close can still name one of those.
    arrived: BTreeMap<TerminalId, TerminalId>,
    /// The processes moves arrived in and closed there, and when. Whoever
    /// asked for that asks again how it went.
    gone: BTreeMap<TerminalId, u64>,
    /// What is known here alone of each saved [`LimitWait`].
    waits: BTreeMap<Lineage, Followed>,
    /// The accounts there were to choose from at the last pass over those.
    accounts: Option<Choosable>,
    /// When the accounts that automations wait for were last read.
    read: BTreeMap<AccountId, u64>,
    /// When each conversation was last asked to go on.
    asked: BTreeMap<Lineage, Asked>,
    /// When the next conversation that waited may start, so that those one
    /// reset lets go on don't all start at once.
    next_start: u64,
    /// When the modes of the agents at work are next read.
    modes_due: u64,
    /// The conversation a test keeps where it is while it arranges the rest.
    #[cfg(test)]
    kept: Option<TerminalId>,
}

/// A conversation was asked to go on.
#[derive(Clone, Copy)]
struct Asked {
    at: u64,
    /// How many times in a row it was asked on the account that had stopped
    /// it, each soon after the last.
    again: u32,
}

impl State {
    /// `chat`, where an earlier move may have taken a conversation, went on
    /// as `successor`.
    fn went_on(&mut self, chat: TerminalId, successor: TerminalId) {
        for arrived in self.arrived.values_mut() {
            if *arrived == chat {
                *arrived = successor;
            }
        }
    }

    /// The person did something else about `chat`, which comes instead of
    /// what they asked for before, also while that waits for its turn or is
    /// tried again. Returns whether they had asked for something.
    fn withdraw(&mut self, chat: TerminalId) -> bool {
        let Self {
            pressed,
            arrived,
            moving,
            ..
        } = self;
        let moving = moving.as_ref().filter(|moving| moving.carries(chat));
        let mut asked = false;
        for (source, withdrawn) in pressed {
            let now = arrived.get(source).copied().unwrap_or(*source);
            if [*source, now].contains(&chat)
                || moving.is_some_and(|moving| moving.carries(*source) || moving.carries(now))
            {
                *withdrawn = true;
                asked = true;
            }
        }
        asked
    }

    /// Whether the person did something else since they asked `chat` to go on
    /// elsewhere.
    fn withdrawn(&self, chat: TerminalId) -> bool {
        self.pressed.get(&chat) != Some(&false)
    }

    fn wrote_since(&self, chat: TerminalId, stop: &Stop) -> bool {
        self.written.get(&chat).is_some_and(|written| {
            written
                .iter()
                .any(|(turn, at)| *turn == stop.turn && *at >= stop.at)
        })
    }
}

/// A turn of a conversation, in the process that ran it: a process counts its
/// own turns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::host) struct Turn {
    instance: uuid::Uuid,
    number: u64,
}

impl Turn {
    pub(in crate::host) fn new(instance: uuid::Uuid, number: u64) -> Self {
        Self { instance, number }
    }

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

/// The last turn of the work someone ended.
#[derive(Clone, Copy)]
struct Ended {
    turn: Turn,
    /// When that turn finished, once it has. Codex doesn't count a turn it
    /// refuses before that begins, so the number alone doesn't tell such a
    /// turn from the one before it.
    finished: Option<u64>,
}

impl Ended {
    /// `turn` of `chat`, as it is now.
    fn of(host: &SharedHost, chat: TerminalId, turn: Turn) -> Self {
        let finished = host
            .chat_presentation()
            .handle(chat)
            .and_then(|handle| handle.finished_at());
        Self {
            turn,
            finished: finished.filter(|_| Turn::of(host, chat) == Some(turn)),
        }
    }
}

/// One turn a usage limit stopped.
#[derive(Clone, Copy)]
struct Stop {
    turn: Turn,
    at: u64,
    next: Next,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Next {
    /// Look at it at this time, or on the next pass.
    Look(Option<u64>),
    /// Saved as one to carry on, or left as it is.
    Settled,
}

struct Moving {
    source: TerminalId,
    /// The turn it carries on, for when the original's process is gone. None
    /// where that was gone before, until the conversation is open again.
    turn: Option<Turn>,
    /// The process it goes on in, from just before that one starts, or before
    /// one that runs already is given the settings the conversation had. A
    /// window shows it before it was asked to go on.
    successor: Option<TerminalId>,
    /// The person closed the conversation, so neither process is to stay.
    closed: bool,
    /// A close that didn't wait for the move left it to end the process the
    /// conversation arrives in.
    ends: bool,
    /// The person wrote to the conversation, so it is asked nothing else.
    wrote: bool,
    /// The person interrupted or closed it.
    stopped: bool,
    /// The person chose where it goes, rather than cagents.
    picked: bool,
    done: Arc<Done>,
}

impl Moving {
    fn of(source: TerminalId, turn: Option<Turn>, done: &Arc<Done>) -> Self {
        Self {
            source,
            turn,
            successor: None,
            closed: false,
            ends: false,
            wrote: false,
            stopped: false,
            picked: false,
            done: Arc::clone(done),
        }
    }

    fn carries(&self, chat: TerminalId) -> bool {
        self.source == chat || self.successor == Some(chat)
    }

    /// Whether `instance` is the process the conversation leaves. The next one
    /// can have the same ID, and one that goes on where it is leaves none.
    fn leaves(&self, instance: uuid::Uuid) -> bool {
        self.successor != Some(self.source)
            && self.turn.is_some_and(|turn| turn.instance == instance)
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
struct Done {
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
    fn wait(&self, patience: Duration) -> Result<Option<chat::Session>, String> {
        let ended = self.ended.lock().unwrap_or_else(|p| p.into_inner());
        let (ended, _) = self
            .changed
            .wait_timeout_while(ended, patience, |ended| ended.is_none())
            .unwrap_or_else(|p| p.into_inner());
        ended.clone().ok_or_else(|| {
            "The chat is still moving to another account. Try again when it has.".into()
        })
    }
}

/// Where a conversation is to be closed that moved, or is moving, by itself.
pub(in crate::host) struct Whereabouts {
    /// Where an earlier move took it.
    arrived: Option<chat::Session>,
    moving: Option<Arc<Done>>,
}

impl Whereabouts {
    /// The process to close instead of the one the close named, once no move
    /// is under way. `None` where that is still the one.
    pub(in crate::host) fn settled(self) -> Result<Option<chat::Session>, String> {
        self.settled_within(CLOSE_WAIT)
    }

    /// The same, for one who can wait only `patience` for the move.
    pub(in crate::host) fn settled_within(
        self,
        patience: Duration,
    ) -> Result<Option<chat::Session>, String> {
        let moved = self
            .moving
            .map_or(Ok(None), |moving| moving.wait(patience))?;
        Ok(moved.or(self.arrived))
    }
}

/// What to do about a stop now.
enum Verdict {
    /// Nothing: this conversation stays where it is.
    Leave,
    /// Too soon to tell. Look again at this time.
    Wait(u64),
    /// It is to go on, now or once it can.
    GoesOn,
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
    fn end(&self, chat: TerminalId, turn: Option<Ended>, how: Ending) -> Option<Arc<Done>> {
        let mut state = self.state();
        state.withdraw(chat);
        let moving = state
            .moving
            .as_mut()
            .filter(|moving| moving.carries(chat))
            .map(|moving| {
                moving.closed |= how != Ending::Interrupt;
                moving.ends |= how == Ending::CloseThere;
                moving.stopped = true;
                (moving.source, moving.turn, Arc::clone(&moving.done))
            });
        if let Some(turn) = turn {
            state.ended.insert(chat, turn);
        }
        let (source, carried, done) = moving?;
        // The move looks here before it asks for more, whichever of the two
        // processes the person ended.
        if let Some(carried) = carried
            && (source != chat || turn.is_none())
        {
            state.ended.insert(
                source,
                Ended {
                    turn: carried,
                    finished: None,
                },
            );
        }
        Some(done)
    }

    /// Where a move that has ended took `chat`.
    fn arrived(&self, chat: TerminalId) -> Option<TerminalId> {
        self.state().arrived.get(&chat).copied()
    }

    /// The move `chat` is on, if that is to close the process it arrives in.
    fn closes(&self, chat: TerminalId) -> Option<Arc<Done>> {
        let state = self.state();
        let moving = state.moving.as_ref()?;
        (moving.ends && moving.carries(chat)).then(|| Arc::clone(&moving.done))
    }

    /// Whether a move closed the process it took `chat` to.
    fn closed_there(&self, chat: TerminalId) -> bool {
        let state = self.state();
        state
            .arrived
            .get(&chat)
            .is_some_and(|arrived| state.gone.contains_key(arrived))
    }

    /// The person writes to `chat`. Returns whether it is on its way to
    /// another account, which it then doesn't leave its own for, or where it
    /// is asked nothing before they are answered.
    fn write(&self, chat: TerminalId, turn: Option<Turn>) -> bool {
        let mut state = self.state();
        if let Some(turn) = turn {
            let now = now();
            let written = state.written.entry(chat).or_default();
            // A run held for longer is given up, and nothing asks for more.
            written.retain(|(_, at)| now <= after(*at, RECENT));
            written.push((turn, now));
        }
        state.withdraw(chat);
        state
            .moving
            .as_mut()
            .filter(|moving| moving.carries(chat))
            .map(|moving| moving.wrote = true)
            .is_some()
    }

    /// Whether the person wrote to any of `chats` since `since`, in Unix
    /// milliseconds, in whichever turn.
    fn wrote_to(&self, chats: &[TerminalId], since: u64) -> bool {
        let state = self.state();
        chats
            .iter()
            .filter_map(|chat| state.written.get(chat))
            .flatten()
            .any(|(_, at)| *at >= since)
    }

    /// Whether the person wrote to `chat` since `stop`. That message comes
    /// instead of what was stopped, even while their window can't send it yet.
    /// One lined up before the stop goes first too, but only for so long; see
    /// [`Self::gives_way`].
    fn wrote_since(&self, chat: TerminalId, stop: &Stop) -> bool {
        self.state().wrote_since(chat, stop)
    }

    fn has_ended(&self, chat: TerminalId, turn: &Turn) -> bool {
        self.state()
            .ended
            .get(&chat)
            .is_some_and(|ended| ended.turn.ends(turn))
    }

    /// A run in `chat` ended at the limit in `turn`. Its owner was told so and
    /// decides what comes next, so nothing up to there is carried on, however
    /// the stop is seen from now on.
    fn leave(&self, host: &SharedHost, chat: TerminalId, turn: Turn) {
        let left = Ended::of(host, chat, turn);
        let mut state = self.state();
        if state
            .ended
            .get(&chat)
            .is_none_or(|ended| ended.turn == turn || !ended.turn.ends(&turn))
        {
            state.ended.insert(chat, left);
        }
    }

    /// Notes when the turns finished that were ended while they ran.
    fn note_finished(&self, host: &SharedHost) {
        let running: Vec<_> = self
            .state()
            .ended
            .iter()
            .filter(|(_, ended)| ended.finished.is_none())
            .map(|(chat, ended)| (*chat, ended.turn))
            .collect();
        for (chat, turn) in running {
            let now = Ended::of(host, chat, turn);
            if let Some(ended) = self.state().ended.get_mut(&chat)
                && ended.turn == turn
                && ended.finished.is_none()
            {
                ended.finished = now.finished;
            }
        }
    }

    /// The last turn in `chat` that was not the person's own, for a run that
    /// stopped there at `stopped_ms`: the one it was in when they first wrote
    /// after that.
    fn last_turn_of_run(
        &self,
        host: &SharedHost,
        chat: TerminalId,
        stopped_ms: u64,
    ) -> Option<Turn> {
        let written = self.state().written.get(&chat).and_then(|written| {
            let mut since = written.iter().filter(|(_, at)| *at >= stopped_ms);
            since.next().map(|(turn, _)| *turn)
        });
        written.or_else(|| Turn::of(host, chat))
    }

    fn keep_modes(&self, host: &SharedHost, now: u64) {
        {
            let mut state = self.state();
            if now < state.modes_due {
                return;
            }
            state.modes_due = after(now, MODES);
        }
        keep_modes(host);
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
        if let Err(error) = owed_modes::save(host) {
            tracing::warn!(%error, "cannot save which conversations have their permission mode back");
        }
        self.keep_modes(host, now);
        let saved = held_runs(host).and_then(|held| {
            Ok((
                held,
                with_registry(host, |registry| registry.limit_waits())?,
            ))
        });
        let (mut held, waits) = match saved {
            Ok(saved) => saved,
            Err(error) => {
                tracing::warn!(%error, "cannot read what a usage limit stopped");
                return Some(after(now, RETRY));
            }
        };
        let open = self.follow(host, limits, now);
        if self.moving() {
            return None;
        }
        let mut due = self.settle_held(host, &mut held, &waits, limits, now);
        for (chat, stop) in open {
            if held.get(&chat).is_some_and(HeldRun::is_automation) {
                // Followed by what stopped the run.
                self.settle(chat, stop.turn, Next::Settled);
                continue;
            }
            let run = held.get(&chat).map(|held| held.run);
            if run.is_none() && self.has_ended(chat, &stop.turn) {
                // The run it was ended at the limit just now.
                self.settle(chat, stop.turn, Next::Settled);
                continue;
            }
            let judged = match self.judge(host, chat, stop, run, now) {
                Ok(Verdict::GoesOn) => self
                    .follow_stop(host, chat, stop, run, now)
                    .map(|()| Some(Next::Settled)),
                Ok(Verdict::Leave) => Ok(None),
                Ok(Verdict::Wait(until)) => Ok(Some(Next::Look(Some(until)))),
                Err(error) => Err(error),
            };
            let next = judged.unwrap_or_else(|error| {
                tracing::warn!(%chat, %error, "cannot tell whether a limited conversation can go on");
                Some(Next::Look(Some(after(now, RETRY))))
            });
            self.settle(chat, stop.turn, next.unwrap_or(Next::Settled));
            if next.is_none()
                && let Some(run) = run
            {
                self.leave(host, chat, stop.turn);
                if !give_up(host, run, None) {
                    due = sooner(due, after(now, RETRY));
                }
            }
            if let Some(Next::Look(Some(at))) = next {
                due = sooner(due, at);
            }
        }
        match self.step_waits(courier, host, &held, limits, now) {
            waits::Stepped::Look(at) => at.map_or(due, |at| sooner(due, at)),
            // Its end wakes the courier for the others.
            waits::Stepped::Begun => None,
        }
    }

    /// Decides the held runs whose conversation no limit stops any more, or
    /// has another process than the one it stopped in, or whose stop was
    /// already left as it is, and leaves in `held` those still undecided and
    /// those that go on with one of `waits`. Returns when to look again.
    fn settle_held(
        &self,
        host: &SharedHost,
        held: &mut BTreeMap<TerminalId, HeldRun>,
        waits: &[LimitWait],
        limits: &BTreeMap<TerminalId, UsageLimit>,
        now: u64,
    ) -> Option<u64> {
        let mut due: Option<u64> = None;
        held.retain(|chat, held| {
            if held.may_go_on && waits.iter().any(|wait| wait.run == Some(held.run)) {
                return true;
            }
            if held.may_go_on && held.is_automation() {
                let limited = limits.contains_key(chat);
                let at = self
                    .follow_held(host, *chat, held, limited, now)
                    .unwrap_or_else(|error| {
                        tracing::warn!(%chat, %error, "cannot save that an automation's run is to go on");
                        Some(after(now, RETRY))
                    });
                if let Some(at) = at {
                    due = sooner(due, at);
                }
                return true;
            }
            let settled = self
                .state()
                .stops
                .get(chat)
                .map(|stop| stop.next == Next::Settled);
            // The run and the limit are read apart, so one just stopped may
            // show no limit yet.
            let sure = after(held.stopped_ms, RETRY);
            // One that has ended no turn by then was opened under the same ID
            // since, and isn't the one the run stopped in. A turn refused
            // before it began isn't counted, but did end.
            let ran_it = |handle: &runtime::Handle| {
                now < sure || handle.turn_generation() > 0 || handle.finished_at().is_some()
            };
            let handle = host
                .chat_presentation()
                .handle(*chat)
                .filter(|handle| !handle.is_completed() && ran_it(handle));
            // Too old to start by itself, or a person took the agent over or
            // reopened its conversation, which may have other settings now.
            let until = after(held.stopped_ms, RECENT);
            let next = match (settled, handle) {
                _ if !held.may_go_on || now > until || held.session != *chat => None,
                // Followed, and looked at below.
                (Some(false), Some(_)) => Some(u64::MAX),
                (None, Some(handle)) => {
                    if limits.contains_key(chat) {
                        Some(u64::MAX)
                    } else if now < sure {
                        Some(sure)
                    } else if let Some(at) =
                        self.run_gives_way(host, *chat, held.stopped_ms, now)
                    {
                        Some(at)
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
                    self.leave(host, *chat, turn);
                }
                if !give_up(host, held.run, None) {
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
        self.note_finished(host);
        let presentation = host.chat_presentation();
        let stopped: Vec<_> = limits
            .keys()
            .filter_map(|id| {
                let (provider, handle) = presentation.provider_and_handle(*id)?;
                if !matches!(provider, Provider::Claude | Provider::Codex) {
                    return None;
                }
                let turn = Turn::of(host, *id)?;
                let at = handle.finished_at()?;
                let refused = refused_before_it_began(handle.failure().as_deref());
                // `limits` was read earlier in the pass. A turn that began
                // since, and may have ended, is not the one that ran out.
                (super::directory::chat_limit(provider, &handle, || None, now).is_some()
                    && Turn::of(host, *id) == Some(turn))
                .then_some((*id, turn, at, refused))
            })
            .collect();
        let mut state = self.state();
        if state.moving.is_some() {
            return Vec::new();
        }
        state
            .ended
            .retain(|id, _| presentation.handle(*id).is_some());
        // A wait can outlive the process they wrote to.
        state.written.retain(|id, written| {
            presentation.handle(*id).is_some()
                || written.iter().any(|(_, at)| now <= after(*at, RECENT))
        });
        state.gone.retain(|_, at| now < after(*at, 2 * CLOSE_WAIT));
        let State { arrived, gone, .. } = &mut *state;
        arrived.retain(|_, id| gone.contains_key(id) || presentation.handle(*id).is_some());
        let current: BTreeSet<_> = stopped.iter().map(|(id, ..)| *id).collect();
        state.stops.retain(|id, _| current.contains(id));
        let mut open = Vec::new();
        for (id, turn, at, refused) in stopped {
            // A prompt sent since the work was ended, and refused before its
            // turn was counted. One that was ended while it had no answer yet
            // has no earlier end.
            if refused
                && state.ended.get(&id).is_some_and(|ended| {
                    ended.turn == turn && ended.finished.is_some_and(|finished| finished < at)
                })
            {
                state.ended.remove(&id);
            }
            let ended = state
                .ended
                .get(&id)
                .is_some_and(|ended| ended.turn.ends(&turn));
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

    /// Whether `stop` is one to carry on. Whether it can be now is for
    /// [`Self::ready`].
    fn judge(
        &self,
        host: &SharedHost,
        chat: TerminalId,
        stop: Stop,
        run: Option<RunId>,
        now: u64,
    ) -> Result<Verdict, String> {
        if let Next::Look(Some(at)) = stop.next
            && at > now
        {
            return Ok(Verdict::Wait(at));
        }
        if self.wrote_since(chat, &stop) {
            return Ok(Verdict::Leave);
        }
        let Some((availability, handle)) = host.chat_presentation().availability_and_handle(chat)
        else {
            return Ok(Verdict::Leave);
        };
        if handle.is_read_only_history() {
            return Ok(Verdict::Leave);
        }
        match availability {
            Availability::Running => {}
            // Which can be called off.
            Availability::Retiring => return Ok(Verdict::Wait(after(now, RETRY))),
            Availability::Parked | Availability::Exited => return Ok(Verdict::Leave),
        }
        if handle.confirmed_session_id().is_none() {
            // Its first turn confirms the conversation, just after the limit
            // that stopped that turn can be seen.
            return Ok(if now < after(stop.at, RETRY) {
                Verdict::Wait(after(now, SETTLING))
            } else {
                Verdict::Leave
            });
        }
        let session = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            let Some(record) = state.chats.get(&chat) else {
                return Ok(Verdict::Leave);
            };
            if in_a_terminal(record) {
                return Ok(Verdict::Leave);
            }
            if state.chat_spawning.contains_key(&chat) || state.chat_handoffs.contains_key(&chat) {
                return Ok(Verdict::Wait(after(now, RETRY)));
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
                && run.is_none()
            {
                // The registry holds the run that can go on once its
                // provider's report of the stop has settled, which may have
                // been since `run` was read.
                if registry.agent_has_unsettled_work(agent.id)?
                    || registry.agent_waits_at_limit(agent.id)?
                {
                    return Ok(Verdict::Wait(after(now, SETTLING)));
                }
                // Its owner follows its runs, which a prompt outside them
                // would leave behind. Where a person took it over, only a
                // turn of their own goes on, not a run that has just ended.
                if !registry.agent_is_interactive(agent.id)? || self.has_ended(chat, &stop.turn) {
                    return Ok(Verdict::Leave);
                }
            }
        }
        // Only now is it sure that no run is about to be held for this stop. A
        // run the provider refused is sent its own prompt, and one refused as
        // it was asked to go on still has what it was to go on with.
        if run.is_none()
            && refused_before_it_began(handle.failure().as_deref())
            && !self.asked_lately(lineage_of(host, chat)?, now)
        {
            return Ok(Verdict::Leave);
        }
        if loses_schedule(&handle, now) {
            return Ok(Verdict::Leave);
        }
        Ok(Verdict::GoesOn)
    }

    /// Whether the conversation of `wait`, in `chat`, can go on now. Otherwise
    /// when to look again: at that time, or at the next edge. `limit` is the
    /// one its account is known to be at.
    fn ready(
        &self,
        host: &SharedHost,
        wait: &LimitWait,
        chat: TerminalId,
        handle: &runtime::Handle,
        limit: Option<&UsageLimit>,
        now: u64,
    ) -> Result<(), Option<u64>> {
        #[cfg(test)]
        if self.state().kept == Some(chat) {
            return Err(Some(after(now, RETRY)));
        }
        if !handle.takes_courier() || !handle.requests().is_empty() {
            // A message the person queued goes first, and a question waits
            // for its answer. Either ends in an edge.
            return Err(None);
        }
        if !handle.background_subagents().is_empty()
            || handle.background_tasks().is_some_and(|tasks| tasks > 0)
                && now < after(wait.stopped_ms, BACKGROUND_WORK)
        {
            return Err(Some(after(now, RETRY)));
        }
        // A window keeps what it holds until the account has usage again, so
        // while the account has none there is nothing to let go first.
        let window_waits =
            limit.is_some_and(|limit| chat::failure::account_wide_limit(&limit.summary));
        if !window_waits && let Some(until) = self.gives_way(host, wait.lineage, chat, now) {
            return Err(Some(until));
        }
        Ok(())
    }

    /// Has a conversation go on, on a thread of its own, or finds out what it
    /// waits for. False where none could be started now.
    fn begin(&self, courier: &mailbox::Handle, host: &SharedHost, begin: Begin) -> bool {
        let done = Arc::new(Done::default());
        let chat = begin
            .live
            .as_ref()
            .map_or(begin.wait.session.id, |(chat, ..)| *chat);
        let turn = begin.live.as_ref().map(|(_, turn, _)| *turn);
        {
            let mut state = self.state();
            // The person's own choice goes first, also one made since this
            // was looked at.
            if state.moving.is_some() || state.pressed.contains_key(&chat) {
                return false;
            }
            // They can have written since that was looked at.
            let wrote = turn.is_some_and(|turn| {
                state.wrote_since(chat, &Stop::new(turn, begin.wait.stopped_ms))
            });
            state.moving = Some(Moving {
                wrote,
                ..Moving::of(chat, turn, &done)
            });
        }
        let (courier, host) = (courier.clone(), Arc::clone(host));
        let ended = Arc::clone(&done);
        let worker = std::thread::Builder::new()
            .name("account-continue".into())
            .spawn(move || {
                carry(&courier, &host, chat, &begin, &ended);
            });
        if let Err(error) = worker {
            tracing::warn!(%chat, %error, "cannot carry a limited conversation on");
            self.state().moving = None;
            done.end(None);
            return false;
        }
        true
    }

    /// Notes that the person asks for `chat` to go on, until what this returns
    /// is dropped. What they do about it from now on comes instead.
    fn press(&self, chat: TerminalId) -> Result<Press<'_>, String> {
        let mut state = self.state();
        // What cagents does by itself with the chat is waited for instead.
        if state.pressed.contains_key(&chat)
            || state
                .moving
                .as_ref()
                .is_some_and(|moving| moving.picked && moving.carries(chat))
        {
            return Err("This chat is already changing accounts.".into());
        }
        state.pressed.insert(chat, false);
        Ok(Press {
            continuations: self,
            chat,
        })
    }

    /// Reserves the move of `chat`, stopped in `turn`, that the person asks
    /// for with `press`, once nothing else is moving, which can be cagents'
    /// own look at this one. False where they did something else about it
    /// since. What they ended of it before no longer counts, nor what its
    /// owner was told of a run they took over.
    fn reserve(
        &self,
        press: &Press<'_>,
        chat: TerminalId,
        turn: Option<Turn>,
        done: &Arc<Done>,
    ) -> Result<bool, String> {
        let until = Instant::now() + TURN_TO_MOVE;
        loop {
            {
                let mut state = self.state();
                if state.withdrawn(press.chat) {
                    return Ok(false);
                }
                if state.moving.is_none() {
                    if state.arrived.contains_key(&chat) {
                        return Err(NOT_OPEN.into());
                    }
                    state.ended.remove(&chat);
                    state.moving = Some(Moving {
                        picked: true,
                        ..Moving::of(chat, turn, done)
                    });
                    return Ok(true);
                }
            }
            if Instant::now() >= until {
                return Err("Another chat is changing accounts. Try again in a moment.".into());
            }
            std::thread::sleep(POLL);
        }
    }

    /// Ends the move, unless a close left it the conversation's next process
    /// to end first, which this returns. `closed` says whether that worked.
    /// Until then the conversation is still moving to whoever asks. A close
    /// that comes later is told of that process.
    fn finish<'a>(
        &self,
        chat: TerminalId,
        outcome: &'a Outcome,
        closed: Option<bool>,
    ) -> Option<&'a chat::Session> {
        let mut state = self.state();
        if let Some(successor) = &outcome.successor {
            if closed.is_none() && state.moving.as_ref().is_some_and(|moving| moving.ends) {
                return Some(successor);
            }
            // One opened again before it moved has left that process too.
            let left = state.moving.as_ref().map(|moving| moving.source);
            for left in left.into_iter().chain([chat]) {
                if successor.id != left {
                    state.went_on(left, successor.id);
                    state.arrived.insert(left, successor.id);
                }
            }
            if closed == Some(true) {
                state.gone.insert(successor.id, now());
            }
        }
        state.moving = None;
        None
    }
}

/// The person's own choice of where a conversation goes on, while it is
/// carried out.
struct Press<'a> {
    continuations: &'a Continuations,
    chat: TerminalId,
}

impl Press<'_> {
    /// Whether they did something else about the conversation since.
    fn withdrawn(&self) -> bool {
        self.continuations.state().withdrawn(self.chat)
    }
}

impl Drop for Press<'_> {
    fn drop(&mut self) {
        self.continuations.state().pressed.remove(&self.chat);
    }
}

impl Stop {
    fn new(turn: Turn, at: u64) -> Self {
        Self {
            turn,
            at,
            next: Next::Look(None),
        }
    }
}

/// Makes the attempt that the move of `chat` was reserved for, then ends the
/// move and tells `done`. Returns how it went, and whether the person came
/// first.
fn carry(
    courier: &mailbox::Handle,
    host: &SharedHost,
    chat: TerminalId,
    begin: &Begin,
    done: &Done,
) -> (Outcome, bool) {
    let continuations = courier.continuations();
    let turn = begin.live.as_ref().map(|(_, turn, _)| *turn);
    let attempt = Attempt {
        host,
        continuations,
        chat,
        turn,
        wait: begin.wait.clone(),
        begin,
        first: None,
        reopened: None,
        mode: None,
    };
    let mut outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| attempt.run()))
        .unwrap_or_else(|_| Outcome::after(After::Stays));
    let yielded = continuations
        .state()
        .moving
        .as_ref()
        .is_some_and(|moving| moving.stopped || moving.wrote || moving.closed);
    if yielded
        && matches!(
            outcome.after,
            After::Refused
                | After::Look
                | After::Closed
                | After::Waits
                | After::Slot
                | After::Holds
        )
    {
        // Nothing else has what they did once the move has ended, and another
        // attempt would go on over it.
        outcome.after = After::Over;
    }
    if begin.saved {
        // Before the next look, which would send a run still held on from
        // wherever its conversation is by then.
        continuations.conclude(courier, host, begin, chat, &outcome);
    }
    let mut closed = None;
    while let Some(successor) = continuations.finish(chat, &outcome, closed) {
        closed = Some(close_arrived(host, successor));
    }
    done.end(outcome.successor.clone());
    courier.wake();
    (outcome, yielded)
}

/// How an attempt to carry a conversation on ended.
struct Outcome {
    after: After,
    /// The process that now runs the conversation, where it has another.
    successor: Option<chat::Session>,
    /// Whether that process has the other account.
    moved: bool,
    /// The account it could not move to.
    failed: Option<AccountId>,
    /// The account its history can't go to, which only moving it showed.
    closed_to: Option<AccountId>,
    /// What refused it.
    why: Option<String>,
}

impl Outcome {
    fn after(after: After) -> Self {
        Self {
            after,
            successor: None,
            moved: false,
            failed: None,
            closed_to: None,
            why: None,
        }
    }

    /// Nothing changed, and it is tried again a few times.
    fn refused() -> Self {
        Self::after(After::Refused)
    }

    /// As [`Self::after`], with `why` it couldn't go on.
    fn told(after: After, why: impl Into<String>) -> Self {
        Self {
            why: Some(why.into()),
            ..Self::after(after)
        }
    }
}

/// One attempt to carry a conversation on, on its own thread.
struct Attempt<'a> {
    host: &'a SharedHost,
    continuations: &'a Continuations,
    /// The process that runs it, or that last did.
    chat: TerminalId,
    /// The turn it carries on. None until the conversation is open.
    turn: Option<Turn>,
    wait: LimitWait,
    begin: &'a Begin,
    /// Holds mail back once the conversation is open again here.
    first: Option<First<'a>>,
    /// The process this opened it in, before it went on anywhere.
    reopened: Option<chat::Session>,
    /// The conversation's permission mode, from before it is owed until this
    /// attempt ends. The person chooses no other meanwhile.
    mode: Option<owed_modes::Held>,
}

/// Where the person has a stopped conversation go on.
#[derive(Debug, Clone)]
struct Pick {
    account: AccountId,
    /// Why it leaves the account it has.
    left: Cause,
    /// The process that said so, which must still say it. One opened since may
    /// have yet to find out.
    said_by: uuid::Uuid,
    /// Set where the conversation may not have the message that was refused,
    /// so there may be nothing in it to go on with.
    unsent: Option<Unsaved>,
    /// The process they asked it of, which names what [`State::pressed`] has
    /// of it.
    pressed: TerminalId,
}

impl Pick {
    /// Whether what the person chose this for still holds of `handle`.
    fn holds(&self, provider: Provider, turn: Option<Turn>, handle: &runtime::Handle) -> bool {
        self.left != Cause::SignIn
            || turn.is_none_or(|turn| turn.instance != self.said_by)
            || signed_out(provider, handle)
    }
}

/// The account a conversation goes on under.
struct Choice {
    account: Account,
    left: AccountId,
    /// What to tell the reader.
    moved: Box<Moved>,
    /// The capacity it was chosen by, unless the person chose it.
    score: Option<CapacityScore>,
    reservation: account_selection::ReservationGuard,
    leaves: Leaves,
}

/// What became of the account a conversation leaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Leaves {
    Listed,
    /// It was archived as a duplicate of the one the conversation goes on
    /// under, which has the same login. So that is no other account to anyone
    /// who chose where the conversation stays.
    Duplicate,
    /// It was removed, so that nothing starts under it.
    Removed,
}

/// The permission mode a conversation is owed while it has no process.
struct Owing {
    /// What it was owed before.
    before: Option<String>,
    mode: Option<String>,
}

/// Where a conversation goes on now.
enum Go {
    Elsewhere(Choice),
    /// Under the account it has.
    Here,
    Nowhere {
        waits_for: WaitsFor,
        /// Whether its own account was removed, so that it can't be asked
        /// there all the same.
        removed: bool,
    },
    /// Nowhere any more, for the reason given.
    Ends(&'static str),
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

    /// Gives the process in `handle` these settings once it is ready, and
    /// waits until it shows them. False, giving it none, where they are no
    /// longer `current` by then.
    fn give(
        &self,
        handle: &runtime::Handle,
        ready: Duration,
        confirm: Duration,
        current: impl FnOnce() -> Result<bool, String>,
    ) -> Result<bool, String> {
        let shown = until(ready, handle, |snapshot| snapshot.ready)
            .ok_or("its provider did not become ready")?;
        let commands = self.commands(&Self::of(&shown));
        if !commands.is_empty() {
            // Its provider can have taken long to start.
            if !current()? {
                return Ok(false);
            }
            for command in commands {
                handle.try_command(command).map_err(String::from)?;
            }
            until(confirm, handle, |snapshot| {
                self.commands(&Self::of(snapshot)).is_empty()
            })
            .ok_or("its provider did not confirm the settings the conversation had")?;
        }
        Ok(true)
    }
}

impl<'a> Attempt<'a> {
    fn ended(&self) -> bool {
        // Whoever ends an agent's work ends the run that waits.
        self.during(|moving| moving.stopped)
            || self.withdrawn()
            || self
                .turn
                .is_some_and(|turn| self.continuations.has_ended(self.chat, &turn))
            || self.wait.run.is_some_and(|run| !may_go_on(self.host, run))
    }

    /// Whether the person did something else since they asked for this
    /// themselves, also where that names a process it had before.
    fn withdrawn(&self) -> bool {
        let pick = self.begin.pick.as_ref();
        pick.is_some_and(|pick| self.continuations.state().withdrawn(pick.pressed))
    }

    /// What the person did about the conversation while it moves.
    fn during(&self, did: impl Fn(&Moving) -> bool) -> bool {
        self.continuations.state().moving.as_ref().is_some_and(did)
    }

    fn wrote(&self) -> bool {
        self.during(|moving| moving.wrote)
    }

    /// Holds the permission mode of `conversation`, so that the saved one,
    /// which this attempt goes by, is the last the person chose until it ends.
    fn hold_mode(&mut self, conversation: &str) -> Result<(), Box<Outcome>> {
        if self.mode.is_none() {
            self.mode = self
                .host
                .services()
                .owed_modes()
                .hold(conversation, CONFIRM);
        }
        match self.is_current() {
            Ok(true) if self.mode.is_some() => Ok(()),
            Ok(_) => Err(Outcome::after(After::Look).into()),
            Err(error) => {
                tracing::warn!(chat = %self.chat, %error, "cannot read whether a limited conversation still goes on");
                Err(Outcome::refused().into())
            }
        }
    }

    /// Saves the wait as it is here. False where the person changed or ended
    /// it since it was read.
    fn save(&mut self) -> Result<bool, String> {
        if !self.begin.saved {
            return Ok(true);
        }
        with_registry(self.host, |registry| {
            registry.change_limit_wait(&mut self.wait)
        })
    }

    fn run(mut self) -> Outcome {
        let mut outcome = self.carry_on();
        outcome.successor = outcome.successor.or(self.reopened.take());
        outcome
    }

    /// Holds mail for `chat` back until this attempt ends.
    fn hold_mail(&mut self, chat: TerminalId) {
        if self.first.as_ref().is_none_or(|first| first.1 != chat) {
            self.first = Some(First::hold(self.host, chat));
        }
    }

    fn carry_on(&mut self) -> Outcome {
        let chat = self.chat;
        let mut open = match &self.begin.live {
            Some(_) => {
                let state = self.host.lock().unwrap_or_else(|p| p.into_inner());
                match state.chats.get(&chat) {
                    Some(record) => Some((record.current_session(), record.handle())),
                    None => return Outcome::refused(),
                }
            }
            None => None,
        };
        if self.begin.original
            && let Some((_, handle)) = &open
        {
            let Some(snapshot) = handle.snapshot(None) else {
                return Outcome::refused();
            };
            let shown = Kept::of(&snapshot);
            if self.wait.mode_chosen && shown.permission_mode != self.wait.kept.permission_mode {
                // Its provider is still to take the mode the person chose.
                return Outcome::refused();
            }
            self.wait.kept = shown;
        }
        let mut kept = self.wait.kept.clone();
        // Decided before anything is opened, so that one that must wait on
        // stays closed.
        let source = open
            .as_ref()
            .map_or_else(|| self.wait.session.clone(), |(session, _)| session.clone());
        let handle = open.as_ref().map(|(_, handle)| handle);
        let begin = self.begin;
        let go = match &begin.pick {
            Some(pick) => match self.choose_picked(pick, &source, &kept) {
                Ok(Some(choice)) => Ok(Go::Elsewhere(choice)),
                Ok(None) => return Outcome::after(After::Waits),
                Err(error) => Err(error),
            },
            None => self.choose(&source, handle, &kept),
        };
        let go = match go {
            Ok(go) => go,
            Err(error) => {
                tracing::warn!(%chat, %error, "cannot choose the account a limited conversation goes on under");
                return Outcome::refused();
            }
        };
        if self.ended() || self.wrote() {
            return Outcome::after(After::Over);
        }
        let go = match go {
            Go::Ends(why) => {
                tracing::info!(%chat, why, "a limited conversation can't go on by itself any more");
                let Some(run) = self.wait.run else {
                    // Its row says so.
                    return Outcome::after(After::Stays);
                };
                let trouble = {
                    let state = self.continuations.state();
                    let followed = state.waits.get(&self.wait.lineage);
                    followed.and_then(|followed| followed.trouble.clone())
                };
                let why = trouble.map_or_else(
                    || why.to_owned(),
                    |trouble| format!("{why} The last attempt failed: {trouble}"),
                );
                change(self.host, run, |registry| {
                    registry.end_held_run(run, &why, now())
                });
                return Outcome::after(After::Over);
            }
            Go::Nowhere { waits_for, removed } => {
                self.wait.waits_for = Some(waits_for);
                if removed || !self.begin.pressed {
                    let noted = self.note_choice().and_then(|()| self.note_cause());
                    return match noted.and_then(|()| self.save()) {
                        Ok(true) => {
                            self.say();
                            Outcome::after(After::Waits)
                        }
                        Ok(false) => Outcome::after(After::Look),
                        Err(error) => {
                            tracing::warn!(%chat, %error, "cannot save what a limited conversation waits for");
                            Outcome::refused()
                        }
                    };
                }
                // The person knows better, or asks its provider to say so.
                Go::Here
            }
            go => go,
        };
        if let Some(outcome) = self.waits_for_slot().or_else(|| self.lacks_channel()) {
            return outcome;
        }
        let go = match go {
            // Nothing opens it under the account it had, not even to move it.
            Go::Elsewhere(choice) if choice.leaves == Leaves::Removed => {
                self.shows_automation();
                return self.move_to(&source, None, choice, &kept);
            }
            go => go,
        };
        if !self.begin.original {
            let (session, handle, shown) = match self.open_as_it_was(open.take(), &kept) {
                Ok(opened) => opened,
                Err(outcome) => return *outcome,
            };
            kept = shown;
            open = Some((session, handle));
        }
        let Some((source, original)) = open else {
            return Outcome::refused();
        };
        self.shows_automation();
        match go {
            Go::Elsewhere(choice) => self.move_to(&source, Some(&original), choice, &kept),
            Go::Here | Go::Nowhere { .. } | Go::Ends(_) => {
                // One opened again since the computer restarted has none.
                consoles::open(self.host, source.id, self.wait.run);
                self.ask_here(&source, &kept)
            }
        }
    }

    /// Where the conversation can go on now: under its own account where that
    /// has room again, or else under another. Where what is known of the
    /// others shows none with room, reads their usage once for each stop, and
    /// once more for each reset that has passed since. One that could not be
    /// read is used by what an old reading showed, unless a reset is near. One
    /// it just failed to move to is tried again only where no other has room.
    ///
    /// Its account can have been archived while no process ran. Where that
    /// was as a duplicate, the entry kept for the same login takes its place,
    /// once a current reading proves that login. Where it was removed, only the
    /// others count, and none does where its project had chosen that one.
    fn choose(
        &self,
        source: &chat::Session,
        handle: Option<&runtime::Handle>,
        kept: &Kept,
    ) -> Result<Go, String> {
        let provider = source.launch.provider;
        let model = super::settings::normalize_recorded_model(provider, kept.model.clone());
        let (model, effort) = (model.as_deref(), kept.reasoning.as_deref());
        let reach = account_selection::reach(self.host, source)?;
        let seen = self.wait.waits_for.as_ref().map(|waits| waits.seen_ms);
        let since = seen.filter(|_| !self.begin.reread);
        // An agent's run spreads over the accounts as a new agent does.
        let unattended = self.wait.run.is_some();
        let (failed, found_closed) = {
            let state = self.continuations.state();
            let followed = state.waits.get(&self.wait.lineage);
            followed.map_or_else(Default::default, |followed| {
                (followed.failed.clone(), followed.closed_to.clone())
            })
        };
        let mut refreshed = None;
        let mut closed = None;
        let mut proved = false;
        loop {
            let accounts = AccountSelection::current(self.host)?.unattended(unattended);
            let on = match handle {
                Some(_) => accounts.running(self.host, source),
                None => self
                    .wait
                    .on
                    .as_ref()
                    .and_then(|on| accounts.known_account(provider, on)),
            };
            let runs = handle.is_some_and(|handle| !handle.provider_parked());
            if let Some(on) = self.wait.on.as_ref().filter(|_| !runs)
                && accounts.is_gone(provider, on)
            {
                return Ok(Go::Ends(ACCOUNT_GONE));
            }
            let removed = !runs && on.as_ref().is_some_and(|on| accounts.is_removed(on));
            if removed && self.wait.project_chose && reach == Reach::Anywhere {
                return Ok(Go::Ends(PROJECT_ACCOUNT_ARCHIVED));
            }
            let duplicate = on.as_ref().filter(|_| !self.begin.original);
            let entry = duplicate.and_then(|on| accounts.entry_for(on));
            let kept_entry = duplicate.and_then(|on| accounts.kept_for(on));
            if let Some(entry) = entry.as_ref().filter(|_| kept_entry.is_none())
                && !std::mem::replace(&mut proved, true)
                && let Some(refresh) = accounts.prepare_refresh_of(self.host, entry)
            {
                self.read(refresh);
                continue;
            }
            let current = kept_entry.clone().or_else(|| on.clone());
            // Neither usage nor a sign-in brings its own account back.
            let closed_off = removed
                || duplicate.is_some_and(|on| self.wait.is_stranded(&accounts, on, model, effort));
            // A lost connection comes back whatever account it is on, so it
            // leaves only one that nothing starts on any more.
            let stays = self.wait.stays_on_account() && !closed_off;
            if !removed && self.has_room_here(&accounts, current.as_ref(), handle, model, effort) {
                // Where it can't go to that entry, its own still takes it.
                let onto = kept_entry
                    .filter(|entry| {
                        !failed.contains(&entry.id())
                            && self
                                .closed_to(source, std::slice::from_ref(entry), &found_closed)
                                .is_empty()
                    })
                    .zip(on);
                return Ok(onto.map_or(Go::Here, |(entry, on)| {
                    Go::Elsewhere(self.onto_kept(&accounts, &on, entry))
                }));
            }
            let (mut others, barred) = current
                .as_ref()
                .filter(|_| !stays)
                .map(|current| accounts.others(provider, &current.id(), &reach))
                .unwrap_or_default();
            let closed: &Vec<_> =
                closed.get_or_insert_with(|| self.closed_to(source, &others, &found_closed));
            others.retain(|other| !closed.contains(&other.id()));
            // One under an account cagents doesn't know has nothing to move
            // away from, and one that lost its connection nowhere to go.
            let own = others.is_empty();
            if closed_off && own {
                return Ok(Go::Ends(ACCOUNT_ARCHIVED));
            }
            let limit = self.begin.limit.as_ref();
            let automation = self.wait.automation;
            if closed_off
                && self.wait.stays_on_account()
                && !self.begin.pressed
                && !self.wait.is_connected(&accounts)
            {
                // The others need the connection as well.
                let waits_for = WaitsFor {
                    own: true,
                    account: self.wait.on.clone(),
                    until_ms: automation
                        .and_then(|automation| automation.again_ms)
                        .filter(|at| *at > accounts.now()),
                    seen_ms: accounts.now(),
                    closed: closed.clone(),
                };
                return Ok(Go::Nowhere { waits_for, removed });
            }
            let own_back = automation
                .and_then(|automation| automation.again_ms)
                .or_else(|| {
                    limit
                        .and_then(|limit| limit.resets_at)
                        .and_then(|at| u64::try_from(at).ok())
                        .map(|at| at.saturating_mul(1000))
                })
                .or_else(|| accounts.back(current.as_ref()?, model, effort))
                .filter(|at| !closed_off && *at > accounts.now());
            let mut apart: BTreeSet<_> = current.iter().chain(&barred).map(Account::id).collect();
            apart.extend(closed.iter().cloned());
            let again = self.begin.pressed || accounts.now() >= self.begin.not_before;
            let mut left = self
                .wait
                .still_out(self.host, &accounts, again, model, effort)?;
            left.extend(apart.iter().cloned());
            let avoided: BTreeSet<_> = left.union(&failed).cloned().collect();
            // The account to go on under outside `left`, and whether only an
            // old reading says it has room, which counts for work that runs
            // `unattended`.
            let pick = |unattended, left: &BTreeSet<AccountId>| {
                let current = current.as_ref().filter(|_| !own)?;
                let work = account_selection::Work::GoOn {
                    provider,
                    left,
                    model,
                    reasoning_effort: effort,
                };
                let account_selection::Taken {
                    account,
                    score,
                    accounts,
                    reservation,
                } = account_selection::take(self.host, &work, unattended).ok()?;
                let moved = Moved {
                    to: accounts.label(&account).map(str::to_owned),
                    from: accounts
                        .label(on.as_ref().unwrap_or(current))
                        .map(str::to_owned),
                    left: automation.map_or(Cause::Usage, |automation| automation.cause),
                    back_ms: own_back,
                    archived: closed_off,
                };
                let old = account
                    .cache_key()
                    .is_some_and(|key| !accounts.freshly_read(&key));
                let choice = Choice {
                    account,
                    left: current.id(),
                    moved: moved.into(),
                    score,
                    reservation,
                    leaves: if removed {
                        Leaves::Removed
                    } else {
                        Leaves::Listed
                    },
                };
                Some((choice, old))
            };
            let unread = match pick(unattended, &avoided) {
                // One chosen by an old reading is read again first.
                Some((choice, true)) if unattended => Some(choice),
                Some((choice, _)) => return Ok(Go::Elsewhere(choice)),
                None => None,
            };
            if refreshed.is_none() {
                let since = since.filter(|_| unread.is_none());
                let elsewhere = (!own)
                    .then(|| accounts.prepare_refresh_elsewhere(self.host, provider, &apart, since))
                    .flatten();
                // Someone signs in to the entry that was kept, not to this one.
                let here = entry
                    .as_ref()
                    .or(current.as_ref())
                    .filter(|_| !stays && !closed_off && (self.begin.reread || own_back.is_none()))
                    .and_then(|here| match automation {
                        Some(automation) if automation.cause == Cause::SignIn => {
                            accounts.prepare_login_refresh(self.host, here, self.wait.stopped_ms)
                        }
                        _ => accounts.prepare_refresh_of(self.host, here),
                    });
                let refreshes: Vec<_> = elsewhere.into_iter().chain(here).collect();
                if !refreshes.is_empty() {
                    // It is chosen anew by what the reads say.
                    drop(unread);
                    refreshed = Some(accounts.now());
                    for refresh in refreshes {
                        self.read(refresh);
                    }
                    continue;
                }
            }
            let mut first = own_back.map(|at| (at, current.as_ref().map(Account::id)));
            if !own {
                for other in accounts.could_take(&others, current.as_ref(), model, effort) {
                    if let Some(at) = accounts.back(other, model, effort)
                        && at > accounts.now()
                        && first.as_ref().is_none_or(|(first, _)| at < *first)
                    {
                        first = Some((at, Some(other.id())));
                    }
                }
            }
            let near = first
                .as_ref()
                .is_some_and(|(at, _)| *at <= after(accounts.now(), NEAR_RESET));
            if let Some(choice) = unread {
                if self.begin.pressed || !near {
                    return Ok(Go::Elsewhere(choice));
                }
                // This close to the reset, only an account whose reading is
                // current is worth the move.
                drop(choice);
                if let Some((choice, _)) = pick(false, &avoided) {
                    return Ok(Go::Elsewhere(choice));
                }
            }
            if !failed.is_empty()
                && let Some((choice, _)) = pick(unattended && (self.begin.pressed || !near), &left)
            {
                // From here on each of them gets another turn.
                if let Some(followed) = self.continuations.state().waits.get_mut(&self.wait.lineage)
                {
                    followed.failed.clear();
                }
                return Ok(Go::Elsewhere(choice));
            }
            let (until_ms, account) = first.map_or_else(
                || (None, current.as_ref().filter(|_| own).map(Account::id)),
                |(at, account)| (Some(at), account),
            );
            let waits_for = WaitsFor {
                own,
                account,
                until_ms,
                // Read just now where that was due, whatever it showed.
                seen_ms: if self.begin.reread {
                    accounts.now()
                } else {
                    refreshed.or(seen).unwrap_or(accounts.now())
                },
                closed: closed.clone(),
            };
            return Ok(Go::Nowhere { waits_for, removed });
        }
    }

    /// Reads accounts. What is known of them stands until the next look where
    /// that fails.
    fn read(&self, refresh: account_selection::RoutingRefresh) {
        if let Err(error) = refresh.run(self.host) {
            tracing::info!(chat = %self.chat, error = %error.message, "cannot read the usage of an account a conversation could go on under");
        }
    }

    /// Goes on under `entry`, kept for the login of the account `on` that the
    /// conversation has. That login has room, so nothing else is asked of it.
    fn onto_kept(&self, accounts: &AccountSelection, on: &Account, entry: Account) -> Choice {
        let automation = self.wait.automation;
        let to = accounts.label(&entry).unwrap_or("the account you kept");
        let moved = Moved {
            to: Some(to.to_owned()),
            from: accounts.label(on).map(str::to_owned),
            left: automation.map_or(Cause::Usage, |automation| automation.cause),
            back_ms: None,
            archived: true,
        };
        let reservations = Arc::clone(self.host.account_reservations());
        let reservation = account_selection::Routing::lock(&reservations).reserve(
            &entry,
            accounts.proposal().autonomous,
            accounts.now(),
            None,
        );
        Choice {
            account: entry,
            left: on.id(),
            moved: moved.into(),
            score: None,
            reservation,
            leaves: Leaves::Duplicate,
        }
    }

    /// Those of `others` that the conversation's saved history can't go to,
    /// with those `found` so by moving it. Moving it to one is refused each
    /// time, so it waits as if they weren't there.
    fn closed_to(
        &self,
        source: &chat::Session,
        others: &[Account],
        found: &BTreeSet<AccountId>,
    ) -> Vec<AccountId> {
        others
            .iter()
            .filter(|other| {
                if found.contains(&other.id()) {
                    return true;
                }
                let reason = history_stays(source, other);
                if let Some(reason) = &reason {
                    tracing::info!(chat = %self.chat, %reason, "a limited conversation can't go on under another account");
                }
                reason.is_some()
            })
            .map(Account::id)
            .collect()
    }

    /// The account the person chose, where that has room. Reads its usage once
    /// where what is known of it shows none.
    fn choose_picked(
        &self,
        pick: &Pick,
        source: &chat::Session,
        kept: &Kept,
    ) -> Result<Option<Choice>, String> {
        let found = find_room(self.host, source, &pick.account, kept, |routing, room| {
            let Room {
                accounts, current, ..
            } = room;
            let Selected {
                account, decision, ..
            } = room.selected;
            let limit = self.begin.limit.as_ref();
            let back = limit
                .and_then(|limit| limit.resets_at)
                .and_then(|at| u64::try_from(at).ok())
                .map(|at| at.saturating_mul(1000))
                .or_else(|| accounts.back(current, room.model, room.effort))
                .filter(|at| *at > accounts.now());
            let moved = Moved {
                to: accounts.label(&account).map(str::to_owned),
                from: accounts.label(current).map(str::to_owned),
                left: pick.left,
                back_ms: back,
                archived: accounts.is_archived(current),
            };
            let reservation = routing.reserve(
                &account,
                accounts.proposal().autonomous,
                accounts.now(),
                decision,
            );
            Choice {
                account,
                left: current.id(),
                moved: moved.into(),
                score: None,
                reservation,
                leaves: Leaves::Listed,
            }
        })?;
        Ok(found.ok())
    }

    /// Ends the subagents of a conversation whose account is signed out. They
    /// share that sign-in, so none can work on, and the conversation is told
    /// to have them continue. False where one still runs, or where the agent
    /// began something else over it.
    fn end_subagents(&mut self, provider: Provider, original: &runtime::Handle) -> bool {
        let live = |snapshot: &chat::Snapshot| {
            snapshot
                .subagents
                .iter()
                .filter(|agent| agent.is_live())
                .map(|agent| agent.id.clone())
                .collect::<Vec<_>>()
        };
        let Some(snapshot) = original.snapshot(None) else {
            return false;
        };
        let ends = live(&snapshot);
        if ends.is_empty() {
            return true;
        }
        for id in ends {
            if let Err(error) = original.try_command(Command::StopSubagent { id }) {
                tracing::info!(chat = %self.chat, error = %String::from(error), "a subagent of a signed-out conversation could not be stopped");
            }
        }
        // Its provider may tell the agent of each, in a turn that is refused
        // as the last one was.
        let ended = until(CONFIRM, original, |snapshot| {
            live(snapshot).is_empty() && original.takes_courier()
        });
        if ended.is_none() || !signed_out(provider, original) {
            return false;
        }
        let turn = Turn::of(self.host, self.chat);
        self.turn = turn;
        if let Some(moving) = &mut self.continuations.state().moving {
            moving.turn = turn;
        }
        true
    }

    /// Whether the account the conversation has takes more of it now.
    fn has_room_here(
        &self,
        accounts: &AccountSelection,
        current: Option<&Account>,
        handle: Option<&runtime::Handle>,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> bool {
        if let Some(current) = current
            && self.wait.unsaid_on(Some(&current.id())).is_some()
        {
            // It was just moved there, for the room that account had, which
            // nothing newer denies.
            return accounts.may_take(current, model, effort);
        }
        if let Some(passed) = self.wait.passed(accounts, current, model, effort) {
            return passed;
        }
        if accounts.now() < self.begin.not_before && !self.begin.pressed {
            return false;
        }
        if self.begin.original
            && let Some(handle) = handle
        {
            // What its provider said, and every reading since, is known of
            // the process that was stopped.
            return super::current_chat_limit(self.wait.session.launch.provider, handle).is_none();
        }
        let reset = self.wait.waits_for.as_ref().is_some_and(|waits| {
            (waits.own
                || waits.account == current.map(Account::id)
                || waits.account.is_some() && waits.account == self.wait.on)
                && waits.until_ms.is_some_and(|until| until <= accounts.now())
        });
        match current {
            Some(current) => {
                !accounts.refuses(current, model, effort)
                    && (reset || accounts.has_room(current, self.wait.stopped_ms, model, effort))
            }
            None => reset,
        }
    }

    /// Closes the `original` process of the conversation, unless its account
    /// was removed and none runs, and opens it again under `choice`. Then asks
    /// it to go on.
    fn move_to(
        &mut self,
        source: &chat::Session,
        original: Option<&runtime::Handle>,
        choice: Choice,
        kept: &Kept,
    ) -> Outcome {
        let chat = self.chat;
        let lineage = self.wait.lineage;
        let pick = self.begin.pick.as_ref();
        let picked = pick.map(|pick| pick.left);
        let mut replacement = source.account_successor();
        if pick.is_some() && account_selection::reach(self.host, source) != Ok(Reach::Anywhere) {
            // It stays where the person put it, as it did where it was.
            Hold::Pinned.record(&mut replacement.launch.recipe);
        } else if choice.leaves != Leaves::Duplicate
            && Hold::recorded(&replacement.launch.recipe).is_none()
        {
            // Its account told that nobody had chosen one. The next can't.
            Hold::Preferred.record(&mut replacement.launch.recipe);
        }
        if let Err(error) = choice.account.bind_launch(&mut replacement.launch.recipe) {
            tracing::warn!(%chat, %error, "cannot bind a limited conversation to another account");
            return Outcome::after(After::Stays);
        }
        if !chat::is_account_recovery(source, &replacement) {
            tracing::warn!(%chat, "a limited conversation can't keep its launch settings under another account");
            return Outcome::after(After::Stays);
        }
        match picked {
            Some(Cause::SignIn) => {
                if let Some(original) = original
                    && !self.end_subagents(source.launch.provider, original)
                {
                    return Outcome::refused();
                }
            }
            // Saved before anything changes, so that no daemon takes it back
            // to an account that is still out.
            _ => {
                let back = choice
                    .moved
                    .back_ms
                    .unwrap_or_else(|| after(now(), UNKNOWN_RESET));
                if let Err(error) = with_registry(self.host, |registry| {
                    registry.leave_account(lineage, &choice.left, back, now())
                }) {
                    tracing::warn!(%chat, %error, "cannot save which account a limited conversation leaves");
                    return Outcome::refused();
                }
            }
        }
        let ended_commands = original
            .and_then(runtime::Handle::background_tasks)
            .unwrap_or(0);
        let successor = replacement.id;
        // A window says again what it holds once it shows the next process,
        // which it can from before this has it.
        let followups = self.host.held_followups();
        let lined_up = followups.lined_up(chat) == LinedUp::Held || followups.expects(chat);
        if lined_up {
            followups.expect(successor, PATIENCE + READY);
        }
        // Mail for the conversation waits for the prompt that carries it on,
        // as it would for the person's own message.
        self.hold_mail(successor);
        if let Some(moving) = &mut self.continuations.state().moving {
            moving.source = chat;
            moving.successor = Some(successor);
        }
        let started = match original {
            Some(original) => self.recover(source, original, replacement, &choice, kept),
            None => self.recover_removed(source, replacement, &choice.account, kept),
        };
        let started = match started {
            Ok(started) => started,
            Err(outcome) => {
                // Where it stays, it has its console back.
                let stays = outcome.successor.as_ref().map_or(chat, |stays| stays.id);
                consoles::open(self.host, stays, self.wait.run);
                if !matches!(outcome.after, After::Refused | After::Closed) {
                    return *outcome;
                }
                let account = choice.account.id();
                // One whose history still can't be read after so many attempts
                // may never be. The others, or its own account, are left.
                if history_refused(source, &choice.account)
                    || picked.is_none()
                        && self.is_last_attempt()
                        && !can_stage(source, &choice.account)
                {
                    tracing::info!(%chat, "a limited conversation's history can't go to another account");
                    return Outcome {
                        // Only the person's own choice has no other to look for.
                        after: if picked.is_some() {
                            After::Refused
                        } else {
                            After::Look
                        },
                        closed_to: Some(account),
                        ..*outcome
                    };
                }
                return Outcome {
                    failed: Some(account),
                    ..*outcome
                };
            }
        };
        if lined_up {
            followups.expect(successor, READY);
        }
        choice.reservation.bind_chat(successor);
        match registry(self.host) {
            Ok(registry) => {
                resume::save_pane(self.host, &registry, source, &started);
                announce(self.host, &registry);
            }
            Err(error) => {
                tracing::warn!(%chat, %error, "a moved conversation's pane still names its stopped process");
            }
        }
        consoles::open(self.host, successor, self.wait.run);
        if self.during(|moving| moving.closed) {
            // Nothing is asked of it, so it needs no settings.
            return Outcome {
                successor: Some(started),
                moved: true,
                ..Outcome::after(After::Over)
            };
        }
        if pick.is_some_and(|pick| pick.unsent.is_some()) {
            // The person still has the message, and sends it themselves.
            if let Err(error) = self
                .handle(&started)
                .and_then(|handle| self.restore(&handle, kept))
            {
                tracing::warn!(%chat, successor = %started.id, %error, "a moved conversation doesn't have the settings it had");
            }
            return Outcome {
                successor: Some(started),
                moved: true,
                ..Outcome::after(After::Over)
            };
        }
        let why = match picked {
            Some(Cause::SignIn) => chat::CONTINUE_SIGNED_OUT,
            _ if choice.leaves == Leaves::Listed && self.wait.waits_for_usage() => {
                chat::CONTINUE_ON_ACCOUNT
            }
            _ => chat::CONTINUE_ELSEWHERE,
        };
        let unsaid = Unsaid {
            account: choice.account.id(),
            moved: *choice.moved,
            why: why.into(),
            ended: ended_commands,
        };
        let prompt = unsaid.prompt();
        self.wait.session = started.clone();
        self.wait.on = Some(choice.account.id());
        self.wait.unsaid = Some(unsaid);
        self.went_on(&choice.account, choice.left, choice.score);
        // Saved before it is asked, so that whoever asks it later says so too.
        let asked = match self.save_arrival() {
            Ok(true) => self.ask(&started, kept, prompt, false),
            Ok(false) if self.ended() || self.wrote() => Ok(After::Over),
            Ok(false) => Ok(After::Look),
            Err(error) => {
                tracing::warn!(%chat, successor = %started.id, %error, "cannot save where a limited conversation moved");
                Ok(self.failed())
            }
        };
        let mut why = None;
        let after = match asked {
            Ok(after) => {
                tracing::info!(%chat, successor = %started.id, ?after, "a limited conversation went on under another account");
                after
            }
            Err(error) => {
                tracing::warn!(%chat, successor = %started.id, %error, "a moved conversation could not be asked to go on");
                why = Some(error);
                if self.lacks_settings(&started, kept) {
                    // Its provider refuses them, and the person chooses others.
                    After::Stays
                } else {
                    self.failed()
                }
            }
        };
        Outcome {
            successor: Some(started),
            moved: true,
            why,
            ..Outcome::after(after)
        }
    }

    /// Whether it is left as it is once this attempt is refused as well.
    fn is_last_attempt(&self) -> bool {
        let state = self.continuations.state();
        let followed = state.waits.get(&self.wait.lineage);
        let failures = followed.map_or(0, |followed| followed.failures);
        failures.saturating_add(1) >= attempts(self.wait.run)
    }

    /// Saves where the conversation is and what it is still to be told of
    /// that. False where the person changed the wait since it was read, which
    /// stands.
    fn save_arrival(&mut self) -> Result<bool, String> {
        if self.save()? {
            return Ok(true);
        }
        with_registry(self.host, |registry| {
            if let Some(mut wait) = registry.limit_wait(self.wait.lineage)? {
                wait.session = self.wait.session.clone();
                wait.on = self.wait.on.clone();
                wait.unsaid = self.wait.unsaid.clone();
                registry.change_limit_wait(&mut wait)?;
            }
            Ok(false)
        })
    }

    /// Whether the conversation in `handle` still has the settings this
    /// attempt goes by. What the person chose meanwhile is never undone.
    fn is_as_read(&self, handle: &runtime::Handle, kept: &Kept) -> Result<bool, String> {
        Ok(self.is_current()?
            && handle
                .snapshot(None)
                .is_some_and(|snapshot| Kept::of(&snapshot) == *kept))
    }

    /// Whether the person changed nothing about the wait since it was read.
    fn is_current(&self) -> Result<bool, String> {
        if !self.begin.saved {
            return Ok(true);
        }
        with_registry(self.host, |registry| {
            registry.limit_wait_is_current(&self.wait)
        })
    }

    /// What an attempt leaves that failed after the conversation had left its
    /// process. It was asked nothing, so another can pick it up. The person's
    /// own choice says that it failed instead.
    fn failed(&self) -> After {
        if self.begin.pick.is_some() {
            After::Stays
        } else {
            After::Refused
        }
    }

    /// Whether the provider of `session` runs, but without the settings `kept`.
    fn lacks_settings(&self, session: &chat::Session, kept: &Kept) -> bool {
        self.handle(session)
            .ok()
            .and_then(|handle| handle.snapshot(None))
            .is_some_and(|snapshot| {
                snapshot.ready
                    && !snapshot.exited
                    && !kept.commands(&Kept::of(&snapshot)).is_empty()
            })
    }

    /// Asks the conversation to go on where it is.
    fn ask_here(&mut self, source: &chat::Session, kept: &Kept) -> Outcome {
        let chat = source.id;
        self.hold_mail(chat);
        let moved = self.wait.unsaid_on(self.wait.on.as_ref());
        let prompt = match (moved, self.wait.automation) {
            (Some(unsaid), _) => unsaid.prompt(),
            (None, Some(automation)) => automation.prompt().into(),
            (None, None) => chat::CONTINUE_PAST_LIMIT.into(),
        };
        match self.ask(source, kept, prompt, true) {
            Ok(after) => {
                tracing::info!(%chat, ?after, "a limited conversation went on under its own account");
                Outcome::after(after)
            }
            Err(error) => {
                tracing::warn!(%chat, %error, "a limited conversation could not be asked to go on yet");
                Outcome::told(After::Refused, error)
            }
        }
    }

    /// Whether the conversation, last in `source`, may still go to `account`.
    /// Someone can have chosen one for it, or for its project, while this was
    /// found.
    fn may_reach(&self, source: &chat::Session, account: &Account) -> Result<(), Box<Outcome>> {
        match account_selection::reach(self.host, source) {
            Ok(reach) if reach.allows(account) => Ok(()),
            Ok(_) => Err(Outcome::after(After::Look).into()),
            Err(error) => {
                tracing::warn!(chat = %self.chat, %error, "cannot tell whether a limited conversation may still move");
                Err(Outcome::refused().into())
            }
        }
    }

    /// As [`Self::recover`], where the account of `source` was removed. Its
    /// last process ended before that.
    fn recover_removed(
        &mut self,
        source: &chat::Session,
        replacement: chat::Session,
        account: &Account,
        kept: &Kept,
    ) -> Result<chat::Session, Box<Outcome>> {
        let chat = self.chat;
        self.still_stopped(&source.launch)?;
        let conversation = conversation_of(source);
        self.hold_mode(&conversation)?;
        if self.ended() || self.wrote() {
            return Err(Outcome::after(After::Over).into());
        }
        self.may_reach(source, account)?;
        let owing = match self.owe(&conversation, kept) {
            Ok(owing) => owing,
            Err(error) => {
                tracing::warn!(%chat, %error, "a limited conversation stays stopped: its permission mode could not be saved");
                return Err(Outcome::refused().into());
            }
        };
        let opened = mailbox::with_control(self.host, || self.open_elsewhere(source, replacement));
        let outcome = match opened {
            Some(Ok(Some(session))) => return Ok(session),
            None | Some(Ok(None)) => Outcome::after(After::Look),
            Some(Err(error)) => {
                tracing::warn!(%chat, %error, "a limited conversation whose account was removed could not be opened under another");
                Outcome::told(After::Refused, error)
            }
        };
        self.owe_as_before(&conversation, owing);
        Err(outcome.into())
    }

    fn recover(
        &mut self,
        source: &chat::Session,
        original: &runtime::Handle,
        replacement: chat::Session,
        choice: &Choice,
        kept: &Kept,
    ) -> Result<chat::Session, Box<Outcome>> {
        let chat = self.chat;
        // The same login is no other account than the one it holds to.
        let chosen = self.begin.pick.is_some() || choice.leaves == Leaves::Duplicate;
        let gate = Arc::clone(
            &self
                .host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .control_gate,
        );
        let Some(shared) = gate.shared_or_exit() else {
            // The next daemon finds it saved.
            return Err(Outcome::after(After::Look).into());
        };
        if crate::host::client::ensure_control_open(self.host).is_err()
            || mailbox::defers_for_update(self.host)
        {
            return Err(Outcome::after(After::Look).into());
        }
        // From before a process that starts in the launch's mode can be
        // reached, nothing begins a turn in that mode, nor does the person
        // give the original another, which the next process wouldn't get.
        let conversation = conversation_of(source);
        self.hold_mode(&conversation)?;
        // The original closes only as it is now: at rest after the turn that
        // was stopped, with nothing sent to it since. One whose settings
        // changed while an account was chosen is looked at again with those.
        let at_rest = |snapshot: &chat::Snapshot| {
            Turn::of(self.host, chat) == self.turn
                && original.takes_courier()
                && Kept::of(snapshot) == *kept
                // Someone who has signed in again needs no other account.
                && self.begin.pick.as_ref().is_none_or(|pick| {
                    pick.holds(source.launch.provider, self.turn, original)
                })
        };
        let Some(snapshot) = original.snapshot(None) else {
            return Err(Outcome::refused().into());
        };
        if !at_rest(&snapshot) {
            return Err(Outcome::after(After::Look).into());
        }
        if !chosen {
            self.may_reach(source, &choice.account)?;
        }
        // Called under the control gate's own lock, where the registry can't be
        // read. A held run that ended without its conversation is left alone
        // when the time comes to send it on.
        let withdrawn = || {
            self.turn
                .is_some_and(|turn| self.continuations.has_ended(chat, &turn))
                || self.wrote()
                || self.withdrawn()
        };
        let owing = match self.owe(&conversation, kept) {
            Ok(owing) => owing,
            Err(error) => {
                // A daemon that takes over from this one wouldn't know of it.
                tracing::warn!(%chat, %error, "a limited conversation stays where it is: its permission mode could not be saved");
                return Err(Outcome::refused().into());
            }
        };
        // An agent's console is paired with this process, so it ends before
        // the process does. The next one gets another.
        let source = match consoles::put_away(self.host, chat, original) {
            Ok(alone) => alone,
            Err(error) => {
                tracing::warn!(%chat, %error, "a limited conversation stays where it is: its console could not be put away");
                self.owe_as_before(&conversation, owing);
                return Err(Outcome::refused().into());
            }
        };
        // Its console can have sent it something until then.
        let Some(snapshot) = original.snapshot(None).filter(at_rest) else {
            self.owe_as_before(&conversation, owing);
            return Err(Outcome::after(After::Look).into());
        };
        let generation = snapshot.generation;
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
                chosen,
                // This attempt gives them back before it asks it anything.
                keeps_settings: false,
            }),
            // As for any conversation the daemon opens by itself. The original's
            // names the account it leaves.
            Default::default(),
        );
        let failure = match recovered {
            Ok(ServerResponse::ChatAttached { session, .. }) => return Ok(session),
            Ok(_) => "The daemon did not attach the moved conversation".to_owned(),
            Err(failure) => {
                // One not admitted never came to close the original. Where
                // that has ended all the same, the person's own switch or
                // close ended it, and what comes next is theirs.
                let ours = failure.code != ProtocolErrorCode::NotAdmitted;
                if !ours || !original.is_completed() {
                    if !original.is_completed() {
                        self.owe_as_before(&conversation, owing);
                    }
                    if withdrawn() {
                        return Err(Outcome::after(After::Over).into());
                    }
                    if self.reopened.is_some()
                        && original
                            .snapshot(None)
                            .is_some_and(|shown| shown.generation != generation)
                    {
                        // A provider just opened still reports on itself.
                        return Err(Outcome::after(After::Look).into());
                    }
                    if ours {
                        tracing::info!(%chat, error = %failure.message, "a limited conversation could not move to another account yet");
                    }
                    return Err(Outcome::told(After::Refused, failure.message).into());
                }
                failure.message
            }
        };
        tracing::warn!(%chat, error = %failure, "a limited conversation stopped on its way to another account; reopening it where it was");
        if self.during(|moving| moving.closed) {
            return Err(Outcome::after(After::Over).into());
        }
        if self.wait.automation.is_some() {
            // Nobody else would have it go on.
            return Err(Outcome::told(After::Closed, failure).into());
        }
        if self.wait.run.is_some() {
            // The next attempt opens it, or its owner's next prompt.
            return Err(Outcome::told(self.failed(), failure).into());
        }
        // The switch gave its admission up when it failed.
        let Some(reopened) = mailbox::with_control(self.host, || {
            resume::reopen(self.host, &source, resume::Basis::Prompt)
        }) else {
            // The next daemon opens it, or this one once its update ends.
            return Err(Outcome::after(After::Look).into());
        };
        match reopened {
            Ok(reopened) => {
                let session = reopened.session;
                if let Some(moving) = &mut self.continuations.state().moving {
                    moving.successor = Some(session.id);
                }
                if let Err(error) = self
                    .handle(&session)
                    .and_then(|handle| self.restore(&handle, kept))
                {
                    tracing::warn!(%chat, successor = %session.id, %error, "a reopened conversation doesn't have the settings it had");
                }
                Err(Box::new(Outcome {
                    successor: Some(session),
                    ..Outcome::told(self.failed(), failure)
                }))
            }
            Err(error) => {
                tracing::warn!(%chat, %error, "a limited conversation could not be reopened after its move failed");
                Err(Outcome::told(self.failed(), failure).into())
            }
        }
    }

    fn handle(&self, session: &chat::Session) -> Result<runtime::Handle, String> {
        self.host
            .chat_presentation()
            .handle(session.id)
            .ok_or_else(|| "the conversation is no longer hosted".into())
    }

    /// Gives the process in `handle` the settings its conversation had. False,
    /// giving it none, where the person changed or ended the wait since it was
    /// read. The permission mode, which this attempt holds, is still owed
    /// until something begins a turn there.
    fn restore(&self, handle: &runtime::Handle, kept: &Kept) -> Result<bool, String> {
        kept.give(handle, READY, CONFIRM, || self.is_current())
    }

    /// `session` has the mode in `kept` and is about to begin a turn, in which
    /// its provider may change that.
    fn mode_given(&self, session: &chat::Session, kept: &Kept) {
        let conversation = conversation_of(session);
        if kept.permission_mode.is_some()
            && self.host.services().owed_modes().get(&conversation) == kept.permission_mode
        {
            self.note_owed(&conversation, None);
        }
    }

    /// `conversation` is owed the mode in `kept` from here on. Returns what
    /// that takes the place of. Where it can't be saved, that stands.
    fn owe(&self, conversation: &str, kept: &Kept) -> Result<Owing, String> {
        let before = self.host.services().owed_modes().get(conversation);
        let mode = kept.permission_mode.clone().or_else(|| before.clone());
        let owing = Owing { before, mode };
        match owed_modes::owe(self.host, conversation, owing.mode.as_deref()) {
            Ok(()) => Ok(owing),
            Err(error) => {
                self.owe_as_before(conversation, owing);
                Err(error)
            }
        }
    }

    /// No process that was opened for `conversation` is left, so what an
    /// earlier one was owed still is, unless the person chose another mode
    /// since.
    fn owe_as_before(&self, conversation: &str, owing: Owing) {
        if self.host.services().owed_modes().get(conversation) == owing.mode {
            self.note_owed(conversation, owing.before.as_deref());
        }
    }

    /// The courier's next pass saves this where it can't be saved now.
    fn note_owed(&self, conversation: &str, mode: Option<&str>) {
        if let Err(error) = owed_modes::owe(self.host, conversation, mode) {
            tracing::warn!(chat = %self.chat, %error, "cannot save which permission mode a conversation is owed");
        }
    }

    /// Whether the account it is about to be asked on is one it left before
    /// that was due back.
    fn is_back_early(&self) -> Result<bool, String> {
        let left = with_registry(self.host, |registry| {
            registry.accounts_left(self.wait.lineage, now())
        })?;
        Ok(self.wait.on.as_ref().is_some_and(|on| left.contains(on)))
    }

    /// Sends `prompt` to the conversation once it has the settings it had,
    /// unless the person has ended it or written first. It is asked `here`,
    /// in the process this attempt found or opened with those settings, or in
    /// one just started under another account.
    fn ask(
        &mut self,
        started: &chat::Session,
        kept: &Kept,
        prompt: String,
        here: bool,
    ) -> Result<After, String> {
        let handle = self.handle(started)?;
        let turn = handle.turn_generation();
        if !here {
            if !self.restore(&handle, kept)? {
                return Ok(if self.ended() || self.wrote() {
                    After::Over
                } else {
                    After::Look
                });
            }
        } else if !self.is_as_read(&handle, kept)? {
            return Ok(After::Look);
        }
        // An account it was just moved to has refused nothing yet, unless it
        // did before.
        let refused_before =
            here && self.wait.unsaid_on(self.wait.on.as_ref()).is_none() || self.is_back_early()?;
        // An update that began meanwhile waits for this move to end.
        mailbox::with_open_control(self.host, || {
            if self.ended() || self.wrote() || handle.turn_generation() != turn {
                return Ok(After::Over);
            }
            if !self.begin.pressed
                && self
                    .continuations
                    .gives_way(self.host, self.wait.lineage, started.id, now())
                    .is_some()
            {
                return self.give_way(started, turn, here);
            }
            if let Some(run) = self.wait.run {
                if !self.is_current()? {
                    return Ok(After::Look);
                }
                // The courier sends it, as it does any run in the queue.
                self.mode_given(started, kept);
                self.continuations
                    .asked(self.wait.lineage, refused_before);
                let sent = with_registry(self.host, |registry| {
                    registry.carry_on_held_run(run, started.id, &prompt)
                })?;
                announce(self.host, &registry(self.host)?);
                return Ok(if sent { After::Asked } else { After::Over });
            }
            // A daemon that ends from here on doesn't know whether it was
            // asked, and one that doesn't get here knows it was not.
            self.wait.phase = WaitPhase::Asking;
            let unsaid = self.wait.unsaid.take();
            if !self.save()? {
                return Ok(After::Look);
            }
            self.mode_given(started, kept);
            self.continuations
                .asked(self.wait.lineage, refused_before);
            let sent = super::submit_work(Some(self.host), started.id, &handle, || {
                handle.try_courier_prompt(prompt, runtime::CourierEntry::Prompt)
            });
            match sent {
                Ok(()) => {}
                Err(runtime::Rejection::Refused(reason)) => {
                    self.wait.phase = WaitPhase::Waiting;
                    self.wait.unsaid = unsaid;
                    self.save()?;
                    return Err(reason);
                }
                Err(unknown) => {
                    tracing::warn!(chat = %started.id, error = %String::from(unknown), "a limited conversation may not have been asked to go on");
                    return Ok(After::Unsure);
                }
            }
            // An interrupt between the look above and the prompt reached the
            // process before there was a turn to interrupt.
            if self.ended() {
                handle
                    .try_command(Command::Interrupt)
                    .map_err(String::from)?;
            }
            Ok(After::Asked)
        })
        .unwrap_or_else(|| Err("the daemon is closing".into()))
    }
}

/// Whether a run `agent` is given now would go on under another account, where
/// a usage limit stops its conversation: its provider refuses it, and it then
/// moves as any run does that a limit stops.
pub(super) fn has_room_elsewhere(host: &SharedHost, agent: &Agent) -> bool {
    room_elsewhere(host, agent).unwrap_or_else(|error| {
        tracing::warn!(agent = %agent.id, %error, "cannot tell whether a limited agent can go on under another account");
        false
    })
}

/// Whether the conversation of `record` is open in its provider's own
/// terminal, which keeps the account it has. An agent's console only shows the
/// agent, and follows it.
fn in_a_terminal(record: &crate::host::chat::Record) -> bool {
    record.returning_terminal()
        || record.paired_terminal.is_some() && !record.owns_execution_console()
}

/// Whether the provider keeps a schedule in the process a move closes. One
/// cagents keeps follows the conversation.
fn loses_schedule(handle: &runtime::Handle, now: u64) -> bool {
    !handle.stops_schedule()
        && handle
            .schedule_pending_until()
            .is_some_and(|until| until > now)
}

fn room_elsewhere(host: &SharedHost, agent: &Agent) -> Result<bool, String> {
    let Some(HostedSession::Chat(session)) = &agent.session else {
        return Ok(false);
    };
    let provider = session.launch.provider;
    if !matches!(provider, Provider::Claude | Provider::Codex)
        || host.services().mailbox().is_none()
        || !with_registry(host, |registry| registry.agent_goes_on_by_itself(agent))?
    {
        return Ok(false);
    }
    let handle = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        match state.chats.get(&session.id) {
            Some(record) if !in_a_terminal(record) => record.handle(),
            _ => return Ok(false),
        }
    };
    if loses_schedule(&handle, now()) {
        return Ok(false);
    }
    // Asked on every pass that has mail for it, so without a copy of the
    // whole conversation where its process is here.
    let settings = handle.local_model_settings().or_else(|| {
        let kept = Kept::of(&handle.snapshot(None)?);
        Some((kept.model, kept.reasoning))
    });
    let Some((model, effort)) = settings else {
        return Ok(false);
    };
    let model = super::settings::normalize_recorded_model(provider, model);
    // An old reading may place a run that waits already, but its owner is
    // better told now than once it turns out wrong.
    let accounts = AccountSelection::current(host)?.unattended(false);
    let Some(current) = accounts
        .running(host, session)
        .or_else(|| accounts.bound(&session.launch))
    else {
        return Ok(false);
    };
    let lineage = lineage_of(host, session.id)?;
    let left = with_registry(host, |registry| {
        registry.accounts_left(lineage, accounts.now())
    })?;
    others_have_room(
        host,
        &accounts,
        left,
        session,
        &current.id(),
        (model.as_deref(), effort.as_deref()),
        |other| history_stays(session, other).is_some(),
    )
}

/// Whether what is known of the `accounts` shows room for the conversation of
/// `session` on one it may go on under, other than `on`, which it has, and
/// those it `left` that can't take it back yet. Whether one is `closed` to it
/// can take reading files, so that is asked only of those with room, and with
/// the registry unlocked.
fn others_have_room(
    host: &SharedHost,
    accounts: &AccountSelection,
    mut left: BTreeSet<AccountId>,
    session: &chat::Session,
    on: &AccountId,
    (model, effort): (Option<&str>, Option<&str>),
    closed: impl Fn(&Account) -> bool,
) -> Result<bool, String> {
    let provider = session.launch.provider;
    let reach = account_selection::reach(host, session)?;
    let (others, barred) = accounts.others(provider, on, &reach);
    if others.is_empty() {
        return Ok(false);
    }
    left.insert(on.clone());
    left.extend(barred.iter().map(Account::id));
    loop {
        let decided = accounts.decide(&account_selection::Work::GoOn {
            provider,
            left: &left,
            model,
            reasoning_effort: effort,
        });
        match decided {
            Ok(Selected { account, .. }) if closed(&account) => {
                left.insert(account.id());
            }
            decided => return Ok(decided.is_ok()),
        }
    }
}

/// Whether `handle`'s conversation is stopped by an account that has to sign
/// in again.
fn signed_out(provider: Provider, handle: &runtime::Handle) -> bool {
    handle
        .failure()
        .is_some_and(|failure| chat::requires_sign_in(provider, &failure))
}

/// Room for a conversation on the account the person chose for it.
struct Room<'a> {
    accounts: &'a AccountSelection,
    /// The account it has now.
    current: &'a Account,
    /// What it works with there.
    model: Option<&'a str>,
    effort: Option<&'a str>,
    selected: Selected,
}

/// Finds room for `source`, with the settings `kept`, on the account
/// `chosen`, and gives that to `take` while nothing else can reserve it.
/// Reads that account's usage once where what is known of it shows none, and
/// then says what it lacks.
fn find_room<T>(
    host: &SharedHost,
    source: &chat::Session,
    chosen: &AccountId,
    kept: &Kept,
    take: impl FnOnce(account_selection::Routing<'_>, Room<'_>) -> T,
) -> Result<Result<T, Lack>, String> {
    let provider = source.launch.provider;
    let model = super::settings::normalize_recorded_model(provider, kept.model.clone());
    let (model, effort) = (model.as_deref(), kept.reasoning.as_deref());
    let mut refreshed = false;
    loop {
        let accounts = AccountSelection::current(host)?.unattended(false);
        let current = accounts
            .running(host, source)
            .or_else(|| accounts.bound(&source.launch))
            .ok_or("cagents doesn't know which account this chat is on.")?;
        let account = accounts
            .account(provider, chosen)
            .ok_or("That account isn't in cagents any more.")?;
        let mut left = accounts.but(chosen);
        left.insert(current.id());
        {
            let reservations = Arc::clone(host.account_reservations());
            let mut routing = account_selection::Routing::lock(&reservations);
            let accounts = AccountSelection::current(host)?
                .unattended(false)
                .with_load(host, &mut routing);
            let work = account_selection::Work::GoOn {
                provider,
                left: &left,
                model,
                reasoning_effort: effort,
            };
            if let Ok(selected) = accounts.decide(&work) {
                let room = Room {
                    accounts: &accounts,
                    current: &current,
                    model,
                    effort,
                    selected,
                };
                return Ok(Ok(take(routing, room)));
            }
        }
        let refresh = (!std::mem::replace(&mut refreshed, true))
            .then(|| accounts.prepare_refresh_of(host, &account))
            .flatten();
        let Some(refresh) = refresh else {
            return Ok(Err(accounts.lacks(&account, model, effort)));
        };
        if let Err(error) = refresh.run(host) {
            tracing::info!(chat = %source.id, error = %error.message, "cannot read the usage of the account chosen for a conversation");
        }
    }
}

/// Why the conversation in `chat` can't go on under the account the person
/// chose, where that is so.
fn no_room(
    host: &SharedHost,
    chat: TerminalId,
    chosen: &AccountId,
) -> Result<Option<String>, String> {
    let (session, handle) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state.chats.get(&chat).ok_or(NOT_OPEN)?;
        (record.current_session(), record.handle())
    };
    // One that waits keeps the settings it had, whatever its process shows.
    let waits = with_registry(host, |registry| registry.limit_wait_of(chat))?;
    let kept = match waits {
        Some(wait) => wait.kept,
        None => Kept::of(&handle.snapshot(None).ok_or(NOT_OPEN)?),
    };
    let Err(lack) = find_room(host, &session, chosen, &kept, |_, _| ())? else {
        return Ok(None);
    };
    let why = match lack {
        Lack::Usage => "That account has no usage left now, so the chat stays where it is.",
        Lack::ModelUsage => {
            "That account has no usage left for this chat's model, so the chat stays where it is."
        }
        Lack::Model => {
            "That account doesn't offer this chat's model, so the chat stays where it is. Choose another model, then try again."
        }
        Lack::SignIn => "That account has to be signed in again, so the chat stays where it is.",
        Lack::Reading => {
            "cagents can't tell whether that account has usage left, so the chat stays where it is. Try again in a moment."
        }
    };
    Ok(Some(why.into()))
}

/// Moves `chat`, which its account stopped, to `account`, as the person asked,
/// and has it go on with its turn there. Returns once it was asked to, or says
/// why it stays where it is.
pub(in crate::host) fn continue_on(
    host: &SharedHost,
    client: ClientId,
    chat: TerminalId,
    account: &AccountId,
) -> Result<ChatContinueOnReply, String> {
    let courier = host
        .services()
        .mailbox()
        .ok_or("cagents can't move chats now. Restart cagents, then try again.")?;
    let press = courier.continuations().press(chat)?;
    let pick = picked(host, &courier, chat, account)?;
    // Before anything changes, which taking it over from an agent's owner
    // does.
    if let Some(why) = no_room(host, chat, account)? {
        return Err(why);
    }
    if press.withdrawn() {
        return Ok(ChatContinueOnReply::Withdrawn { moved: false });
    }
    let owned = with_registry(host, |registry| match registry.agent_for_session(chat)? {
        Some(agent) if !agent.closed => Ok(!registry.agent_is_interactive(agent.id)?),
        _ => Ok(false),
    })
    .unwrap_or(false);
    mailbox::with_control(host, || {
        super::take_over(host, client, chat).map_err(|error| error.message)
    })
    .unwrap_or_else(|| Err("cagents is closing or updating. Try again in a moment.".into()))?;
    let mut replaced = false;
    let end = carry_picked(host, &courier, chat, &pick, &press, &mut replaced).map_err(|why| {
        if owned {
            format!("{why} {TAKEN_OVER}")
        } else {
            why
        }
    });
    let Some(unsaved) = pick.unsent.filter(|_| replaced) else {
        return end;
    };
    // The process that showed the refused message is gone, and the one that
    // took its place may not have it.
    match end {
        Ok(ChatContinueOnReply::Withdrawn { moved: false }) => {
            Ok(ChatContinueOnReply::Stayed { unsaved, why: None })
        }
        Err(why) => Ok(ChatContinueOnReply::Stayed {
            unsaved,
            why: Some(why),
        }),
        end => end,
    }
}

/// Carries out what the person picked for `chat`, and tries again where it
/// changed meanwhile. `replaced` says whether its process ended on the way.
fn carry_picked(
    host: &SharedHost,
    courier: &mailbox::Handle,
    mut chat: TerminalId,
    pick: &Pick,
    press: &Press<'_>,
    replaced: &mut bool,
) -> Result<ChatContinueOnReply, String> {
    let mut tries = 0;
    loop {
        tries += 1;
        let Some((outcome, yielded)) = attempt_picked(host, courier, chat, pick, press, replaced)?
        else {
            return Ok(ChatContinueOnReply::Withdrawn { moved: false });
        };
        if outcome.moved
            && let Some(unsaved) = &pick.unsent
        {
            // Whatever else the person did meanwhile, they need it back.
            return Ok(ChatContinueOnReply::Moved(unsaved.clone()));
        }
        let withdrawn = ChatContinueOnReply::Withdrawn {
            moved: outcome.moved,
        };
        return match outcome.after {
            // Whether it was asked may not be known, and it is asked once.
            After::Asked | After::Unsure => Ok(ChatContinueOnReply::Continued),
            _ if yielded || press.withdrawn() => Ok(withdrawn),
            _ if outcome.moved => Err(
                "The chat is on that account now, but it couldn't be asked to go on. Send it a message to continue.".into(),
            ),
            _ if outcome.closed_to.is_some() => Err(HISTORY_DIFFERS.into()),
            After::Look | After::Refused if tries < TRIES => {
                if let Some(successor) = &outcome.successor {
                    chat = successor.id;
                }
                std::thread::sleep(SETTLING);
                continue;
            }
            After::Waits => Err(no_room(host, chat, &pick.account)?.unwrap_or_else(|| {
                "That account couldn't take the chat a moment ago, so it stays where it is. Try again.".into()
            })),
            After::Closed => {
                Err("This chat is paused and couldn't be opened again. Resume it, then try again.".into())
            }
            // Someone went on with it, or it was put away.
            After::Over => Ok(withdrawn),
            // Only an automation's run waits for a slot, and this is none. Nor
            // does what the person chose give way to what they lined up.
            After::Look | After::Refused | After::Stays | After::Slot | After::Holds => {
                Err(COULD_NOT_MOVE.into())
            }
        };
    }
}

/// What the person's choice of `account` for `chat` is to do, or why it can't
/// be done.
fn picked(
    host: &SharedHost,
    courier: &mailbox::Handle,
    chat: TerminalId,
    account: &AccountId,
) -> Result<Pick, String> {
    let (session, handle) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state.chats.get(&chat).ok_or(NOT_OPEN)?;
        (record.current_session(), record.handle())
    };
    if courier.continuations().arrived(chat).is_some() {
        // The process it left has the same failure. Only where it went can
        // move.
        return Err(NOT_OPEN.into());
    }
    let turn = Turn::of(host, chat).ok_or(NOT_OPEN)?;
    let provider = session.launch.provider;
    let failure = handle.failure();
    let left = if signed_out(provider, &handle) {
        Cause::SignIn
    } else if super::current_chat_limit(provider, &handle).is_some()
        || refused_before_it_began(failure.as_deref())
        || with_registry(host, |registry| registry.limit_wait_of(chat))?.is_some()
    {
        Cause::Usage
    } else {
        return Err(WORKS_AGAIN.into());
    };
    let accounts = AccountSelection::installation()?;
    let other = accounts
        .account(provider, account)
        .ok_or("That account isn't in cagents any more.")?;
    let current = accounts
        .running(host, &session)
        .or_else(|| accounts.bound(&session.launch));
    if current
        .as_ref()
        .is_some_and(|current| current.id() == other.id())
    {
        return Err("This chat is already on that account.".into());
    }
    if left == Cause::SignIn
        && (handle.provider_parked() || handle.is_completed())
        && let Some(current) = &current
        && let Some(failed) = handle.finished_at()
        && accounts.has_room(current, failed, None, None)
    {
        // A paused one can't tell that its account was signed in elsewhere.
        return Err(WORKS_AGAIN.into());
    }
    stays_for(host, chat, &handle, left)?;
    if let Some(reason) = history_stays(&session, &other) {
        return Err(format!("{reason}."));
    }
    let refused = refused_before_it_began(failure.as_deref());
    let unsent = (refused || left == Cause::SignIn)
        .then(|| unsaved(&session, &handle, refused))
        .flatten();
    Ok(Pick {
        account: account.clone(),
        left,
        pressed: chat,
        said_by: turn.instance,
        unsent,
    })
}

/// The messages in `handle` since the last one answered that the conversation
/// its provider saved, which another process of it opens, may not have.
/// `refused` says that it doesn't have the one sent last, which `handle` may
/// not show either.
fn unsaved(session: &chat::Session, handle: &runtime::Handle, refused: bool) -> Option<Unsaved> {
    let provider = session.launch.provider;
    let snapshot = handle
        .snapshot(None)
        .filter(|snapshot| !snapshot.has_later && !snapshot.history_loading);
    let mut points: Vec<_> = snapshot
        .iter()
        .flat_map(|snapshot| {
            chat::unanswered::unanswered(provider, &snapshot.items)
                .into_iter()
                .flat_map(|asked| asked.items)
                .filter_map(move |item| ResumePoint::of_message(provider, snapshot, item))
        })
        .collect();
    points.dedup();
    if points.is_empty() {
        // The last thing said there was not a message of the person's.
        points.extend(snapshot.and_then(|last| ResumePoint::capture(provider, &last)));
    }
    let mut known = match (points.is_empty(), refused) {
        (_, true) => Some(LastMessage::Missing),
        (true, false) => Some(LastMessage::Unknown),
        (false, false) => None,
    };
    let mut messages = Vec::new();
    for point in points {
        match point.is_saved(&session.launch) {
            Some(true) => continue,
            Some(false) => {
                known.get_or_insert(LastMessage::Missing);
            }
            None => known = Some(LastMessage::Unknown),
        }
        messages.push(point.turn().to_owned());
    }
    known.map(|known| Unsaved { known, messages })
}

/// Why the saved history of `source` can't go on under `account`, where trying
/// again wouldn't change that.
fn history_stays(source: &chat::Session, account: &Account) -> Option<String> {
    let mut replacement = source.account_successor();
    account.bind_launch(&mut replacement.launch.recipe).ok()?;
    crate::account::handoff::stays(source, &replacement)
}

/// Whether a move of `source` to `account` that was just refused always will
/// be, for what either account has of its history.
fn history_refused(source: &chat::Session, account: &Account) -> bool {
    let mut replacement = source.account_successor();
    account
        .bind_launch(&mut replacement.launch.recipe)
        .is_ok_and(|()| {
            crate::account::handoff::stays(source, &replacement).is_some()
                || crate::account::handoff::diverged(source, &replacement)
        })
}

/// Whether the history of `source` can be made ready for `account` now.
fn can_stage(source: &chat::Session, account: &Account) -> bool {
    let mut replacement = source.account_successor();
    account
        .bind_launch(&mut replacement.launch.recipe)
        .is_ok_and(|()| crate::account::handoff::stage(source, &replacement).is_ok())
}

/// Refuses the person's move of `chat` where it would end or lose work, and
/// says what to do about it.
fn stays_for(
    host: &SharedHost,
    chat: TerminalId,
    handle: &runtime::Handle,
    left: Cause,
) -> Result<(), String> {
    let refusal = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state.chats.get(&chat).ok_or(NOT_OPEN)?;
        let launch = record.current_session().launch;
        if !matches!(launch.provider, Provider::Claude | Provider::Codex) {
            Some("This provider's chats can't change accounts.")
        } else if in_a_terminal(record) {
            Some(
                "This chat is also open in a terminal, which keeps its account. Close that terminal, then try again.",
            )
        } else if state.chat_spawning.contains_key(&chat) || state.chat_handoffs.contains_key(&chat)
        {
            Some("This chat is still starting. Try again in a moment.")
        } else if launch.session_id.is_none() {
            Some("This chat has nothing saved to go on with yet. Start a new one on that account.")
        } else {
            None
        }
    };
    let paused = handle.provider_parked() || handle.is_completed();
    let refusal = refusal.or_else(|| {
        if paused {
            None
        } else if !handle.requests().is_empty() {
            Some("This chat is waiting for your answer. Answer it first.")
        } else if left == Cause::Usage && !handle.background_subagents().is_empty() {
            Some("A subagent is still working here. Try again once it has finished, so its work isn't lost.")
        } else if !handle.takes_courier() {
            Some("This chat is working or has a message waiting. Try again once it stops.")
        } else if loses_schedule(handle, now()) {
            Some("This chat has something scheduled that would be lost on another account. Sign in again or wait for usage to keep it.")
        } else {
            None
        }
    });
    refusal.map_or(Ok(()), |refusal| Err(refusal.into()))
}

/// One attempt at the move the person chose. Returns how it went, and whether
/// they did something else about the conversation meanwhile, or `None` where
/// they did before it began. `replaced` is set once its process has ended.
fn attempt_picked(
    host: &SharedHost,
    courier: &mailbox::Handle,
    chat: TerminalId,
    pick: &Pick,
    press: &Press<'_>,
    replaced: &mut bool,
) -> Result<Option<(Outcome, bool)>, String> {
    let continuations = courier.continuations();
    let (availability, handle) = host
        .chat_presentation()
        .availability_and_handle(chat)
        .ok_or(NOT_OPEN)?;
    let turn = Turn::of(host, chat).ok_or(NOT_OPEN)?;
    let live = (availability != Availability::Exited).then(|| (chat, turn, handle.clone()));
    let done = Arc::new(Done::default());
    if !continuations.reserve(press, chat, live.as_ref().map(|_| turn), &done)? {
        return Ok(None);
    }
    let ran = !handle.is_completed();
    let begin = begin_picked(host, courier, chat, turn, &handle, live, availability, pick);
    match begin {
        Ok(begin) => {
            let (outcome, yielded) = carry(courier, host, chat, &begin, &done);
            *replaced |= outcome.successor.is_some() || ran && handle.is_completed();
            Ok(Some((outcome, yielded)))
        }
        Err(error) => {
            continuations.state().moving = None;
            done.end(None);
            courier.wake();
            tracing::warn!(%chat, %error, "cannot tell how the person's move of a conversation is to go");
            Err(COULD_NOT_MOVE.into())
        }
    }
}

/// What [`attempt_picked`] begins, once its move is reserved. Until that ends
/// only the person changes what is saved of the conversation's wait.
fn begin_picked(
    host: &SharedHost,
    courier: &mailbox::Handle,
    chat: TerminalId,
    turn: Turn,
    handle: &runtime::Handle,
    live: Option<(TerminalId, Turn, runtime::Handle)>,
    availability: Availability,
    pick: &Pick,
) -> Result<Begin, String> {
    let continuations = courier.continuations();
    let session = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state.chats.get(&chat).ok_or("it is no longer hosted")?;
        record.current_session()
    };
    let lineage = lineage_of(host, chat)?;
    let saved = with_registry(host, |registry| registry.limit_wait(lineage))?;
    let running = availability == Availability::Running;
    let kept_row = match saved {
        // Its settings and what it waits for are those of the limit.
        Some(wait) if pick.left == Cause::Usage && wait.run.is_none() => Some(wait),
        // The person decides what comes next instead of the run's owner, or of
        // the usage it waited for before.
        Some(_) => {
            continuations.over(courier, host, lineage, None)?;
            None
        }
        None => None,
    };
    let is_saved = kept_row.is_some();
    let original = running
        && (!is_saved
            || continuations
                .state()
                .waits
                .get(&lineage)
                .is_some_and(|followed| followed.original()));
    let wait = match kept_row {
        Some(wait) => wait,
        None => {
            let snapshot = handle.snapshot(None).ok_or("nothing is known of it")?;
            LimitWait::new(
                lineage,
                session.clone(),
                AccountSelection::installation()?
                    .running(host, &session)
                    .map(|account| account.id()),
                handle.finished_at().unwrap_or_else(now),
                ResumePoint::saved(&session.launch),
                Kept::of(&snapshot),
                None,
            )
        }
    };
    // Also where it was paused, which something else may have opened.
    if Turn::of(host, chat) != Some(turn) {
        return Err("it went on meanwhile".into());
    }
    Ok(Begin {
        wait,
        live,
        original,
        limit: super::current_chat_limit(session.launch.provider, handle),
        pressed: true,
        reread: false,
        not_before: 0,
        pick: Some(pick.clone()),
        saved: is_saved,
    })
}

/// The lineage `chat` belongs to.
fn lineage_of(host: &SharedHost, chat: TerminalId) -> Result<Lineage, String> {
    with_registry(host, |registry| {
        Ok(registry.session_lineage(chat)?.unwrap_or(Lineage(chat)))
    })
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
                give_up(host, held.run, None);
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

/// Fails the held `run` with the limit that stopped it, and `why` nothing
/// carried it on where that is known. False where that could not be recorded.
fn give_up(host: &SharedHost, run: RunId, why: Option<&str>) -> bool {
    change(host, run, |registry| {
        registry.give_up_held_run(run, why, now())
    })
}

/// Has the held `run` go on in `chat` with `prompt`. False where that could
/// not be recorded.
fn go_on(host: &SharedHost, run: RunId, chat: TerminalId, prompt: &str) -> bool {
    change(host, run, |registry| {
        registry.carry_on_held_run(run, chat, prompt)
    })
}

fn with_registry<T>(
    host: &SharedHost,
    read: impl FnOnce(&mut Registry) -> Result<T, String>,
) -> Result<T, String> {
    let registry = registry(host)?;
    let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    read(&mut registry)
}

/// Tells everyone watching the agents, the courier included, of a held run
/// that `settle` changed. False where it failed to.
fn change(
    host: &SharedHost,
    run: RunId,
    settle: impl FnOnce(&mut Registry) -> Result<bool, String>,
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

/// The person interrupts `chat`, so what it was doing stays stopped, and what
/// cagents itself wrote to it stays unsaid. The caller doesn't hold the
/// registry.
pub(in crate::host) fn interrupted(host: &SharedHost, chat: TerminalId) {
    interrupted_by(host, chat, Who::Person);
}

/// The work of `chat` as it is when someone ends it.
fn ended_now(host: &SharedHost, chat: TerminalId) -> Option<Ended> {
    Turn::of(host, chat).map(|turn| Ended::of(host, chat, turn))
}

/// [`interrupted`], by `who`.
pub(super) fn interrupted_by(host: &SharedHost, chat: TerminalId, who: Who) {
    unfinished::interrupted(host, chat, who);
    mailbox::interrupted(host, chat);
    if let Some(courier) = host.services().mailbox() {
        courier
            .continuations()
            .end(chat, ended_now(host, chat), Ending::Interrupt);
        waits::interrupted(&courier, host, chat);
    }
}

/// `chat` was closed for good, rather than parked, replaced or ended with the
/// daemon. That counts as the person's Stop, so opening it again just to read
/// it doesn't set it to work. The caller holds neither the host nor the
/// registry.
pub(in crate::host) fn closed_for_good(host: &SharedHost, chat: TerminalId) {
    unfinished::closed(host, chat);
    unfinished::interrupted(host, chat, Who::Person);
    mailbox::interrupted(host, chat);
}

/// The person closes `chat`. Returns where to close it, if it is on its way to
/// another account or has arrived there since the close was asked for.
pub(in crate::host) fn closed(host: &SharedHost, chat: TerminalId) -> Option<Whereabouts> {
    close(host, chat, Ending::Close)
}

fn close(host: &SharedHost, chat: TerminalId, how: Ending) -> Option<Whereabouts> {
    let courier = host.services().mailbox()?;
    let continuations = courier.continuations();
    let end = |chat| continuations.end(chat, ended_now(host, chat), how);
    waits::closed(host, chat);
    // A move says where it went as it ends, so one looked for first can't be
    // missed in between.
    if let Some(moving) = end(chat) {
        return Some(Whereabouts {
            arrived: None,
            moving: Some(moving),
        });
    }
    let presentation = host.chat_presentation();
    if presentation
        .handle(chat)
        .is_some_and(|handle| !handle.is_completed() && !handle.is_read_only_history())
    {
        return None;
    }
    let arrived = continuations.arrived(chat)?;
    // It can have run out there too, and be on its way again.
    let moving = end(arrived);
    let session = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state.chats.get(&arrived)?.current_session()
    };
    Some(Whereabouts {
        arrived: Some(session),
        moving,
    })
}

/// What a close that waits for no move did about the conversation elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::host) enum Elsewhere {
    /// No move took it anywhere.
    No,
    /// It is closed where a move took it.
    Closed,
    /// It is on its way, and the move closes the process it arrives in.
    ClosesThere,
}

/// The person closes `chat` and doesn't wait for a move it is on, which then
/// closes the process it arrives in. One that has arrived is closed there. The
/// caller is admitted.
pub(in crate::host) fn closed_wherever(
    host: &SharedHost,
    chat: TerminalId,
) -> Result<Elsewhere, ProtocolError> {
    match close(host, chat, Ending::CloseThere) {
        None => Ok(
            if host
                .services()
                .mailbox()
                .is_some_and(|courier| courier.continuations().closed_there(chat))
            {
                Elsewhere::Closed
            } else {
                Elsewhere::No
            },
        ),
        Some(Whereabouts {
            arrived: Some(session),
            moving: None,
        }) => close_there(host, &session).map(|()| Elsewhere::Closed),
        Some(_) => Ok(Elsewhere::ClosesThere),
    }
}

/// The move of `agent`'s conversation that is to close the agent once it
/// arrives, for a close by its owner to wait for. One that is already over has
/// closed it.
pub(in crate::host) fn closes_on_arrival(
    host: &SharedHost,
    authority: &Authority,
    agent: AgentId,
) -> Option<Whereabouts> {
    let courier = host.services().mailbox()?;
    let owner = super::origin(host, authority).ok()?;
    let registry = registry(host).ok()?;
    let read = || {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent(agent)
            .ok()
    };
    let agent = read().filter(|agent| agent.origin == owner)?;
    let moving = courier.continuations().closes(agent.session?.id());
    // A move closes the agent before it ends, so one missed above has.
    (moving.is_some() || read()?.closed).then_some(Whereabouts {
        arrived: None,
        moving,
    })
}

/// The person moved `chat` to an account themselves, so what closes one of its
/// earlier processes closes `successor`.
pub(in crate::host) fn switched(host: &SharedHost, chat: TerminalId, successor: TerminalId) {
    if let Some(courier) = host.services().mailbox() {
        courier.continuations().state().went_on(chat, successor);
    }
}

/// The settings of a conversation the person moves to another account
/// themselves, which its process there is to have too. That one starts in the
/// permission mode the conversation was launched with, which can allow more
/// than the one it has now. So the mode is owed from before the original
/// closes, and no message begins a turn there without it. Nobody chooses
/// another until this is dropped.
pub(in crate::host) struct Carried {
    held: owed_modes::Held,
    kept: Kept,
    /// The mode it was owed before.
    before: Option<String>,
}

impl Carried {
    /// Takes the settings of `source`, which runs in `original` and hasn't
    /// been asked to close. A refusal leaves everything as it was.
    pub(in crate::host) fn take(
        host: &SharedHost,
        source: &chat::Session,
        original: &runtime::Handle,
    ) -> Result<Self, ProtocolError> {
        let refused =
            |message: &str| ProtocolError::new(ProtocolErrorCode::NotAdmitted, message, true);
        let modes = host.services().owed_modes();
        let conversation = conversation_of(source);
        let held = modes
            .hold(&conversation, CONFIRM)
            .ok_or_else(|| refused(super::CHANGING_ACCOUNTS))?;
        let snapshot = original
            .snapshot(None)
            .ok_or_else(|| refused(super::CHANGING_ACCOUNTS))?;
        let mut carried = Self {
            held,
            kept: Kept::of(&snapshot),
            before: modes.get(&conversation),
        };
        let owed = carried.last_chosen(host, source.id).and_then(|chosen| {
            if chosen.is_some() {
                carried.kept.permission_mode = chosen;
            }
            if carried.kept.permission_mode.is_none() {
                return Ok(());
            }
            carried.owe(host, carried.kept.permission_mode.as_deref())
        });
        if let Err(error) = owed {
            tracing::warn!(chat = %source.id, %error, "a conversation keeps its account: its permission mode could not be saved");
            carried.stays(host);
            return Err(refused(SWITCH_MODE_NOT_SAVED));
        }
        Ok(carried)
    }

    /// The mode the person chose that the original doesn't have, or may not
    /// have confirmed yet.
    fn last_chosen(&self, host: &SharedHost, chat: TerminalId) -> Result<Option<String>, String> {
        if self.before.is_some() {
            return Ok(self.before.clone());
        }
        let Some(registry) = host.services().execution_registry() else {
            return Ok(None);
        };
        let wait = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .limit_wait_of(chat)?;
        Ok(wait
            .filter(|wait| wait.mode_chosen)
            .and_then(|wait| wait.kept.permission_mode))
    }

    fn owe(&self, host: &SharedHost, mode: Option<&str>) -> Result<(), String> {
        self.held.owe(mode);
        match host.services().execution_registry() {
            Some(registry) => self
                .held
                .save(&mut registry.lock().unwrap_or_else(|p| p.into_inner())),
            None => Ok(()),
        }
    }

    /// The original goes on as it was.
    pub(in crate::host) fn stays(self, host: &SharedHost) {
        if let Err(error) = self.owe(host, self.before.as_deref()) {
            // The courier's next pass saves it.
            tracing::warn!(%error, "cannot save which permission mode a conversation is owed");
        }
    }

    /// Gives the process in `handle` the settings, as far as its provider
    /// takes them within `patience`. A mode it doesn't take stays owed, and
    /// the window says which setting to look at.
    pub(in crate::host) fn give(&self, handle: &runtime::Handle, patience: Duration) {
        let by = Instant::now() + patience;
        let left = |most: Duration| most.min(by.saturating_duration_since(Instant::now()));
        let model = Kept {
            permission_mode: None,
            ..self.kept.clone()
        };
        let mode = Kept {
            permission_mode: self.kept.permission_mode.clone(),
            ..Kept::default()
        };
        // Apart, since the account may not offer the model.
        for kept in [model, mode] {
            if kept.commands(&Kept::default()).is_empty() {
                continue;
            }
            if let Err(error) = kept.give(handle, left(READY), left(CONFIRM), || Ok(true)) {
                tracing::warn!(%error, "a conversation doesn't have a setting it had on its last account");
            }
        }
    }
}

/// Closes `session`, where a conversation arrived that was closed on its way.
/// Returns whether it is closed.
fn close_arrived(host: &SharedHost, session: &chat::Session) -> bool {
    let closed = mailbox::with_open_control(host, || {
        close_there(host, session).map_err(|error| error.message)
    })
    .unwrap_or_else(|| Err("the daemon is closing".into()));
    if let Err(error) = &closed {
        tracing::warn!(successor = %session.id, %error, "a conversation closed on its way to another account still runs there");
    }
    closed.is_ok()
}

fn close_there(host: &SharedHost, session: &chat::Session) -> Result<(), ProtocolError> {
    let target = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let Some(record) = state.chats.get(&session.id) else {
            return Ok(());
        };
        super::super::chat::CloseTarget::for_execution(&state, record, session)
    }?;
    super::super::chat::close_captured(host, target)?;
    super::super::schedules::closed(host, session.id);
    closed_for_good(host, session.id);
    Ok(())
}

/// The person writes to `chat`. Returns whether it was on its way to another
/// account by itself, which is then taken back while it can be.
pub(in crate::host) fn wrote(host: &SharedHost, chat: TerminalId) -> bool {
    host.services()
        .mailbox()
        .is_some_and(|courier| courier.continuations().write(chat, Turn::of(host, chat)))
}

/// A window says that it holds what the person wrote for `chat`: from now on
/// where that is `newly` so, or one message more. Written since a limit stopped
/// the conversation, that comes instead of its turn.
pub(in crate::host) fn lined_up(host: &SharedHost, chat: TerminalId, newly: bool) {
    // A window that shows where the conversation moved to says again what it
    // held before.
    if newly && host.held_followups().expects(chat) {
        return;
    }
    // Once the person has the turn go on now, what they line up follows it.
    let pressed = host.services().mailbox().is_some_and(|courier| {
        lineage_of(host, chat).is_ok_and(|lineage| courier.continuations().pressed(lineage))
    });
    if !pressed {
        wrote(host, chat);
    }
}

/// The provider in `chat` reported `update` of `run` at the end of `turn`, and
/// `registry` has it. The owner of a run that failed is told so, and may give
/// the work out again. Where a person took the agent over meanwhile, their
/// conversation would otherwise still go on with it.
pub(in crate::host) fn reported(
    host: &SharedHost,
    registry: &Registry,
    run: RunId,
    update: &Update,
    chat: TerminalId,
    turn: Turn,
) {
    if !matches!(
        update,
        Update::Finished {
            state: RunState::Failed,
            ..
        }
    ) {
        return;
    }
    let theirs = || {
        let run = registry.agent_run(run)?;
        // One that is held goes on as itself, and one the person sent from
        // the agent's console is theirs to go on.
        Ok::<_, String>(
            !run.state.is_terminal() || registry.agent_dispatch_is_authorized(run.agent, run.id)?,
        )
    };
    match theirs() {
        Ok(true) => {}
        Ok(false) => {
            if let Some(courier) = host.services().mailbox() {
                courier.continuations().leave(host, chat, turn);
            }
        }
        Err(error) => {
            tracing::warn!(%chat, %error, "cannot tell whose run a usage limit stopped");
        }
    }
}

/// The person moves `chat` to an account themselves, with a message for it. A
/// move of its own yields to that as it does to a message, and this waits
/// while it does.
pub(in crate::host) fn yields_to_switch(
    host: &SharedHost,
    chat: TerminalId,
    until: Instant,
    withdrawn: impl Fn() -> bool,
) -> Result<(), ProtocolError> {
    if !wrote(host, chat) {
        return Ok(());
    }
    loop {
        {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            // One that hasn't reserved the conversation no longer can.
            if !state.account_moves.contains_key(&chat) {
                return Ok(());
            }
            if state
                .chats
                .get(&chat)
                .is_none_or(|record| record.handle().is_completed())
                || Instant::now() >= until
            {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::NotAdmitted,
                    super::CHANGING_ACCOUNTS,
                    true,
                ));
            }
        }
        if withdrawn() {
            return Err(super::super::control_gate::withdrawn());
        }
        std::thread::sleep(POLL);
    }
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

/// Whether `command` changes a setting that `chat` can't be given now, since a
/// move is about to give the conversation the ones it had.
pub(super) fn settings_on_the_way(host: &SharedHost, chat: TerminalId, command: &Command) -> bool {
    match command {
        Command::SetModel { .. } => arriving(host, chat),
        Command::SetPermissionMode { .. } => {
            arriving(host, chat)
                || conversation(host, chat).is_some_and(|(conversation, _)| {
                    host.services().owed_modes().is_held(&conversation)
                        && host.services().mailbox().is_some_and(|courier| {
                            let state = courier.continuations().state();
                            state.moving.as_ref().is_some_and(|m| m.carries(chat))
                        })
                })
        }
        _ => false,
    }
}

/// Whether a limit stopped the conversation of `lineage` and it is about to go
/// on by itself. What starts another turn there first would keep it from that.
/// It holds that up for as long as it holds up messages: usage can be back for
/// hours before there is a network to go on with. One that waits for something
/// else and hasn't gone on a while after that was back holds nothing up.
pub(in crate::host) fn goes_on_soon(host: &SharedHost, lineage: Lineage, now: u64) -> bool {
    with_registry(host, |registry| {
        if waits_for_usage_until(registry, lineage, now).is_some() {
            return Ok(true);
        }
        Ok(registry.limit_wait(lineage)?.is_some_and(|wait| {
            wait.phase == WaitPhase::Waiting
                && now <= after(wait.until_ms().unwrap_or(wait.stopped_ms), RECENT)
        }))
    })
    .unwrap_or_else(|error| {
        tracing::warn!(%lineage, %error, "cannot read whether a conversation goes on by itself");
        false
    })
}

/// The permission mode `chat` had before its process closed for another
/// account, where the one it runs in now doesn't have it.
pub(super) fn owed_mode(
    host: &SharedHost,
    chat: TerminalId,
    handle: &runtime::Handle,
) -> Option<String> {
    let modes = host.services().owed_modes();
    if !modes.any() {
        return None;
    }
    let (conversation, instance) = conversation(host, chat)?;
    let shown = handle.permission_mode();
    let courier = host.services().mailbox();
    // A move keeps what its conversation is owed as it is until it ends.
    let state = courier
        .as_ref()
        .map(|courier| courier.continuations().state());
    let moving = state.as_ref().and_then(|state| state.moving.as_ref());
    if moving.is_some_and(|moving| moving.leaves(instance)) {
        return None;
    }
    let mode = modes.get(&conversation)?;
    if shown.as_ref() != Some(&mode) {
        return Some(mode);
    }
    // It may change from here on. The courier saves that, since the caller
    // can hold the registry.
    if !handle.is_completed()
        && moving.is_none_or(|moving| !moving.carries(chat))
        && modes.given(&conversation, &mode)
    {
        drop(state);
        if let Some(courier) = &courier {
            courier.wake();
        }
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
    let modes = host.services().owed_modes();
    let mut asked = false;
    while !handle.is_completed() && owed_mode(host, chat, handle).is_some() {
        if Instant::now() >= until {
            return Err(runtime::Rejection::Refused(MODE_NOT_RESTORED.into()));
        }
        if !asked
            && handle.is_ready()
            && !arriving(host, chat)
            && let Some((conversation, _)) = conversation(host, chat)
            && let Some(_held) = modes.hold(&conversation, Duration::ZERO)
            // Read again, since the person can have chosen another.
            && let Some(mode) = owed_mode(host, chat, handle)
        {
            asked = handle
                .try_command(Command::SetPermissionMode { mode })
                .is_ok();
        }
        std::thread::sleep(POLL);
    }
    Ok(())
}

/// The process of `chat` was sent the permission mode the person
/// [chose](choosing_mode). Its provider can refuse this one too, so where the
/// conversation was owed one, it is owed until the process has it.
pub(in crate::host) fn mode_chosen(
    host: &SharedHost,
    chat: TerminalId,
    handle: &runtime::Handle,
    mode: String,
) {
    let modes = host.services().owed_modes();
    if !modes.any() || conversation(host, chat).is_none_or(|(owed, _)| modes.get(&owed).is_none()) {
        return;
    }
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

/// Keeps the permission mode each agent at work has, which its provider or an
/// approved plan can change too. One not in a turn may be in a process that
/// has yet to be given it back.
fn keep_modes(host: &SharedHost) {
    let working = match with_registry(host, |registry| registry.working_agent_modes()) {
        Ok(working) => working,
        Err(error) => {
            tracing::warn!(%error, "cannot read which agents are at work");
            return;
        }
    };
    for (agent, chat, kept) in working {
        let Some(mode) = host
            .chat_presentation()
            .handle(chat)
            .and_then(|handle| handle.permission_mode())
            .filter(|mode| kept.as_ref() != Some(mode))
        else {
            continue;
        };
        if let Err(error) = with_registry(host, |registry| {
            registry.choose_agent_mode(agent, Some(&mode))
        }) {
            tracing::warn!(%chat, %error, "cannot save the permission mode of an agent at work");
        }
    }
}

/// Owes the conversation of `agent`, opened again by a daemon that never saw
/// the process it was in, the permission mode it had there. The new process
/// has the one the agent was started with.
pub(super) fn owe_chosen_mode(
    host: &SharedHost,
    agent: &crate::agent_execution::Agent,
) -> Result<(), String> {
    let Some(HostedSession::Chat(session)) = &agent.session else {
        return Ok(());
    };
    let Some(mode) = with_registry(host, |registry| registry.agent_chosen_mode(agent.id))? else {
        return Ok(());
    };
    let conversation =
        conversation(host, session.id).map_or_else(|| conversation_of(session), |(id, _)| id);
    // What they choose from here on comes after this.
    let _held = host
        .services()
        .owed_modes()
        .hold(&conversation, CONFIRM)
        .ok_or(SETTINGS_ON_THE_WAY)?;
    owed_modes::owe(host, &conversation, Some(&mode))
}

/// The permission mode a conversation goes on in after its provider ended, of
/// the one it last had `shown` and one `chosen` since that it never answered.
/// The choice counts where it allows no more; a wider one was to count only
/// once it was shown. None where the two can't be compared.
fn mode_to_keep(
    provider: Provider,
    shown: Option<String>,
    chosen: Option<String>,
) -> Option<String> {
    let Some(chosen) = chosen else { return shown };
    let shown = shown?;
    if allows_no_more(provider, &shown, &chosen) {
        Some(chosen)
    } else {
        allows_no_more(provider, &chosen, &shown).then_some(shown)
    }
}

/// Whether `handle` stopped by itself with a permission mode chosen that it
/// never answered, and [neither that nor the one it had](mode_to_keep) can be
/// said to allow less.
pub(in crate::host) fn ended_mode_unknown(
    session: &chat::Session,
    handle: &runtime::Handle,
) -> bool {
    if session.launch.provider != crate::agent::Provider::Codex
        || !session.owns_codex_listener()
        || !handle.ended_by_itself()
    {
        return false;
    }
    let chosen = handle.unanswered_permission_mode();
    chosen.is_some()
        && mode_to_keep(session.launch.provider, handle.permission_mode(), chosen).is_none()
}

/// Owes each Codex conversation whose server ended by itself the permission
/// mode [it goes on in](mode_to_keep). The next daemon opens it again without naming one.
pub(in crate::host) fn owe_ended_modes(
    host: &SharedHost,
    chats: &[(chat::Session, runtime::Handle, uuid::Uuid)],
) {
    let modes = host.services().owed_modes();
    let mut noted = false;
    for (session, handle, _) in chats {
        if session.launch.provider != crate::agent::Provider::Codex
            || !session.owns_codex_listener()
            || !handle.ended_by_itself()
        {
            continue;
        }
        if let Some(conversation) = handle.confirmed_session_id()
            && let Some(mode) = mode_to_keep(
                session.launch.provider,
                handle.permission_mode(),
                handle.unanswered_permission_mode(),
            )
            // One it is still owed came first, and it never had that.
            && modes.get(&conversation).is_none()
        {
            modes.note(&conversation, Some(&mode));
            noted = true;
        }
    }
    if noted && let Err(error) = owed_modes::save(host) {
        tracing::warn!(%error, "cannot save the permission modes of chats whose provider ended");
    }
}

/// The computer ends this daemon and the agents with it, as when it shuts
/// down. Their runs go on once a daemon serves again.
pub(in crate::host) fn cut_off_at_exit(host: &SharedHost) {
    match with_registry(host, |registry| registry.cut_off_agent_runs(now())) {
        Ok(0) => {}
        Ok(runs) => tracing::info!(runs, "agents at work go on when cagents next runs"),
        Err(error) => {
            tracing::warn!(%error, "agents at work will not go on by themselves");
        }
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

/// The name `session`'s permission mode is held and owed under: the ID its
/// conversation has with its provider, once it has one.
fn conversation_of(session: &chat::Session) -> String {
    let conversation = session.launch.session_id.clone();
    conversation.unwrap_or_else(|| session.id.to_string())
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

impl Unsaid {
    /// The prompt that says so as things are now: the account it left can be
    /// back by the time it is asked.
    fn prompt(&self) -> String {
        let notice = self.moved.notice(&Calendar::now());
        chat::continue_on_account(&notice, &self.why, self.ended)
    }
}

impl Moved {
    /// The line that says what happened: where the conversation goes on, and
    /// until when the account it left is out. The conversation's provider
    /// receives it, so it names accounts only as the reader named them, never
    /// by their e-mail.
    fn notice(&self, calendar: &Calendar) -> String {
        let to = self.to.as_deref().unwrap_or("another account");
        let from = self.from.as_deref().unwrap_or("The last one");
        if self.archived {
            return format!("Continued on {to}. {from} was archived.");
        }
        match self.left {
            Cause::Usage => {}
            Cause::SignIn => return format!("Continued on {to}. {from} is signed out."),
            Cause::Capacity => {
                return format!("Continued on {to}. {from} had no capacity for the model.");
            }
            Cause::Connection => {
                return format!("Continued on {to}. {from} lost its connection.");
            }
        }
        let Some(back) = self.back_ms.and_then(timestamp_ms) else {
            return format!("Continued on {to}. {from} is out.");
        };
        match calendar.until(back) {
            Some(until) => format!("Continued on {to}. {from} is out until {until}."),
            None => format!("Continued on {to}. {from} was out."),
        }
    }
}

#[cfg(test)]
#[path = "continuation_tests.rs"]
mod tests;
