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
        Account, AccountId, Identity, handoff,
        registry::Choosable,
        routing::{CapacityScore, Hold, Reach, Selected},
    },
    agent::Provider,
    agent_execution::{
        Agent, Authority, HostedSession, Lineage, State as RunState, Update,
        directory::UsageLimit,
        permission::{
            LiveModeOutcome, acts_unasked, allows_no_more, claude_terminal_mode, goes_on_without,
        },
    },
    chat::{
        self, Command,
        draft_permission::{PermissionPreview, recipe_permission_mode},
        permission_mode::{self, same_mode, skips_approvals},
        runtime,
    },
    host::{
        chat::{
            Availability, LeftSettings, StartMode, last_settings_left, recorded_agent_for_resume,
            trust::names_settings,
        },
        model::{
            AgentSettings, Cause, ConversationTraces, EndedTurn, HeldRun, KeptSettings as Kept,
            LimitWait, Moved, Registry, Unsaid, WaitPhase, WaitsFor,
        },
        parting,
        state::LinedUp,
        unfinished::{self, Who},
    },
    model::{AgentId, LaunchRecipe, RunId, TerminalId, agent_recovery::AgentProcess},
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
pub(in crate::host) use crate::chat::failure::SETTINGS_ON_THE_WAY;
pub(in crate::host) use automation::{Routed, kept, route};
use waits::{After, Begin, Followed};
pub(super) use waits::{chats_out_of_usage, out_of_usage};
pub(in crate::host) use waits::{
    choosing_mode, folders_waited_in, plan, settings_chosen, waits_for_usage, waits_for_usage_until,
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
/// How long a stop waits in all until those who hold the permission mode of a
/// chat let go of it. A restart leaves 5 s for the whole stop.
const LET_GO: Duration = Duration::from_secs(1);
const POLL: Duration = Duration::from_millis(50);
/// How often the modes of the agents at work are read. One in a helper is asked
/// for its whole snapshot, so not on each pass.
const MODES: Duration = Duration::from_secs(30);
/// How many conversations are looked at in one pass for a mode that isn't kept:
/// each can take a helper some seconds to answer, and mail waits meanwhile. The
/// next pass, [`SETTLING`] later, takes the rest.
const MODE_LOOKS: usize = 4;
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
/// person has to act first, doesn't keep the work stopped for good, nor does
/// one that closed and may not come back.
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

/// How long something sent waits for a process that starts, which most are
/// ready within. Past that its sender is told to send it again. What a window
/// sends waits this long twice, 4 seconds in all: before it takes the control
/// gate, in [`started`], and once more where it is admitted.
pub(super) const STARTING: Duration = Duration::from_secs(2);
/// Why a conversation whose process starts takes no message yet.
const STILL_STARTING: &str = "Not sent: this chat is still starting. Send again in a moment.";
/// How long a permission mode the person chose is watched for, so that what
/// waits for it goes on once the process has it.
const MODE_ARRIVES: Duration = Duration::from_secs(2 * 60);
/// How long a new chat made from another waits for that one to have its
/// permission mode. A window waits for the copy as well, so not for long.
const MODE_TO_COPY: Duration = Duration::from_secs(4);
/// And one that is to say whether that mode is all there is to its permissions.
const PROFILE_TO_TELL: Duration = Duration::from_secs(1);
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
    /// When the reads began that each firing waited for before it started.
    rounds: BTreeMap<uuid::Uuid, u64>,
    /// When each conversation was last asked to go on.
    asked: BTreeMap<Lineage, Asked>,
    /// When the next conversation that waited may start, so that those one
    /// reset lets go on don't all start at once.
    next_start: u64,
    /// When the modes of the agents at work are next read.
    modes_due: u64,
    /// The last turn in which each open conversation's mode was looked at,
    /// whether that ran, and whether there is more to look at before the next.
    looked: BTreeMap<TerminalId, (u64, bool, Option<u64>)>,
    /// The look taken last at each open conversation for a mode that
    /// [isn't kept](find_mode).
    unfound: BTreeMap<TerminalId, Unfound>,
    /// The conversations with messages the person queued that wait for their
    /// account to be signed in again.
    signed_out: BTreeMap<TerminalId, SignedOut>,
    /// The conversation a test keeps where it is while it arranges the rest.
    #[cfg(test)]
    kept: Option<TerminalId>,
}

/// A conversation whose queue waits for a sign-in.
struct SignedOut {
    /// The turn that the login ended.
    turn: Turn,
    /// The login its account had then, if known.
    login: Option<Identity>,
    /// Only a reading later than this tells of a sign-in: when that turn
    /// ended, or when its provider was last asked about the login.
    since: u64,
}

/// A conversation that may have gone to a mode of which nothing is kept.
struct Unfound {
    /// The turn it was in, or was in last, and whether that ran.
    turn: (u64, bool),
    /// When it was first seen there.
    since: u64,
    /// When to look again, if anything can still be on its way.
    next: Option<u64>,
    /// The mode it showed last, and when in its history that was.
    seen: SeenMode,
}

/// The generation of its conversation a mode was read at, and that mode.
type SeenMode = Option<(u64, Option<String>)>;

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

    pub(in crate::host) fn number(self) -> u64 {
        self.number
    }

    pub(in crate::host) fn ended_turn(self, finished_at: Option<u64>) -> EndedTurn {
        EndedTurn {
            instance: self.instance,
            turn: self.number,
            finished_at,
        }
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

    fn from_ended_turn(host: &SharedHost, chat: TerminalId, ended: EndedTurn) -> Self {
        let turn = Turn::new(ended.instance, ended.turn);
        let finished = ended
            .finished_at
            .or_else(|| Self::of(host, chat, turn).finished);
        Self { turn, finished }
    }

    fn into_ended_turn(self) -> EndedTurn {
        self.turn.ended_turn(self.finished)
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
        self.leave_ended(chat, Ended::of(host, chat, turn));
    }

    fn leave_ended(&self, chat: TerminalId, left: Ended) {
        let mut state = self.state();
        if state
            .ended
            .get(&chat)
            .is_none_or(|ended| ended.turn == left.turn || !ended.turn.ends(&left.turn))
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
            let mut noted = None;
            if let Some(ended) = self.state().ended.get_mut(&chat)
                && ended.turn == turn
                && ended.finished.is_none()
            {
                ended.finished = now.finished;
                noted = now.finished;
            }
            if let Some(finished) = noted
                && let Err(error) = with_registry(host, |registry| {
                    let Some(agent) = registry.agent_for_session(chat)? else {
                        return Ok(());
                    };
                    registry.note_ended_turn_finished_at(
                        agent.id,
                        turn.instance,
                        turn.number,
                        finished,
                    )
                })
            {
                tracing::warn!(%chat, %error, "cannot record when an ended turn finished");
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

    /// Looks for the permission mode that each open conversation went to while
    /// [nothing was kept](find_mode) of it. A turn can bring one, so it looks as
    /// a turn begins or ends, and now and then during one, since the computer
    /// can go down in the middle of it. In a process an earlier daemon opened, a
    /// choice can also still be on its way for a while after. That of an agent at
    /// work is [kept](keep_modes) as the agent's. Returns when to look again.
    fn find_modes(&self, host: &SharedHost, now: u64) -> Option<u64> {
        let working = with_registry(host, |registry| registry.working_agent_modes());
        let working = working.unwrap_or_default();
        let working: BTreeSet<_> = working.into_iter().map(|(_, chat, _)| chat).collect();
        let open: Vec<_> = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            state
                .chats
                .iter()
                .filter(|(_, record)| changes_modes(record.stream().session.launch.provider))
                .filter(|(chat, record)| {
                    !working.contains(chat) || record.start_mode() == StartMode::Unknown
                })
                .map(|(chat, record)| (*chat, record.handle()))
                .filter(|(_, handle)| handle.provider_running() || handle.provider_parked())
                .collect()
        };
        let mut before = std::mem::take(&mut self.state().unfound);
        let mut next = None;
        let mut found = false;
        let mut unfound = BTreeMap::new();
        let mut looks = 0;
        for (chat, handle) in open {
            let turn = handle.turn_state();
            let turn = (turn.generation, turn.running);
            let mut look = match before.remove(&chat) {
                Some(last) if last.turn == turn => last,
                last => Unfound {
                    turn,
                    since: now,
                    next: Some(now),
                    seen: last.and_then(|last| last.seen),
                },
            };
            if look.next.is_some_and(|at| at <= now) {
                if looks == MODE_LOOKS {
                    next = sooner(next, after(now, SETTLING));
                    unfound.insert(chat, look);
                    continue;
                }
                looks += 1;
                found |= find_mode(host, chat, &handle, &mut look.seen);
                let arrives = turn.1
                    || now < after(look.since, MODE_ARRIVES)
                        && start_mode(host, chat) == Some(StartMode::Unknown);
                look.next = arrives.then(|| after(now, MODES));
            }
            if let Some(at) = look.next {
                next = sooner(next, at);
            }
            unfound.insert(chat, look);
        }
        self.state().unfound = unfound;
        if found && let Err(error) = owed_modes::save(host) {
            tracing::warn!(%error, "cannot save the permission modes conversations went to");
        }
        next
    }

    /// Follows the permission mode of each open conversation that can have
    /// changed since the last step, as one whose turn has ended, and now and
    /// then of all. Returns when to look again at one that is still to get
    /// its mode.
    fn keep_modes(&self, host: &SharedHost, now: u64) -> Option<u64> {
        let mut next = self.find_modes(host, now);
        let open = open_chats(host);
        let (every, before) = {
            let mut state = self.state();
            let every = now >= state.modes_due;
            if every {
                state.modes_due = after(now, MODES);
            }
            (every, std::mem::take(&mut state.looked))
        };
        let mut looked = BTreeMap::new();
        let mut noted = false;
        let approvals = host.services().sandbox_approvals();
        let said = approvals.modes_untaken();
        for open in &open {
            noted |= note_start(host, open.chat, &open.handle);
            // Nothing took it up where the chat told it before it was published.
            noted |= note_left_to_do(host, open.instance, &open.handle);
            let (turn, running) = open.turn;
            let last = before.get(&open.chat).copied();
            let same = last.filter(|last| (last.0, last.1) == open.turn);
            let look_again = match same {
                // One still to get its mode is looked at whatever told of it,
                // as the person can have chosen that just now. So is one that
                // says it goes on without, or is to say so, as either can end.
                Some((_, _, None))
                    if !every && !misses_mode(host, open.chat) && !said.contains(&open.chat) =>
                {
                    None
                }
                _ => follow_mode_of(host, open).map(|wait| after(now, wait)),
            };
            if last.is_some() && same.is_none() && !running {
                keep_agent_mode(host, open.chat, &open.handle);
            }
            if let Some(at) = look_again {
                next = sooner(next, at);
            }
            looked.insert(open.chat, (turn, running, look_again));
        }
        for chat in approvals.modes_untaken() {
            if open.iter().any(|open| open.chat == chat) {
                // Nothing may tell of its process ending.
                next = sooner(next, after(now, MODES));
            } else if approvals.say_mode_untaken(chat, None) {
                // The next process says it again if it doesn't take it either.
                crate::host::sandbox_approvals::notify_chat_changed(host, chat, None);
            }
        }
        self.state().looked = looked;
        if noted && let Err(error) = owed_modes::save(host) {
            tracing::warn!(%error, "cannot save what the next processes of open conversations are to have");
        }
        if every {
            keep_modes(host);
            see_picked_modes(host);
        }
        next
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
        let modes = self.keep_modes(host, now);
        let saved = held_runs(host).and_then(|held| {
            Ok((
                held,
                with_registry(host, |registry| registry.limit_waits())?,
            ))
        });
        let (mut held, unattached, waits) = match saved {
            Ok(((held, unattached), waits)) => (held, unattached, waits),
            Err(error) => {
                tracing::warn!(%error, "cannot read what a usage limit stopped");
                return Some(after(now, RETRY));
            }
        };
        let open = self.follow(host, limits, now);
        if self.moving() {
            return None;
        }
        let mut due = self.settle_held(host, &mut held, &unattached, &waits, limits, now);
        if let Some(at) = modes {
            due = sooner(due, at);
        }
        if let Some(at) = self.check_signed_in(host, now) {
            due = sooner(due, at);
        }
        for (chat, stop) in open {
            if held.get(&chat).is_some_and(|held| {
                held.is_automation()
                    || held.waits_for_newer
                    || held.cause != Cause::Usage
                    || held.no_allowance
            }) {
                // Followed by what stopped the run, or by a later version.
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
                && let Some(held_run) = held.get(&chat)
            {
                let ended = held_run
                    .ended_turn
                    .map(|ended| Ended::from_ended_turn(host, chat, ended))
                    .unwrap_or_else(|| Ended::of(host, chat, stop.turn));
                self.leave_ended(chat, ended);
                if !give_up(host, held_run.run, None, Some(ended.into_ended_turn())) {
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
    /// already left as it is, and leaves in `held` those still undecided,
    /// those that go on with one of `waits` and those whose wait can't be
    /// read. Returns when to look again.
    fn settle_held(
        &self,
        host: &SharedHost,
        held: &mut BTreeMap<TerminalId, HeldRun>,
        unattached: &[HeldRun],
        waits: &[LimitWait],
        limits: &BTreeMap<TerminalId, UsageLimit>,
        now: u64,
    ) -> Option<u64> {
        let mut due: Option<u64> = None;
        for held in unattached {
            if held.waits_for_newer {
                continue;
            }
            if held.cause == Cause::Start {
                self.settle_held_start(host, held, now, &mut due);
            }
        }
        held.retain(|chat, held| {
            if held.may_go_on
                && let Some(mut ended) = held.ended_turn
                && ended.finished_at.is_none()
                && let Some(finished) =
                    Ended::of(host, *chat, Turn::new(ended.instance, ended.turn)).finished
            {
                ended.finished_at = Some(finished);
                held.ended_turn = Some(ended);
                if let Err(error) = with_registry(host, |registry| {
                    registry.note_held_turn_finished_at(
                        held.run,
                        ended.instance,
                        ended.turn,
                        finished,
                    )
                }) {
                    tracing::warn!(%chat, run = %held.run, %error, "cannot record when a held turn finished");
                }
            }
            if held.waits_for_newer {
                return true;
            }
            if held.may_go_on && waits.iter().any(|wait| wait.run == Some(held.run)) {
                return true;
            }
            if held.may_go_on && wait_is_unreadable(host, *chat) {
                due = sooner(due, after(now, RETRY));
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
            if held.cause == Cause::Start {
                return self.settle_held_start(host, held, now, &mut due);
            }
            if held.cause == Cause::SignIn {
                return self.settle_held_sign_in(host, *chat, held, now, &mut due);
            }
            if held.cause == Cause::Usage
                && (held.no_allowance
                    || !matches!(held.agent.spec.provider, Provider::Claude | Provider::Codex))
            {
                return self.settle_held_other_usage(host, *chat, held, limits, now, &mut due);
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
                _ if !held.may_go_on || now > until || held.session != Some(*chat) => None,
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
                if !self.give_up_chat_held(host, *chat, held) {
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

    fn give_up_chat_held(&self, host: &SharedHost, chat: TerminalId, held: &HeldRun) -> bool {
        let ended = held
            .ended_turn
            .map(|ended| Ended::from_ended_turn(host, chat, ended))
            .or_else(|| {
                self.last_turn_of_run(host, chat, held.stopped_ms)
                    .map(|turn| Ended::of(host, chat, turn))
            });
        if let Some(ended) = ended {
            self.leave_ended(chat, ended);
        }
        give_up(host, held.run, None, ended.map(Ended::into_ended_turn))
    }

    /// Decides a held `Cause::Start` run. Returns `true` while it remains held.
    fn settle_held_start(
        &self,
        host: &SharedHost,
        held: &HeldRun,
        now: u64,
        due: &mut Option<u64>,
    ) -> bool {
        if !held.may_go_on {
            let ended = if let Some(HostedSession::Chat(session)) = &held.agent.session {
                let ended = held
                    .ended_turn
                    .map(|ended| Ended::from_ended_turn(host, session.id, ended));
                if let Some(ended) = ended {
                    self.leave_ended(session.id, ended);
                }
                ended.map(Ended::into_ended_turn)
            } else {
                held.ended_turn
            };
            if !give_up(host, held.run, None, ended) {
                *due = sooner(*due, after(now, RETRY));
            }
            return false;
        }
        if !cli_is_ready(&held.agent) {
            *due = sooner(*due, after(now, RETRY));
            return true;
        }
        // Space out retries whenever the binary already looks executable (e.g.
        // `Exec format error` or bad interpreter) so an unchanged broken binary
        // never burns through retry attempts in seconds.
        let wait = RETRY * (1u32 << held.stops.saturating_sub(1).min(5));
        let backoff = after(held.stopped_ms, wait.min(LONGEST_RETRY));
        if now < backoff {
            *due = sooner(*due, backoff);
            return true;
        }
        if !release_held(host, held.run, "") {
            *due = sooner(*due, after(now, RETRY));
            return true;
        }
        false
    }

    /// Decides a non-automation held `Cause::SignIn` run across all providers.
    /// Keeps the run held while signed out instead of timing out after
    /// `RECENT`, and resumes once `Event::LoginRecovered` clears the chat
    /// failure (past `RETRY` so a pre-failure `finished_at` never spuriously
    /// releases a freshly held run) or the managed account signs in again.
    /// Returns `true` while it remains held.
    fn settle_held_sign_in(
        &self,
        host: &SharedHost,
        chat: TerminalId,
        held: &HeldRun,
        now: u64,
        due: &mut Option<u64>,
    ) -> bool {
        if !held.may_go_on {
            if !self.give_up_chat_held(host, chat, held) {
                *due = sooner(*due, after(now, RETRY));
            }
            return false;
        }
        let provider = held.agent.spec.provider;
        let handle = host
            .chat_presentation()
            .handle(chat)
            .filter(|handle| !handle.is_completed());
        if handle.is_some() && held.session != Some(chat) {
            // Reopened in another process, which may carry different settings.
            if !self.give_up_chat_held(host, chat, held) {
                *due = sooner(*due, after(now, RETRY));
            }
            return false;
        }
        let sure = after(held.stopped_ms, RETRY);
        let account_recovered = matches!(
            provider,
            Provider::Claude | Provider::Codex | Provider::Antigravity
        ) && matches!(
            &held.agent.session,
            Some(HostedSession::Chat(session))
                if account_signed_in_since(host, session, held.stopped_ms)
        );
        let live_recovered = match &handle {
            Some(handle) if handle.failure().is_none() => {
                if now < sure && !account_recovered {
                    *due = sooner(*due, sure);
                    return true;
                }
                now >= sure && handle.finished_at().is_some()
            }
            _ => false,
        };
        if !live_recovered && !account_recovered {
            if matches!(
                provider,
                Provider::Claude | Provider::Codex | Provider::Antigravity
            ) {
                *due = sooner(*due, after(now, RECHECK));
            }
            return true;
        }
        if let Some(handle) = handle {
            if let Some(at) = self.run_gives_way(host, chat, held.stopped_ms, now) {
                *due = sooner(*due, at);
                return true;
            }
            if !handle.takes_courier() {
                return true;
            }
            if !go_on(host, held.run, chat, chat::CONTINUE_SIGNED_IN) {
                *due = sooner(*due, after(now, RETRY));
                return true;
            }
            return false;
        }
        if !release_held(host, held.run, chat::CONTINUE_SIGNED_IN) {
            *due = sooner(*due, after(now, RETRY));
            return true;
        }
        false
    }

    /// Has the provider of each conversation whose queue waits for a sign-in
    /// check its login, once its account was read signed in again as who it
    /// was. The provider sends the queue where the login works, except what a
    /// Stop holds, so that needs no window to show the conversation. Returns
    /// when to look again.
    fn check_signed_in(&self, host: &SharedHost, now: u64) -> Option<u64> {
        let mut before = std::mem::take(&mut self.state().signed_out);
        let mut waiting = BTreeMap::new();
        let mut accounts = None;
        for open in open_chats(host) {
            let Open { chat, handle, .. } = &open;
            // Idle, and yet closed to the courier: the person queued messages.
            if !handle.is_idle() || handle.takes_courier() {
                continue;
            }
            let Some(session) = host.chat_presentation().session(*chat) else {
                continue;
            };
            let provider = session.launch.provider;
            // Those that read their sign-in again while they run, and whose
            // readings say who is signed in.
            if !matches!(provider, Provider::Claude | Provider::Codex) {
                continue;
            }
            let Some(failure) = handle
                .failure()
                .filter(|failure| chat::requires_sign_in(provider, failure))
            else {
                continue;
            };
            let Some(finished) = handle.finished_at() else {
                continue;
            };
            if accounts.is_none() {
                match AccountSelection::current(host) {
                    Ok(current) => accounts = Some(current),
                    Err(error) => {
                        tracing::warn!(%error, "cannot read whether an account is signed in again");
                        self.state().signed_out = before;
                        return Some(after(now, RETRY));
                    }
                }
            }
            let Some(accounts) = &accounts else { continue };
            let Some(account) = accounts
                .running(host, &session)
                .or_else(|| accounts.bound(&session.launch))
            else {
                continue;
            };
            let turn = Turn::new(open.instance, open.turn.0);
            let mut waits = before
                .remove(chat)
                .filter(|waits| waits.turn == turn)
                .unwrap_or_else(|| SignedOut {
                    turn,
                    login: accounts.login_before(&account, finished),
                    since: finished,
                });
            if let Some(login) = &waits.login
                && accounts.stops(&account, None, None) != Some(Cause::SignIn)
                && accounts.signed_in_as(&account, login, waits.since)
            {
                let command = Command::ResumeAfterLogin {
                    failure,
                    expected: Some(login.clone()),
                };
                let asked = mailbox::with_open_control(host, || {
                    super::submit_work(Some(host), *chat, handle, || handle.try_command(command))
                });
                match asked {
                    // An update holds it, or a window asks just now.
                    None => {}
                    Some(Err(runtime::Rejection::Refused(error))) => {
                        tracing::debug!(%chat, %error, "cannot check a new sign-in yet");
                    }
                    Some(Ok(()) | Err(runtime::Rejection::Unacknowledged(_))) => waits.since = now,
                }
            }
            waiting.insert(*chat, waits);
        }
        let next = (!waiting.is_empty()).then(|| after(now, RECHECK));
        self.state().signed_out = waiting;
        next
    }

    /// Decides a non-automation held `Cause::Usage` run for providers without
    /// multi-account auto-migration (`Antigravity`, `Muse`, `Omp`), or for any
    /// login with `FailureKind::NoAllowance`. Stays held while limited or
    /// lacking allowance, and resumes once the reset passes, account readings
    /// show recovery, or the failure clears. Returns `true` while it remains
    /// held.
    fn settle_held_other_usage(
        &self,
        host: &SharedHost,
        chat: TerminalId,
        held: &HeldRun,
        limits: &BTreeMap<TerminalId, UsageLimit>,
        now: u64,
        due: &mut Option<u64>,
    ) -> bool {
        if !held.may_go_on {
            if !self.give_up_chat_held(host, chat, held) {
                *due = sooner(*due, after(now, RETRY));
            }
            return false;
        }
        let provider = held.agent.spec.provider;
        let handle = host
            .chat_presentation()
            .handle(chat)
            .filter(|handle| !handle.is_completed());
        if handle.is_some() && held.session != Some(chat) {
            // Reopened in another process, which may carry different settings.
            if !self.give_up_chat_held(host, chat, held) {
                *due = sooner(*due, after(now, RETRY));
            }
            return false;
        }
        let sure = after(held.stopped_ms, RETRY);
        if held.no_allowance {
            let Some(handle) = handle else {
                return true;
            };
            if handle.failure().is_some() {
                return true;
            }
            if now < sure {
                *due = sooner(*due, sure);
                return true;
            }
            if handle.finished_at().is_none() {
                return true;
            }
            if let Some(at) = self.run_gives_way(host, chat, held.stopped_ms, now) {
                *due = sooner(*due, at);
                return true;
            }
            if !handle.takes_courier() {
                return true;
            }
            if !go_on(host, held.run, chat, chat::CONTINUE_PAST_LIMIT) {
                *due = sooner(*due, after(now, RETRY));
                return true;
            }
            return false;
        }
        if let Some(handle) = handle {
            if limits.contains_key(&chat) {
                return true;
            }
            let handle_has_usage_failure = handle
                .failure()
                .as_deref()
                .is_some_and(|failure| Cause::of_failure(provider, failure) == Some(Cause::Usage));
            if handle_has_usage_failure {
                // Re-check the live handle at `now` so a stale or empty
                // `limits` snapshot never releases a run whose usage limit
                // still holds, while a reset or newer account reading that
                // genuinely lifted the limit still releases it.
                if let Some(limit) = super::directory::chat_limit(
                    provider,
                    &handle,
                    || {
                        super::account_info::Accounts::load(host, now)
                            .and_then(|accounts| accounts.of(provider, &handle))
                    },
                    now,
                ) {
                    if let Some(at) = limit.resets_at.filter(|at| *at >= 0) {
                        *due = sooner(*due, (at as u64).saturating_mul(1000));
                    }
                    return true;
                }
            } else if now < sure {
                *due = sooner(*due, sure);
                return true;
            } else if handle.failure().is_some() || handle.finished_at().is_none() {
                return true;
            }
            if let Some(at) = self.run_gives_way(host, chat, held.stopped_ms, now) {
                *due = sooner(*due, at);
                return true;
            }
            if !handle.takes_courier() {
                return true;
            }
            if !go_on(host, held.run, chat, chat::CONTINUE_PAST_LIMIT) {
                *due = sooner(*due, after(now, RETRY));
                return true;
            }
            return false;
        }
        let Some(diagnostic) = held.diagnostic.as_deref() else {
            return true;
        };
        let account = match &held.agent.session {
            Some(HostedSession::Chat(session)) => AccountSelection::current(host)
                .ok()
                .and_then(|accounts| accounts.bound(&session.launch))
                .and_then(|account| {
                    super::account_info::Accounts::load(host, now).map(|info| {
                        let account = info.of_account(&account);
                        if provider == Provider::Antigravity {
                            let model = held.agent.spec.model.as_deref().or_else(|| {
                                session
                                    .launch
                                    .draft_model
                                    .as_deref()
                                    .and_then(|draft| draft.model.as_deref())
                            });
                            super::directory::on_antigravity_pool(account, model)
                        } else {
                            account
                        }
                    })
                }),
            _ => None,
        };
        if let Some(limit) = super::directory::usage_limit(
            provider,
            diagnostic,
            Some(held.stopped_ms),
            account.as_ref(),
            now,
        ) {
            if let Some(at) = limit.resets_at.filter(|at| *at >= 0) {
                *due = sooner(*due, (at as u64).saturating_mul(1000));
            }
            return true;
        }
        if !release_held(host, held.run, chat::CONTINUE_PAST_LIMIT) {
            *due = sooner(*due, after(now, RETRY));
            return true;
        }
        false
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
        if run.is_some() && wait_is_unreadable(host, chat) {
            return Ok(Verdict::Wait(after(now, RETRY)));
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
        let refused = refused_before_it_began(handle.failure().as_deref());
        {
            let registry = registry(host)?;
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(agent) = registry.agent_for_session(chat)?
                && !agent.closed
                && run.is_none()
            {
                // The registry holds the run that can go on once its
                // provider's report of the stop has settled, which may have
                // been since `run` was read. One held for longer is one this
                // version can't read.
                if registry.agent_has_unsettled_work(agent.id)? {
                    return Ok(Verdict::Wait(after(now, SETTLING)));
                }
                if registry.agent_waits_at_limit(agent.id)? {
                    let soon = if now < after(stop.at, RETRY) {
                        SETTLING
                    } else {
                        RETRY
                    };
                    return Ok(Verdict::Wait(after(now, soon)));
                }
                // Its owner follows its runs, which a prompt outside them
                // would leave behind. Where a person took it over, only a
                // turn of their own goes on, not a run that has just ended.
                if !registry.agent_is_interactive(agent.id)?
                    || self.has_ended(chat, &stop.turn)
                    || registry.agent_turn_ended(
                        agent.id,
                        stop.turn.instance,
                        stop.turn.number,
                        stop.at,
                        refused,
                    )?
                {
                    return Ok(Verdict::Leave);
                }
            }
        }
        // Only now is it sure that no run is about to be held for this stop. A
        // run the provider refused is sent its own prompt, and one refused as
        // it was asked to go on still has what it was to go on with.
        if run.is_none() && refused && !self.asked_lately(lineage_of(host, chat)?, now) {
            return Ok(Verdict::Leave);
        }
        if loses_schedule(&handle, now) {
            return Ok(Verdict::Leave);
        }
        Ok(Verdict::GoesOn)
    }

    /// Whether the conversation of `wait`, which `handle` runs, can go on now.
    /// Otherwise when to look again: at that time, or at the next edge.
    fn ready(wait: &LimitWait, handle: &runtime::Handle, now: u64) -> Result<(), Option<u64>> {
        if !handle.takes_courier_for_limit_move() || !handle.requests().is_empty() {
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
        Ok(())
    }

    /// As [`Self::gives_way`], for a conversation whose account is known to be
    /// at `limit`.
    fn window_first(
        &self,
        host: &SharedHost,
        lineage: Lineage,
        chat: TerminalId,
        limit: Option<&UsageLimit>,
        now: u64,
    ) -> Option<u64> {
        // A window keeps what it holds until the account has usage again, so
        // while the account has none there is nothing to let go first.
        let window_waits =
            limit.is_some_and(|limit| chat::failure::account_wide_limit(&limit.summary));
        if window_waits {
            return None;
        }
        self.gives_way(host, lineage, chat, now)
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
                | After::WentOn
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
    /// Whether the move carried and sent a limit-held queue onto the successor
    /// in place of sending a continuation prompt.
    continued_queue: bool,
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
            continued_queue: false,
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
    /// What was noted of it before.
    before: Option<owed_modes::Owed>,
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

    /// The settings `session` keeps, whose process shows `snapshot`: the mode
    /// it is still owed, or goes on without there, where there is one, or the
    /// one the person chose last, where an earlier choice shows late. Codex can open a conversation in
    /// a mode that nobody chose, and that neither its launch nor the account's
    /// configuration names, which allows more. That one is left to Codex,
    /// rather than given to the next process as if the person had chosen it.
    /// Nor is one that is only [the most](owed_modes::OwedModes::is_most) the
    /// conversation may have, which its next process sees to by itself.
    fn carried(host: &SharedHost, session: &chat::Session, snapshot: &chat::Snapshot) -> Self {
        let mut kept = Self::of(snapshot);
        // A turn under way can still have an earlier one.
        kept.permission_mode = snapshot.permission_mode_ahead().map(str::to_owned);
        let modes = host.services().owed_modes();
        let conversation = conversation_of(session);
        let provider = session.launch.provider;
        if let Some(most) = modes.most(&conversation) {
            kept.permission_mode
                .take_if(|mode| !allows_no_more(provider, &most, mode));
        }
        let owed = modes
            .get(&conversation)
            .or_else(|| modes.let_go(&conversation))
            .filter(|_| !modes.is_most(&conversation));
        if owed.is_some() {
            kept.permission_mode = owed;
            return kept;
        }
        let last = kept.permission_mode.as_deref().and_then(|mode| {
            modes.overtaken(
                &conversation,
                mode,
                &|one, other| same_mode(provider, one, other),
                &|mode, owed| allows_no_more(provider, owed, mode),
            )
        });
        if last.is_some() {
            kept.permission_mode = last;
            return kept;
        }
        kept.permission_mode.take_if(|mode| {
            provider == Provider::Codex
                && !modes.chose(&conversation, |chosen| same_mode(provider, chosen, mode))
                && acts_unasked(provider, mode) != Some(false)
                && !cagents_project_trust::draft_permission::draft(&session.launch.recipe, provider)
                    .is_some_and(|starts| allows_no_more(provider, &starts, mode))
        });
        kept
    }

    /// Whether the process in `snapshot` has these, as far as they are known.
    fn shows(&self, snapshot: &chat::Snapshot) -> bool {
        let shown = Self::of(snapshot);
        (&self.model, &self.reasoning) == (&shown.model, &shown.reasoning)
            && (self.permission_mode.is_none() || self.permission_mode == shown.permission_mode)
    }

    /// As [`Self::shows`], for the process `conversation` has. A mode it
    /// [goes on without](owed_modes::OwedModes::let_go) there is no other.
    fn shows_in(&self, host: &SharedHost, conversation: &str, snapshot: &chat::Snapshot) -> bool {
        let let_go = host.services().owed_modes().let_go(conversation);
        if let_go.is_none() || let_go != self.permission_mode {
            return self.shows(snapshot);
        }
        let others = Self {
            permission_mode: None,
            ..self.clone()
        };
        others.shows(snapshot)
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

    /// Gives the process in `handle` the mode alone, where it doesn't have it.
    fn give_mode(&self, handle: &runtime::Handle) -> Result<(), String> {
        let mode = Self {
            permission_mode: self.permission_mode.clone(),
            ..Self::default()
        };
        mode.give(handle, READY, CONFIRM, |_| Ok(true)).map(drop)
    }

    /// Gives the process in `handle` these settings once it is ready, and
    /// waits until it shows them. False, giving it none, where they are no
    /// longer `current` by then, which is asked with the ones it has.
    fn give(
        &self,
        handle: &runtime::Handle,
        ready: Duration,
        confirm: Duration,
        current: impl FnOnce(&Self) -> Result<bool, String>,
    ) -> Result<bool, String> {
        let shown = until(ready, handle, |snapshot| snapshot.ready)
            .ok_or("its provider did not become ready")?;
        let shown = Self::of(&shown);
        let commands = self.commands(&shown);
        if !commands.is_empty() {
            // Its provider can have taken long to start.
            if !current(&shown)? {
                return Ok(false);
            }
            for command in commands {
                handle.try_command(command).map_err(String::from)?;
            }
            #[cfg(test)]
            tests::while_settings_are_held();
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
            && let Some((session, handle)) = &open
        {
            note_start(self.host, chat, handle);
            let conversation = conversation_of(session);
            let modes = self.host.services().owed_modes();
            let owed = match modes.is_most(&conversation) {
                true => shows_more(self.host, chat, handle),
                false => modes.get(&conversation),
            };
            if let Some(mode) = owed {
                // Its provider is still to take the mode the person chose,
                // which it can have refused during the turn.
                if let Err(outcome) = self.hold_mode(&conversation) {
                    return *outcome;
                }
                let owed = Kept {
                    permission_mode: Some(mode),
                    ..Kept::default()
                };
                let given = owed.give_mode(handle);
                self.mode = None;
                if let Err(error) = given
                    && !lets_go(self.host, chat, handle)
                {
                    tracing::warn!(%chat, %error, "a limited conversation doesn't have the permission mode it should have yet");
                    return Outcome::refused();
                }
            }
            let Some(snapshot) = handle.snapshot(None) else {
                return Outcome::refused();
            };
            let shown = Kept::carried(self.host, session, &snapshot);
            // What its process changed to since they chose is not their choice.
            self.wait.mode_chosen = shown
                .permission_mode
                .as_deref()
                .is_some_and(|mode| self.chose_for_later(mode, session));
            self.wait.kept = shown;
        }
        let mut kept = self.wait.kept.clone();
        // What the conversation is to have can have changed since that was
        // saved.
        let conversation = conversation_of(&self.wait.session);
        let modes = self.host.services().owed_modes();
        let source = open
            .as_ref()
            .map_or_else(|| self.wait.session.clone(), |(session, _)| session.clone());
        if modes.is_most(&conversation) {
            // That stays what it is, and is not asked for as if someone had
            // chosen it. A process still there shows whether it has less.
            kept.permission_mode.take_if(|_| !self.begin.original);
        } else if let Some(changed) = modes.kept(&conversation) {
            kept.permission_mode = Some(changed);
        } else if !self.begin.original {
            // It comes from an earlier process, also where the conversation
            // was opened again since.
            kept = self.given_back(&kept, &source);
        }
        // Decided before anything is opened, so that one that must wait on
        // stays closed.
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
                let ended = self
                    .turn
                    .map(|turn| Ended::of(self.host, chat, turn).into_ended_turn());
                change(self.host, run, |registry| {
                    registry.end_held_run(run, &why, ended, now())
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
                                .closed_to(
                                    source,
                                    std::slice::from_ref(entry),
                                    &found_closed,
                                    false,
                                )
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
            let closed: &Vec<_> = closed
                .get_or_insert_with(|| self.closed_to(source, &others, &found_closed, removed));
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
    /// time, so it waits as if they weren't there. `removed` says that the
    /// account it has was.
    fn closed_to(
        &self,
        source: &chat::Session,
        others: &[Account],
        found: &BTreeSet<AccountId>,
        removed: bool,
    ) -> Vec<AccountId> {
        others
            .iter()
            .filter(|other| {
                if found.contains(&other.id()) {
                    return true;
                }
                let reason = history_stays(source, other, removed);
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
            live(snapshot).is_empty() && original.takes_courier_for_limit_move()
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
        let provider = self.wait.session.launch.provider;
        if self.begin.original
            && let Some(handle) = handle
            && speaks_of_usage(provider, handle)
        {
            // What its provider said, and every reading since, is known of
            // the process that was stopped.
            return super::current_chat_limit(self.host, provider, handle).is_none();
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
        let given = &self.given_back(kept, &replacement);
        let started = match original {
            Some(original) => self.recover(source, original, replacement, &choice, kept, given),
            None => self
                .recover_removed(source, replacement, &choice.account, given)
                .map(|started| (started, None)),
        };
        let (started, carried_queue) = match started {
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
                let removed = original.is_none();
                // Nor may this go on by itself where someone else did.
                let went_on =
                    || removed && !self.begin.pressed && went_on_under(source, &choice.account);
                if history_refused(source, &choice.account, removed)
                    || went_on()
                    || picked.is_none()
                        && self.is_last_attempt()
                        && !can_stage(source, &choice.account, removed)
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
            if let Some(carried) = carried_queue {
                carried.release_for_person(self.host, &started);
            }
            // Nothing is asked of it, so it needs no settings.
            return Outcome {
                successor: Some(started),
                moved: true,
                ..Outcome::after(After::Over)
            };
        }
        if pick.is_some_and(|pick| pick.unsent.is_some()) {
            if let Some(carried) = carried_queue {
                carried.release_for_person(self.host, &started);
            }
            // The person still has the message, and sends it themselves.
            if let Err(error) = self
                .handle(&started)
                .and_then(|handle| self.restore(started.id, &handle, given))
            {
                tracing::warn!(%chat, successor = %started.id, %error, "a moved conversation doesn't have the settings it had");
            }
            return Outcome {
                successor: Some(started),
                moved: true,
                ..Outcome::after(After::Over)
            };
        }
        // A window can have gone away with what it held since the look above.
        followups.carry_over(chat, successor);
        if let Some(carried) = carried_queue {
            self.wait.session = started.clone();
            self.wait.on = Some(choice.account.id());
            self.went_on(
                &choice.account,
                choice.left,
                choice.leaves,
                choice.score,
                given,
            );
            // Save where the conversation moved before submitting the carried
            // queue so the registry never stays pointing at the closed source.
            let sent = match self.save_arrival() {
                Ok(true) => self.send_carried_queue(&started, given, carried),
                Ok(false) => {
                    carried.release_for_person(self.host, &started);
                    Ok((After::Over, false))
                }
                Err(error) => {
                    tracing::warn!(%chat, successor = %started.id, %error, "cannot save where a limited conversation moved");
                    carried.release_for_person(self.host, &started);
                    Ok((After::Over, false))
                }
            };
            let mut why = None;
            let (after, continued_queue) = match sent {
                Ok(result) => {
                    tracing::info!(%chat, successor = %started.id, ?result, "a limited conversation carried its held queue onto another account");
                    result
                }
                Err(error) => {
                    tracing::warn!(%chat, successor = %started.id, %error, "a moved conversation could not send its carried queue");
                    why = Some(error);
                    // Unsent prompts were already restored to the archive and
                    // closed handle; settle without retrying CONTINUE_ON_ACCOUNT
                    // ahead of them.
                    let after = if self.lacks_settings(&started, given) {
                        After::Stays
                    } else {
                        After::Over
                    };
                    (after, false)
                }
            };
            return Outcome {
                successor: Some(started),
                moved: true,
                continued_queue,
                why,
                ..Outcome::after(after)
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
        self.went_on(
            &choice.account,
            choice.left,
            choice.leaves,
            choice.score,
            given,
        );
        // Saved before it is asked, so that whoever asks it later says so too.
        let asked = match self.save_arrival() {
            Ok(true) => self.ask(&started, given, prompt, false),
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
                if self.lacks_settings(&started, given) {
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
    fn is_as_read(
        &self,
        session: &chat::Session,
        handle: &runtime::Handle,
        kept: &Kept,
    ) -> Result<bool, String> {
        let conversation = conversation_of(session);
        Ok(self.is_current()?
            && handle
                .snapshot(None)
                .is_some_and(|snapshot| kept.shows_in(self.host, &conversation, &snapshot)))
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

    /// Whether the conversation may still go to `account` though nobody chose
    /// that one. What pays for it can have changed since it was found, and
    /// nothing moves by itself to where each use may be billed.
    fn may_pay(&self, account: &Account) -> Result<(), Box<Outcome>> {
        match AccountSelection::installation() {
            Ok(accounts) if !accounts.takes_only_chosen_work(account) => Ok(()),
            Ok(_) => Err(Outcome::after(After::Look).into()),
            Err(error) => {
                tracing::warn!(chat = %self.chat, %error, "cannot tell what pays for the account a limited conversation goes on under");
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
        self.still_stopped_elsewhere(source, &replacement)?;
        // Someone can have chosen less for it outside cagents while it waited.
        if narrowed_meanwhile(self.host, source, kept) {
            return Err(Outcome::after(After::Look).into());
        }
        let conversation = conversation_of(source);
        self.hold_mode(&conversation)?;
        if self.ended() || self.wrote() {
            return Err(Outcome::after(After::Over).into());
        }
        self.may_reach(source, account)?;
        self.may_pay(account)?;
        let owing = match self.owe(&conversation, kept, Some(&replacement)) {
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
        given: &Kept,
    ) -> Result<(chat::Session, Option<super::super::chat::CarriedLimitQueue>), Box<Outcome>> {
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
                && original.takes_courier_for_limit_move()
                && kept.shows_in(self.host, &conversation, snapshot)
                // Someone who has signed in again needs no other account.
                && self.begin.pick.as_ref().is_none_or(|pick| {
                    pick.holds(source.launch.provider, self.turn, original)
                })
        };
        let Some(snapshot) = original.snapshot(None) else {
            return Err(Outcome::refused().into());
        };
        // Nor does it have a mode the person chose since, which the next look
        // gives it first.
        let modes = self.host.services().owed_modes();
        let owed = modes
            .get(&conversation)
            .filter(|_| !modes.is_most(&conversation));
        if !at_rest(&snapshot) || owed.is_some_and(|mode| kept.permission_mode != Some(mode)) {
            return Err(Outcome::after(After::Look).into());
        }
        if !chosen {
            self.may_reach(source, &choice.account)?;
        }
        // The entry kept for a duplicate can have begun to bill as well.
        if self.begin.pick.is_none() {
            self.may_pay(&choice.account)?;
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
        let owing = match self.owe(&conversation, given, Some(&replacement)) {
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
        let mut carried_queue = None;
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
                carried_queue: Some(&mut carried_queue),
            }),
            // As for any conversation the daemon opens by itself. The original's
            // names the account it leaves.
            Default::default(),
        );
        let failure = match recovered {
            Ok(ServerResponse::ChatAttached { session, .. }) => {
                return Ok((session, carried_queue));
            }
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
                self.host.held_followups().carry_over(chat, session.id);
                if let Err(error) = self
                    .handle(&session)
                    .and_then(|handle| self.restore(session.id, &handle, given))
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

    /// Gives the process of `chat` in `handle` the settings its conversation
    /// had. False, giving it none, where the person changed or ended the wait
    /// since it was read. The permission mode, which this attempt holds, is
    /// still owed until something begins a turn there. One that allows more than
    /// the process has, and that it doesn't take, keeps nothing from going on.
    fn restore(
        &self,
        chat: TerminalId,
        handle: &runtime::Handle,
        kept: &Kept,
    ) -> Result<bool, String> {
        let mut given = kept.give(handle, READY, CONFIRM, |shown| {
            opened_in(self.host, chat, shown);
            self.is_current()
        });
        // One that opened with more than the most it may have is given that.
        if given == Ok(true)
            && kept.permission_mode.is_none()
            && let Some(most) = shows_more(self.host, chat, handle)
        {
            let most = Kept {
                permission_mode: Some(most),
                ..Kept::default()
            };
            given = most.give_mode(handle).and_then(|()| self.is_current());
        }
        let has_the_others = || {
            let others = Kept {
                permission_mode: None,
                ..kept.clone()
            };
            handle
                .snapshot(None)
                .is_some_and(|snapshot| snapshot.ready && others.shows(&snapshot))
        };
        if given.is_err() && has_the_others() && lets_go(self.host, chat, handle) {
            return self.is_current();
        }
        given
    }

    /// What the next process of the conversation, `session`, is given of
    /// `kept`. A project that is off may leave less of a permission mode that
    /// was only read from the last process, unless the launch names one
    /// somebody asked for or somebody picked it. One the person chose for when
    /// the conversation goes on stands.
    fn given_back(&self, kept: &Kept, session: &chat::Session) -> Kept {
        let mut given = kept.clone();
        given.permission_mode = given
            .permission_mode
            .map(|mode| self.mode_given_back(mode, session));
        given
    }

    /// Whether `mode` is the one the person chose for when the conversation of
    /// `session` goes on. Its process can have changed it since.
    fn chose_for_later(&self, mode: &str, session: &chat::Session) -> bool {
        let chosen = self.wait.kept.permission_mode.as_deref();
        self.wait.mode_chosen
            && chosen.is_some_and(|chosen| same_mode(session.launch.provider, chosen, mode))
    }

    /// As [`Self::given_back`], of a permission `mode`.
    fn mode_given_back(&self, mode: String, session: &chat::Session) -> String {
        if self.chose_for_later(&mode, session) {
            mode
        } else {
            let source = &self.wait.session;
            super::super::chat::mode_within_limits(self.host, source, &session.launch, mode)
        }
    }

    /// `session` has the mode in `kept` and is about to begin a turn, in which
    /// its provider may change that.
    fn mode_given(&self, session: &chat::Session, kept: &Kept) {
        let place = place(self.host, session.id);
        if let Some(mode) = &kept.permission_mode
            && let Some(held) = &self.mode
            && let Some(place) = place
            && self.host.services().owed_modes().get(&place.name).as_ref() == Some(mode)
        {
            held.has(mode, place.instance, place.outlasts(mode), None);
            if let Err(error) = owed_modes::save(self.host) {
                tracing::warn!(chat = %self.chat, %error, "cannot save that a conversation has its permission mode");
            }
        }
    }

    /// `conversation` is owed the mode in `kept` from here on, or the one it was
    /// owed already, of which the `next` process it is opened in is
    /// [given back](Self::given_back) as much as `kept` has. One that is only
    /// the most it may have stays that. Returns what that takes the place of.
    /// Where it can't be saved, that stands.
    fn owe(
        &self,
        conversation: &str,
        kept: &Kept,
        next: Option<&chat::Session>,
    ) -> Result<Owing, String> {
        let modes = self.host.services().owed_modes();
        let before = modes.row(conversation);
        if let Some(most) = modes.most(conversation)
            && kept.permission_mode.is_none()
        {
            if let Some(next) = next {
                modes.limits(conversation, self.mode_given_back(most, next));
            }
            let mode = modes.get(conversation);
            let owing = Owing { before, mode };
            return match owed_modes::save(self.host) {
                Ok(()) => Ok(owing),
                Err(error) => {
                    self.owe_as_before(conversation, owing);
                    Err(error)
                }
            };
        }
        let owed = modes
            .get(conversation)
            .filter(|_| !modes.is_most(conversation));
        let mode = match (owed, next) {
            (Some(owed), Some(next)) => {
                let given = self.mode_given_back(owed, next);
                modes.limits(conversation, given.clone());
                Some(given)
            }
            (Some(owed), None) => Some(owed),
            (None, _) => kept.permission_mode.clone(),
        };
        if mode.is_none() {
            return Ok(Owing { before, mode });
        }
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
        let modes = self.host.services().owed_modes();
        if owing.mode.is_none() || modes.get(conversation) != owing.mode {
            return;
        }
        modes.put_back(conversation, owing.before);
        if let Err(error) = owed_modes::save(self.host) {
            // The courier's next pass saves it.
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

    /// Restores settings on `started` and submits limit-held `carried`
    /// messages in order (`PromptMode::Send` for the first, `PromptMode::Queue`
    /// for the rest). A prompt leaves `exited_queue_archive` only once
    /// `started` has taken it, so a daemon that ends in between returns it to
    /// the person as one that may have gone rather than losing it. What isn't
    /// sent is released to subscribers on `started`.
    fn send_carried_queue(
        &mut self,
        started: &chat::Session,
        kept: &Kept,
        carried: super::super::chat::CarriedLimitQueue,
    ) -> Result<(After, bool), String> {
        let handle = match self.handle(started) {
            Ok(handle) => handle,
            Err(error) => {
                carried.release_for_person(self.host, started);
                return Err(error);
            }
        };
        let turn = handle.turn_generation();
        match self.restore(started.id, &handle, kept) {
            Ok(true) => {}
            Ok(false) => {
                carried.release_for_person(self.host, started);
                return Ok((After::Over, false));
            }
            Err(error) => {
                carried.release_for_person(self.host, started);
                return Err(error);
            }
        }
        let mut carried = Some(carried);
        let outcome = mailbox::with_open_control(self.host, || {
            let mut carried = carried.take().expect("carried queue taken once");
            if self.ended() || self.wrote() || handle.turn_generation() != turn {
                carried.release_for_person(self.host, started);
                return Ok((After::Over, false));
            }
            // Persist `WaitPhase::Asking` and clear `unsaid` BEFORE the first
            // submit so a crash/restart never sends `CONTINUE_ON_ACCOUNT` on
            // top of the first carried prompt.
            self.wait.phase = WaitPhase::Asking;
            self.wait.unsaid.take();
            match self.save() {
                Ok(true) => {}
                Ok(false) => {
                    carried.release_for_person(self.host, started);
                    return Ok((After::Over, false));
                }
                Err(error) => {
                    carried.release_for_person(self.host, started);
                    return Err(error);
                }
            }
            self.mode_given(started, kept);
            let mut messages = std::collections::VecDeque::from(carried.take_messages());
            // From here the archive alone holds them, each until the
            // successor has taken it.
            if let Err(error) = carried.save_remainder(self.host, messages.make_contiguous()) {
                carried.release_for_person(self.host, started);
                return Err(error);
            }
            let mut sent_any = false;
            while let Some(message) = messages.pop_front() {
                let mode = if sent_any {
                    chat::PromptMode::Queue
                } else {
                    chat::PromptMode::Send
                };
                let command = Command::Prompt {
                    text: message.text.clone(),
                    attachments: message.attachments.clone(),
                    mode,
                };
                #[cfg(test)]
                let submitted = match before_carried_submit(started, &message, sent_any) {
                    Some(forced) => forced,
                    None => super::submit_work(Some(self.host), started.id, &handle, || {
                        handle.try_command(command)
                    }),
                };
                #[cfg(not(test))]
                let submitted = super::submit_work(Some(self.host), started.id, &handle, || {
                    handle.try_command(command)
                });
                if let Err(error) = submitted {
                    let unacknowledged = matches!(error, runtime::Rejection::Unacknowledged(_));
                    // The archive still holds this one and what follows it.
                    carried.release_for_person(self.host, started);
                    if sent_any || unacknowledged {
                        tracing::warn!(
                            chat = %self.chat,
                            successor = %started.id,
                            error = %String::from(error),
                            "carried prompt delivery was uncertain or stopped mid-queue; remaining prompts were surfaced to the person"
                        );
                        return Ok((After::Over, sent_any));
                    }
                    return Err(String::from(error));
                }
                sent_any = true;
                if let Err(error) = carried.save_remainder(self.host, messages.make_contiguous()) {
                    // Sending more would leave more of them saved as unsent.
                    // The person sees what may have gone and decides.
                    tracing::warn!(
                        chat = %self.chat,
                        successor = %started.id,
                        %error,
                        "could not save which carried prompts were handed over"
                    );
                    carried.release_for_person(self.host, started);
                    return Ok((After::Over, true));
                }
                #[cfg(test)]
                if after_carried_submit(started, sent_any) {
                    return Ok((After::Unsure, true));
                }
            }
            if carried.has_preserved_earlier() {
                carried.release_for_person(self.host, started);
            }
            if self.ended() {
                unfinished::stopping(self.host, Some(started.id), &handle, || {
                    handle.try_command(Command::Interrupt)
                })
                .map_err(String::from)?;
            }
            Ok((After::Over, true))
        });
        match outcome {
            Some(result) => result,
            None => {
                if let Some(carried) = carried.take() {
                    carried.release_for_person(self.host, started);
                }
                Err("the daemon is closing".into())
            }
        }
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
            if !self.restore(started.id, &handle, kept)? {
                return Ok(if self.ended() || self.wrote() {
                    After::Over
                } else {
                    After::Look
                });
            }
        } else if !self.is_as_read(started, &handle, kept)? {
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
            if here && handle.limit_held_queue() {
                if !self.is_current()? {
                    return Ok(After::Look);
                }
                // A daemon that ends from here on doesn't know whether it was
                // asked, and one that doesn't get here knows it was not.
                self.wait.phase = WaitPhase::Asking;
                let unsaid = self.wait.unsaid.take();
                if !self.save()? {
                    return Ok(After::Look);
                }
                let sent = super::submit_work(Some(self.host), started.id, &handle, || {
                    handle.send_limit_held_queue_now()
                });
                match sent {
                    Ok(()) => {
                        self.mode_given(started, kept);
                        self.continuations.asked(self.wait.lineage, refused_before);
                        if self.ended() {
                            unfinished::stopping(self.host, Some(started.id), &handle, || {
                                handle.try_command(Command::Interrupt)
                            })
                            .map_err(String::from)?;
                        }
                        return Ok(After::Asked);
                    }
                    Err(runtime::Rejection::Refused(_)) if !handle.limit_held_queue() => {
                        self.wait.phase = WaitPhase::Waiting;
                        self.wait.unsaid = unsaid;
                        let _ = self.save()?;
                        return Ok(After::Look);
                    }
                    other => {
                        if let Some(after) = ask_outcome(started.id, other, || {
                            self.wait.phase = WaitPhase::Waiting;
                            self.wait.unsaid = unsaid;
                            self.save().map(drop)
                        })? {
                            return Ok(after);
                        }
                        return Ok(After::Asked);
                    }
                }
            }
            if let Some(run) = self.wait.run {
                if !self.is_current()? {
                    return Ok(After::Look);
                }
                // The courier sends it, as it does any run in the queue.
                self.mode_given(started, kept);
                self.continuations.asked(self.wait.lineage, refused_before);
                let sent = with_registry(self.host, |registry| {
                    registry.carry_on_held_run(run, started.id, &prompt)
                })?;
                announce(self.host, &registry(self.host)?);
                return Ok(if sent { After::Asked } else { After::Over });
            }
            // A daemon that ends from here on can still ask a surviving
            // `takes_once` helper whether it took the prompt; otherwise it
            // leaves the wait for the person to decide.
            let asking_actor = handle.surviving_once_actor();
            self.wait.begin_asking(asking_actor);
            let unsaid = self.wait.unsaid.take_if(|_| asking_actor.is_none());
            if !self.save()? {
                return Ok(After::Look);
            }
            self.mode_given(started, kept);
            self.continuations.asked(self.wait.lineage, refused_before);
            let name = limit_wait_prompt_name(self.wait.lineage, self.wait.stopped_ms);
            let wait = Duration::from_secs(10);
            let sent = super::submit_work(Some(self.host), started.id, &handle, || {
                let began = Instant::now();
                handle
                    .begin_courier_prompt(
                        prompt,
                        runtime::CourierEntry::Prompt,
                        None,
                        vec![name],
                        wait,
                    )?
                    .within(wait.saturating_sub(began.elapsed()))
                    .unwrap_or_else(|| {
                        Err(runtime::Rejection::Unacknowledged(
                            chat::failure::COMMAND_UNACKNOWLEDGED.into(),
                        ))
                    })
            });
            if let Some(after) = ask_outcome(started.id, sent, || {
                self.wait.phase = WaitPhase::Waiting;
                self.wait.clear_asking();
                if let Some(unsaid) = unsaid {
                    self.wait.unsaid = Some(unsaid);
                }
                self.save().map(drop)
            })? {
                return Ok(after);
            }
            // An interrupt between the look above and the prompt reached the
            // process before there was a turn to interrupt.
            if self.ended() {
                unfinished::stopping(self.host, Some(started.id), &handle, || {
                    handle.try_command(Command::Interrupt)
                })
                .map_err(String::from)?;
            }
            Ok(After::Asked)
        })
        .unwrap_or_else(|| Err("the daemon is closing".into()))
    }
}

/// Deterministic courier dedupe name for a saved limit wait so a retained
/// helper never accepts the same continuation prompt twice across daemon loss.
fn limit_wait_prompt_name(lineage: Lineage, stopped_ms: u64) -> String {
    format!("limit-wait:{lineage}:{stopped_ms}")
}

/// Interprets the outcome of submitting a limit-wait continuation prompt.
/// Returns `Ok(None)` when the prompt was newly sent, `Ok(Some(after))` when
/// the attempt settles directly (`ALREADY_TAKEN` -> `Asked`, unacknowledged ->
/// `Unsure`), or `Err` after invoking `revert` on an ordinary refusal.
fn ask_outcome(
    chat: TerminalId,
    sent: Result<(), runtime::Rejection>,
    revert: impl FnOnce() -> Result<(), String>,
) -> Result<Option<After>, String> {
    match sent {
        Ok(()) => Ok(None),
        Err(runtime::Rejection::Refused(reason)) if reason == runtime::ALREADY_TAKEN => {
            Ok(Some(After::Asked))
        }
        Err(runtime::Rejection::Refused(reason)) => {
            revert()?;
            Err(reason)
        }
        Err(unknown) => {
            tracing::warn!(%chat, error = %String::from(unknown), "a limited conversation may not have been asked to go on");
            Ok(Some(After::Unsure))
        }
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
    if host.services().mailbox().is_none()
        || !with_registry(host, |registry| registry.carries_on_past_limits(agent))?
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
        |other| history_stays(session, other, false).is_some(),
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
        None => Kept::carried(host, &session, &handle.snapshot(None).ok_or(NOT_OPEN)?),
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
            After::Over if outcome.continued_queue => Ok(ChatContinueOnReply::Continued),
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
            After::Over | After::WentOn => Ok(withdrawn),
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
    } else if super::current_chat_limit(host, provider, &handle).is_some()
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
    if let Some(reason) = history_stays(&session, &other, false) {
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
/// again wouldn't change that. `removed` says that the account it has was.
fn history_stays(source: &chat::Session, account: &Account, removed: bool) -> Option<String> {
    let mut replacement = source.account_successor();
    account.bind_launch(&mut replacement.launch.recipe).ok()?;
    if removed {
        handoff::stays_removed(source, &replacement)
    } else {
        handoff::stays(source, &replacement)
    }
}

/// Whether a move of `source` to `account` that was just refused always will
/// be, for what either account has of its history.
fn history_refused(source: &chat::Session, account: &Account, removed: bool) -> bool {
    let mut replacement = source.account_successor();
    account
        .bind_launch(&mut replacement.launch.recipe)
        .is_ok_and(|()| {
            if removed {
                handoff::stays_removed(source, &replacement).is_some()
                    || handoff::diverged_removed(source, &replacement)
            } else {
                handoff::stays(source, &replacement).is_some()
                    || handoff::diverged(source, &replacement)
            }
        })
}

/// Whether the conversation of `source`, whose account was removed, went on
/// under `account` from a copy it has.
fn went_on_under(source: &chat::Session, account: &Account) -> bool {
    let mut replacement = source.account_successor();
    account
        .bind_launch(&mut replacement.launch.recipe)
        .is_ok_and(|()| handoff::went_on_elsewhere(source, &replacement))
}

/// Whether the history of `source` can be made ready for `account` now.
fn can_stage(source: &chat::Session, account: &Account, removed: bool) -> bool {
    let mut replacement = source.account_successor();
    account
        .bind_launch(&mut replacement.launch.recipe)
        .is_ok_and(|()| {
            if removed {
                handoff::stage_removed(source, &replacement).is_ok()
            } else {
                handoff::stage(source, &replacement).is_ok()
            }
        })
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
        } else if !handle.takes_courier_for_limit_move() {
            if handle.is_idle() {
                if left == Cause::SignIn {
                    Some("This chat has a message waiting. Sign in again, or send or remove the waiting messages before changing accounts.")
                } else {
                    Some("This chat has a message waiting. Send or remove the waiting messages before changing accounts.")
                }
            } else {
                Some("This chat is working or has a message waiting. Try again once it stops.")
            }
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
    if with_registry(host, |registry| waits::chat_waits_for_newer(registry, chat))
        .map_err(|error| could_not_move(chat, &error))?
    {
        return Err(waits::NEEDS_NEWER.into());
    }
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
            Err(could_not_move(chat, &error))
        }
    }
}

fn could_not_move(chat: TerminalId, error: &str) -> String {
    tracing::warn!(%chat, %error, "cannot tell how the person's move of a conversation is to go");
    COULD_NOT_MOVE.into()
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
            let kept = Kept::carried(host, &session, &snapshot);
            LimitWait::new(
                lineage,
                session.clone(),
                AccountSelection::installation()?
                    .running(host, &session)
                    .map(|account| account.id()),
                handle.finished_at().unwrap_or_else(now),
                ResumePoint::saved(&session.launch),
                kept,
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
        limit: super::current_chat_limit(host, session.launch.provider, handle),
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

/// Whether it is saved how the conversation in `chat` goes on, but not in a way
/// this version can read, as a later one can.
fn wait_is_unreadable(host: &SharedHost, chat: TerminalId) -> bool {
    with_registry(host, |registry| registry.limit_wait_of(chat)).is_err()
}

/// The runs held in `agent_run_limits`: those bound to a chat session, and
/// any launch-failed runs held before their agent bound a first session.
fn held_runs(host: &SharedHost) -> Result<(BTreeMap<TerminalId, HeldRun>, Vec<HeldRun>), String> {
    let mut by_chat = BTreeMap::new();
    let mut unattached = Vec::new();
    for held in registry(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .held_agent_runs()?
    {
        match &held.agent.session {
            Some(HostedSession::Chat(session)) => {
                by_chat.insert(session.id, held);
            }
            None if held.cause == Cause::Start => unattached.push(held),
            _ => {}
        }
    }
    Ok((by_chat, unattached))
}

fn is_executable_path(path: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    path.is_file()
        && std::ffi::CString::new(path.as_os_str().as_bytes())
            .is_ok_and(|path| unsafe { libc::access(path.as_ptr(), libc::X_OK) } == 0)
}

/// Whether `agent`'s provider executable is present and executable again,
/// honoring an explicit path or recorded `PATH` in the session recipe before
/// falling back to `PATH` lookup when no session recipe exists.
fn cli_is_ready(agent: &Agent) -> bool {
    if let Some(HostedSession::Chat(session)) = &agent.session {
        let recipe = &session.launch.recipe;
        let program = &recipe.program;
        if program.contains('/') {
            return is_executable_path(&recipe.working_directory.join(program));
        }
        if let Some(path) = recipe.environment.get("PATH") {
            return std::env::split_paths(path)
                .map(|directory| recipe.working_directory.join(directory).join(program))
                .any(|candidate| is_executable_path(&candidate));
        }
    }
    crate::account::probe::finds_cli(agent.spec.provider)
}

fn account_signed_in_since(host: &SharedHost, session: &chat::Session, since: u64) -> bool {
    let Ok(accounts) = AccountSelection::current(host) else {
        return false;
    };
    accounts
        .running(host, session)
        .or_else(|| accounts.bound(&session.launch))
        .is_some_and(|account| {
            accounts.stops(&account, None, None) != Some(Cause::SignIn)
                && accounts.signed_in_since(&account, since, None)
        })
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
        Ok((held, unattached)) => {
            for (chat, held) in &held {
                // A later version goes on with the others.
                if !held.waits_for_newer && !wait_is_unreadable(host, *chat) {
                    let ended = held
                        .ended_turn
                        .map(|ended| Ended::from_ended_turn(host, *chat, ended).into_ended_turn());
                    give_up(host, held.run, None, ended);
                }
            }
            for held in &unattached {
                if !held.waits_for_newer {
                    give_up(host, held.run, None, held.ended_turn);
                }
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
fn give_up(host: &SharedHost, run: RunId, why: Option<&str>, ended: Option<EndedTurn>) -> bool {
    change(host, run, |registry| {
        registry.give_up_held_run(run, why, ended, now())
    })
}

/// Has the held `run` go on in `chat` with `prompt`. False where that could
/// not be recorded.
fn go_on(host: &SharedHost, run: RunId, chat: TerminalId, prompt: &str) -> bool {
    change(host, run, |registry| {
        registry.carry_on_held_run(run, chat, prompt)
    })
}

/// Releases the held `run` so the queue dispatcher launches or reopens its
/// conversation with `prompt` (empty when its original prompt was never sent).
/// False where that could not be recorded.
fn release_held(host: &SharedHost, run: RunId, prompt: &str) -> bool {
    change(host, run, |registry| registry.release_held_run(run, prompt))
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

/// Whether what `handle` last came to says something about usage: the limit
/// that stopped it, also once that has passed, or a turn its provider began by
/// itself since, which went well. Another failure, such as a command its
/// provider refused, says nothing about usage.
fn speaks_of_usage(provider: Provider, handle: &runtime::Handle) -> bool {
    use chat::failure::{Failure, FailureKind};
    handle.failure().is_none_or(|failure| {
        Failure::parse(provider, &failure)
            .is_some_and(|failure| failure.kind == FailureKind::AccountLimit)
    })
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

/// As [`interrupted`], right before the turn is [stopped](unfinished::stopping),
/// which waits for the disk once for both.
pub(in crate::host) fn interrupting(host: &SharedHost, chat: TerminalId) {
    unfinished::interrupting(host, chat, Who::Person);
    end_waits(host, chat);
}

/// The work of `chat` as it is when someone ends it.
fn ended_now(host: &SharedHost, chat: TerminalId) -> Option<Ended> {
    Turn::of(host, chat).map(|turn| Ended::of(host, chat, turn))
}

/// [`interrupted`], by `who`.
pub(super) fn interrupted_by(host: &SharedHost, chat: TerminalId, who: Who) {
    unfinished::interrupted(host, chat, who);
    end_waits(host, chat);
}

/// Ends what would set an interrupted `chat` to work again.
fn end_waits(host: &SharedHost, chat: TerminalId) {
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
/// it doesn't set it to work: what it had scheduled goes too. The caller holds
/// neither the host nor the registry.
pub(in crate::host) fn closed_for_good(host: &SharedHost, chat: TerminalId) {
    super::super::schedules::closed(host, chat);
    unfinished::closed(host, chat);
    unfinished::interrupted(host, chat, Who::Person);
    mailbox::interrupted(host, chat);
    host.held_followups().closed(chat);
}

/// The person closes `chat`. Returns where to close it, if it is on its way to
/// another account or has arrived there since the close was asked for.
pub(in crate::host) fn closed(host: &SharedHost, chat: TerminalId) -> Option<Whereabouts> {
    close(host, chat, Ending::Close)
}

fn close(host: &SharedHost, chat: TerminalId, how: Ending) -> Option<Whereabouts> {
    last_look(host, chat);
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
/// arrives, for whoever may close it to wait for. One that is already over
/// has closed it.
pub(in crate::host) fn closes_on_arrival(
    host: &SharedHost,
    authority: &Authority,
    agent: AgentId,
) -> Option<Whereabouts> {
    let courier = host.services().mailbox()?;
    let closer = super::Answerer::of(host, authority).ok()?;
    let registry = registry(host).ok()?;
    let read = || {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent(agent)
            .ok()
    };
    let agent = read().filter(|agent| closer.may_answer(agent))?;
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

/// The permission mode the person chose for when `chat` goes on after a limit.
fn chosen_for_later(host: &SharedHost, chat: TerminalId) -> Result<Option<String>, String> {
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

/// The settings of a conversation the person moves to another account
/// themselves, which its process there is to have too. That one starts in the
/// permission mode the conversation was launched with, which can allow more
/// than the one it has now. So the mode is owed from before the original
/// closes, and no message begins a turn there without it. Nobody chooses
/// another until this is dropped.
pub(in crate::host) struct Carried {
    held: owed_modes::Held,
    kept: Kept,
    /// What was noted of its mode before.
    before: Option<owed_modes::Owed>,
}

impl Carried {
    /// Takes the settings of `source`, which runs in `original` and hasn't
    /// been asked to close, to the process `next` launches. A project that is
    /// off may leave less of the permission mode there, unless the person
    /// chose it for when the conversation goes on. A refusal leaves everything
    /// as it was. The caller holds neither the registry nor the host.
    pub(in crate::host) fn take(
        host: &SharedHost,
        source: &chat::Session,
        original: &runtime::Handle,
        next: &chat::Launch,
    ) -> Result<Self, ProtocolError> {
        let refused =
            |message: &str| ProtocolError::new(ProtocolErrorCode::NotAdmitted, message, true);
        note_start(host, source.id, original);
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
            kept: Kept::carried(host, source, &snapshot),
            before: modes.row(&conversation),
        };
        if let Some(place) = place(host, source.id) {
            carried.held.leaves(place.instance);
        }
        // One it is still owed is in `kept`.
        let owed = modes.get(&conversation).is_some();
        let owed = chosen_for_later(host, source.id).and_then(|chosen| {
            // What its process changed to since can allow less, and is newer.
            let provider = source.launch.provider;
            let newer = |chosen: &String| {
                let shown = carried.kept.permission_mode.as_deref();
                shown.is_some_and(|shown| allows_no_more(provider, chosen, shown))
            };
            if !owed && chosen.as_ref().is_some_and(|chosen| !newer(chosen)) {
                carried.kept.permission_mode.clone_from(&chosen);
            }
            let Some(mode) = carried.kept.permission_mode.take() else {
                return Ok(());
            };
            carried.kept.permission_mode = Some(if chosen.as_ref() == Some(&mode) {
                mode
            } else {
                super::super::chat::mode_within_limits(host, source, next, mode)
            });
            carried.owe(host, carried.kept.permission_mode.as_deref())
        });
        if let Err(error) = owed {
            tracing::warn!(chat = %source.id, %error, "a conversation keeps its account: its permission mode could not be saved");
            carried.stays(host);
            return Err(refused(SWITCH_MODE_NOT_SAVED));
        }
        Ok(carried)
    }

    fn owe(&self, host: &SharedHost, mode: Option<&str>) -> Result<(), String> {
        self.held.owe(mode);
        self.save(host)
    }

    fn save(&self, host: &SharedHost) -> Result<(), String> {
        match host.services().execution_registry() {
            Some(registry) => self
                .held
                .save(&mut registry.lock().unwrap_or_else(|p| p.into_inner())),
            None => Ok(()),
        }
    }

    /// The original goes on as it was.
    pub(in crate::host) fn stays(self, host: &SharedHost) {
        self.held.put_back(self.before.clone());
        if let Err(error) = self.save(host) {
            // The courier's next pass saves it.
            tracing::warn!(%error, "cannot save which permission mode a conversation is owed");
        }
    }

    /// Gives `chat`, which runs in `handle`, the settings, as far as its
    /// provider takes them within `patience`. Mail and messages wait there
    /// until then. A mode it doesn't take stays owed, and the window says
    /// which setting to look at. One chosen there meanwhile stands where it
    /// allows no more.
    pub(in crate::host) fn give(
        &self,
        host: &SharedHost,
        chat: TerminalId,
        handle: &runtime::Handle,
        patience: Duration,
    ) {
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
            let given = kept.give(handle, left(READY), left(CONFIRM), |shown| {
                let opened = opened_in(host, chat, shown);
                let allows_less = |owed: &str| {
                    let place = place(host, chat);
                    place
                        .zip(shown.permission_mode.as_deref())
                        .is_some_and(|(place, mode)| allows_no_more(place.provider, owed, mode))
                };
                // What was chosen there while it was given the model is newer
                // than the mode, and counts from the next look on. A process can
                // go to one that allows more by itself, as where the account or
                // the model doesn't have the one it opened in.
                Ok(opened || !kept.permission_mode.as_deref().is_some_and(allows_less))
            });
            match given {
                // Nothing else tells of the mail that waited for it.
                Ok(false) => mailbox::wake(host),
                Ok(true) => {
                    if let Some(mode) = &kept.permission_mode {
                        self.given(host, chat, mode);
                    }
                }
                Err(error) => {
                    tracing::warn!(%chat, %error, "a conversation doesn't have a setting it had on its last account");
                }
            }
        }
    }

    /// Whether the chat in `handle` still shows no permission mode where one goes
    /// along.
    pub(in crate::host) fn lacks_mode(&self, handle: &runtime::Handle) -> bool {
        self.kept.permission_mode.is_some() && handle.permission_mode().is_none()
    }

    /// `chat` has `mode`, and can begin a turn, in which its agent can change
    /// that.
    fn given(&self, host: &SharedHost, chat: TerminalId, mode: &str) {
        let Some(place) = place(host, chat) else {
            return;
        };
        self.held
            .has(mode, place.instance, place.outlasts(mode), None);
        if let Err(error) = self.save(host) {
            tracing::warn!(%chat, %error, "cannot save that a conversation has its permission mode");
        }
        // Nothing else tells of the mail that waited for it.
        mailbox::wake(host);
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
    // It closes where it went, on cagents' word.
    target.decide_close_cause(chat::StopCause::Cagents);
    super::super::chat::close_for_good(host, target)?;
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
    // held before. One that was away can have something new.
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
                || place(host, chat).is_some_and(|place| {
                    host.services().owed_modes().is_held(&place.name)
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
    goes_on_until(host, lineage, now)
        .unwrap_or_else(|error| {
            tracing::warn!(%lineage, %error, "cannot read whether a conversation goes on by itself");
            None
        })
        .is_some()
}

/// Until when at most [`goes_on_soon`] holds, where it does.
fn goes_on_until(host: &SharedHost, lineage: Lineage, now: u64) -> Result<Option<u64>, String> {
    with_registry(host, |registry| {
        if let Some(until) = waits_for_usage_until(registry, lineage, now) {
            return Ok(Some(until));
        }
        Ok(registry
            .limit_wait(lineage)?
            .filter(|wait| wait.phase == WaitPhase::Waiting)
            .map(|wait| after(wait.until_ms().unwrap_or(wait.stopped_ms), RECENT))
            .filter(|until| now <= *until))
    })
}

/// Where a conversation runs, for the permission mode it is to have.
struct Place {
    /// The name its mode is [held and owed](owed_modes) under.
    name: String,
    instance: uuid::Uuid,
    provider: Provider,
    /// How its next process is started.
    recipe: LaunchRecipe,
    /// The mode that one starts in, as far as its launch says.
    launched: PermissionPreview,
}

impl Place {
    /// Whether the conversation's next process could allow more than `mode`.
    fn outlasts(&self, mode: &str) -> bool {
        match &self.launched {
            PermissionPreview::Known(Some(launched)) => {
                !allows_no_more(self.provider, mode, launched)
            }
            _ => !skips_approvals(mode),
        }
    }

    /// Whether the conversation's next process would start in a mode known to
    /// allow more than `mode`. That can read the settings of its account.
    fn starts_in_more(&self, mode: &str) -> bool {
        let provider = self.provider;
        allows_less(provider, mode, &starts_in(&self.recipe, provider))
    }

    fn same(&self, one: &str, other: &str) -> bool {
        same_mode(self.provider, one, other)
    }
}

/// Whether `mode` is known to allow less than what `launched` says a process
/// starts in. Where that names no mode, the provider's own settings decide,
/// which can allow anything, so a mode counts that does nothing unasked.
fn allows_less(provider: Provider, mode: &str, launched: &PermissionPreview) -> bool {
    match launched {
        PermissionPreview::Known(Some(launched)) => {
            !same_mode(provider, mode, launched) && allows_no_more(provider, launched, mode)
        }
        _ => acts_unasked(provider, mode) == Some(false),
    }
}

/// The mode a process of `provider` that `recipe` launches starts in. Claude
/// Code's account names it where neither the launch nor the project does. A
/// launch that names settings of its own, or leaves some out, can do so there,
/// and then it isn't known.
fn starts_in(recipe: &LaunchRecipe, provider: Provider) -> PermissionPreview {
    match recipe_permission_mode(recipe, provider) {
        PermissionPreview::ReadConfig
            if provider == Provider::Claude && !names_settings(&recipe.arguments) =>
        {
            PermissionPreview::Known(chat::claude_configured_default_mode(recipe))
        }
        launched => launched,
    }
}

fn place(host: &SharedHost, chat: TerminalId) -> Option<Place> {
    let place = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state.chats.get(&chat)?;
        let session = record.current_session();
        Place {
            name: conversation_of(&session),
            instance: record.execution_instance(),
            provider: session.launch.provider,
            launched: recipe_permission_mode(&session.launch.recipe, session.launch.provider),
            recipe: session.launch.recipe,
        }
    };
    take_name(host, chat, &place.name, place.instance, place.provider);
    Some(place)
}

/// What the conversation of `session` is called where its mode is kept.
pub(super) fn conversation(host: &SharedHost, session: &chat::Session) -> String {
    place(host, session.id).map_or_else(|| conversation_of(session), |place| place.name)
}

/// The name of the [place](place) of `chat`, for a look at every open
/// conversation: it leaves out how the next process is started, which is all a
/// launch says, with its environment.
fn name_of(host: &SharedHost, chat: TerminalId) -> Option<String> {
    let (name, instance, provider) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state.chats.get(&chat)?;
        let stream = record.stream();
        let conversation = stream.handle.session_id();
        let name = conversation.unwrap_or_else(|| stream.session.id.to_string());
        let provider = stream.session.launch.provider;
        drop(stream);
        (name, record.execution_instance(), provider)
    };
    take_name(host, chat, &name, instance, provider);
    Some(name)
}

/// The process `instance` of `chat` has the conversation `name`, which what was
/// noted there before goes by from here on.
fn take_name(
    host: &SharedHost,
    chat: TerminalId,
    name: &str,
    instance: uuid::Uuid,
    provider: Provider,
) {
    let modes = host.services().owed_modes();
    modes.named(name, &chat.to_string(), instance);
    if !changes_modes(provider) && modes.row(name).is_some() {
        modes.note(name, None);
    }
}

/// Whether a conversation of `provider` can be given a permission mode. One
/// that can't has the mode its process started in, which its provider's own
/// settings can decide, and there is no control to choose another. So nothing
/// is kept of it for the next process, which would wait for that for good.
pub(super) fn changes_modes(provider: Provider) -> bool {
    !permission_mode::draft_modes(provider).is_empty()
}

/// What a person is told of the mode `chat` is to have and doesn't, with what
/// they can do about it.
fn should_be(host: &SharedHost, chat: TerminalId, mode: &str, what: &str) -> String {
    let label =
        place(host, chat).map_or(mode, |place| permission_mode::label(place.provider, mode));
    format!("This chat's permission mode should be {label}, and isn't yet. {what}")
}

/// Until when at most a new prompt for `chat` waits for the turn a limit
/// stopped there to go on, also while it moves to another account for that.
pub(super) fn goes_on_first(
    host: &SharedHost,
    chat: TerminalId,
    now: u64,
) -> Result<Option<u64>, String> {
    let moving = host.services().mailbox().is_some_and(|courier| {
        let state = courier.continuations().state();
        state.moving.as_ref().is_some_and(|m| m.carries(chat))
    });
    if moving {
        // Its end wakes the courier.
        return Ok(Some(after(now, RETRY)));
    }
    goes_on_until(host, lineage_of(host, chat)?, now)
}

/// A new prompt is about to begin a turn in `chat`, so what ended the ones
/// before says nothing of it: a provider can refuse it before its turn counts
/// as another one.
pub(super) fn begins_anew(host: &SharedHost, chat: TerminalId) {
    if let Some(courier) = host.services().mailbox() {
        courier.continuations().state().ended.remove(&chat);
    }
}

/// The permission mode `chat` is to have and its process doesn't, so nothing
/// begins a turn there.
pub(super) fn owed_mode(
    host: &SharedHost,
    chat: TerminalId,
    handle: &runtime::Handle,
) -> Option<String> {
    owed_mode_before(host, chat, handle, false)
}

/// As [`owed_mode`], before something that `joins_turn` where one runs.
fn owed_mode_before(
    host: &SharedHost,
    chat: TerminalId,
    handle: &runtime::Handle,
    joins_turn: bool,
) -> Option<String> {
    owed_mode_while(host, chat, handle, joins_turn, !handle.is_completed())
}

/// As [`owed_mode_before`], noting what `chat` shows where that `counts`.
fn owed_mode_while(
    host: &SharedHost,
    chat: TerminalId,
    handle: &runtime::Handle,
    joins_turn: bool,
    counts: bool,
) -> Option<String> {
    let modes = host.services().owed_modes();
    if !modes.any() {
        return None;
    }
    let place = place(host, chat)?;
    let before = modes.before();
    let (shown, next) = modes_had(handle);
    let turn = handle.turn_state();
    // What joins a turn has only the mode of that one.
    let ahead = next.as_deref().filter(|_| !joins_turn);
    let refused = (modes.is_unanswered(&place.name, place.instance)
        || modes.is_from_before(&place.name))
    .then(|| handle.refused_permission_mode())
    .flatten();
    #[cfg(test)]
    if let Some(meanwhile) = tests::BEFORE_A_SHOWN_MODE_COUNTS.take() {
        meanwhile();
    }
    let courier = host.services().mailbox();
    // A move keeps what its conversation is owed as it is until it ends.
    let state = courier
        .as_ref()
        .map(|courier| courier.continuations().state());
    let moving = state.as_ref().and_then(|state| state.moving.as_ref());
    if moving.is_some_and(|moving| moving.leaves(place.instance)) {
        return None;
    }
    let settles = counts && moving.is_none_or(|moving| !moving.carries(chat));
    let noted = modes.shows(
        &place.name,
        &owed_modes::Shown {
            chat: &chat.to_string(),
            before,
            instance: place.instance,
            mode: shown.as_deref(),
            next: next.as_deref(),
            refused: refused.as_deref(),
            turn: turn.running.then_some(turn.generation),
            joins_turn,
            same: &|one, other| place.same(one, other),
            within: &|mode, owed| allows_no_more(place.provider, owed, mode),
            outlasts: &|mode| place.outlasts(mode),
            starts_in_more: &|mode| place.starts_in_more(mode),
            goes_on_without: &|asked| {
                goes_on_without(place.provider, asked, shown.as_deref())
                    && ahead.is_none_or(|next| goes_on_without(place.provider, asked, Some(next)))
            },
            stays_within: &|most| stays_within(place.provider, handle, shown.as_deref(), most),
        },
        settles,
    );
    drop(state);
    let Some((owed, changed)) = noted else {
        return owed_mode_while(host, chat, handle, joins_turn, counts);
    };
    // The courier saves that, since the caller can hold the registry.
    if changed && let Some(courier) = &courier {
        courier.wake();
    }
    owed
}

/// The permission mode the next process of the conversation in `session`, which
/// has none now, is to be given and the last one didn't have. Where nothing
/// says what that had, the one kept for the conversation.
pub(super) fn mode_ahead(host: &SharedHost, session: &chat::Session) -> Option<String> {
    let modes = host.services().owed_modes();
    let place = place(host, session.id);
    let showed = |handle: &runtime::Handle| modes_had(handle).0.is_some();
    let handle = host.chat_presentation().handle(session.id);
    let (handle, place) = match (handle.filter(showed), place) {
        (Some(handle), Some(place)) => (handle, place),
        (_, place) => {
            let conversation = place.map_or_else(|| saved_name(host, session), |place| place.name);
            return modes
                .kept(&conversation)
                .or_else(|| modes.kept(&session.id.to_string()));
        }
    };
    let courier = host.services().mailbox();
    let moves = courier.is_some_and(|courier| {
        let state = courier.continuations().state();
        let moving = state.moving.as_ref();
        moving.is_some_and(|moving| moving.leaves(place.instance))
    });
    // Whoever moves or holds it is about to give that to another process.
    if moves || modes.is_held(&place.name) {
        return modes.get(&place.name);
    }
    owed_mode_while(host, session.id, &handle, false, false)
}

/// What [`conversation_of`] says of `session`, which has no process now. An
/// agent's record can lack the name its provider gave the conversation, and the
/// pane has it then, as for whatever reopens it.
fn saved_name(host: &SharedHost, session: &chat::Session) -> String {
    let pane = || with_registry(host, |registry| registry.chat_pane_descriptor(session.id));
    let named = match &session.launch.session_id {
        Some(_) => None,
        None => pane()
            .inspect_err(|error| {
                tracing::warn!(chat = %session.id, %error, "cannot read which conversation a chat has");
            })
            .ok()
            .flatten()
            .filter(|pane| crate::agent_execution::same_chat_process(pane, session)),
    };
    conversation_of(named.as_ref().unwrap_or(session))
}

/// Whether the process of `handle` can say which permission mode it has, or
/// had when it ended. One still starting can show what it was launched with,
/// so that says nothing.
fn shows_modes(handle: &runtime::Handle) -> bool {
    handle.is_ready() || (handle.is_completed() && handle.turn_state().generation > 0)
}

/// The permission mode the process of `handle` has, or had when it ended, and
/// the one that counts from its next turn where that is another.
fn modes_had(handle: &runtime::Handle) -> (Option<String>, Option<String>) {
    match shows_modes(handle) {
        true => handle.permission_modes(),
        false => (None, None),
    }
}

/// Whether the Codex process of `handle` says that no permission mode stands
/// for what its thread may do, and not only leaves out which.
fn has_no_mode(handle: &runtime::Handle) -> bool {
    shows_modes(handle)
        && handle
            .snapshot(None)
            .is_some_and(|snapshot| snapshot.permission_mode_ahead().is_none())
}

/// Whether what the process of `handle` may do, which shows the mode `shown`,
/// is known to be no more than `most`, also where no mode stands for that.
fn stays_within(
    provider: Provider,
    handle: &runtime::Handle,
    shown: Option<&str>,
    most: &str,
) -> bool {
    match shown {
        Some(shown) => allows_no_more(provider, most, shown),
        None => {
            has_no_mode(handle)
                && handle
                    .codex_idle_policy()
                    .is_some_and(|opened| opened.allows_no_more_than(most))
        }
    }
}

/// The permission mode the conversation in `handle` goes on with, as far as its
/// process has said. `seen` is the one it showed last, if it was asked before.
fn mode_had(handle: &runtime::Handle, seen: &mut SeenMode) -> Option<String> {
    shows_modes(handle)
        .then(|| handle.permission_mode_ahead_since(seen))
        .flatten()
}

/// The permission mode `chat` has where its process shows `shown`: the one it is
/// still to be given, where that allows less.
pub(super) fn narrower_mode(
    host: &SharedHost,
    chat: TerminalId,
    shown: Option<String>,
) -> Option<String> {
    let modes = host.services().owed_modes();
    if !modes.any() {
        return shown;
    }
    let owed = place(host, chat).and_then(|place| {
        let owed = modes.get(&place.name)?;
        let within = |shown: &str| allows_no_more(place.provider, shown, &owed);
        shown.as_deref().is_none_or(within).then_some(owed)
    });
    owed.or(shown)
}

/// Waits until `chat` has the permission mode it is to have, and asks for that
/// once more where it doesn't. One that still starts has only until `starts`,
/// as it takes nothing that is sent either. The caller can hold the control
/// gate, so what is sent to such a process [waits](started) before that. Once
/// it is ready, a mode that only the provider's record names, or that allows
/// more than the one it has, is asked for ahead of what is sent, and keeps that
/// back only until `until`. A process that was ready just before that had no
/// time to answer, so nothing is let go of there yet. Where the mode changes
/// meanwhile, as one the process doesn't take can, there is time for the other.
/// What a client sends comes back at the [last moment](parting::is_last_moment)
/// of this daemon.
pub(super) fn restored(
    host: &SharedHost,
    chat: TerminalId,
    handle: &runtime::Handle,
    starts: Instant,
    until: Instant,
    joins_turn: bool,
) -> Result<(), runtime::Rejection> {
    let mut until = until;
    let mut wanted: Option<String> = None;
    let mut asked = false;
    let mut ready_since: Option<Instant> = None;
    while !handle.is_completed()
        && let Some(mode) = owed_mode_before(host, chat, handle, joins_turn)
    {
        if parting::is_last_moment(host) {
            return Err(runtime::Rejection::Refused(STILL_STARTING.into()));
        }
        let ready = handle.is_ready();
        if ready {
            ready_since.get_or_insert_with(Instant::now);
        }
        if wanted
            .replace(mode.clone())
            .is_some_and(|before| before != mode)
        {
            asked = false;
            until = until.max(Instant::now() + super::SETTLING);
        }
        let modes = host.services().owed_modes();
        asked = asked || ask_for_owed_mode(host, chat, handle, true);
        if Instant::now() >= if ready { until } else { starts } {
            let place = place(host, chat);
            let shown = modes_had(handle).0;
            let with_less = place
                .as_ref()
                .is_some_and(|place| goes_on_without(place.provider, &mode, shown.as_deref()));
            let recorded = place
                .as_ref()
                .is_some_and(|place| modes.is_recorded(&place.name));
            // One that was ready by `starts` has this long at least.
            let answers = super::SETTLING.saturating_sub(STARTING);
            let answering =
                ready_since.is_some_and(|since| since <= starts && since.elapsed() < answers);
            if ready
                && !answering
                && !with_less
                && !handle.turn_state().running
                && place
                    .as_ref()
                    .is_some_and(|place| modes.falls_back(&place.name))
            {
                // The courier saves that.
                mailbox::wake(host);
                continue;
            }
            if ready
                && !answering
                && place
                    .as_ref()
                    .is_some_and(|place| modes.waits_no_longer(&place.name))
            {
                // The courier saves that.
                mailbox::wake(host);
                return Ok(());
            }
            let arrives = place.is_some_and(|place| modes.arrives(&place.name, place.instance));
            // During a turn it can still take the mode after that, and so can
            // one that is still to answer.
            let later = answering || handle.turn_state().running;
            if ready && with_less && !arrives && (later || lets_go(host, chat, handle)) {
                return Ok(());
            }
            return Err(runtime::Rejection::Refused(if ready && arrives {
                super::CHANGING_ACCOUNTS.into()
            } else if ready && !(recorded && answering) {
                let what = "Choose a permission mode, then send again.";
                format!("Not sent. {}", should_be(host, chat, &mode, what))
            } else {
                STILL_STARTING.into()
            }));
        }
        std::thread::sleep(POLL);
    }
    Ok(())
}

/// The permission mode that a new chat made from `chat` is to start in, or why
/// none can be made now. What `chat` shows counts only at rest, once it has the
/// mode it is to have: before that it can show the wider one it was launched
/// with, and nothing is owed to the new chat, which would run in that. Every
/// way to such a chat asks this first. The caller holds no gate.
pub(in crate::host) fn mode_to_copy(
    host: &SharedHost,
    chat: TerminalId,
    handle: &runtime::Handle,
) -> Result<String, String> {
    const UNREADY: &str = "This chat isn't ready yet. Edit this message once it is.";
    const CHOOSE: &str = "Choose a permission mode, then edit this message.";
    let until = Instant::now() + MODE_TO_COPY;
    let mut asked = false;
    loop {
        let owed = owed_mode(host, chat, handle);
        let (shown, next) = modes_had(handle);
        let Some(mut place) = place(host, chat) else {
            return Err(UNREADY.into());
        };
        // Read after the modes: nothing is owed to a process that is left.
        let moving = host.services().mailbox().is_some_and(|courier| {
            let state = courier.continuations().state();
            state.moving.as_ref().is_some_and(|m| m.carries(chat))
        });
        if moving || handle.is_completed() || !handle.is_ready() {
            return Err(UNREADY.into());
        }
        if handle.turn_state().running {
            return Err(format!(
                "Wait for {} to finish, then edit this message.",
                place.provider.label()
            ));
        }
        // One that no launch can name would leave the new chat in the mode
        // this one was launched with.
        let known = next.or(shown).filter(|mode| {
            place.provider != Provider::Claude
                || chat::apply_claude_permission_mode(&mut place.recipe, mode)
        });
        match (owed, known) {
            (None, Some(mode)) => return Ok(mode),
            (Some(mode), _) if Instant::now() >= until => {
                return Err(should_be(host, chat, &mode, CHOOSE));
            }
            (None, None) if Instant::now() >= until => {
                return Err(format!("This chat's permission mode isn't known. {CHOOSE}"));
            }
            (Some(_), _) => asked = asked || ask_for_owed_mode(host, chat, handle, true),
            (None, None) => {}
        }
        std::thread::sleep(POLL);
    }
}

/// The same for a new chat that begins where `chat` did. It is launched in that
/// mode, which would replace a Codex permission profile of the person's own and
/// so allow what that denies. Nothing puts it back there, as in a copy.
pub(in crate::host) fn mode_to_begin_in(
    host: &SharedHost,
    chat: TerminalId,
    handle: &runtime::Handle,
) -> Result<String, String> {
    const MAY_LOSE: &str = "This chat may have a Codex permission profile of your own, which a new chat wouldn't keep. Copy this message into a new chat instead.";
    let codex = place(host, chat).is_none_or(|place| place.provider == Provider::Codex);
    // Codex may not have answered yet which profile its configuration selects.
    let until = Instant::now() + PROFILE_TO_TELL;
    while codex && !handle.mode_tells_all() && Instant::now() < until {
        std::thread::sleep(POLL);
    }
    let mode = mode_to_copy(host, chat, handle)?;
    if codex && !handle.mode_tells_all() {
        return Err(MAY_LOSE.into());
    }
    Ok(mode)
}

/// Has the thread `copy`, which the process of `handle` just made of `chat`,
/// open in `mode`: Codex gave it the one the chat had when it was made. An
/// error says that it might open in another. The launch of a Claude copy names
/// its mode.
pub(in crate::host) fn copy_is_to_have(
    host: &SharedHost,
    chat: TerminalId,
    handle: &runtime::Handle,
    copy: &str,
    mode: &str,
) -> Result<(), String> {
    const UNSAVED: &str = "cagents couldn't save the new chat's permission mode.";
    if place(host, chat).is_some_and(|place| place.provider == Provider::Claude) {
        return Ok(());
    }
    let fork = handle.fork_made().filter(|fork| fork.id == copy);
    let fork = fork.ok_or(UNSAVED)?;
    // Noted first, or what it was given would count once it opens.
    fork_made(host, &fork);
    if fork.permission_mode.as_deref() == Some(mode) {
        return Ok(());
    }
    owed_modes::owe(host, copy, Some(mode)).map_err(|error| {
        tracing::warn!(%error, "cannot save the permission mode a copied chat is to have");
        UNSAVED.to_owned()
    })
}

/// The process a conversation arrived in as `chat` is ready with the settings
/// `shown`, and about to be told those it had. A narrower mode it changes to
/// meanwhile, as in a terminal that shares it, is a choice. False where it has
/// another already.
fn opened_in(host: &SharedHost, chat: TerminalId, shown: &Kept) -> bool {
    let (Some(place), Some(mode)) = (place(host, chat), &shown.permission_mode) else {
        return true;
    };
    let modes = host.services().owed_modes();
    let opened = modes.opened_in(&place.name, place.instance, mode);
    opened.is_none_or(|opened| place.same(&opened, mode))
}

/// Has `chat` go on at rest in the mode its process has, where that allows less
/// than the one it is to have. The process had its time to take that one.
fn lets_go(host: &SharedHost, chat: TerminalId, handle: &runtime::Handle) -> bool {
    let (Some(place), (Some(shown), None)) = (place(host, chat), modes_had(handle)) else {
        return false;
    };
    let modes = host.services().owed_modes();
    let lets_go = !handle.turn_state().running
        && modes.lets_go(&place.name, place.instance, &shown, |asked| {
            goes_on_without(place.provider, asked, Some(&shown))
        });
    if lets_go {
        // The chat says so.
        mailbox::wake(host);
    }
    lets_go
}

/// Waits, for at most [`STARTING`], while `chat` is still to be given its
/// permission mode by a process that isn't ready to take one, before something
/// is sent there. The caller holds no gate, but its connection carries the
/// chat's Stop and approvals too, which come after this. Once the gate is
/// closed the caller goes there at once, so that its client still hears that
/// nothing was sent, and asks the next daemon.
pub(in crate::host) fn started(host: &SharedHost, chat: TerminalId) {
    let until = Instant::now() + STARTING;
    while Instant::now() < until
        && !host.shutting_down()
        && !host.control_gate().is_closed()
        && let Some(handle) = host.chat_presentation().handle(chat)
        && !handle.is_ready()
        && !handle.is_completed()
        && owed_mode(host, chat, &handle).is_some()
    {
        std::thread::sleep(POLL);
    }
}

/// Tells the process of `chat` the mode it is still owed, sooner again where
/// something is to be `sent` there. False where it can't be told now.
fn ask_for_owed_mode(
    host: &SharedHost,
    chat: TerminalId,
    handle: &runtime::Handle,
    sent: bool,
) -> bool {
    let modes = host.services().owed_modes();
    if !handle.is_ready() || arriving(host, chat) {
        return false;
    }
    let Some(place) = place(host, chat) else {
        return false;
    };
    let Some(_held) = modes.hold(&place.name, Duration::ZERO) else {
        return false;
    };
    // Read again, since the person can have chosen another.
    let Some(mode) = owed_mode(host, chat, handle) else {
        return false;
    };
    if !modes.tells(&place.name, place.instance, sent) {
        return false;
    }
    let counts = !handle.turn_state().running;
    let refuses = || handle.refused_permission_mode().is_some();
    let refused = counts && refuses();
    let told = handle.try_command(Command::SetPermissionMode { mode });
    if counts {
        // What it refused before shows until its actor takes this up, which
        // can be later where that didn't answer in time.
        modes.asks_at_rest(&place.name, place.instance, refused && refuses());
    } else {
        modes.asks_in_turn(&place.name, place.instance);
    }
    told.is_ok()
}

/// The permission mode the person chose for the conversation of `session`,
/// which its next process is to have. Where nothing is kept of that,
/// `agent_mode` is the one its agent had last. That one counts only where it
/// allows less than the launch, since nothing says whether the person chose
/// it.
pub(in crate::host) fn chosen_mode(
    host: &SharedHost,
    session: &chat::Session,
    agent_mode: Option<String>,
) -> Option<String> {
    let modes = host.services().owed_modes();
    let provider = session.launch.provider;
    if !changes_modes(provider) {
        return None;
    }
    modes
        .kept(&conversation_of(session))
        .or_else(|| modes.kept(&session.id.to_string()))
        .or_else(|| {
            let launched = starts_in(&session.launch.recipe, provider);
            agent_mode.filter(|mode| allows_less(provider, mode, &launched))
        })
}

/// The settings a conversation that no process has goes on with. What leaves
/// any doubt is left out, since a wrong one is worse than none.
#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::host) struct GoesOnWith {
    pub(in crate::host) mode: Option<String>,
    pub(in crate::host) model: Option<super::transcript::LastModel>,
}

/// The settings the conversation of `session`, which has no process, goes on
/// with from the next message, for whoever only reads it. They are found as
/// that process would be given them. This changes nothing, and waits for
/// nothing. The caller holds neither the host nor the registry.
pub(in crate::host) fn goes_on_with(host: &SharedHost, session: &chat::Session) -> GoesOnWith {
    let launch = &session.launch;
    let Some(id) = launch.session_id.as_deref() else {
        return GoesOnWith::default();
    };
    let traces = match host.services().execution_registry() {
        Some(_) => with_registry(host, |registry| {
            registry.traces_of_conversation(launch.provider, id, &host.proof().boot_id)
        }),
        None => Ok(ConversationTraces::default()),
    };
    let traces = match traces {
        Ok(traces) => traces,
        Err(error) => {
            tracing::warn!(%error, "cannot read what is saved of a conversation's settings");
            return GoesOnWith::default();
        }
    };
    let agent = match &traces.agents[..] {
        [] => None,
        [first, others @ ..] if others.iter().all(|other| other == first) => Some(first.clone()),
        _ => return GoesOnWith::default(),
    };
    let left = match &traces.last {
        Some(helper) => last_settings_left(host, launch, helper),
        None => Ok(None),
    };
    // Each chat that has it starts with what its own last process left.
    let left = match traces.panes {
        0 | 1 => left.map_err(|_| Untold),
        _ => Err(Untold),
    };
    let mode_left = match &left {
        Ok(left) => Ok(left.as_ref().and_then(|left| left.mode.clone())),
        Err(Untold) => Err(Untold),
    };
    GoesOnWith {
        mode: mode_to_go_on_in(
            host,
            session,
            &traces.chats,
            agent.as_ref().and_then(|agent| agent.mode.as_deref()),
            mode_left,
        ),
        model: model_to_go_on_with(launch, agent, left),
    }
}

/// The last process may still run, or nobody knows how it ended.
struct Untold;

/// The model of [`goes_on_with`]. Claude Code goes by what it is started with,
/// whichever answered last, and a Codex thread has its own.
fn model_to_go_on_with(
    launch: &chat::Launch,
    agent: Option<AgentSettings>,
    left: Result<Option<LeftSettings>, Untold>,
) -> Option<super::transcript::LastModel> {
    if launch.provider != Provider::Claude {
        return super::transcript::last_model(launch);
    }
    let option = |flag| {
        let named = chat::fresh::claude_option(&launch.recipe.arguments, flag);
        named.map(str::to_owned)
    };
    // An agent's own replace both options of its launch, also where it was put
    // back to the defaults, which it has as none.
    let started = match agent {
        Some(agent) => (agent.model, agent.effort),
        None => (option("--model"), option("--effort")),
    };
    let (model, effort) = match left.ok()? {
        Some(left) => (left.model.or(started.0), left.effort.unwrap_or(started.1)),
        None => started,
    };
    Some(super::transcript::LastModel {
        // The list has it by this name.
        id: model.unwrap_or_else(|| "default".into()),
        reasoning: effort,
    })
}

/// The permission mode of [`goes_on_with`]: what was [chosen](chosen_mode) in
/// cagents, unless what the provider recorded since allows less, and else the
/// one the last process `left` or the launch names. The conversation is shown
/// in `chats`, and its agent had `agent_mode`.
fn mode_to_go_on_in(
    host: &SharedHost,
    session: &chat::Session,
    chats: &[TerminalId],
    agent_mode: Option<&str>,
    left: Result<Option<String>, Untold>,
) -> Option<String> {
    let launch = &session.launch;
    let provider = launch.provider;
    let id = launch.session_id.as_deref()?;
    if !changes_modes(provider) || host.execution().opens_as_defined(Some(id)) {
        return None;
    }
    let modes = host.services().owed_modes();
    let same = |one: &str, other: &str| same_mode(provider, one, other);
    let within = |mode| super::super::chat::mode_within_limits(host, session, launch, mode);

    let kept = [id.to_owned()]
        .into_iter()
        .chain(chats.iter().map(ToString::to_string))
        .find_map(|name| Some((modes.kept(&name)?, name)));
    if let Some((most, _)) = kept.as_ref().filter(|(_, name)| modes.is_most(name)) {
        // It can have less than that, which only its record tells.
        let recorded = chat::protocol::recorded_mode(launch, 0)?.mode?;
        return allows_no_more(provider, most, &recorded).then_some(recorded);
    }
    let chosen = kept
        .map(|(mode, _)| mode)
        .or_else(|| chosen_mode(host, session, agent_mode.map(str::to_owned)))
        .map(within)
        .or_else(|| started_elsewhere(host, session, launch));
    if let Some(chosen) = chosen {
        if let Some(recorded) = chat::protocol::recorded_mode(launch, modes.known(id)) {
            let mode = recorded.mode.as_deref().unwrap_or("readOnly");
            if !allows_no_more(provider, mode, &chosen) {
                return recorded.mode;
            }
        }
        // One that ended with less can have been given that since.
        let outlasts =
            |left: String| same(&left, &chosen) || allows_no_more(provider, &left, &chosen);
        let left = left.ok().flatten();
        return left.is_none_or(outlasts).then_some(chosen);
    }
    let left = left.ok()?;

    let launched = match starts_in(&launch.recipe, provider) {
        PermissionPreview::Known(launched) => launched,
        _ => None,
    };
    let goes_on_in = match provider {
        // A thread keeps its own settings, whatever it was started with.
        Provider::Codex => super::transcript::last_mode(launch),
        Provider::Antigravity => {
            let saved = chat::protocol::recorded_mode(launch, 0).and_then(|saved| saved.mode);
            antigravity_goes_on_in(saved, left, launched)
        }
        // It starts as the last process ended, and else as it was launched.
        // What the last message was sent in can be another, and nothing says
        // whether the person chose that.
        _ => left.or_else(|| {
            let launched = launched?;
            let sent = super::transcript::last_mode(launch);
            sent.is_none_or(|sent| same(&sent, &launched))
                .then_some(launched)
        }),
    }?;
    agent_mode
        .is_none_or(|agent| same(agent, &goes_on_in))
        .then(|| within(goes_on_in))
}

/// The mode an Antigravity conversation that nobody chose one for in cagents
/// goes on in. It was `saved` at its last change, a process that was paused had
/// the one it `left`, and the next is `launched` in that or what allows less.
/// The person can have chosen more in the conversation, which isn't told here.
fn antigravity_goes_on_in(
    saved: Option<String>,
    left: Option<String>,
    launched: Option<String>,
) -> Option<String> {
    let provider = Provider::Antigravity;
    match (saved, left) {
        (Some(saved), Some(left)) => same_mode(provider, &saved, &left).then_some(saved),
        (Some(saved), None) => launched
            .is_none_or(|launched| allows_no_more(provider, &launched, &saved))
            .then_some(saved),
        (None, left) => left.or(launched),
    }
}

/// Whether nobody is known to have chosen the mode the conversation of
/// `session` is owed, which only its provider's own record names.
pub(in crate::host) fn is_recorded(host: &SharedHost, session: &chat::Session) -> bool {
    let modes = host.services().owed_modes();
    modes.is_recorded(&conversation_of(session))
}

/// The most the conversation in `chat` may have, where its process, once it can
/// say, isn't known to have no more, also where it shows no mode.
fn shows_more(host: &SharedHost, chat: TerminalId, handle: &runtime::Handle) -> Option<String> {
    let place = place(host, chat)?;
    let most = host.services().owed_modes().most(&place.name)?;
    if !shows_modes(handle) {
        return None;
    }
    let shown = modes_had(handle).0;
    (!stays_within(place.provider, handle, shown.as_deref(), &most)).then_some(most)
}

/// Whether the mode kept for the conversation of `session` is only the most it
/// is to have.
pub(in crate::host) fn is_most(host: &SharedHost, session: &chat::Session) -> bool {
    let modes = host.services().owed_modes();
    modes.is_most(&conversation_of(session))
}

/// The conversation of `ended` is to be opened as `next`, which has another ID.
/// One its provider never named is kept under that ID, so its mode is kept
/// under the next one too, before `next` is asked for. The caller doesn't hold
/// the registry.
pub(in crate::host) fn goes_on_as(host: &SharedHost, ended: &chat::Session, next: &chat::Session) {
    if let Some(handle) = host.chat_presentation().handle(ended.id)
        && find_mode(host, ended.id, &handle, &mut None)
        && let Err(error) = owed_modes::save(host)
    {
        tracing::warn!(chat = %ended.id, %error, "cannot save the permission mode a conversation already had");
    }
    if let Some(handle) = host.chat_presentation().handle(ended.id)
        && mode_had(&handle, &mut None).is_some()
    {
        settle_earlier_mode(host, ended.id);
    }
    let modes = host.services().owed_modes();
    let conversation = conversation_of(next);
    if modes.row(&conversation).is_none()
        && let Some(mode) = modes.kept(&ended.id.to_string())
    {
        // It is still picked, where somebody did that.
        if is_picked(host, ended, &mode)
            && let Some(chats) = host.services().unfinished()
        {
            chats.pick_mode(next.id, &conversation, &mode);
        }
        if let Err(error) = owed_modes::owe(host, &conversation, Some(&mode)) {
            tracing::warn!(chat = %next.id, %error, "cannot save which permission mode a conversation is owed");
        }
    }
}

/// The conversation of `session` is about to go on in a process that `launch`
/// starts. Where it is from before cagents kept its permission mode, the one
/// its provider's own record names counts as the one kept for it, if that
/// allows less than the launch. That is asked once, and not at all where
/// something is `saved` of its mode. The caller holds neither the host nor the
/// registry.
pub(in crate::host) fn recall_mode(
    host: &SharedHost,
    session: &chat::Session,
    launch: &chat::Launch,
    saved: bool,
) {
    let provider = session.launch.provider;
    let chat = session.id;
    if session.launch.session_id.is_none()
        || !changes_modes(provider)
        || host.services().execution_registry().is_none()
    {
        return;
    }
    let is_earlier = || match with_registry(host, |registry| registry.has_earlier_mode(chat)) {
        Ok(earlier) => earlier,
        Err(error) => {
            tracing::warn!(%chat, %error, "cannot read whether a permission mode is known");
            false
        }
    };
    if !is_earlier() {
        return;
    }
    // What a process still shows is newer than any record.
    last_look(host, chat);
    if !is_earlier() {
        return;
    }
    let modes = host.services().owed_modes();
    let conversation = conversation_of(session);
    let Some(_held) = modes.hold(&conversation, Duration::ZERO) else {
        // Whoever has it knows its mode.
        return;
    };
    let kept = |name: &str| modes.kept(name).is_some();
    if !saved && !kept(&conversation) && !kept(&chat.to_string()) {
        let mode = super::transcript::last_mode(launch).filter(|mode| {
            [&session.launch.recipe, &launch.recipe]
                .iter()
                .all(|recipe| allows_less(provider, mode, &starts_in(recipe, provider)))
        });
        if let Some(mode) = mode
            && let Err(error) = owed_modes::owe_recorded(host, &conversation, &mode)
        {
            tracing::warn!(%chat, %error, "cannot save the permission mode a conversation had");
            return;
        }
    }
    settle_earlier_mode(host, chat);
}

/// The conversation of `session` is about to go on in a process that `launch`
/// starts, and has `saved` kept as the mode it is to have. Where its own
/// [record](chat::protocol::recorded_mode) names one since that allows less, it
/// was given that outside cagents, or its process ended before the daemon heard
/// of it. That one counts then, and the chat offers the other, which stays the
/// most it may have. What can't be read says nothing, and nor does what a branch
/// begins with. The caller holds neither the host nor the registry.
pub(in crate::host) fn narrowed_elsewhere(
    host: &SharedHost,
    session: &chat::Session,
    launch: &chat::Launch,
    saved: Option<String>,
) {
    if session.launch.session_id.is_none() {
        return;
    }
    let modes = host.services().owed_modes();
    let conversation = conversation_of(session);
    modes.offers_nothing(&conversation);
    let Some(saved) = saved.or_else(|| started_elsewhere(host, session, launch)) else {
        return;
    };
    let known = modes.known(&conversation);
    let within = |mode: &str| allows_no_more(session.launch.provider, mode, &saved);
    let narrower = chat::protocol::recorded_mode(launch, known)
        // Where no mode stands for it, only what allows least isn't more.
        .filter(|recorded| !within(recorded.mode.as_deref().unwrap_or("readOnly")));
    let Some(narrower) = narrower else {
        return;
    };
    #[cfg(test)]
    if let Some(meanwhile) = tests::BEFORE_A_NARROWER_MODE_COUNTS.take() {
        meanwhile();
    }
    // A long record takes a while to read. Whoever opens the chat meanwhile goes
    // on at once where the mode is held, so it is only held once there is one to
    // note.
    let Some(held) = modes.hold(&conversation, Duration::ZERO) else {
        // Whoever has it knows its mode.
        return;
    };
    // What was chosen in cagents meanwhile is newer than what was read. A last
    // look at a process that ended before it isn't.
    let now_known = modes.known(&conversation);
    if narrower.at.map_or(now_known != known, |at| at <= now_known) {
        return;
    }
    let instead = narrower.mode;
    let offer = owed_modes::Offer {
        instead: instead.clone(),
        mode: saved,
    };
    held.offer(offer);
    waits::change_waiting(host, session.id, |wait| {
        wait.kept.permission_mode.clone_from(&instead);
        wait.mode_chosen = false;
    });
    let kept = owed_modes::save(host).and_then(|()| {
        with_registry(host, |registry| {
            // Its agent can still have the chat this one goes on from.
            match recorded_agent_for_resume(registry, session.id, session.launch.provider) {
                Some(agent) => registry.choose_agent_mode(agent.id, instead.as_deref()),
                None => Ok(()),
            }
        })
    });
    if let Err(error) = kept {
        tracing::warn!(chat = %session.id, %error, "cannot save the permission mode a conversation was given elsewhere");
    }
}

/// Whether the record of the conversation of `session`, which has no process,
/// names what allows less than the mode `kept` for it and is newer. The next one
/// has that then, and what waits was changed.
fn narrowed_meanwhile(host: &SharedHost, session: &chat::Session, kept: &Kept) -> bool {
    let Some(mode) = &kept.permission_mode else {
        return false;
    };
    let modes = host.services().owed_modes();
    let conversation = conversation_of(session);
    // Found once, so that the next look goes on.
    if modes.offers_to_next(&conversation) {
        return false;
    }
    narrowed_elsewhere(host, session, &session.launch, Some(mode.clone()));
    modes.offers_to_next(&conversation)
}

/// The permission mode of `chat` is known from here on, so its provider's
/// record of it is never asked.
fn settle_earlier_mode(host: &SharedHost, chat: TerminalId) {
    if host.services().execution_registry().is_some()
        && let Err(error) = with_registry(host, |registry| registry.settle_earlier_mode(chat))
    {
        tracing::warn!(%chat, %error, "cannot save that a permission mode is known");
    }
}

/// `session` is about to be opened in another process, which has yet to be
/// given the mode that is [`chosen`](chosen_mode) for it. One that is kept from
/// an earlier process can be more than a project allows that was turned off
/// since. The caller holds neither the host nor the registry.
pub(in crate::host) fn opens(host: &SharedHost, session: &chat::Session, chosen: Option<&str>) {
    let modes = host.services().owed_modes();
    let conversation = conversation_of(session);
    let unnamed = session.id.to_string();
    if !changes_modes(session.launch.provider) {
        // An earlier version can have kept one, which the courier now forgets.
        modes.note(&conversation, None);
        modes.note(&unnamed, None);
        return;
    }
    if modes.row(&conversation).is_none()
        && let Some(row) = modes.row(&unnamed)
    {
        modes.put_back(&conversation, Some(row));
        modes.note(&unnamed, None);
    }
    modes.opens(&conversation);
    if modes.is_held(&conversation) {
        return;
    }
    if let Some(kept) = modes.kept(&conversation) {
        let given = match chosen_for_later(host, session.id) {
            Ok(Some(chosen)) if chosen == kept => return,
            _ => {
                super::super::chat::mode_within_limits(host, session, &session.launch, kept.clone())
            }
        };
        if given != kept {
            modes.limits(&conversation, given);
            if let Err(error) = owed_modes::save(host) {
                tracing::warn!(chat = %session.id, %error, "cannot save what a project that is off leaves of a permission mode");
            }
        }
        return;
    }
    let started = || started_elsewhere(host, session, &session.launch);
    let Some(mode) = chosen.map(str::to_owned).or_else(started) else {
        return;
    };
    if let Err(error) = owed_modes::owe(host, &conversation, Some(&mode)) {
        tracing::warn!(chat = %session.id, %error, "cannot save which permission mode a conversation is owed");
    }
}

/// The permission mode the next process of the conversation of `session`, which
/// `launch` starts, opens in where the last one `had` one. That process can act
/// by itself before it is given another, so it opens in the one
/// [`chosen`](chosen_mode) since where that allows less, and in no more than a
/// project allows that was turned off since. Whoever holds the mode, as a move
/// does, has seen to that. The caller holds neither the host nor the registry.
pub(in crate::host) fn mode_to_open_in(
    host: &SharedHost,
    session: &chat::Session,
    launch: &chat::Launch,
    chosen: Option<String>,
    had: String,
) -> String {
    let provider = session.launch.provider;
    let decided = host
        .services()
        .owed_modes()
        .is_held(&conversation_of(session));
    let mode = chosen
        .clone()
        .filter(|chosen| allows_no_more(provider, &had, chosen))
        .unwrap_or(had);
    let is = |other: Option<String>| other.is_some_and(|other| same_mode(provider, &other, &mode));
    if decided && is(chosen) || chosen_for_later(host, session.id).is_ok_and(is) {
        return mode;
    }
    super::super::chat::mode_within_limits(host, session, launch, mode)
}

/// The mode the conversation of `session`
/// [started in](owed_modes::OwedModes::started_elsewhere) on another account,
/// or what a project that is off leaves of it in a process that `launch` starts.
/// The caller doesn't hold the registry.
fn started_elsewhere(
    host: &SharedHost,
    session: &chat::Session,
    launch: &chat::Launch,
) -> Option<String> {
    let modes = host.services().owed_modes();
    let mode = modes.started_elsewhere(&conversation_of(session))?;
    Some(super::super::chat::mode_within_limits(
        host, session, launch, mode,
    ))
}

/// The conversation of `source` is about to be opened under another account.
/// The mode it started in still counts there. One that nobody is known to have
/// chosen doesn't go along, which its next process [says](mode_left).
pub(in crate::host) fn changes_account(host: &SharedHost, source: &chat::Session) {
    let handle = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state.chats.get(&source.id);
        record.map(|record| record.handle().clone())
    };
    let left = handle
        .filter(|_| source.launch.provider == Provider::Codex)
        .and_then(|handle| handle.snapshot(None))
        .filter(|snapshot| {
            Kept::carried(host, source, snapshot)
                .permission_mode
                .is_none()
        })
        .and_then(|snapshot| snapshot.permission_mode_ahead().map(str::to_owned));
    let modes = host.services().owed_modes();
    modes.moves(&conversation_of(source), left);
}

/// The conversation of `source` was opened under another account, or couldn't
/// be.
pub(in crate::host) fn changed_account(host: &SharedHost, source: &chat::Session) {
    let modes = host.services().owed_modes();
    modes.moved(&conversation_of(source));
}

/// The permission mode the conversation of `session` loses, as it is opened
/// under another account now.
pub(in crate::host) fn mode_left(host: &SharedHost, session: &chat::Session) -> Option<String> {
    let modes = host.services().owed_modes();
    modes.left(&conversation_of(session))
}

/// Notes what the process `instance` in `handle` leaves its conversation's next
/// one to finish. Returns whether that is new.
fn note_left_to_do(host: &SharedHost, instance: uuid::Uuid, handle: &runtime::Handle) -> bool {
    handle.left_to_do().is_some_and(|(conversation, left)| {
        let modes = host.services().owed_modes();
        modes.leaves_to_do(&conversation, instance, !handle.is_completed(), &left)
    })
}

/// The process `instance` of `chat` says what it leaves to finish. That is saved
/// at once, as nothing else would tell of it after a crash.
pub(in crate::host) fn left_to_do_changed(
    host: &SharedHost,
    chat: TerminalId,
    instance: uuid::Uuid,
    handle: &runtime::Handle,
) {
    // A daemon on its way out had its last look, and only ends the process.
    if host.shutting_down()
        || !note_left_to_do(host, instance, handle)
        || host.services().execution_registry().is_none()
    {
        return;
    }
    if let Err(error) = owed_modes::save(host) {
        tracing::warn!(%chat, %error, "cannot save what a conversation's next process has to finish yet");
    }
}

/// A provider made `fork` of a chat. What it is to have is saved before it can be
/// opened.
pub(in crate::host) fn fork_made(host: &SharedHost, fork: &chat::ForkMade) {
    if host.services().owed_modes().forked(fork)
        && host.services().execution_registry().is_some()
        && let Err(error) = owed_modes::save(host)
    {
        tracing::warn!(%error, "cannot save the permission mode a fork is to have");
    }
}

/// `session` is about to be opened. A window can learn of a fork as soon as the
/// daemon does, so it is looked up in the chat it was made from. The caller
/// holds neither the host nor the registry.
pub(in crate::host) fn opens_fork(host: &SharedHost, session: &chat::Session) {
    let Some(conversation) = &session.launch.session_id else {
        return;
    };
    let chats: Vec<_> = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let chats = state.chats.values();
        chats
            .filter(|record| record.session().launch.provider == session.launch.provider)
            .map(|record| record.handle())
            .collect()
    };
    let mut forks = chats.iter().filter_map(runtime::Handle::fork_made);
    if let Some(fork) = forks.find(|fork| fork.id == *conversation) {
        fork_made(host, &fork);
    }
}

/// What the last process of the conversation of `session` left for the next one
/// to finish, before anything begins there.
pub(in crate::host) fn left_to_do(host: &SharedHost, session: &chat::Session) -> Option<String> {
    let modes = host.services().owed_modes();
    modes.to_do(&conversation_of(session))
}

/// A terminal has the conversation of `session` now, where its mode changes
/// unseen. So nothing is kept of the one it had here, nor of a goal that was
/// to go on, which the person can pause there, nor of a fork that was still to be
/// brought back, which they can archive there. What their own profile denies
/// still counts wherever the conversation comes back to.
pub(in crate::host) fn taken_over(host: &SharedHost, session: &chat::Session) {
    let modes = host.services().owed_modes();
    let conversation = conversation_of(session);
    let started = modes.forget_start(&conversation);
    let goal = modes.forget_goal(&conversation);
    if (started || goal || modes.row(&conversation).is_some())
        && let Err(error) = owed_modes::owe(host, &conversation, None)
    {
        tracing::warn!(chat = %session.id, %error, "cannot save that a terminal has a conversation's permission mode");
    }
}

/// The permission mode the conversation of `launch` goes on with in a chat,
/// where somebody chose one in its terminal since the agent `process` started
/// there, and that allows less than the launch. Claude Code's own record names
/// it. One that can't be told from there counts as asking.
pub(in crate::host) fn narrowed_in_terminal(
    process: &AgentProcess,
    launch: &chat::Launch,
) -> Option<String> {
    let provider = launch.provider;
    if provider != Provider::Claude {
        return None;
    }
    let identity = (process.pid, process.start);
    let known = launch.session_id.as_deref();
    let named = match claude_terminal_mode(&process.recovery, identity, known) {
        LiveModeOutcome::NoFreshMode => return None,
        LiveModeOutcome::Mode(named) => Some(named),
        LiveModeOutcome::UnreadableNewer => None,
    };
    // Only this reading knows of a plan approved since, which ends planning.
    // By itself it counts only where it names a mode that allows less than
    // asking.
    let asks = PermissionPreview::Known(Some("manual".to_owned()));
    let mode = super::transcript::last_mode(launch)
        .filter(|mode| {
            named
                .as_ref()
                .is_some_and(|named| same_mode(provider, mode, named))
                || allows_less(provider, mode, &asks)
        })
        .unwrap_or_else(|| "manual".to_owned());
    allows_less(provider, &mode, &starts_in(&launch.recipe, provider)).then_some(mode)
}

/// The permission mode the conversation of `session` goes on with in a
/// terminal, where its process in `handle` shows `shown`. A Codex terminal
/// keeps the one its thread has, so a thread that is still to be given another
/// doesn't go there.
pub(in crate::host) fn mode_to_have(
    host: &SharedHost,
    session: &chat::Session,
    handle: &runtime::Handle,
    shown: Option<&str>,
) -> Result<Option<String>, String> {
    // It can have arrived since the last look.
    owed_mode(host, session.id, handle);
    let provider = session.launch.provider;
    let has = |mode: &str| shown.is_some_and(|shown| same_mode(provider, shown, mode));
    match host.services().owed_modes().get(&conversation_of(session)) {
        Some(mode) if provider == Provider::Codex && !has(&mode) => {
            let what = "Choose a permission mode, then switch to the terminal.";
            Err(should_be(host, session.id, &mode, what))
        }
        Some(mode) => Ok(Some(mode)),
        None => Ok(shown.map(str::to_owned)),
    }
}

/// `chat` was opened in a process that doesn't have the mode it is to have. It
/// is given that as soon as it is ready, rather than with the first message,
/// so that mail doesn't wait for one.
pub(in crate::host) fn give_owed_mode(host: &SharedHost, chat: TerminalId) {
    give_mode_within(host, chat, READY + CONFIRM);
}

fn give_mode_within(host: &SharedHost, chat: TerminalId, patience: Duration) {
    let Some(handle) = host.chat_presentation().handle(chat) else {
        return;
    };
    if place(host, chat).is_none_or(|place| host.services().owed_modes().get(&place.name).is_none())
    {
        return;
    }
    // What isn't given in time stays owed, and is given before anything begins.
    let waits = |_: &runtime::Handle| false;
    follow_mode(host, chat, &handle, patience, waits, move |host, handle| {
        if owed_mode(host, chat, handle).is_none() {
            return true;
        }
        ask_for_owed_mode(host, chat, handle, false);
        false
    });
}

/// Looks at the process of `chat` until what `arrived` waits for has, and then
/// has the mail go out that waited for it, which nothing else tells the courier.
/// It gives up after `patience`, though never while the process `waits` for its
/// turn to end, nor before it had time to take the mode once that did.
fn follow_mode(
    host: &SharedHost,
    chat: TerminalId,
    handle: &runtime::Handle,
    patience: Duration,
    waits: impl Fn(&runtime::Handle) -> bool + Send + 'static,
    arrived: impl Fn(&SharedHost, &runtime::Handle) -> bool + Send + 'static,
) {
    let (host, handle) = (Arc::downgrade(host), handle.clone());
    let waiting = std::thread::Builder::new()
        .name("chat-mode".into())
        .spawn(move || {
            let begun = Instant::now();
            let mut until = begun + patience;
            while !handle.is_completed() {
                let Some(host) = host.upgrade() else {
                    return;
                };
                if arrived(&host, &handle) {
                    mailbox::wake(&host);
                    return;
                }
                drop(host);
                let now = Instant::now();
                if waits(&handle) {
                    until = until.max(now + CONFIRM);
                }
                if now >= until {
                    return;
                }
                std::thread::sleep(if begun.elapsed() < CONFIRM {
                    POLL
                } else {
                    SETTLING
                });
            }
        });
    if let Err(error) = waiting {
        tracing::warn!(%chat, %error, "a permission mode is noticed later");
    }
}

/// The process of `chat` was sent the permission mode the person
/// [chose](choosing_mode). A wider one counts once the process has it, and
/// only then is the conversation known to be in the one that was picked.
/// The caller holds neither the host nor the registry.
pub(in crate::host) fn mode_chosen(
    host: &SharedHost,
    chat: TerminalId,
    handle: &runtime::Handle,
    mode: String,
) {
    mode_chosen_within(host, chat, handle, mode, MODE_ARRIVES);
}

fn mode_chosen_within(
    host: &SharedHost,
    chat: TerminalId,
    handle: &runtime::Handle,
    mode: String,
    patience: Duration,
) {
    // By the time the process has it, the conversation can have stopped at a
    // limit. The choice was not for when it goes on then.
    let later = with_registry(host, |registry| registry.limit_wait_of(chat))
        .is_ok_and(|wait| wait.is_some());
    let waits = |handle: &runtime::Handle| handle.permission_modes().1.is_some();
    follow_mode(host, chat, handle, patience, waits, move |host, handle| {
        // Whoever noted the later choice waits for that one.
        if waits::chose_another(host, chat, &mode) {
            return true;
        }
        let arrived = waits::mode_arrived(host, chat, handle, &mode, later);
        if arrived {
            settle_earlier_mode(host, chat);
            see_picked_mode(host, chat, &mode);
        }
        arrived
    });
    // It has the courier look again until the process has it.
    mailbox::wake(host);
}

/// Saves the permission mode `chat` has as the one of its agent, if it is one,
/// since a turn can change it, as an approved plan does. Not while it is to
/// have another.
fn keep_agent_mode(host: &SharedHost, chat: TerminalId, handle: &runtime::Handle) {
    let saved = save_agent_mode(host, chat, || agent_mode_to_keep(host, chat, handle));
    if let Err(error) = saved {
        tracing::warn!(%chat, %error, "cannot save the permission mode of an agent");
    }
}

/// Saves the permission mode that `read` finds the agent of `chat` in. The
/// person can choose another between the two, which is then read again rather
/// than replaced by the one before it. `read` finds none while someone holds the
/// mode.
fn save_agent_mode(
    host: &SharedHost,
    chat: TerminalId,
    read: impl Fn() -> Result<Option<(AgentId, String)>, String>,
) -> Result<(), String> {
    let modes = host.services().owed_modes();
    loop {
        let releases = modes.releases();
        let Some((agent, mode)) = read()? else {
            return Ok(());
        };
        let name = name_of(host, chat);
        #[cfg(test)]
        if let Some(meanwhile) = tests::BEFORE_AGENT_MODE_IS_SAVED.take() {
            meanwhile();
        }
        let reading = with_registry(host, |registry| {
            let reading = Reading::of(&modes, chat, name.as_deref(), releases);
            if reading == Reading::Current {
                registry.choose_agent_mode(agent, Some(&mode))?;
            }
            Ok(reading)
        })?;
        if reading != Reading::Old {
            return Ok(());
        }
    }
}

/// What a mode that was read of a chat is worth when it is to be saved. Whoever
/// chooses one holds it before they save it, so ask this under the registry's
/// lock that saves the one read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reading {
    Current,
    /// Somebody let go of a mode since, so it is to be read again.
    Old,
    /// Somebody holds it, who saves the one it is to have.
    Held,
}

impl Reading {
    /// Of `chat`, whose conversation has the `name`, since there were that many
    /// [`releases`](owed_modes::OwedModes::releases). It can have got its name
    /// since somebody held it by the chat's.
    fn of(
        modes: &owed_modes::OwedModes,
        chat: TerminalId,
        name: Option<&str>,
        releases: u64,
    ) -> Self {
        let unnamed = chat.to_string();
        let names = || name.into_iter().chain([unnamed.as_str()]);
        if names().any(|name| modes.is_held(name)) {
            Self::Held
        } else if names().any(|name| modes.may_have_been_held(name, releases)) {
            Self::Old
        } else {
            Self::Current
        }
    }
}

/// The agent of `chat` and the permission mode it has, where that is to be
/// [saved](keep_agent_mode) and isn't.
fn agent_mode_to_keep(
    host: &SharedHost,
    chat: TerminalId,
    handle: &runtime::Handle,
) -> Result<Option<(AgentId, String)>, String> {
    let Some(place) = place(host, chat).filter(|place| changes_modes(place.provider)) else {
        return Ok(None);
    };
    let modes = host.services().owed_modes();
    // One that only its record names stays that, so that nothing waits for it
    // in the next process either. One it goes on without is for that one too.
    if modes.get(&place.name).is_some()
        || modes.let_go(&place.name).is_some()
        || modes.is_recorded(&place.name)
        || modes.is_held(&place.name)
    {
        return Ok(None);
    }
    let kept = with_registry(host, |registry| {
        let Some(agent) = registry.agent_for_session(chat)? else {
            return Ok(None);
        };
        Ok(Some((agent.id, registry.agent_chosen_mode(agent.id)?)))
    })?;
    // The process can be slow to say which it has, so that is asked in between.
    Ok(kept.and_then(|(agent, kept)| {
        let mode = mode_had(handle, &mut None).filter(|mode| kept.as_ref() != Some(mode))?;
        Some((agent, mode))
    }))
}

/// Waits, for at most `patience` in all, until nobody holds the mode of any of
/// `chats`. A move isn't waited for: it goes by what is kept until it ends. The
/// caller holds neither the host nor the registry.
fn wait_for_modes(host: &SharedHost, chats: &[TerminalId], patience: Duration) {
    let until = Instant::now() + patience;
    let modes = host.services().owed_modes();
    for &chat in chats {
        let moves = host.services().mailbox().is_some_and(|courier| {
            let state = courier.continuations().state();
            state.moving.as_ref().is_some_and(|m| m.carries(chat))
        });
        if !moves && let Some(place) = place(host, chat) {
            // Who began before it had its name holds it by the chat's.
            for name in [place.name, chat.to_string()] {
                let left = until.saturating_duration_since(Instant::now());
                modes.wait_for(&name, left);
            }
        }
    }
}

/// Whether somebody may have held the mode of `chat` since there were that many
/// [`releases`](owed_modes::OwedModes::releases). Who saves one that has arrived
/// does, and a look notes nothing meanwhile.
fn may_have_been_held(host: &SharedHost, chat: TerminalId, releases: u64) -> bool {
    let modes = host.services().owed_modes();
    name_of(host, chat)
        .is_some_and(|name| Reading::of(&modes, chat, Some(&name), releases) != Reading::Current)
}

/// As a [`last_look`] at each of `chats` before the daemon ends. Nothing looks
/// after that, so it looks again where somebody held the mode.
pub(in crate::host) fn last_looks_at_exit(host: &SharedHost, chats: &[TerminalId]) {
    let looked = chats.iter().copied();
    let held: Vec<_> = looked.filter(|&chat| last_look(host, chat)).collect();
    wait_for_modes(host, &held, LET_GO);
    for chat in held {
        last_look(host, chat);
    }
}

/// The process of `chat` is about to go, or has gone. What it changed its
/// permission mode to since the last look counts for the next one. Returns
/// whether somebody may have held that mode, so that nothing was noted. The
/// caller holds neither the host nor the registry.
pub(in crate::host) fn last_look(host: &SharedHost, chat: TerminalId) -> bool {
    let releases = host.services().owed_modes().releases();
    let Some(handle) = note_last_mode(host, chat) else {
        return false;
    };
    keep_agent_mode(host, chat, &handle);
    if host.services().execution_registry().is_some()
        && let Err(error) = owed_modes::save(host)
    {
        tracing::warn!(%chat, %error, "cannot save the permission mode a conversation had last");
    }
    if mode_had(&handle, &mut None).is_some() {
        settle_earlier_mode(host, chat);
    }
    may_have_been_held(host, chat, releases)
}

/// As [`last_looks_at_exit`], which waits for the disk once for all of `chats`,
/// and once more for those whose mode somebody held. They have `patience` to let
/// go of it.
pub(in crate::host) fn last_looks(
    host: &SharedHost,
    chats: &[TerminalId],
    patience: Duration,
) -> Result<(), String> {
    let until = Instant::now() + patience;
    let missed = save_last_modes(host, chats)?;
    let mut missed: Vec<_> = missed.into_iter().map(|(chat, _)| chat).collect();
    if missed.is_empty() {
        return Ok(());
    }
    wait_for_modes(host, &missed, patience);
    loop {
        let again = save_last_modes(host, &missed)?;
        missed = again
            .into_iter()
            .filter(|(_, reading)| *reading == Reading::Old)
            .map(|(chat, _)| chat)
            .collect();
        if missed.is_empty() {
            return Ok(());
        }
        if Instant::now() >= until {
            tracing::warn!(chats = ?missed, "the last permission modes of agents aren't saved: they were still being chosen");
            return Ok(());
        }
    }
}

/// Notes and saves what the processes of `chats` have or had last. Returns those
/// whose mode somebody held or may have held meanwhile, which can have kept it
/// from being noted and of which nothing was saved for their agents.
fn save_last_modes(
    host: &SharedHost,
    chats: &[TerminalId],
) -> Result<Vec<(TerminalId, Reading)>, String> {
    let mut missed = Vec::new();
    let mut looked = Vec::new();
    for &chat in chats {
        let releases = host.services().owed_modes().releases();
        let Some(handle) = note_last_mode(host, chat) else {
            continue;
        };
        let agent = agent_mode_to_keep(host, chat, &handle).unwrap_or_else(|error| {
            tracing::warn!(%chat, %error, "cannot read the permission mode kept for an agent");
            None
        });
        let name = name_of(host, chat);
        let known = mode_had(&handle, &mut None).is_some();
        looked.push((chat, name, releases, agent, known));
    }
    #[cfg(test)]
    if let Some(meanwhile) = tests::BEFORE_AGENT_MODE_IS_SAVED.take() {
        meanwhile();
    }
    let registry = registry(host)?;
    let mut registry = Registry::lock_syncing_late(&registry);
    // What one of them can't save says nothing of the others.
    let modes = host.services().owed_modes();
    let mut saved = modes.save(&mut registry);
    for (chat, name, releases, agent, known) in looked {
        let reading = Reading::of(&modes, chat, name.as_deref(), releases);
        if reading != Reading::Current {
            missed.push((chat, reading));
            continue;
        }
        if let Some((agent, mode)) = agent {
            saved = saved.and(registry.choose_agent_mode(agent, Some(&mode)));
        }
        if known {
            saved = saved.and(registry.settle_earlier_mode(chat));
        }
    }
    let settled = registry.settle();
    saved.and(settled).map(|()| missed)
}

/// Notes what the process of `chat` has or had last, which the caller saves.
fn note_last_mode(host: &SharedHost, chat: TerminalId) -> Option<runtime::Handle> {
    let handle = host.chat_presentation().handle(chat)?;
    note_start(host, chat, &handle);
    find_mode(host, chat, &handle, &mut None);
    if let Some(place) = place(host, chat) {
        note_left_to_do(host, place.instance, &handle);
        let modes = host.services().owed_modes();
        // One chosen for the next process can be saved beside one that ended.
        let is_older = || !handle.is_completed() && modes.is_from_before(&place.name);
        if modes.is_in(&place.name, place.instance) || is_older() {
            owed_mode_while(host, chat, &handle, false, true);
        }
        if let Some(mode) = mode_had(&handle, &mut None) {
            modes.ended_in(&place.name, |chosen| place.same(chosen, &mode));
        } else if place.provider == Provider::Codex && has_no_mode(&handle) {
            modes.ended_in(&place.name, |_| false);
        }
    }
    // What changed in it is known now, but not what did after it ended, or after
    // the daemon lost its helper.
    let until = if handle.lost_helper() || handle.is_out_of_reach() {
        None
    } else if handle.is_completed() {
        handle.finished_at()
    } else {
        Some(now())
    };
    if let (Some(place), Some(until)) = (place(host, chat), until) {
        host.services().owed_modes().knows(&place.name, until);
    }
    Some(handle)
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
        let Some(handle) = host.chat_presentation().handle(chat) else {
            continue;
        };
        if place(host, chat).is_some_and(|place| !changes_modes(place.provider)) {
            continue;
        }
        let saved = save_agent_mode(host, chat, || {
            // One that is still to get the mode it should have shows another.
            // One that has what only its record names stays kept as that.
            let owed = owed_mode(host, chat, &handle).is_some()
                || place(host, chat).is_some_and(|place| {
                    let modes = host.services().owed_modes();
                    modes.get(&place.name).is_some()
                        || modes.let_go(&place.name).is_some()
                        || modes.is_recorded(&place.name)
                        || modes.is_held(&place.name)
                });
            let mode = handle
                .permission_mode_ahead()
                .filter(|mode| !owed && kept.as_ref() != Some(mode));
            Ok(mode.map(|mode| (agent, mode)))
        });
        if let Err(error) = saved {
            tracing::warn!(%chat, %error, "cannot save the permission mode of an agent at work");
        }
    }
}

/// A conversation with a process, for its permission mode.
struct Open {
    chat: TerminalId,
    instance: uuid::Uuid,
    handle: runtime::Handle,
    /// Whether a terminal shares its process.
    shared: bool,
    /// The turn it is in, or was in last, and whether that runs.
    turn: (u64, bool),
}

fn open_chats(host: &SharedHost) -> Vec<Open> {
    let open: Vec<_> = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .chats
            .iter()
            .filter(|(_, record)| record.provider_running())
            .map(|(chat, record)| {
                let shared = record.paired_terminal.is_some();
                (*chat, record.execution_instance(), record.handle(), shared)
            })
            .collect()
    };
    let open = open.into_iter().map(|(chat, instance, handle, shared)| {
        let turn = handle.turn_state();
        Open {
            chat,
            instance,
            handle,
            shared,
            turn: (turn.generation, turn.running),
        }
    });
    open.collect()
}

/// Notes the permission mode the conversation of `chat` started in, where its
/// process began it, its launch doesn't name the mode and the agent acts
/// unasked in it. Codex can take that from the account's configuration, which
/// another account's can differ from. One that Codex opens a saved conversation
/// in by itself is nobody's choice. Returns whether there is one to save.
fn note_start(host: &SharedHost, chat: TerminalId, handle: &runtime::Handle) -> bool {
    let begins = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .chats
            .get(&chat)
            .is_some_and(|record| record.starts_unnoted())
    };
    if !begins {
        return false;
    }
    let (Some(place), Some(mode)) = (place(host, chat), mode_had(handle, &mut None)) else {
        return false;
    };
    let named = matches!(place.launched, PermissionPreview::Known(Some(_)));
    let counts = !named
        && acts_unasked(place.provider, &mode) != Some(false)
        && permission_mode::draft_modes(place.provider)
            .iter()
            .any(|offered| place.same(offered, &mode));
    if counts && !host.services().owed_modes().starts(&place.name, &mode) {
        return false;
    }
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(record) = state.chats.get(&chat) {
        record.set_starts_unnoted(false);
    }
    counts
}

/// What is known of the permission mode the process of `chat` started in.
fn start_mode(host: &SharedHost, chat: TerminalId) -> Option<StartMode> {
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    state.chats.get(&chat).map(|record| record.start_mode())
}

/// Keeps the permission mode the process of `chat` has or had last, where
/// nothing is kept and the next one would start in one that allows more. The
/// person can have typed `/plan` or approved a plan, and its agent can plan by
/// itself. They can also have chosen it under a version of cagents that kept
/// nothing. The one a process this daemon opened started in is nobody's choice,
/// so it isn't kept. Returns whether there is one to save.
fn find_mode(
    host: &SharedHost,
    chat: TerminalId,
    handle: &runtime::Handle,
    seen: &mut SeenMode,
) -> bool {
    let (Some(start), Some(place)) = (start_mode(host, chat), place(host, chat)) else {
        return false;
    };
    let note = |start: StartMode| {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(record) = state.chats.get(&chat) {
            record.set_start_mode(start);
        }
    };
    let modes = host.services().owed_modes();
    // Nor can a mode that allows less be found where the launch allows least.
    let less = |mode: &String| allows_less(place.provider, mode, &place.launched);
    if modes.row(&place.name).is_some()
        || !permission_mode::draft_modes(place.provider)
            .iter()
            .any(less)
    {
        note(StartMode::Left);
        return false;
    }
    let Some(mode) = mode_had(handle, seen) else {
        return false;
    };
    match &start {
        // The first turn can have begun with `/plan` before anything looked.
        StartMode::Unseen
            if mode != permission_mode::PLAN || handle.turn_state().generation == 0 =>
        {
            note(StartMode::Has(mode));
            return false;
        }
        StartMode::Has(started) if place.same(started, &mode) => return false,
        _ => {}
    }
    if !place.starts_in_more(&mode) {
        // Where an earlier daemon opened it, a choice can still be on its way.
        if start != StartMode::Unknown {
            note(StartMode::Left);
        }
        return false;
    }
    let Some(held) = modes.hold(&place.name, Duration::ZERO) else {
        return false;
    };
    // The person can have chosen another meanwhile.
    let found = modes.row(&place.name).is_none();
    if found {
        held.went_to(&mode, place.instance);
    }
    note(StartMode::Left);
    found
}

/// Whether the process of `chat` is still to get the mode kept for it.
#[cfg(test)]
fn awaits_mode(host: &SharedHost, chat: TerminalId) -> bool {
    let modes = host.services().owed_modes();
    modes.any() && place(host, chat).is_some_and(|place| modes.get(&place.name).is_some())
}

/// Whether the process of `chat` is still to get the mode kept for it, or goes
/// on without that, or without one that was kept before.
fn misses_mode(host: &SharedHost, chat: TerminalId) -> bool {
    let modes = host.services().owed_modes();
    modes.any() && name_of(host, chat).is_some_and(|name| modes.is_missed(&name))
}

/// Follows the mode kept for the next process of an open conversation, and
/// gives it to a process that wasn't told it, as one that outlived the last
/// daemon, or that didn't take it. The chat says so where it still doesn't.
/// Returns how soon to look again where nothing tells of it.
fn follow_mode_of(host: &SharedHost, open: &Open) -> Option<Duration> {
    let modes = host.services().owed_modes();
    let chat = open.chat;
    let place = modes.any().then(|| place(host, chat)).flatten();
    let mut again = None;
    let mut untaken = None;
    if let Some(place) = &place {
        let (look, soon) = modes.look(&place.name, place.instance, open.turn, open.shared);
        again = soon;
        match look {
            owed_modes::Look::Nothing => {}
            owed_modes::Look::Follow => {
                owed_mode(host, chat, &open.handle);
            }
            owed_modes::Look::Give => {
                // What it shows can be newer than one an earlier daemon kept,
                // which a move in the same step would go by.
                owed_mode(host, chat, &open.handle);
                give_mode_within(host, chat, CONFIRM);
                // Until it is ready, it can't be told.
                if !open.handle.is_ready() {
                    again = again.map(|again| again.max(CONFIRM));
                }
            }
        }
        untaken = modes.untaken(&place.name, place.instance);
    }
    // What stops the chat already says what to do, and the mode is tried again
    // once that is over.
    let stopped = |provider| {
        signed_out(provider, &open.handle)
            || super::current_chat_limit(host, provider, &open.handle).is_some()
    };
    let untaken = untaken.filter(|_| !place.as_ref().is_some_and(|place| stopped(place.provider)));
    let said = untaken
        .map(|mode| should_be(host, chat, &mode, crate::chat::failure::MODE_UNTAKEN))
        .or_else(|| goes_on_with_less(host, place.as_ref()?, &open.handle));
    let approvals = host.services().sandbox_approvals();
    if approvals.say_mode_untaken(chat, said) {
        crate::host::sandbox_approvals::notify_chat_changed(host, chat, None);
    }
    again
}

/// What the person is told where the conversation at `place` goes on in `handle`
/// without the mode it was to have.
fn goes_on_with_less(host: &SharedHost, place: &Place, handle: &runtime::Handle) -> Option<String> {
    let modes = host.services().owed_modes();
    if let Some(offer) = modes.offered(&place.name) {
        let shown = handle.permission_mode();
        let shows = |mode: &str| {
            shown
                .as_deref()
                .is_some_and(|shown| place.same(shown, mode))
        };
        // Only where it has that, and not while it is still to be given one.
        let has = match &offer.instead {
            Some(instead) => shows(instead),
            None => modes.is_most(&place.name) && !shows(&offer.mode),
        };
        return (has && modes.get(&place.name).is_none()).then(|| {
            chat::failure::mode_used_last(place.provider, offer.instead.as_deref(), &offer.mode)
        });
    }
    if modes.forks_with_less(&place.name) && modes.get(&place.name).is_none() {
        return Some(chat::failure::FORK_WITH_LESS.to_owned());
    }
    let let_go = modes.let_go(&place.name)?;
    let shown = handle.permission_mode()?;
    Some(chat::failure::mode_unconfirmed(
        place.provider,
        &let_go,
        &shown,
    ))
}

/// Looks which chats are still in the permission mode somebody picked for them.
fn see_picked_modes(host: &SharedHost) {
    let Some(chats) = host.services().unfinished() else {
        return;
    };
    let open: Vec<_> = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let sessions = state
            .chats
            .values()
            .map(|record| (record, record.current_session()))
            .filter(|(_, session)| chats.has_pick(session));
        sessions
            .map(|(record, session)| (session, record.handle(), record.execution_instance()))
            .collect()
    };
    let modes = host.services().owed_modes();
    for (session, handle, instance) in open {
        // One that is still owed a mode, or goes on without it, is in whichever
        // its process started in.
        let conversation = conversation_of(&session);
        if !handle.is_completed()
            && modes.get(&conversation).is_none()
            && modes.let_go(&conversation).is_none()
            // Before the mode is read: the chat can get another one while its
            // process is asked below.
            && let Some(pick) = chats.pick_of(&session)
            && let Some(mode) = mode_had(&handle, &mut None)
        {
            // Some modes come only once the conversation is at rest, so until
            // then their provider hasn't refused them. Nor has it where the
            // mode came just now.
            if chats.awaits_pick(&session, &mode)
                && (handle.turn_state().running
                    || handle.mode_wait().is_some()
                    || mode_had(&handle, &mut None).as_ref() != Some(&mode))
            {
                continue;
            }
            chats.mode_read(&session, instance, &mode, &pick);
        }
    }
}

/// The process of `chat` has `mode`, which somebody picked.
fn see_picked_mode(host: &SharedHost, chat: TerminalId, mode: &str) {
    let Some(chats) = host.services().unfinished() else {
        return;
    };
    let process = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state.chats.get(&chat);
        record.map(|record| (record.current_session(), record.execution_instance()))
    };
    if let Some((session, instance)) = process {
        chats.picked_mode_came(&session, instance, mode);
    }
}

/// Whether somebody picked `mode` for the conversation of `session`.
pub(in crate::host) fn is_picked(host: &SharedHost, session: &chat::Session, mode: &str) -> bool {
    let Some(chats) = host.services().unfinished() else {
        return false;
    };
    let current = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state.chats.get(&session.id);
        record.map(|record| record.current_session())
    };
    chats.is_picked(session, mode) || current.is_some_and(|current| chats.is_picked(&current, mode))
}

/// Owes the conversation of `agent`, opened again by a daemon that never saw
/// the process it was in, the permission mode it had there, or what a project
/// that is off leaves of it. The new process has the one the agent was started
/// with.
pub(super) fn owe_chosen_mode(
    host: &SharedHost,
    agent: &crate::agent_execution::Agent,
) -> Result<(), String> {
    let Some(HostedSession::Chat(session)) = &agent.session else {
        return Ok(());
    };
    if !changes_modes(session.launch.provider) {
        return Ok(());
    }
    let Some(mode) = with_registry(host, |registry| registry.agent_chosen_mode(agent.id))? else {
        return Ok(());
    };
    let mode = super::super::chat::mode_within_limits(host, session, &session.launch, mode);
    let conversation = conversation(host, session);
    let modes = host.services().owed_modes();
    // What they choose from here on comes after this.
    let _held = modes
        .hold(&conversation, CONFIRM)
        .ok_or(SETTINGS_ON_THE_WAY)?;
    if modes.kept(&conversation).is_some() {
        // They chose this one last, or it is the same. A process that has yet
        // to get it is given it.
        return Ok(());
    }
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
/// mode [it goes on in](mode_to_keep), or what a project that is off leaves of
/// it. The next daemon opens it again without naming one.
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
            && modes.kept(&conversation).is_none()
        {
            let mode = super::super::chat::mode_within_limits(host, session, &session.launch, mode);
            modes.note(&conversation, Some(&mode));
            noted = true;
        }
    }
    if noted && let Err(error) = owed_modes::save(host) {
        tracing::warn!(%error, "cannot save the permission modes of chats whose provider ended");
    }
}

/// Owes each conversation of a service that an update killed the permission
/// mode it `had` there. Nothing opened any of them yet.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(in crate::host) fn owe_modes_had(
    host: &SharedHost,
    had: &[crate::update::EndedMode],
) -> Result<(), String> {
    let modes = host.services().owed_modes();
    let mut known = Vec::new();
    for ended in had.iter().filter(|ended| changes_modes(ended.provider)) {
        let unnamed = ended.chat.to_string();
        let conversation = ended.conversation.as_ref().unwrap_or(&unnamed);
        let Some(held) = modes.hold(conversation, CONFIRM) else {
            tracing::warn!(chat = %ended.chat, "a chat may not have the permission mode it had before the update");
            continue;
        };
        // One that is kept already can be from before that, or a choice that was
        // still on its way to its process. Of the two, what allows less counts.
        let kept = modes.kept(conversation).or_else(|| modes.kept(&unnamed));
        let counts = kept.is_none_or(|kept| {
            let kept = PermissionPreview::Known(Some(kept));
            allows_less(ended.provider, &ended.mode, &kept)
        });
        if !ended.as_launched && counts {
            modes.note(&unnamed, None);
            held.owe(Some(&ended.mode));
        }
        // What its provider's record names from before that is older.
        if let Some(until) = ended.known_until {
            modes.knows(conversation, until);
        }
        known.push(ended.chat);
    }
    if known.is_empty() {
        return Ok(());
    }
    owed_modes::save(host)?;
    for chat in known {
        settle_earlier_mode(host, chat);
    }
    Ok(())
}

/// The computer ends this daemon and the agents with it, as when it shuts
/// down. Their runs go on once a daemon serves again.
pub(in crate::host) fn cut_off_at_exit(host: &SharedHost) {
    // An agent that this daemon never took up goes on in its helper.
    let left = host.lifecycle().taking_up().still_left(host);
    let left = left
        .into_iter()
        .map(|(_, id)| id.to_string())
        .collect::<BTreeSet<_>>();
    let stays = |session: &str| left.contains(session);
    match with_registry(host, |registry| registry.cut_off_agent_runs(now(), stays)) {
        Ok(0) => {}
        Ok(runs) => tracing::info!(runs, "agents at work go on when cagents next runs"),
        Err(error) => {
            tracing::warn!(%error, "agents at work will not go on by themselves");
        }
    }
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
        let on = format!("{}{to}.", chat::CONTINUED_ON);
        let from = self.from.as_deref().unwrap_or("The last one");
        if self.archived {
            return format!("{on} {from} was archived.");
        }
        match self.left {
            Cause::Usage => {}
            Cause::SignIn => return format!("{on} {from} is signed out."),
            Cause::Start => return format!("{on} {from} could not start."),
            Cause::Capacity => {
                return format!("{on} {from} had no capacity for the model.");
            }
            Cause::Connection => {
                return format!("{on} {from} lost its connection.");
            }
        }
        let Some(back) = self.back_ms.and_then(timestamp_ms) else {
            return format!("{on} {from} is out.");
        };
        match calendar.until(back) {
            Some(until) => format!("{on} {from} is out until {until}."),
            None => format!("{on} {from} was out."),
        }
    }
}

#[cfg(test)]
type BeforeCarriedSubmitHook = Box<
    dyn FnMut(&chat::Session, &chat::QueuedMessage, bool) -> Option<Result<(), runtime::Rejection>>
        + Send,
>;

#[cfg(test)]
static BEFORE_CARRIED_SUBMIT: Mutex<Option<BeforeCarriedSubmitHook>> = Mutex::new(None);

#[cfg(test)]
fn before_carried_submit(
    started: &chat::Session,
    message: &chat::QueuedMessage,
    sent_any: bool,
) -> Option<Result<(), runtime::Rejection>> {
    let mut guard = BEFORE_CARRIED_SUBMIT
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    guard
        .as_mut()
        .and_then(|hook| hook(started, message, sent_any))
}

#[cfg(test)]
type AfterCarriedSubmitHook = Box<dyn FnMut(&chat::Session, bool) -> bool + Send>;

#[cfg(test)]
static AFTER_CARRIED_SUBMIT: Mutex<Option<AfterCarriedSubmitHook>> = Mutex::new(None);

#[cfg(test)]
fn after_carried_submit(started: &chat::Session, sent_any: bool) -> bool {
    let mut guard = AFTER_CARRIED_SUBMIT
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    guard.as_mut().is_some_and(|hook| hook(started, sent_any))
}

#[cfg(test)]
#[path = "continuation_tests.rs"]
mod tests;
