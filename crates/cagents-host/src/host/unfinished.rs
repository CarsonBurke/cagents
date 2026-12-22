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
//! # Lock order
//!
//! The record's mutex is a leaf: it is taken under `HostMutex<HostState>` or
//! a `ChatStream` and holds neither those, a registry nor a watcher. SQLite
//! is the writer thread's alone.

mod latest;
mod store;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread::JoinHandle,
};

use crate::{
    agent::{ActivityState, Provider},
    agent_execution::Origin,
    chat::{
        Session,
        runtime::Rejection,
        unfinished::{CRASHED, CUT_OFF, Chat, Fact, Reply, Request, still_running},
    },
    model::TerminalId,
};

use super::state::{HostLock, HostState, SharedHost};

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
    /// Those running, or that were when the chat stopped.
    commands: Vec<String>,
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
        self.has_work() || matches!(self.state, State::Left(_))
    }

    fn fact(&self) -> Option<Fact> {
        let State::Left(left) = self.state else {
            return None;
        };
        let (kind, words) = match left {
            Left::CutOff => (CUT_OFF, "cut off"),
            Left::Crashed => (CRASHED, "crashed"),
        };
        Some(Fact {
            kind: kind.into(),
            words: words.into(),
            unfinished: true,
            at_ms: Some(self.changed_at),
            detail: still_running(&self.commands),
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

    fn forget_underway(&mut self, id: TerminalId) {
        if self
            .entries
            .get(&id)
            .is_some_and(|entry| matches!(entry.state, State::Underway { .. }))
        {
            self.forget(id);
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
        let left = matches!(entry.state, State::Left(_));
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
    /// given. New work takes up whatever the conversation had left.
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
        let (was_working, was_stopping, had_commands, was_named) = match self.entries.get(&id) {
            Some(Entry {
                state: State::Underway { working, stopping },
                commands,
                conversation,
                ..
            }) => (*working, *stopping, commands.clone(), conversation.clone()),
            _ => Default::default(),
        };
        let working = working.unwrap_or(was_working);
        let entry = Entry {
            provider: session.launch.provider,
            conversation: session.launch.session_id.clone().or(was_named),
            state: State::Underway {
                working,
                stopping: working && was_stopping,
            },
            commands: commands.unwrap_or(had_commands),
            changed_at: now,
        };
        if !working && entry.commands.is_empty() {
            // At rest, which settles nothing it had left.
            self.forget_underway(id);
            return false;
        }
        let taken_up: Vec<_> = self
            .entries
            .iter()
            .filter(|(other, left)| {
                matches!(left.state, State::Left(_))
                    && (**other == id
                        || starts
                            && entry.conversation.is_some()
                            && left.provider == entry.provider
                            && left.conversation == entry.conversation)
            })
            .map(|(other, _)| *other)
            .collect();
        for other in &taken_up {
            self.forget(*other);
        }
        self.put(id, entry);
        !taken_up.is_empty()
    }

    /// Someone asked the chat to stop what it is doing. Says whether that is
    /// news.
    fn stop(&mut self, id: TerminalId) -> bool {
        self.set_stopping(id, true)
    }

    /// What the chat does now is no part of what was asked to stop.
    fn not_stopping(&mut self, id: TerminalId) {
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
            self.forget(id);
            return false;
        }
        entry.state = State::Left(if crashed { Left::Crashed } else { Left::CutOff });
        entry.changed_at = now;
        self.unwritten.insert(id);
        true
    }

    /// The chat left the daemon's list. What it had left stays.
    fn removed(&mut self, id: TerminalId) {
        if !self.exiting {
            self.forget_underway(id);
        }
    }

    /// The person confirmed that the daemon and everything it runs may stop.
    fn exit_confirmed(&mut self) {
        if !std::mem::replace(&mut self.exiting, true) {
            let ids: Vec<_> = self.entries.keys().copied().collect();
            for id in ids {
                self.forget_underway(id);
            }
        }
    }

    /// Settles what an earlier daemon left at work: `hosted` survived it.
    fn restored(&mut self, hosted: impl Fn(TerminalId) -> bool) {
        for (id, entry) in &mut self.entries {
            if matches!(entry.state, State::Underway { .. }) && !hosted(*id) {
                // Its time stays that of the last change before the end.
                entry.state = State::Left(Left::CutOff);
                self.unwritten.insert(*id);
            }
        }
    }

    fn settle(&mut self, ids: &[TerminalId]) -> bool {
        let mut shown = false;
        for id in ids {
            if self
                .entries
                .get(id)
                .is_some_and(|entry| matches!(entry.state, State::Left(_)))
            {
                self.forget(*id);
                shown = true;
            }
        }
        shown
    }
}

#[derive(Default)]
struct Shared {
    inner: Mutex<Inner>,
    changed: Condvar,
}

#[derive(Default)]
struct Inner {
    record: Record,
    latest: latest::Exchanges,
    /// Something changed since the writer last looked.
    pending: bool,
    closed: bool,
    /// A chat last read as left unfinished has a coordinator, whose own work
    /// decides whether it shows.
    delegated: bool,
}

#[derive(Clone)]
pub(super) struct Handle(Arc<Shared>);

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

impl Handle {
    pub(super) fn open() -> Result<(Self, Writer), String> {
        let dirs = crate::instance::project_dirs().ok_or("The data directory is unavailable")?;
        Self::at(&dirs.data_dir().join("chats.sqlite3"))
    }

    pub(super) fn at(path: &Path) -> Result<(Self, Writer), String> {
        let mut store = store::Store::open(path)?;
        let entries = store.load(now())?;
        let latest = latest::Exchanges::restored(store.load_latest(now())?);
        let handle = Self(Arc::new(Shared {
            inner: Mutex::new(Inner {
                record: Record {
                    entries,
                    ..Record::default()
                },
                latest,
                ..Inner::default()
            }),
            changed: Condvar::new(),
        }));
        let writes = handle.clone();
        let thread = std::thread::Builder::new()
            .name("chat-record".into())
            .spawn(move || writes.write_loop(store))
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

    fn write_loop(&self, mut store: store::Store) {
        loop {
            let (changes, latest, closed) = {
                let mut inner = self
                    .0
                    .changed
                    .wait_while(self.lock(), |inner| !inner.pending && !inner.closed)
                    .unwrap_or_else(PoisonError::into_inner);
                inner.pending = false;
                let record = &mut inner.record;
                let changes: Vec<_> = std::mem::take(&mut record.unwritten)
                    .into_iter()
                    .map(|id| {
                        let entry = record.entries.get(&id).filter(|entry| entry.remembered());
                        (id, entry.cloned())
                    })
                    .collect();
                let latest = inner.latest.take_unwritten();
                (changes, latest, inner.closed)
            };
            if !(changes.is_empty() && latest.is_empty())
                && let Err(error) = store.write(&changes, &latest, now())
            {
                tracing::warn!(%error, "could not remember what chats are doing");
                // Tried again with the next change.
                let mut inner = self.lock();
                inner
                    .record
                    .unwritten
                    .extend(changes.into_iter().map(|(id, _)| id));
                inner
                    .latest
                    .write_again(latest.into_iter().map(|(id, _)| id));
            }
            if closed {
                return;
            }
        }
    }

    fn change<T>(&self, change: impl FnOnce(&mut Record) -> T) -> T {
        let mut inner = self.lock();
        let changed = change(&mut inner.record);
        if !inner.record.unwritten.is_empty() {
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
    pub(super) fn stop(&self, id: TerminalId) -> bool {
        self.change(|record| record.stop(id))
    }

    /// The chat started a new turn, or the stop asked of it failed.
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

    /// The chat left the daemon's list.
    #[must_use = "a change is announced to the windows"]
    pub(super) fn removed(&self, id: TerminalId) -> bool {
        self.lock().latest.left(id);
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

    fn restored(&self, hosted: impl Fn(TerminalId) -> bool) {
        self.change(|record| record.restored(hosted));
    }

    /// The chat's provider is gone, and `asked` says whether that was meant.
    #[must_use = "a change is announced to the windows"]
    pub(super) fn ended(&self, id: TerminalId, asked: bool, at_exit: Option<AtExit>) -> bool {
        !crate::daemon::termination_requested()
            && self.change_chat(id, |record| record.ended(id, asked, at_exit, now()))
    }

    /// Every chat that left something unfinished, hosted or not, newest
    /// first. A chat another agent started is left out while that agent is
    /// at work: what becomes of it is still that agent's to say.
    pub(super) fn chats(&self, host: &SharedHost) -> Vec<Chat> {
        let mut chats: Vec<Chat> = self
            .lock()
            .record
            .entries
            .iter()
            .filter_map(|(&session, entry)| {
                Some(Chat {
                    session,
                    provider: entry.provider,
                    conversation: entry.conversation.clone(),
                    fact: entry.fact()?,
                })
            })
            .collect();
        chats.sort_by_key(|chat| std::cmp::Reverse(chat.fact.at_ms));
        let coordinators = coordinators(host, chats.iter().map(|chat| chat.session));
        let mut inner = self.lock();
        inner.delegated = !coordinators.is_empty();
        chats.retain(|chat| {
            coordinators
                .get(&chat.session)
                .is_none_or(|sessions| !sessions.iter().any(|&id| inner.record.at_work(id)))
        });
        chats
    }

    pub(super) fn serve(&self, host: &SharedHost, request: Request) -> Reply {
        if let Request::Settle(sessions) = request
            && self.change(|record| record.settle(&sessions))
        {
            host.watchers().notifications_changed();
        }
        Reply {
            chats: self.chats(host),
            unchecked: Vec::new(),
        }
    }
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
        && unfinished.observe(session, Some(state != ActivityState::Idle), None)
    {
        host.watchers().notifications_changed();
    }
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
    if let Some(unfinished) = host.services().unfinished()
        && unfinished.change(|record| record.named(id, conversation))
    {
        host.watchers().notifications_changed();
    }
}

/// Someone asks `chat` to stop what it is doing, by `interrupt`. The chat is
/// told of it first, since its provider may end with its turn. A stop that was
/// refused was none; one that went unanswered may still end the provider.
pub(super) fn stopping(
    host: &HostLock,
    chat: Option<TerminalId>,
    interrupt: impl FnOnce() -> Result<(), Rejection>,
) -> Result<(), Rejection> {
    let unfinished = host.services().unfinished();
    let stopping = chat
        .zip(unfinished.as_ref())
        .filter(|(chat, unfinished)| unfinished.stop(*chat));
    let interrupted = interrupt();
    if let Some((chat, unfinished)) = stopping
        && matches!(interrupted, Err(Rejection::Refused(_)))
    {
        unfinished.not_stopping(chat);
    }
    interrupted
}

/// `id` was just put in `chats`: what it does now, which nothing announced
/// to a daemon that did not have it.
pub(super) fn hosted(state: &HostState, id: TerminalId) {
    let (Some(unfinished), Some(record)) = (state.services.unfinished(), state.chats.get(&id))
    else {
        return;
    };
    let handle = record.handle();
    unfinished.exchange(|exchanges| {
        exchanges.listed(id);
        exchanges.observe(id, &handle.latest());
    });
    if handle.is_ending() || handle.is_read_only_history() {
        return;
    }
    // A provider that is still being reached has reported what it runs.
    let working = match handle.activity() {
        ActivityState::Unknown => None,
        activity => Some(activity != ActivityState::Idle),
    };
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
    let state = host.lock().unwrap_or_else(PoisonError::into_inner);
    // A provider that ended while no daemon ran says itself what it lost,
    // and may have finished its work first.
    for (&id, record) in &state.chats {
        if let Some(at_exit) = AtExit::of(&record.handle()) {
            let _ = unfinished.ended(id, false, Some(at_exit));
        }
    }
    unfinished.restored(|id| {
        state.chats.get(&id).is_some_and(|record| {
            let handle = record.handle();
            !handle.is_ending() && !handle.is_read_only_history() && !handle.lost_helper()
        })
    });
}

#[cfg(test)]
mod tests;
