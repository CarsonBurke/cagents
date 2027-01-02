//! What each chat left unfinished when it stopped, from what the daemon saw
//! of it: whether it was working, which commands it was running, and whether
//! anyone asked for its end. See [`crate::chat::unfinished`].
//!
//! A chat at work is remembered on disk, so a daemon that finds it there
//! without its provider knows the work was cut off. Whatever ends a chat on
//! someone's word forgets it first: Stop, closing it, and an exit of the
//! daemon the person confirmed. An exit nobody confirmed, by a signal as
//! much as by a power cut, leaves it.
//!
//! Closing a run clears what it was doing step by step, and the daemon may
//! read any of those steps. So once a provider is on its way out, what it was
//! doing is what its own actor recorded before the first of them
//! ([`Snapshot::worked_at_exit`](crate::chat::Snapshot::worked_at_exit)), and
//! what the chat reports from there on changes nothing here.
//!
//! A turn that failed usually leaves its provider running, so that is noted
//! beside what the chat does rather than in place of it, until its next turn
//! starts, the person settles it, or the provider's end leaves something
//! worse to say.
//!
//! That a chat was interrupted is remembered too, until whoever did so writes
//! to it again, so that cagents sets none to work by itself that was told to
//! stop. A turn anything else starts there changes nothing about that. An
//! update that suspends one is no such interruption.
//!
//! What people say is on disk before anything is done or answered on it: a
//! Stop, a close, that they settled something, or wrote to a chat they had
//! stopped. Whoever carries it out waits for that with [`Handle::keep`]. What
//! chats report by themselves is written [soon after](GATHER), and nothing
//! waits for it. If the daemon is killed in between, the next asks the helpers
//! that outlived it what their chats do and what was said last. They don't say
//! whether the last turn failed, so that can be missing, or stand for a turn
//! longer.
//!
//! # Lock order
//!
//! The record's mutex is a leaf: it is taken under `HostMutex<HostState>` or
//! a `ChatStream`, or a registry, and holds neither those nor a watcher.
//! SQLite is the writer thread's alone.

mod latest;
mod picked;
mod store;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use crate::{
    agent::{ActivityState, Provider, standing::Failure},
    agent_execution::Origin,
    chat::{
        Session,
        runtime::Rejection,
        unfinished::{
            CONSOLE_DISCONNECTED, CRASHED, CUT_OFF, Chat, FAILED, Fact, Reply, Request, Seen,
            still_running,
        },
    },
    daemon::holder_registry::Kind,
    model::TerminalId,
};

use super::{
    model::CutRun,
    state::{HostLock, HostState, SharedHost},
};
pub(super) use picked::Pick;

/// Who told a chat to stop, or gave it something to do. What the person says
/// counts for more than what the agent that started the chat's does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Who {
    /// The agent that started the chat's, or another with Full approvals.
    Owner,
    Person,
}

/// How many times this daemon was told to stop a chat. Read before a message
/// is handed on, it tells which Stops came before the message.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Stops(u64);

/// A Stop that stands.
#[derive(Debug, Clone, Copy)]
struct Halt {
    who: Who,
    /// Which Stop it was. One from before this daemon is older than any.
    stop: Stops,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Left {
    CutOff,
    Crashed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Underway {
        /// The agent or one of its subagents is at work, or it waits for an
        /// answer in the middle of it.
        working: bool,
        /// Someone asked that work to stop, so its end is no loss.
        stopping: bool,
    },
    Left(Left),
}

/// What a chat was doing when its provider ended, by the provider's actor.
#[derive(Debug)]
pub(super) struct AtExit {
    working: bool,
    commands: Vec<String>,
}

impl AtExit {
    /// `None` from a helper that lacks it, or that is gone without a word:
    /// then what the daemon last heard stands.
    pub(super) fn of(chat: &crate::chat::runtime::Handle) -> Option<Self> {
        Some(Self {
            working: chat.worked_at_exit()?,
            commands: chat.background_commands(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    provider: Provider,
    conversation: Option<String>,
    state: State,
    /// The last turn failed and no other has started, in a chat that is
    /// [`State::Underway`].
    failed: bool,
    /// The person settled what the chat had left and no turn has started
    /// since, in a chat that is [`State::Underway`] and not `failed`.
    settled: bool,
    /// Those running, or that were when the chat stopped.
    commands: Vec<String>,
    /// When the turn failed, for one that did.
    changed_at: u64,
}

impl Entry {
    /// Whether the chat's end now would lose something.
    fn has_work(&self) -> bool {
        match self.state {
            State::Underway { working, stopping } => {
                working && !stopping || !self.commands.is_empty()
            }
            State::Left(_) => false,
        }
    }

    fn remembered(&self) -> bool {
        self.has_work() || self.left_something() || self.settled
    }

    /// Whether there is a [`Self::fact`] to show.
    fn left_something(&self) -> bool {
        self.failed || matches!(self.state, State::Left(_))
    }

    /// What a chat that stopped lost, in a line, for a listing of stopped ones.
    fn lost(&self) -> Option<String> {
        let State::Left(left) = self.state else {
            return None;
        };
        let how = match left {
            Left::CutOff => "cut off",
            Left::Crashed => "crashed",
        };
        Some(match still_running(&self.commands) {
            Some(commands) => format!("{how}; {commands}"),
            None => format!("{how} while it was working"),
        })
    }

    /// What to show of the chat, on a computer that started at `booted_at`.
    fn fact(&self, booted_at: Option<u64>) -> Option<Fact> {
        let (kind, words, detail) = match self.state {
            State::Left(Left::CutOff) => (CUT_OFF, "cut off", still_running(&self.commands)),
            State::Left(Left::Crashed) => (CRASHED, "crashed", still_running(&self.commands)),
            // Its commands are running, not lost.
            State::Underway { .. } if self.failed => (FAILED, "failed", None),
            State::Underway { .. } => return None,
        };
        Some(Fact {
            kind: kind.into(),
            words: words.into(),
            unfinished: true,
            at_ms: Some(self.changed_at),
            restarted_at_ms: booted_at
                .filter(|at| matches!(self.state, State::Left(_)) && self.changed_at < *at),
            detail,
            pull_request: None,
        })
    }
}

/// The chats, apart from how they are stored and announced. Every change
/// says whether what a person is shown changed.
#[derive(Debug, Default)]
struct Record {
    entries: BTreeMap<TerminalId, Entry>,
    /// Entries to write.
    unwritten: BTreeSet<TerminalId>,
    /// The turn each chat was in when last asked to stop. How it ended can
    /// be told after the chat came to rest, and then it was no failure.
    stopped: BTreeMap<TerminalId, u64>,
    /// Chats whose reattached stopped turn has not reported its initial
    /// activity yet, so the first `Working` observation inherits `stopping`.
    reattaching_stopped: BTreeSet<TerminalId>,
    /// Chats whose place in `stopped` is to be written.
    unwritten_stopped: BTreeSet<TerminalId>,
    /// Chats that were interrupted, and by whom, who has not written to them
    /// since. Unlike the rest this outlives the daemon however the chat came
    /// to rest, and even the chat's leaving the list: until they write,
    /// nothing may set it to work by itself.
    halted: BTreeMap<TerminalId, Halt>,
    stops: Stops,
    /// Chats that are being closed on someone's word. On disk they do nothing
    /// any more, so a daemon lost before they are gone cut nothing off.
    closing: BTreeSet<TerminalId>,
    /// Chats whose place in `halted` is to be written.
    unwritten_halts: BTreeSet<TerminalId>,
    /// When this computer started, by the wall clock. Read once: read again
    /// it would differ a little, and so would what the windows are told.
    booted_at: Option<u64>,
    /// The daemon is on its way out: what happens to a chat from here on is
    /// its doing, and what was at work stays remembered.
    exiting: bool,
}

impl Record {
    /// Keeps the time of the last change where `entry` changes nothing.
    fn put(&mut self, id: TerminalId, entry: Entry) {
        let same = self.entries.get(&id).is_some_and(|before| {
            *before
                == Entry {
                    changed_at: before.changed_at,
                    ..entry.clone()
                }
        });
        if !same {
            self.entries.insert(id, entry);
            self.unwritten.insert(id);
        }
    }

    fn forget(&mut self, id: TerminalId) {
        if self.entries.remove(&id).is_some() {
            self.unwritten.insert(id);
        }
    }

    /// The chat does nothing any more, and lost nothing by it. That its last
    /// turn failed stands, and so does that the person settled it.
    fn rest(&mut self, id: TerminalId) {
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        let State::Underway { working, stopping } = &mut entry.state else {
            return;
        };
        if !(entry.failed || entry.settled) {
            self.forget(id);
        } else if *working || !entry.commands.is_empty() {
            (*working, *stopping) = (false, false);
            entry.commands.clear();
            self.unwritten.insert(id);
        }
    }

    /// Whether the chat works, or waits for commands it runs in the
    /// background.
    fn at_work(&self, id: TerminalId) -> bool {
        self.entries
            .get(&id)
            .is_some_and(|entry| match entry.state {
                State::Underway { working, .. } => working || !entry.commands.is_empty(),
                State::Left(_) => false,
            })
    }

    /// The provider named the chat's conversation, which a new one is only
    /// once it runs. What a chat left belongs to the conversation it was in,
    /// so that is filled in and never changed.
    fn named(&mut self, id: TerminalId, conversation: Option<String>) -> bool {
        let Some(entry) = self.entries.get_mut(&id) else {
            return false;
        };
        let left = entry.left_something();
        if conversation.is_none()
            || entry.conversation == conversation
            || left && entry.conversation.is_some()
        {
            return false;
        }
        entry.conversation = conversation;
        self.unwritten.insert(id);
        left
    }

    /// Records whether `session` works and what it runs, where either is
    /// given. New work takes up whatever the conversation had left, except that
    /// a turn that failed in this chat is for [`Self::turn_started`]: what the
    /// turn had started, such as a subagent, can go on working after it.
    fn observe(
        &mut self,
        session: &Session,
        working: Option<bool>,
        commands: Option<Vec<String>>,
        now: u64,
    ) -> bool {
        if self.exiting {
            return false;
        }
        let id = session.id;
        let starts = working == Some(true);
        let reattached_stopping =
            working.is_some() && self.reattaching_stopped.remove(&id) && starts;
        let before = self
            .entries
            .get(&id)
            .filter(|entry| matches!(entry.state, State::Underway { .. }));
        let (was_working, was_stopping) = match before.map(|entry| entry.state) {
            Some(State::Underway { working, stopping }) => (working, stopping),
            _ => (false, false),
        };
        let failed = before.is_some_and(|entry| entry.failed);
        let settled = before.is_some_and(|entry| entry.settled);
        let working = working.unwrap_or(was_working);
        let entry = Entry {
            provider: session.launch.provider,
            conversation: session
                .launch
                .session_id
                .clone()
                .or_else(|| before?.conversation.clone()),
            state: State::Underway {
                working,
                stopping: working && (was_stopping || reattached_stopping),
            },
            failed,
            settled,
            commands: commands
                .or_else(|| Some(before?.commands.clone()))
                .unwrap_or_default(),
            changed_at: before
                .filter(|_| failed || settled && !starts)
                .map_or(now, |entry| entry.changed_at),
        };
        if !working && entry.commands.is_empty() {
            // At rest, which settles nothing it had left.
            self.rest(id);
            return false;
        }
        let taken_up: Vec<_> = self
            .entries
            .iter()
            .filter(|(other, left)| {
                if **other == id {
                    return matches!(left.state, State::Left(_));
                }
                starts
                    && left.left_something()
                    && entry.conversation.is_some()
                    && left.provider == entry.provider
                    && left.conversation == entry.conversation
            })
            .map(|(other, _)| *other)
            .collect();
        for other in &taken_up {
            self.forget(*other);
        }
        self.put(id, entry);
        !taken_up.is_empty()
    }

    /// See [`Handle::lost`]. Matched as [`Self::observe`] takes it up.
    fn lost(&self, session: &Session) -> Option<String> {
        if let Some(entry) = self.entries.get(&session.id) {
            return entry.lost();
        }
        let conversation = session.launch.session_id.as_ref()?;
        self.entries
            .values()
            .filter(|entry| {
                entry.provider == session.launch.provider
                    && entry.conversation.as_ref() == Some(conversation)
            })
            .max_by_key(|entry| entry.changed_at)
            .and_then(Entry::lost)
    }

    /// The chat's last turn failed, by its provider's account.
    fn failed(&mut self, session: &Session, now: u64) -> bool {
        let id = session.id;
        if self.exiting || self.stopped.contains_key(&id) {
            return false;
        }
        let entry = self.entries.entry(id).or_insert_with(|| Entry {
            provider: session.launch.provider,
            conversation: session.launch.session_id.clone(),
            state: State::Underway {
                working: false,
                stopping: false,
            },
            failed: false,
            settled: false,
            commands: Vec::new(),
            changed_at: now,
        });
        // One that crashed or was cut off says so already.
        if entry.left_something() {
            return false;
        }
        entry.failed = true;
        entry.settled = false;
        entry.changed_at = now;
        self.unwritten.insert(id);
        true
    }

    /// The chat started `turn`, which takes up one that failed or was
    /// settled. A daemon on its way out hears of it too, or the next would
    /// show the failure.
    fn turn_started(&mut self, id: TerminalId, turn: u64, now: u64) -> bool {
        // It can be told after the person has stopped that same turn.
        if self.stopped.get(&id).is_none_or(|stopped| *stopped < turn) {
            self.not_stopping(id);
        }
        self.take_up_failure(id, now)
    }

    fn take_up_failure(&mut self, id: TerminalId, now: u64) -> bool {
        let Some(entry) = self
            .entries
            .get_mut(&id)
            .filter(|entry| entry.failed || entry.settled)
        else {
            return false;
        };
        (entry.failed, entry.settled) = (false, false);
        // From here on it is this turn that could be lost.
        entry.changed_at = now;
        let at_rest = !entry.has_work();
        self.unwritten.insert(id);
        if at_rest {
            self.forget(id);
        }
        true
    }

    /// `who` interrupted the chat.
    fn halt(&mut self, id: TerminalId, who: Who) {
        self.stops.0 += 1;
        let stop = self.stops;
        let stood = self.halted.get(&id).map(|halt| halt.who);
        let who = stood.map_or(who, |stood| stood.max(who));
        self.halted.insert(id, Halt { who, stop });
        if stood != Some(who) {
            self.unwritten_halts.insert(id);
        }
    }

    /// `who` gave the chat something to do, after the Stops of `before`. Says
    /// whether that lifted one.
    fn not_halted(&mut self, id: TerminalId, who: Who, before: Stops) -> bool {
        let is_over = |halt: &Halt| halt.who <= who && halt.stop <= before;
        let lifted = self.halted.get(&id).is_some_and(is_over);
        if lifted {
            self.halted.remove(&id);
            self.unwritten_halts.insert(id);
        }
        lifted
    }

    /// Someone has the chat closed, or `closing` it failed and it goes on.
    fn set_closing(&mut self, id: TerminalId, closing: bool) {
        let changed = if closing {
            !self.exiting && self.closing.insert(id)
        } else {
            self.closing.remove(&id)
        };
        if changed && self.entries.get(&id).is_some_and(Entry::has_work) {
            self.unwritten.insert(id);
        }
    }

    /// What the next daemon is to find of the chat, if anything.
    fn on_disk(&self, id: TerminalId) -> Option<Entry> {
        let mut entry = self.entries.get(&id)?.clone();
        if self.closing.contains(&id)
            && let State::Underway { working, stopping } = &mut entry.state
        {
            (*working, *stopping) = (false, false);
            entry.commands.clear();
        }
        entry.remembered().then_some(entry)
    }

    /// Someone asked the chat to stop what it is doing, in `turn`. Says
    /// whether that is news.
    fn stop(&mut self, id: TerminalId, turn: u64) -> bool {
        let news = self.set_stopping(id, true);
        if news {
            self.set_stopped_turn(id, turn);
        }
        news
    }

    fn set_stopped_turn(&mut self, id: TerminalId, turn: u64) {
        if self.stopped.insert(id, turn) != Some(turn) {
            self.unwritten_stopped.insert(id);
        }
    }

    fn clear_stopped(&mut self, id: TerminalId) {
        self.reattaching_stopped.remove(&id);
        if self.stopped.remove(&id).is_some() {
            self.unwritten_stopped.insert(id);
        }
    }

    /// What the chat does now is no part of what was asked to stop.
    fn not_stopping(&mut self, id: TerminalId) {
        self.clear_stopped(id);
        self.set_stopping(id, false);
    }

    fn set_stopping(&mut self, id: TerminalId, stop: bool) -> bool {
        if !self.exiting
            && let Some(entry) = self.entries.get_mut(&id)
            && let State::Underway { working, stopping } = &mut entry.state
            && *stopping != (*working && stop)
        {
            *stopping = *working && stop;
            self.unwritten.insert(id);
            return true;
        }
        false
    }

    /// The chat's provider is gone. `asked` when that is what someone or
    /// something in cagents set out to do.
    fn ended(&mut self, id: TerminalId, asked: bool, at_exit: Option<AtExit>, now: u64) -> bool {
        if self.exiting {
            return false;
        }
        let Some(entry) = self.entries.get_mut(&id) else {
            return false;
        };
        let State::Underway { working, stopping } = &mut entry.state else {
            return false;
        };
        if let Some(at_exit) = at_exit {
            *working = at_exit.working;
            entry.commands = at_exit.commands;
        }
        let crashed = *working && !*stopping;
        if asked || !entry.has_work() {
            self.rest(id);
            return false;
        }
        (entry.failed, entry.settled) = (false, false);
        entry.state = State::Left(if crashed { Left::Crashed } else { Left::CutOff });
        entry.changed_at = now;
        self.unwritten.insert(id);
        true
    }

    /// The chat left the daemon's list. What it had left stays.
    fn removed(&mut self, id: TerminalId) {
        self.closing.remove(&id);
        if !self.exiting {
            self.clear_stopped(id);
            self.rest(id);
        }
    }

    /// The person confirmed that the daemon and everything it runs may stop.
    fn exit_confirmed(&mut self) {
        if !std::mem::replace(&mut self.exiting, true) {
            let ids: Vec<_> = self.entries.keys().copied().collect();
            for id in ids {
                self.rest(id);
            }
        }
    }

    /// Settles what an earlier daemon left at work: `hosted` survived it, and
    /// `keep_stopped` still has a surviving or ending provider that may yet
    /// report on its stopped turn.
    fn restored(
        &mut self,
        hosted: impl Fn(TerminalId) -> bool,
        keep_stopped: impl Fn(TerminalId) -> bool,
    ) {
        for (id, entry) in &mut self.entries {
            // One whose turn had failed, or that was settled, lost only what
            // it left running.
            if matches!(entry.state, State::Underway { .. })
                && (!(entry.failed || entry.settled) || entry.has_work())
                && !hosted(*id)
            {
                (entry.failed, entry.settled) = (false, false);
                // Its time stays that of the last change before the end.
                entry.state = State::Left(Left::CutOff);
                self.unwritten.insert(*id);
            }
        }
        let stale: Vec<_> = self
            .stopped
            .keys()
            .copied()
            .filter(|id| !keep_stopped(*id))
            .collect();
        for id in stale {
            self.clear_stopped(id);
        }
    }

    /// Settles the chats whose fact is still the one the person saw.
    fn settle_seen(&mut self, seen: &[Seen]) -> bool {
        let ids: Vec<_> = seen
            .iter()
            .filter(|seen| {
                self.entries
                    .get(&seen.session)
                    .and_then(|entry| entry.fact(self.booted_at))
                    .is_some_and(|fact| (&fact.kind, fact.at_ms) == (&seen.kind, seen.at_ms))
            })
            .map(|seen| seen.session)
            .collect();
        self.settle(&ids)
    }

    /// The provider had completed the turn the conversation of `session` was
    /// cut off in, perhaps in an earlier session, as [`Self::lost`] finds it.
    /// A command it left running is still lost, and still said.
    fn completed(&mut self, session: &Session) -> bool {
        let conversation = session.launch.session_id.as_ref();
        let ids: Vec<_> = self
            .entries
            .iter()
            .filter(|(id, entry)| {
                let same = **id == session.id
                    || conversation.is_some()
                        && entry.provider == session.launch.provider
                        && entry.conversation.as_ref() == conversation;
                same && matches!(entry.state, State::Left(_)) && entry.commands.is_empty()
            })
            .map(|(&id, _)| id)
            .collect();
        self.settle(&ids)
    }

    fn settle(&mut self, ids: &[TerminalId]) -> bool {
        let mut shown = false;
        for id in ids {
            let Some(entry) = self.entries.get_mut(id) else {
                continue;
            };
            if !entry.left_something() {
                continue;
            }
            shown = true;
            if matches!(entry.state, State::Left(_)) {
                entry.state = State::Underway {
                    working: false,
                    stopping: false,
                };
                entry.commands.clear();
            }
            (entry.failed, entry.settled) = (false, true);
            self.unwritten.insert(*id);
        }
        shown
    }
}

#[derive(Default)]
struct Shared {
    inner: Mutex<Inner>,
    changed: Condvar,
    /// The writer is done with a batch.
    written: Condvar,
}

#[derive(Default)]
struct Inner {
    record: Record,
    latest: latest::Exchanges,
    modes: picked::Modes,
    /// Something changed since the writer last looked.
    pending: bool,
    /// Some of it is someone's word or is waited for, so the writer doesn't
    /// wait for more.
    at_once: bool,
    /// The daemon leaves for another, and the writer no longer waits for more.
    leaving: bool,
    /// How many batches of changes the writer took, and how many of them it
    /// wrote or failed to.
    taken: u64,
    tried: u64,
    closed: bool,
    /// A chat last read as left unfinished has a coordinator, whose own work
    /// decides whether it shows.
    delegated: bool,
    /// The chats last found to go on by themselves; see
    /// [`Handle::going_on`].
    going_on: BTreeSet<TerminalId>,
    /// Those of them last found to wait for it still.
    waiting: BTreeSet<TerminalId>,
}

/// What the record adds to what a chat reports of itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Known {
    /// How it went wrong, unless it goes on by itself.
    pub(super) failure: Option<Failure>,
    /// The turn it was in when last asked to stop.
    pub(super) stopped: Option<u64>,
}

#[derive(Clone)]
pub(super) struct Handle(Arc<Shared>);

/// How long after a write that failed, such as on a full disk, the record is
/// written again when nothing changes: chats at rest may change nothing for
/// hours, and what they were doing would be lost with the daemon.
const WRITE_AGAIN: Duration = if cfg!(test) {
    Duration::from_millis(20)
} else {
    Duration::from_secs(10)
};

/// How long the writer waits for more after a change that nobody waits for. A
/// chat that takes up its work says so in several, one right after the other,
/// and again once it is done, and a write costs the disk far more than what is
/// in it. A power cut takes the last half second of a conversation anyway; see
/// [`transcript_flush`](super::chat::transcript_flush).
const GATHER: Duration = Duration::from_millis(500);

/// How long someone's word waits to be on disk before it is acted on anyway: a
/// Stop has to work on a disk that hangs, too.
const KEEP_WAIT: Duration = Duration::from_secs(2);

/// Writes the record until dropped, which waits for the last change.
pub(super) struct Writer {
    handle: Handle,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.handle.lock().closed = true;
        self.handle.0.changed.notify_one();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn now() -> u64 {
    crate::chat::now_ms().unwrap_or_default()
}

fn booted_at() -> Option<u64> {
    let up = crate::process::clock::since_boot().ok()?;
    crate::chat::now_ms()?.checked_sub(u64::try_from(up.as_millis()).ok()?)
}

pub(super) const FILE_NAME: &str = "chats.sqlite3";

/// Opens the copy at `path` and reads what a start does.
pub(super) fn try_out(path: &Path) -> Result<(), String> {
    let mut store = store::Store::open(path)?;
    store.load(now())?;
    store.load_halted()?;
    store.load_stopped()?;
    store.load_latest(now())?;
    store.load_picks()?;
    Ok(())
}

/// Writes to the copy at `path` as the record's writer does.
pub(super) fn try_writing(path: &Path) -> Result<(), String> {
    let mut store = store::Store::open(path)?;
    let sessions = [TerminalId::new(), TerminalId::new()];
    let now = now();
    for (working, who) in [(true, Who::Person), (false, Who::Owner)] {
        let entry = Entry {
            provider: Provider::Claude,
            conversation: None,
            state: State::Underway {
                working,
                stopping: false,
            },
            failed: false,
            settled: !working,
            commands: Vec::new(),
            changed_at: now,
        };
        let latest = crate::chat::latest::Latest {
            finished_at: (!working).then_some(now),
            ..Default::default()
        };
        let pick = Pick::saved(Some("plan".into()), working.then(|| "default".into()));
        store.write(
            &sessions.map(|session| (session, Some(entry.clone()))),
            &sessions.map(|session| (session, Some(who))),
            &sessions.map(|session| (session, Some(1))),
            &sessions.map(|session| (session, Some(latest.clone()))),
            &sessions.map(|session| (session.to_string(), Some(pick.clone()))),
            now,
        )?;
        let (entries, halted, stopped) = (
            store.load(now)?,
            store.load_halted()?,
            store.load_stopped()?,
        );
        let latests: BTreeMap<_, _> = store.load_latest(now)?.into_iter().collect();
        let picks = store.load_picks()?;
        if sessions.iter().any(|session| {
            entries.get(session) != Some(&entry)
                || halted.get(session) != Some(&who)
                || stopped.get(session) != Some(&1)
                || latests.get(session) != Some(&latest)
                || picks.get(&session.to_string()).map(Pick::to_save) != Some(pick.to_save())
        }) {
            return Err("a chat isn't kept as it was saved".into());
        }
    }
    store.write(
        &sessions.map(|session| (session, None)),
        &sessions.map(|session| (session, None)),
        &sessions.map(|session| (session, None)),
        &sessions.map(|session| (session, None)),
        &sessions.map(|session| (session.to_string(), None)),
        now,
    )
}

impl Handle {
    pub(super) fn open() -> Result<(Self, Writer), String> {
        let dirs = crate::instance::project_dirs().ok_or("The data directory is unavailable")?;
        Self::at(&dirs.data_dir().join(FILE_NAME))
    }

    pub(super) fn at(path: &Path) -> Result<(Self, Writer), String> {
        Self::gathering(path, GATHER)
    }

    fn gathering(path: &Path, gather: Duration) -> Result<(Self, Writer), String> {
        let (store, entries, halted, stopped, latest, picks) = super::damaged::open_or_repair(
            path,
            |_, _| Ok(()),
            |path| {
                let mut store = store::Store::open(path)?;
                let entries = store.load(now())?;
                let halted = store.load_halted()?;
                let stopped = store.load_stopped()?;
                let latest = store.load_latest(now())?;
                let picks = store.load_picks()?;
                Ok::<_, String>((store, entries, halted, stopped, latest, picks))
            },
        )?;
        let halted = halted
            .into_iter()
            .map(|(id, who)| {
                let stop = Stops::default();
                (id, Halt { who, stop })
            })
            .collect();
        let latest = latest::Exchanges::restored(latest);
        let modes = picked::Modes::restored(picks);
        let handle = Self(Arc::new(Shared {
            inner: Mutex::new(Inner {
                record: Record {
                    entries,
                    halted,
                    stopped,
                    booted_at: booted_at(),
                    ..Record::default()
                },
                latest,
                modes,
                ..Inner::default()
            }),
            changed: Condvar::new(),
            written: Condvar::new(),
        }));
        let writes = handle.clone();
        let thread = std::thread::Builder::new()
            .name("chat-record".into())
            .spawn(move || writes.write_loop(store, gather))
            .map_err(|error| error.to_string())?;
        Ok((
            handle.clone(),
            Writer {
                handle,
                thread: Some(thread),
            },
        ))
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What is on record of each chat, all read at one moment.
    pub(super) fn known(&self) -> BTreeMap<TerminalId, Known> {
        let inner = self.lock();
        let mut known: BTreeMap<TerminalId, Known> = BTreeMap::new();
        for (id, entry) in &inner.record.entries {
            if !inner.going_on.contains(id)
                && let Some(failure) = entry
                    .fact(inner.record.booted_at)
                    .as_ref()
                    .and_then(Failure::of)
            {
                known.entry(*id).or_default().failure = Some(failure);
            }
        }
        for (id, turn) in &inner.record.stopped {
            known.entry(*id).or_default().stopped = Some(*turn);
        }
        known
    }

    fn write_loop(&self, mut store: store::Store, gather: Duration) {
        // The next start does it if this one can't.
        if let Err(error) = store.forget_old(now()) {
            tracing::warn!(%error, "could not forget what old chats were doing");
        }
        // The last write failed, and what it held is still to be written.
        let mut failing = false;
        loop {
            let (changes, halts, stopped, latest, picks, closed) = {
                let idle = |inner: &mut Inner| !inner.pending && !inner.closed;
                let changed = &self.0.changed;
                let inner = if failing {
                    changed
                        .wait_timeout_while(self.lock(), WRITE_AGAIN, idle)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                } else {
                    changed
                        .wait_while(self.lock(), idle)
                        .unwrap_or_else(PoisonError::into_inner)
                };
                let mut inner = changed
                    .wait_timeout_while(inner, gather, |inner| {
                        inner.pending && !inner.at_once && !inner.leaving && !inner.closed
                    })
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
                (inner.pending, inner.at_once) = (false, false);
                inner.taken += 1;
                let record = &mut inner.record;
                let changes: Vec<_> = std::mem::take(&mut record.unwritten)
                    .into_iter()
                    .map(|id| (id, record.on_disk(id)))
                    .collect();
                let halts: Vec<_> = std::mem::take(&mut record.unwritten_halts)
                    .into_iter()
                    .map(|id| (id, record.halted.get(&id).map(|halt| halt.who)))
                    .collect();
                let stopped: Vec<_> = std::mem::take(&mut record.unwritten_stopped)
                    .into_iter()
                    .map(|id| (id, record.stopped.get(&id).copied()))
                    .collect();
                let latest = inner.latest.take_unwritten();
                let picks = inner.modes.take_unwritten();
                (changes, halts, stopped, latest, picks, inner.closed)
            };
            let written = if changes.is_empty()
                && halts.is_empty()
                && stopped.is_empty()
                && latest.is_empty()
                && picks.is_empty()
            {
                Ok(())
            } else {
                store.write(&changes, &halts, &stopped, &latest, &picks, now())
            };
            let failed_before = std::mem::replace(&mut failing, written.is_err());
            let mut inner = self.lock();
            inner.tried = inner.taken;
            if let Err(error) = written {
                if !failed_before {
                    tracing::warn!(%error, "could not remember what chats are doing");
                }
                // Tried again with the next change, or after WRITE_AGAIN.
                inner
                    .record
                    .unwritten
                    .extend(changes.into_iter().map(|(id, _)| id));
                inner
                    .record
                    .unwritten_halts
                    .extend(halts.into_iter().map(|(id, _)| id));
                inner
                    .record
                    .unwritten_stopped
                    .extend(stopped.into_iter().map(|(id, _)| id));
                inner
                    .latest
                    .write_again(latest.into_iter().map(|(id, _)| id));
                let picks = picks.into_iter().map(|(conversation, _)| conversation);
                inner.modes.write_again(picks);
            }
            drop(inner);
            self.0.written.notify_all();
            if closed {
                return;
            }
        }
    }

    /// From now on every change is written at once, and so is what was
    /// gathered: the daemon ends soon, and may have no time to wait for it.
    pub(super) fn stop_gathering(&self) {
        self.lock().leaving = true;
        self.0.changed.notify_one();
    }

    /// Returns once what changed so far is on disk, or couldn't be written. The
    /// writer takes all there is at once, so however many wait, each waits for
    /// two writes at most. The caller doesn't hold the host.
    pub(super) fn keep(&self) {
        if !self.written_by(Instant::now() + KEEP_WAIT) {
            tracing::warn!("what someone said of a chat is not on disk yet");
        }
    }

    /// [`Self::keep`], but only until `deadline`. Whether it was in time.
    pub(super) fn written_by(&self, deadline: Instant) -> bool {
        let mut inner = self.lock();
        let batch = inner.taken + u64::from(inner.pending);
        if inner.pending {
            inner.at_once = true;
            self.0.changed.notify_one();
        }
        !self
            .0
            .written
            .wait_timeout_while(
                inner,
                deadline.saturating_duration_since(Instant::now()),
                |inner| inner.tried < batch && !inner.closed,
            )
            .unwrap_or_else(PoisonError::into_inner)
            .1
            .timed_out()
    }

    fn change<T>(&self, change: impl FnOnce(&mut Record) -> T) -> T {
        let mut inner = self.lock();
        let changed = change(&mut inner.record);
        if !(inner.record.unwritten.is_empty()
            && inner.record.unwritten_halts.is_empty()
            && inner.record.unwritten_stopped.is_empty())
        {
            inner.pending = true;
            drop(inner);
            self.0.changed.notify_one();
        }
        changed
    }

    /// Makes a change to `id`, and says whether what a person is shown may
    /// have changed: by the chat itself, or because it coordinates others.
    fn change_chat(&self, id: TerminalId, change: impl FnOnce(&mut Record) -> bool) -> bool {
        let delegated = self.lock().delegated;
        self.change(|record| {
            let was = record.at_work(id);
            let shown = change(record);
            shown || delegated && was != record.at_work(id)
        })
    }

    #[must_use = "a change is announced to the windows"]
    fn observe(
        &self,
        session: &Session,
        working: Option<bool>,
        commands: Option<Vec<String>>,
    ) -> bool {
        // Once told to exit, the daemon's providers can end before it does.
        if crate::daemon::termination_requested() {
            return false;
        }
        self.change_chat(session.id, |record| {
            record.observe(session, working, commands, now())
        })
    }

    /// Someone asked the chat to stop what it is doing. Says whether that is
    /// news, which [`Self::not_stopping`] takes back if the stop fails.
    pub(super) fn stop(&self, id: TerminalId, turn: u64) -> bool {
        self.change(|record| record.stop(id, turn))
    }

    /// Whether any of `sessions`, those of one conversation, was interrupted,
    /// and whoever did so has given it nothing to do since.
    pub(super) fn is_halted(&self, sessions: &BTreeSet<TerminalId>) -> bool {
        let inner = self.lock();
        sessions
            .iter()
            .any(|id| inner.record.halted.contains_key(id))
    }

    /// What the conversation of `session` lost when it stopped, in a line,
    /// until it works again or the person settles it. A session that reopened
    /// it may be another than the one that stopped.
    pub(super) fn lost(&self, session: &Session) -> Option<String> {
        self.lock().record.lost(session)
    }

    /// As [`Self::lost`], of what session `id` itself lost.
    pub(super) fn lost_in(&self, id: TerminalId) -> Option<String> {
        self.lock().record.entries.get(&id).and_then(Entry::lost)
    }

    /// `who` interrupted the chat.
    fn halt(&self, id: TerminalId, who: Who) {
        self.change(|record| record.halt(id, who));
    }

    /// As [`Self::halt`], written with the change that follows it.
    fn halt_with_next(&self, id: TerminalId, who: Who) {
        self.lock().record.halt(id, who);
    }

    fn stops(&self) -> Stops {
        self.lock().record.stops
    }

    /// `who` gave the conversation of `sessions` something to do, after the
    /// Stops of `before`. Says whether that lifted one.
    fn not_halted(&self, sessions: &BTreeSet<TerminalId>, who: Who, before: Stops) -> bool {
        self.change(|record| {
            let mut lifted = false;
            for &id in sessions {
                lifted |= record.not_halted(id, who, before);
            }
            lifted
        })
    }

    /// The chat's last turn failed.
    #[must_use = "a change is announced to the windows"]
    fn failed(&self, session: &Session) -> bool {
        !crate::daemon::termination_requested()
            && self.change_chat(session.id, |record| record.failed(session, now()))
    }

    /// The chat started a new turn.
    #[must_use = "a change is announced to the windows"]
    pub(super) fn turn_started(&self, id: TerminalId, turn: u64) -> bool {
        self.change_chat(id, |record| record.turn_started(id, turn, now()))
    }

    /// The stop asked of the chat failed.
    pub(super) fn not_stopping(&self, id: TerminalId) {
        self.change(|record| record.not_stopping(id));
    }

    fn exchange(&self, change: impl FnOnce(&mut latest::Exchanges)) {
        let mut inner = self.lock();
        change(&mut inner.latest);
        if inner.latest.has_unwritten() {
            inner.pending = true;
            drop(inner);
            self.0.changed.notify_one();
        }
    }

    /// `id` was asked something, or came to rest. Nothing is announced: a
    /// client that lists agents reads what changed along with their states.
    pub(super) fn latest(&self, id: TerminalId, latest: &crate::chat::latest::Latest) {
        self.exchange(|exchanges| exchanges.observe(id, latest));
    }

    /// The agent in terminal `id` is in `state`, all its screen can tell.
    pub(super) fn terminal(&self, id: TerminalId, state: ActivityState) {
        self.exchange(|exchanges| exchanges.terminal(id, state, now()));
    }

    pub(super) fn latest_since(
        &self,
        request: crate::chat::latest::Request,
    ) -> crate::chat::latest::Reply {
        self.lock().latest.since(request.since)
    }

    /// `sessions` were closed for good, and what each was asked and said goes
    /// with it.
    pub(super) fn closed(&self, sessions: &BTreeSet<TerminalId>) {
        self.exchange(|exchanges| {
            for &id in sessions {
                exchanges.forget(id);
            }
        });
    }

    /// The chat left the daemon's list.
    #[must_use = "a change is announced to the windows"]
    pub(super) fn removed(&self, id: TerminalId) -> bool {
        self.change_chat(id, |record| {
            record.removed(id);
            false
        })
    }

    /// The person confirmed an exit of the daemon, or an update that
    /// replaces it, and with it the end of what its chats are doing.
    pub(super) fn exit_confirmed(&self) {
        self.change(Record::exit_confirmed);
    }

    /// The daemon is on its way out; see [`Record::exiting`].
    pub(super) fn exiting(&self) {
        self.lock().record.exiting = true;
    }

    fn restored(
        &self,
        hosted: impl Fn(TerminalId) -> bool,
        keep_stopped: impl Fn(TerminalId) -> bool,
    ) {
        self.change(|record| record.restored(hosted, keep_stopped));
    }

    /// The chat was at work when a daemon ended that kept no record of it.
    /// [`Self::restored`] settles whether it survived.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn was_at_work(
        &self,
        id: TerminalId,
        provider: Provider,
        conversation: Option<String>,
    ) {
        let entry = Entry {
            provider,
            conversation,
            state: State::Underway {
                working: true,
                stopping: false,
            },
            failed: false,
            settled: false,
            commands: Vec::new(),
            changed_at: now(),
        };
        self.change(|record| {
            // One that did knows better.
            if !record.entries.contains_key(&id) {
                record.put(id, entry);
            }
        });
    }

    /// The chat's provider is gone, and `asked` says whether that was meant.
    #[must_use = "a change is announced to the windows"]
    pub(super) fn ended(&self, id: TerminalId, asked: bool, at_exit: Option<AtExit>) -> bool {
        !crate::daemon::termination_requested()
            && self.change_chat(id, |record| record.ended(id, asked, at_exit, now()))
    }

    /// Every agent whose console is disconnected, then every other chat that
    /// left something unfinished, hosted or not, newest first. A chat another
    /// agent started is left out while that agent is at work: what becomes of
    /// it is still that agent's to say. So is one that was cut off and goes on
    /// by itself, which leaves nobody anything to do.
    ///
    /// `going_on` are the chats of [`Self::going_on`].
    fn chats_beside(&self, host: &SharedHost, going_on: &BTreeSet<TerminalId>) -> Vec<Chat> {
        let inner = self.lock();
        let booted_at = inner.record.booted_at;
        let mut chats: Vec<Chat> = inner
            .record
            .entries
            .iter()
            .filter(|(session, _)| !going_on.contains(session))
            .filter_map(|(&session, entry)| {
                Some(Chat {
                    session,
                    provider: entry.provider,
                    conversation: entry.conversation.clone(),
                    title: None,
                    fact: entry.fact(booted_at)?,
                })
            })
            .collect();
        drop(inner);
        chats.sort_by_key(|chat| std::cmp::Reverse(chat.fact.at_ms));
        let coordinators = coordinators(host, chats.iter().map(|chat| chat.session));
        let mut inner = self.lock();
        inner.delegated = !coordinators.is_empty();
        chats.retain(|chat| {
            coordinators
                .get(&chat.session)
                .is_none_or(|sessions| !sessions.iter().any(|&id| inner.record.at_work(id)))
        });
        drop(inner);
        // That an agent can't be reached matters more than how its last turn
        // ended.
        let mut all = disconnected(host);
        chats.retain(|chat| all.iter().all(|held| held.session != chat.session));
        all.append(&mut chats);
        all
    }

    #[cfg(test)]
    pub(super) fn chats(&self, host: &SharedHost) -> Vec<Chat> {
        self.reply(host).chats
    }

    /// Those of `going_on` that still wait to, each as the chat its agent is in
    /// now, which can be another than the one that was cut off. An agent whose
    /// prompt never reached its provider had no work on record to lose.
    fn waiting(&self, going_on: &[CutRun]) -> Vec<Chat> {
        let inner = self.lock();
        going_on
            .iter()
            .filter(|cut| cut.waits)
            .filter_map(|cut| {
                let session = cut.chat()?;
                let fact = inner
                    .record
                    .entries
                    .get(&cut.session)
                    .filter(|entry| matches!(entry.state, State::Left(_)))
                    .and_then(|entry| entry.fact(inner.record.booted_at))
                    .unwrap_or_else(|| Fact {
                        kind: CUT_OFF.into(),
                        words: "cut off".into(),
                        unfinished: true,
                        at_ms: None,
                        restarted_at_ms: None,
                        detail: None,
                        pull_request: None,
                    });
                Some(Chat {
                    session: session.id,
                    provider: session.launch.provider,
                    conversation: session.launch.session_id.clone(),
                    title: None,
                    fact,
                })
            })
            .collect()
    }

    /// The runs that were cut off and that cagents has go on by themselves, as
    /// the registry has it now. The windows are told where that differs from
    /// what was last found, so a chat that can't go on after all is shown
    /// again. Without a courier nothing would start them, and where they can't
    /// be read none is left out.
    fn going_on(&self, host: &SharedHost) -> Vec<CutRun> {
        let services = host.services();
        let registry = services
            .mailbox()
            .and_then(|_| services.execution_registry());
        let (going_on, changed) = {
            // Held until what it says is kept, so that no reader puts an
            // earlier answer in the place of a later one.
            let registry = registry
                .as_ref()
                .map(|registry| registry.lock().unwrap_or_else(PoisonError::into_inner));
            let going_on = registry
                .as_ref()
                .map_or_else(
                    || Ok(Vec::new()),
                    |registry| registry.cut_off_runs_going_on(),
                )
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "cannot read which agents go on after they were cut off");
                    Vec::new()
                });
            let all = sessions(&going_on);
            let waiting = sessions(going_on.iter().filter(|cut| cut.waits));
            let mut inner = self.lock();
            let changed = (&inner.going_on, &inner.waiting) != (&all, &waiting);
            if changed {
                (inner.going_on, inner.waiting) = (all, waiting);
            }
            (going_on, changed)
        };
        if changed {
            host.watchers().notifications_changed();
            host.watchers().mobile_sessions_changed();
        }
        going_on
    }

    pub(super) fn serve(&self, host: &SharedHost, request: Request) -> Reply {
        if let Request::Settle(sessions) = request
            && self.change(|record| record.settle(&sessions))
        {
            self.keep();
            host.watchers().notifications_changed();
            host.watchers().mobile_sessions_changed();
        }
        self.reply(host)
    }

    /// The turn the conversation of `session` was cut off in turned out to be
    /// complete.
    pub(super) fn completed(&self, host: &SharedHost, session: &Session) {
        if self.change(|record| record.completed(session)) {
            host.watchers().notifications_changed();
            host.watchers().mobile_sessions_changed();
        }
    }

    /// The person stopped what was cut off in `sessions` before it went on,
    /// which is their word on it as marking it as done is.
    pub(super) fn stopped_after_cut(&self, host: &SharedHost, sessions: &[TerminalId]) {
        if self.change(|record| record.settle(sessions)) {
            self.keep();
            host.watchers().notifications_changed();
            host.watchers().mobile_sessions_changed();
        }
    }

    /// The person says the chats they saw stop left nothing to do.
    pub(super) fn settle(&self, host: &SharedHost, seen: &[Seen]) -> Reply {
        if self.change(|record| record.settle_seen(seen)) {
            self.keep();
            host.watchers().notifications_changed();
            host.watchers().mobile_sessions_changed();
        }
        self.reply(host)
    }

    fn reply(&self, host: &SharedHost) -> Reply {
        let going_on = self.going_on(host);
        Reply {
            chats: self.chats_beside(host, &sessions(&going_on)),
            waiting: self.waiting(&going_on),
            waiting_for_newer: going_on
                .iter()
                .filter(|cut| cut.waits && cut.waits_for_newer)
                .filter_map(|cut| Some(cut.chat()?.id))
                .collect(),
            unchecked: Vec::new(),
            settled: self
                .lock()
                .record
                .entries
                .iter()
                .filter(|(_, entry)| entry.settled)
                .map(|(&session, _)| session)
                .collect(),
        }
    }
}

/// The processes `runs` were cut off in.
fn sessions<'a>(runs: impl IntoIterator<Item = &'a CutRun>) -> BTreeSet<TerminalId> {
    runs.into_iter().map(|cut| cut.session).collect()
}

/// The agents that still run but whose consoles could not reconnect. Nobody
/// can settle that: it ends once the console reconnects or the agent closes.
fn disconnected(host: &SharedHost) -> Vec<Chat> {
    let state = host.lock().unwrap_or_else(PoisonError::into_inner);
    state
        .held_agents()
        .filter(|(id, held)| state.awaiting_console(*id).is_some() && held.helper.is_current())
        .filter_map(|(session, held)| {
            let source = held.sources.last()?;
            Some(Chat {
                session,
                provider: source.launch.provider,
                conversation: source.launch.session_id.clone(),
                title: held.title.clone(),
                fact: Fact {
                    kind: CONSOLE_DISCONNECTED.into(),
                    words: "console disconnected".into(),
                    unfinished: false,
                    at_ms: None,
                    restarted_at_ms: None,
                    detail: Some(held.reason.clone()),
                    pull_request: None,
                },
            })
        })
        .collect()
}

/// The sessions of the conversation that started each of `chats`, for those
/// another agent started.
fn coordinators(
    host: &SharedHost,
    chats: impl Iterator<Item = TerminalId>,
) -> BTreeMap<TerminalId, Vec<TerminalId>> {
    let mut chats = chats.peekable();
    if chats.peek().is_none() {
        return BTreeMap::new();
    }
    let Ok(registry) = super::agent_execution::registry(host) else {
        return BTreeMap::new();
    };
    let registry = registry.lock().unwrap_or_else(PoisonError::into_inner);
    chats
        .filter_map(|chat| {
            let Origin::Child { parent } = registry.agent_for_session(chat).ok()??.origin else {
                return None;
            };
            Some((chat, registry.lineage_succession(parent).ok()?))
        })
        .collect()
}

/// A chat started or stopped working. What a lost attachment leaves unknown
/// changes nothing: only its provider's end does.
pub(super) fn activity(host: &HostLock, session: &Session, state: ActivityState) {
    if state != ActivityState::Unknown
        && let Some(unfinished) = host.services().unfinished()
        && unfinished.observe(session, Some(state.is_unfinished()), None)
    {
        host.watchers().notifications_changed();
    }
}

/// Agents' runs changed, or the courier looks at them: tells the windows where
/// that changes which agents that were cut off go on by themselves. The caller
/// holds neither the host nor the registry.
pub(super) fn runs_changed(host: &SharedHost) {
    if let Some(unfinished) = host.services().unfinished() {
        unfinished.going_on(host);
    }
}

/// A chat's provider said its turn failed.
pub(super) fn failed(host: &HostLock, session: &Session) {
    if let Some(unfinished) = host.services().unfinished()
        && unfinished.failed(session)
    {
        host.watchers().notifications_changed();
        host.watchers().mobile_sessions_changed();
    }
}

/// A chat started `turn`, by its provider's
/// [count](crate::chat::runtime::Handle::turn_generation).
pub(super) fn turn_started(host: &HostLock, id: TerminalId, turn: u64) {
    if let Some(unfinished) = host.services().unfinished()
        && unfinished.turn_started(id, turn)
    {
        host.watchers().notifications_changed();
    }
    // It also ends a stop asked of the turn before, which the record doesn't say.
    host.watchers().mobile_sessions_changed();
}

/// Chat `id` was closed for good, rather than parked, replaced or ended with
/// the daemon. So are the sessions it carried on, as from another account,
/// except one that still runs. The caller holds neither the host nor the
/// registry.
pub(super) fn closed(host: &SharedHost, id: TerminalId) {
    let Some(record) = host.services().unfinished() else {
        return;
    };
    let mut sessions = super::agent_execution::registry(host)
        .and_then(|registry| {
            registry
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .notice_predecessors(id)
        })
        .unwrap_or_else(|error| {
            tracing::warn!(chat = %id, %error, "could not tell which earlier sessions closed with a chat");
            BTreeSet::new()
        });
    if !sessions.is_empty() {
        let state = host.lock().unwrap_or_else(PoisonError::into_inner);
        sessions.retain(|earlier| {
            state
                .chats
                .get(earlier)
                .is_none_or(|chat| chat.handle().is_completed())
        });
    }
    sessions.insert(id);
    record.closed(&sessions);
}

/// The commands a chat runs in the background changed.
pub(super) fn commands(host: &HostLock, session: &Session, commands: &[String]) {
    if let Some(unfinished) = host.services().unfinished()
        && unfinished.observe(session, None, Some(commands.to_vec()))
    {
        host.watchers().notifications_changed();
    }
}

/// The provider named the chat's conversation.
pub(super) fn named(host: &HostLock, id: TerminalId, conversation: Option<String>) {
    let Some(unfinished) = host.services().unfinished() else {
        return;
    };
    if let Some(conversation) = &conversation {
        unfinished.conversation_named(id, conversation);
    }
    if unfinished.change(|record| record.named(id, conversation)) {
        host.watchers().notifications_changed();
    }
}

/// `who` interrupts `chat`, whether it is at work or waits to go on. cagents
/// sets it to work no more by itself until they [write](wrote) to it, nor does
/// a daemon that starts after this returned. The caller doesn't hold the host.
pub(super) fn interrupted(host: &HostLock, chat: TerminalId, who: Who) {
    if let Some(unfinished) = host.services().unfinished() {
        unfinished.halt(chat, who);
        unfinished.keep();
    }
}

/// As [`interrupted`], for a caller that goes on to [stop](stopping) what the
/// chat does whatever happens in between: that waits once, for both.
pub(super) fn interrupting(host: &HostLock, chat: TerminalId, who: Who) {
    if let Some(unfinished) = host.services().unfinished() {
        unfinished.halt_with_next(chat, who);
    }
}

/// The Stops so far, to read before what someone wrote is handed on, for
/// [`wrote`].
pub(super) fn stops(host: &HostLock) -> Stops {
    host.services()
        .unfinished()
        .map(|unfinished| unfinished.stops())
        .unwrap_or_default()
}

/// `who` gave `chat` something to do, so a Stop of theirs stands no more, unless
/// it came after `before` was read: the provider can take a while to accept what
/// they wrote, and a Stop pressed meanwhile is for that too. The caller holds
/// neither the host nor the registry.
pub(super) fn wrote(host: &HostLock, chat: TerminalId, who: Who, before: Stops) {
    if who == Who::Person {
        super::chat::transcript_flush::person_wrote(host, chat);
    }
    if let Some(record) = lift_stop(host, chat, who, before) {
        record.keep();
    }
}

/// Lifts any Stop of `who` or lower from before `before` on `chat` and its
/// predecessors, returning the record to [keep](Handle::keep) if one changed.
fn lift_stop(host: &HostLock, chat: TerminalId, who: Who, before: Stops) -> Option<Handle> {
    let unfinished = host.services().unfinished()?;
    let earlier = host.services().execution_registry().map(|registry| {
        registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .notice_predecessors(chat)
    });
    let mut sessions = match earlier {
        Some(Ok(sessions)) => sessions,
        None => BTreeSet::new(),
        Some(Err(error)) => {
            tracing::warn!(%chat, %error, "could not tell which sessions a chat carries on");
            BTreeSet::new()
        }
    };
    sessions.insert(chat);
    unfinished
        .not_halted(&sessions, who, before)
        .then_some(unfinished)
}

/// Whether the conversation `session` carries on was interrupted, and whoever
/// did so has not written to it since. `None` without a record, which leaves
/// it unknown.
pub(super) fn is_halted(
    host: &HostLock,
    registry: &super::model::Registry,
    session: TerminalId,
) -> Result<Option<bool>, String> {
    let Some(unfinished) = host.services().unfinished() else {
        return Ok(None);
    };
    let mut sessions = registry.notice_predecessors(session)?;
    sessions.insert(session);
    Ok(Some(unfinished.is_halted(&sessions)))
}

/// `chat` is about to be closed on someone's word, or `closing` it failed and
/// it goes on. The caller doesn't hold the host.
pub(super) fn closing(host: &HostLock, chat: TerminalId, closing: bool) {
    if let Some(unfinished) = host.services().unfinished() {
        unfinished.change(|record| record.set_closing(chat, closing));
        unfinished.keep();
    }
}

/// Someone asks `chat`, which `handle` drives, to stop what it is doing, by
/// `interrupt`. The chat is
/// told of it first, and the disk, since its provider may end with its turn. A
/// stop that was refused was none; one that went unanswered may still end the
/// provider. The caller doesn't hold the host.
pub(super) fn stopping(
    host: &HostLock,
    chat: Option<TerminalId>,
    handle: &crate::chat::runtime::Handle,
    interrupt: impl FnOnce() -> Result<(), Rejection>,
) -> Result<(), Rejection> {
    if let Some(chat) = chat {
        ask_agent_to_stop(host, chat, true);
    }
    let interrupted = stopping_for_update(host, chat, handle, interrupt);
    if matches!(interrupted, Err(Rejection::Refused(_)))
        && let Some(chat) = chat
    {
        ask_agent_to_stop(host, chat, false);
    }
    interrupted
}

/// As [`stopping`], by a confirmed update, which has an agent go on once it is
/// over. So nobody asked the agent to stop, and whether someone else did stays
/// as it was.
pub(super) fn stopping_for_update(
    host: &HostLock,
    chat: Option<TerminalId>,
    handle: &crate::chat::runtime::Handle,
    interrupt: impl FnOnce() -> Result<(), Rejection>,
) -> Result<(), Rejection> {
    let unfinished = host.services().unfinished();
    let stopping = chat
        .zip(unfinished.as_ref())
        .filter(|(chat, unfinished)| unfinished.stop(*chat, handle.turn_generation()));
    if stopping.is_some() {
        host.watchers().mobile_sessions_changed();
    }
    if let Some(unfinished) = &unfinished {
        unfinished.keep();
    }
    let interrupted = interrupt();
    if matches!(interrupted, Err(Rejection::Refused(_)))
        && let Some((chat, unfinished)) = stopping
    {
        unfinished.not_stopping(chat);
        host.watchers().mobile_sessions_changed();
    }
    interrupted
}

/// Saves whether the agent in `chat`, if one is, was asked to stop, so that a
/// daemon that starts before it has doesn't have it go on. The caller doesn't
/// hold the registry.
pub(super) fn ask_agent_to_stop(host: &HostLock, chat: TerminalId, asked: bool) {
    let Some(registry) = host.services().execution_registry() else {
        return;
    };
    let saved = registry
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .ask_agent_to_stop(chat, asked);
    if let Err(error) = saved {
        tracing::warn!(%chat, %error, "cannot save that an agent was asked to stop");
    }
}

/// `id` was just put in `chats`: what it does now, which nothing announced
/// to a daemon that did not have it. `reattached` is true when `id`
/// reconnected to a provider that survived an earlier daemon.
pub(super) fn hosted(state: &HostState, id: TerminalId, reattached: bool) {
    let (Some(unfinished), Some(record)) = (state.services.unfinished(), state.chats.get(&id))
    else {
        return;
    };
    let handle = record.handle();
    let turn = handle.turn_generation();
    let ending = handle.is_ending();
    let read_only = handle.is_read_only_history();
    // A provider that is still being reached has reported what it runs.
    let working = match handle.activity() {
        ActivityState::Unknown => None,
        activity => Some(activity.is_unfinished()),
    };
    // Turns are counted anew by whatever drives the chat from here unless it
    // reattached to a surviving provider, and a close that failed once its
    // provider had ended is over.
    unfinished.change(|record| {
        record.set_closing(id, false);
        if reattached && !read_only {
            if handle.actor_identity().is_some() {
                if record.stopped.get(&id).copied() == Some(turn) {
                    record.set_stopping(id, true);
                    if !ending {
                        record.reattaching_stopped.insert(id);
                    }
                } else {
                    record.clear_stopped(id);
                }
            } else if record.stopped.contains_key(&id) && (ending || working != Some(false)) {
                // An adopted local handle counts turns anew from its reconnect,
                // so rebase its stored stopped turn while it is still winding
                // down or ending.
                record.set_stopped_turn(id, turn);
                record.set_stopping(id, true);
                if !ending {
                    record.reattaching_stopped.insert(id);
                }
            } else {
                record.clear_stopped(id);
            }
        } else {
            record.clear_stopped(id);
        }
    });
    unfinished.latest(id, &handle.latest());
    if ending || read_only {
        return;
    }
    let commands = handle.background_commands();
    if working.is_none() && commands.is_empty() {
        return;
    }
    if unfinished.observe(&record.current_session(), working, Some(commands)) {
        state.watchers_state.notifications_changed();
    }
}

/// Every chat that survived an earlier daemon has been reattached. Runs
/// before the listener accepts a client.
pub(super) fn restored(host: &SharedHost) {
    let Some(unfinished) = host.services().unfinished() else {
        return;
    };
    let returning = host.lifecycle().taking_up().still_returning(host);
    let state = host.lock().unwrap_or_else(PoisonError::into_inner);
    // A provider that ended while no daemon ran says itself what it lost,
    // and may have finished its work first.
    for (&id, record) in &state.chats {
        if let Some(at_exit) = AtExit::of(&record.handle()) {
            let _ = unfinished.ended(id, false, Some(at_exit));
        }
    }
    unfinished.restored(
        |id| {
            // A held agent only lacks its console: its provider still works. So
            // may one whose helper hasn't answered yet.
            state.held_agent(id).is_some()
                || returning.contains(&(Kind::Native, id))
                || state.chats.get(&id).is_some_and(|record| {
                    let handle = record.handle();
                    !handle.is_ending() && !handle.is_read_only_history() && !handle.lost_helper()
                })
        },
        |id| {
            // Keep `stopped` for held agents, helpers still returning, and any
            // live or already-exited reattached provider whose unacked failure
            // outbox may still arrive.
            state.held_agent(id).is_some()
                || returning.contains(&(Kind::Native, id))
                || state.chats.get(&id).is_some_and(|record| {
                    let handle = record.handle();
                    !handle.is_read_only_history() && !handle.lost_helper()
                })
        },
    );
}

#[cfg(test)]
pub(super) mod tests;
