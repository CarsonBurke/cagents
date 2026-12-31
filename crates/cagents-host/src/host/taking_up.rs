//! Answers clients while the sessions an earlier daemon left are taken up.
//!
//! A start adopts every terminal and chat whose helper outlived the last
//! daemon. With many of them that takes seconds, and a daemon that let nobody
//! in until the last was there looked dead for all that time. So an ordinary
//! start accepts clients first and takes the sessions up beside them:
//!
//! - who serves, and how far the start has come, is answered at once;
//! - what is about one terminal or chat waits for that one alone;
//! - everything else waits for all of them, a list too. A client reads what a
//!   list leaves out as ended, and nobody may take a session that is still
//!   coming back for one that ended;
//! - a program that runs in a session waits before it is let in, since what it
//!   may do goes by the session it runs in.
//!
//! None of it waits longer than its client does. What is not there by then is
//! refused in the words that tell a client to ask again, never as missing.
//!
//! A helper that doesn't answer holds the others back for a few seconds. Its
//! session is then left with it, and the start goes on without. Such a session
//! has not ended, so the daemon doesn't say so later either: what is about it
//! is refused as before, what it was doing is left alone, and [`again`] asks
//! its helper until it answers or has ended.

mod adoptions;
pub(super) mod again;

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    os::unix::net::UnixListener,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use super::{
    ClientCapacity, accept_client, reap_finished, recovery_admission,
    state::{HostState, SharedHost},
};
use crate::{
    daemon::{
        self,
        holder_registry::{self, Kind},
    },
    model::TerminalId,
    terminal_ipc::{
        ClientRequest, DAEMON_TAKING_OVER, ProtocolError, ProtocolErrorCode, ResumeCursor,
    },
};

/// How long a request waits for the one session it is about.
const FOR_ONE: Duration = Duration::from_secs(2);
/// How long one waits for all of them: as long as clients of every version
/// wait for an answer ([`crate::control::IO_TIMEOUT`]), less time to give it.
pub(super) const FOR_ALL: Duration = Duration::from_secs(4);
/// How long the start waits in all for helpers that don't answer, before mail,
/// schedules and automations go on without their sessions. Time spent on those
/// that do answer doesn't count.
const FOR_SILENT: Duration = Duration::from_secs(10);
/// How long each gets to answer even so. One on a busy computer can need
/// seconds, and was not among those that used the time up.
const FOR_SILENT_AT_LEAST: Duration = Duration::from_secs(5);
/// The start wakes the reception when it closes it. This only bounds how long
/// it goes on should that wake be lost.
const RECEPTION_CHECK: Duration = Duration::from_secs(1);
/// Before it tries again after it had no room for a client.
const RECEPTION_PAUSE: Duration = Duration::from_millis(100);

/// What has to be there before a request can be answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Needs {
    Nothing,
    Session(Kind, TerminalId),
    /// Every session, and the services that act on them.
    Everything,
}

impl Needs {
    /// What `request` needs. Whatever isn't known to need less waits for
    /// everything, which costs it a moment and nothing else.
    fn of(request: &ClientRequest) -> Self {
        use ClientRequest as R;
        match request {
            R::BuildInfo | R::StartupState | R::DaemonStatus => Self::Nothing,
            // Without a credential it asks for nothing beyond what the
            // connection was let in with.
            R::Authenticate { authority } if authority.token().is_none() => Self::Nothing,
            R::Attach { terminal_id, .. }
            | R::Detach { terminal_id }
            | R::Snapshot { terminal_id, .. }
            | R::TerminalAcknowledge { terminal_id, .. }
            | R::AcknowledgeRedraw { terminal_id, .. }
            | R::SearchTerminal { terminal_id, .. }
            | R::CopyTerminalSelection { terminal_id, .. }
            | R::Input { terminal_id, .. }
            | R::Paste { terminal_id, .. }
            | R::Key { terminal_id, .. }
            | R::Mouse { terminal_id, .. }
            | R::Focus { terminal_id, .. }
            | R::Scroll { terminal_id, .. }
            | R::Resize { terminal_id, .. }
            | R::SetVisibility { terminal_id, .. }
            | R::SetTheme { terminal_id, .. } => Self::Session(Kind::Terminal, *terminal_id),
            // Reading a chat or stopping its work. What is sent to one starts
            // work, and that waits until this daemon knows what all of them
            // were doing.
            R::ChatAttach { session } => Self::Session(Kind::Native, session.id),
            R::ChatDetach { chat_id }
            | R::ChatVisibility { chat_id, .. }
            | R::ChatRead { chat_id, .. }
            | R::ChatAcknowledge { chat_id, .. }
            | R::ChatCommand {
                chat_id,
                command: crate::chat::Command::Interrupt | crate::chat::Command::StopSubagent { .. },
            } => Self::Session(Kind::Native, *chat_id),
            _ => Self::Everything,
        }
    }
}

/// How far a start has come with the sessions an earlier daemon left. A host
/// is open unless a start says otherwise.
#[derive(Default)]
pub(super) struct TakingUp {
    /// [`Progress::phase`], read without its lock.
    phase: AtomicU8,
    /// How many sessions have been neither taken up nor left yet.
    awaiting: AtomicU64,
    /// How many of [`Progress::left`] are to come back, read without its lock.
    returning: AtomicU64,
    /// See [`TakingUp::interrupt`].
    interrupted: AtomicBool,
    progress: Mutex<Progress>,
    changed: Condvar,
}

#[derive(Default)]
struct Progress {
    phase: Phase,
    silence: Silence,
    adoptions: adoptions::Adoptions,
    taken_up: BTreeSet<(Kind, TerminalId)>,
    /// What could not be taken up and was still with its helper.
    left: BTreeMap<(Kind, TerminalId), Left>,
    /// Somebody asked for one of those, so its helper is to be asked now.
    wanted: bool,
}

/// Why a session was left with its helper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Left {
    /// Its helper didn't answer, or something was in the way that passes.
    Returning,
    /// Asking again would only repeat the refusal.
    Refused,
}

/// How long the start has waited for helpers that didn't answer. Several are
/// asked at once, and what they share counts once.
#[derive(Default)]
struct Silence {
    spent: Duration,
    until: Option<Instant>,
}

impl Silence {
    /// How long the next helper may take, which needs `longest` at most.
    fn leaves(&self, longest: Duration) -> Duration {
        longest.min(
            FOR_SILENT
                .saturating_sub(self.spent)
                .max(FOR_SILENT_AT_LEAST),
        )
    }

    fn add(&mut self, asked: Instant, given_up: Instant) {
        let from = self.until.map_or(asked, |until| until.max(asked));
        self.spent += given_up.saturating_duration_since(from);
        self.until = self.until.max(Some(given_up));
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
enum Phase {
    /// Everything is answered.
    #[default]
    Open,
    /// Sessions are being taken up.
    Adopting,
    /// Each was taken up or left, and the services that act on them start.
    Starting,
}

impl Progress {
    /// Whether what `needs` asks for is there.
    fn admits(&self, needs: Needs) -> bool {
        match needs {
            Needs::Nothing => true,
            Needs::Session(kind, id) => match self.phase {
                Phase::Adopting => self.taken_up.contains(&(kind, id)),
                Phase::Starting | Phase::Open => !self.returns(kind, id),
            },
            Needs::Everything => self.phase == Phase::Open,
        }
    }

    fn returns(&self, kind: Kind, id: TerminalId) -> bool {
        self.left.get(&(kind, id)) == Some(&Left::Returning)
    }
}

impl TakingUp {
    fn lock(&self) -> MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn enter(&self, phase: Phase) {
        let mut progress = self.lock();
        progress.phase = phase;
        self.phase.store(phase as u8, Ordering::Release);
        drop(progress);
        self.changed.notify_all();
    }

    fn is(&self, phase: Phase) -> bool {
        self.phase.load(Ordering::Acquire) == phase as u8
    }

    /// Clients are let in from here on, before any session is there.
    pub(super) fn begin(&self) {
        self.enter(Phase::Adopting);
    }

    /// As many more sessions are about to be taken up.
    pub(super) fn expect(&self, sessions: usize) {
        self.awaiting.fetch_add(sessions as u64, Ordering::AcqRel);
    }

    /// Has `ask` ask a helper, which may take until the time it is given: for
    /// `longest` at most. The silent ones share [`FOR_SILENT`] while clients
    /// wait for the rest.
    pub(super) fn ask<T, E>(
        &self,
        longest: Duration,
        ask: impl FnOnce(Instant) -> Result<T, E>,
    ) -> Result<T, E> {
        let asked = Instant::now();
        let by = asked
            + if self.is(Phase::Adopting) {
                self.lock().silence.leaves(longest)
            } else {
                longest
            };
        let answer = ask(by);
        let now = Instant::now();
        if answer.is_err() && now >= by {
            self.lock().silence.add(asked, now);
        }
        answer
    }

    /// The start is done with a session that it expected: it was taken up, or
    /// it was left with its helper because of `otherwise`.
    pub(super) fn settled(&self, host: &SharedHost, kind: Kind, id: TerminalId, otherwise: Left) {
        let (taken_up, held) = {
            let state = host.lock().unwrap_or_else(PoisonError::into_inner);
            (is_here(&state, kind, id), is_held(&state, kind, id))
        };
        let otherwise = if held { Left::Refused } else { otherwise };
        let mut progress = self.lock();
        if taken_up {
            progress.taken_up.insert((kind, id));
        }
        self.leave(&mut progress, kind, id, (!taken_up).then_some(otherwise));
        self.awaiting.fetch_sub(1, Ordering::AcqRel);
        drop(progress);
        self.changed.notify_all();
    }

    /// Notes that the session is left, or with `None` that it no longer is.
    fn leave(&self, progress: &mut Progress, kind: Kind, id: TerminalId, left: Option<Left>) {
        match left {
            Some(left) => progress.left.insert((kind, id), left),
            None => {
                progress.adoptions.recovered(id);
                progress.left.remove(&(kind, id))
            }
        };
        let returning = progress
            .left
            .values()
            .filter(|left| **left == Left::Returning);
        self.returning
            .store(returning.count() as u64, Ordering::Release);
    }

    /// What became of a session that was left; see [`Self::leave`].
    fn became(&self, kind: Kind, id: TerminalId, left: Option<Left>) {
        self.leave(&mut self.lock(), kind, id, left);
        self.changed.notify_all();
    }

    /// Every session is settled, so one that isn't there is really gone or
    /// known to be with its helper.
    pub(super) fn all_settled(&self) {
        if self.is(Phase::Adopting) && !self.is_interrupted() {
            self.enter(Phase::Starting);
        }
    }

    /// The services run too, or the daemon is stopping and says so itself.
    pub(super) fn open(&self) {
        self.enter(Phase::Open);
    }

    /// This daemon is to stop before it reached every session. The rest stay
    /// with their helpers for the next one, and nobody waits for them here.
    pub(super) fn interrupt(&self) {
        // Under the lock, so that no request goes on to wait after this.
        let progress = self.lock();
        self.interrupted.store(true, Ordering::Release);
        drop(progress);
        self.changed.notify_all();
    }

    pub(super) fn is_interrupted(&self) -> bool {
        self.interrupted.load(Ordering::Acquire)
    }

    pub(super) fn is_open(&self) -> bool {
        self.is(Phase::Open)
    }

    /// Whether nothing has to wait, whatever it is about. Takes no lock, so it
    /// costs a request nothing to ask.
    pub(super) fn has_everything(&self) -> bool {
        self.is_open() && self.returning.load(Ordering::Acquire) == 0
    }

    /// How many sessions are still to come, until all are settled.
    pub(super) fn awaiting(&self) -> Option<u64> {
        self.is(Phase::Adopting)
            .then(|| self.awaiting.load(Ordering::Acquire))
    }

    /// The sessions this start didn't take up and that still are with their
    /// helpers.
    pub(super) fn still_left(&self, host: &SharedHost) -> BTreeSet<(Kind, TerminalId)> {
        let left = self.lock().left.keys().copied().collect();
        with_helper(host, left)
    }

    /// As if helpers had already kept this start waiting for so long.
    #[cfg(test)]
    pub(super) fn silent_for_test(&self, spent: Duration) {
        self.lock().silence.spent = spent;
    }

    /// Those of [`Self::still_left`] that are to come back. What they were
    /// doing may still be under way.
    pub(super) fn still_returning(&self, host: &SharedHost) -> BTreeSet<(Kind, TerminalId)> {
        with_helper(host, self.returning())
    }

    fn returning(&self) -> BTreeSet<(Kind, TerminalId)> {
        let progress = self.lock();
        let left = progress.left.iter();
        left.filter(|(_, left)| **left == Left::Returning)
            .map(|(&session, _)| session)
            .collect()
    }

    /// Whether the session was left and hasn't been found to have ended since.
    /// Reads nothing, so it can be asked while the host is locked.
    pub(super) fn may_return(&self, kind: Kind, id: TerminalId) -> bool {
        self.returning.load(Ordering::Acquire) != 0 && self.lock().returns(kind, id)
    }

    /// Whether the session is still to come back.
    fn returns(&self, host: &SharedHost, kind: Kind, id: TerminalId) -> bool {
        self.may_return(kind, id) && !with_helper(host, BTreeSet::from([(kind, id)])).is_empty()
    }

    /// Waits until `request` can be answered; see [`Self::wait_for`].
    pub(super) fn admit(
        &self,
        host: &SharedHost,
        request: &ClientRequest,
    ) -> Result<(), ProtocolError> {
        if self.has_everything() {
            return Ok(());
        }
        let needs = Needs::of(request);
        self.wait_for(host, needs)?;
        // With all the others there, it can still be about one that was left.
        match recovery_admission::session(request) {
            Some(id) if needs == Needs::Everything => [Kind::Terminal, Kind::Native]
                .into_iter()
                .filter(|&kind| self.may_return(kind, id))
                .try_for_each(|kind| self.wait_for(host, Needs::Session(kind, id))),
            _ => Ok(()),
        }
    }

    /// Waits until a connection can attach the terminals of `resume` again.
    pub(super) fn admit_resume(
        &self,
        host: &SharedHost,
        resume: &[ResumeCursor],
    ) -> Result<(), ProtocolError> {
        let deadline = Instant::now() + FOR_ONE;
        resume.iter().try_for_each(|cursor| {
            let terminal = Needs::Session(Kind::Terminal, cursor.terminal_id);
            self.wait_here(host, terminal, deadline)
        })
    }

    /// Waits until what `needs` asks for is there, or refuses. Call it holding
    /// nothing that taking up a session could want.
    pub(super) fn wait_for(&self, host: &SharedHost, needs: Needs) -> Result<(), ProtocolError> {
        let longest = match needs {
            Needs::Everything => FOR_ALL,
            _ => FOR_ONE,
        };
        self.wait_for_until(host, needs, Instant::now() + longest)
    }

    /// As [`Self::wait_for`], capped at `deadline` so a request that waits
    /// twice never exceeds its client's timeout.
    pub(super) fn wait_for_until(
        &self,
        host: &SharedHost,
        needs: Needs,
        deadline: Instant,
    ) -> Result<(), ProtocolError> {
        self.wait_here(host, needs, deadline)
    }

    /// [`Self::wait_until`], which for a session that was left has its helper
    /// asked again. One that ended meanwhile, or that a window took up by
    /// opening it, needs no wait.
    fn wait_here(
        &self,
        host: &SharedHost,
        needs: Needs,
        deadline: Instant,
    ) -> Result<(), ProtocolError> {
        let Needs::Session(kind, id) = needs else {
            return self.wait_until(needs, deadline);
        };
        if self.may_return(kind, id) {
            if !self.is(Phase::Adopting) && !self.returns(host, kind, id) {
                return Ok(());
            }
            self.lock().wanted = true;
            self.changed.notify_all();
        }
        self.wait_until(needs, deadline).or_else(|refused| {
            let settled = !self.is(Phase::Adopting) && !self.returns(host, kind, id);
            if settled { Ok(()) } else { Err(refused) }
        })
    }

    /// Waits until somebody wants a session that was left, for `longest` at
    /// most.
    fn wait_until_wanted(&self, longest: Duration) {
        let (mut progress, _) = self
            .changed
            .wait_timeout_while(self.lock(), longest, |progress| !progress.wanted)
            .unwrap_or_else(PoisonError::into_inner);
        progress.wanted = false;
    }

    fn wait_until(&self, needs: Needs, deadline: Instant) -> Result<(), ProtocolError> {
        let mut progress = self.lock();
        loop {
            if progress.admits(needs) {
                return Ok(());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || self.is_interrupted() {
                return Err(ask_again());
            }
            progress = self
                .changed
                .wait_timeout(progress, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// Refuses what is about a session that isn't back. Panes keep what is typed
/// and go on asking for exactly this.
pub(super) fn ask_again() -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::TerminalUnavailable,
        DAEMON_TAKING_OVER,
        true,
    )
}

/// Those of `sessions` that this daemon hasn't got and that still are with
/// their helpers.
fn with_helper(
    host: &SharedHost,
    mut sessions: BTreeSet<(Kind, TerminalId)>,
) -> BTreeSet<(Kind, TerminalId)> {
    if sessions.is_empty() {
        return sessions;
    }
    {
        let state = host.lock().unwrap_or_else(PoisonError::into_inner);
        sessions.retain(|&(kind, id)| !is_here(&state, kind, id));
    }
    // Not while the host is locked: each reads a file. One that can't be read
    // isn't known to have ended.
    sessions.retain(|&(kind, id)| {
        holder_registry::holding_process(id, kind).map_or(true, |process| process.is_some())
    });
    sessions
}

/// Whether this daemon has the session, rather than only its history.
pub(super) fn is_here(state: &HostState, kind: Kind, id: TerminalId) -> bool {
    match kind {
        Kind::Terminal => state.terminals.contains_key(&id),
        Kind::Native => state
            .chats
            .get(&id)
            .is_some_and(|record| !record.handle().is_read_only_history()),
    }
}

/// Whether this daemon keeps the agent in the session without its console. What
/// is about it has answers of its own.
fn is_held(state: &HostState, kind: Kind, id: TerminalId) -> bool {
    kind == Kind::Native && state.held_agent(id).is_some()
}

/// Lets clients in until `stopped`, which a [`daemon::wake`] has it look at, or
/// until the listener fails for good.
pub(super) fn receive(
    listener: &UnixListener,
    host: &SharedHost,
    next_client_id: &AtomicU64,
    capacity: &ClientCapacity,
    clients: &mut Vec<JoinHandle<()>>,
    #[cfg(all(test, target_os = "linux"))] fixture_user: Option<&super::FixtureUser>,
    stopped: impl Fn() -> bool,
) -> io::Result<()> {
    while !stopped() {
        reap_finished(clients);
        let accepted = accept_client(
            listener,
            host,
            next_client_id,
            capacity,
            clients,
            #[cfg(all(test, target_os = "linux"))]
            fixture_user,
        );
        match accepted {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                daemon::wait_for_activity_until(
                    listener,
                    Some(Instant::now() + RECEPTION_CHECK),
                    &[],
                )?;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            // Such as too few descriptors, which others give back.
            Err(error) if crate::descriptor::transient_accept_error(&error) => {
                daemon::wait_for_wake_until(Instant::now() + RECEPTION_PAUSE, &[])?;
            }
            accepted => accepted?,
        }
    }
    Ok(())
}

/// Accepts clients beside the start, until the daemon's own loop does.
pub(super) struct Reception {
    stop: Arc<AtomicBool>,
    accepting: Option<JoinHandle<Vec<JoinHandle<()>>>>,
}

impl Reception {
    /// Lets clients in from here on. A start that can't have a thread for it
    /// lets them in once it has finished.
    pub(super) fn open(
        host: &SharedHost,
        listener: &UnixListener,
        next_client_id: &Arc<AtomicU64>,
        capacity: &Arc<ClientCapacity>,
        #[cfg(all(test, target_os = "linux"))] fixture_user: Option<super::FixtureUser>,
    ) -> io::Result<Self> {
        let listener = listener.try_clone()?;
        let (host, next_client_id, capacity) = (
            Arc::clone(host),
            Arc::clone(next_client_id),
            Arc::clone(capacity),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let accepting = thread::Builder::new()
            .name("cagentsd-reception".into())
            .spawn(move || {
                let mut clients = Vec::new();
                if let Err(error) = receive(
                    &listener,
                    &host,
                    &next_client_id,
                    &capacity,
                    &mut clients,
                    #[cfg(all(test, target_os = "linux"))]
                    fixture_user.as_ref(),
                    || stopped.load(Ordering::Acquire),
                ) {
                    // The daemon's own loop knows what to do about it.
                    tracing::warn!(%error, "clients are let in once the start has finished");
                }
                clients
            })?;
        Ok(Self {
            stop,
            accepting: Some(accepting),
        })
    }

    /// Stops accepting, and returns the clients that were let in.
    pub(super) fn close(mut self) -> Vec<JoinHandle<()>> {
        self.stop()
    }

    fn stop(&mut self) -> Vec<JoinHandle<()>> {
        self.stop.store(true, Ordering::Release);
        daemon::wake();
        self.accepting
            .take()
            .and_then(|accepting| {
                accepting
                    .join()
                    .inspect_err(|_| tracing::warn!("accepting clients beside the start panicked"))
                    .ok()
            })
            .unwrap_or_default()
    }
}

impl Drop for Reception {
    fn drop(&mut self) {
        if self.accepting.is_some() {
            self.stop();
        }
    }
}

#[cfg(test)]
mod tests;
