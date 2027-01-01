//! Letting go of everything for the daemon that takes this one's place, and
//! seeing that everything goes on there.
//!
//! Terminals and conversations run in processes of their own, and saved data
//! is as a crash would leave it at every moment, so there is nothing to take
//! apart. What a crash would lose is what this daemon had only in its hands:
//! requests it was carrying out, and input on its way to a terminal.
//! [`let_go`] finishes those, or tells the client that a request wasn't taken,
//! so that it can ask the next daemon the same. Whatever doesn't finish in time
//! is left as a crash leaves it. Output isn't waited for: on Linux a terminal's
//! helper keeps the newest, and the next daemon records what of that this one
//! didn't get to.

use super::{
    agent_execution::continuation,
    client::any_version,
    delivery::{InHand, Outbound},
    state::{HostState, SharedHost},
    taking_up::is_here,
};
use crate::{
    chat::NativeContinuity,
    daemon::{
        holder_registry::{self, Kind, holding_process},
        supervision::SERVICE,
    },
    install::Install,
    instance::AdmissionFence,
    model::{HostSessionProof, TerminalId},
    supervisor::{Expected, LetGo, Line, Note, Unwell},
    terminal::{TerminalHandle, stop_reading_output},
    terminal_ipc::{PROTOCOL_VERSION, ServerEnvelope, ServerMessage, StartupState, named::Leaving},
};
use std::{
    cell::RefCell,
    collections::BTreeSet,
    io,
    marker::PhantomData,
    mem,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// How long this daemon goes on while something else holds the launch fence. A
/// window that opens has it for a moment, an update until it is done.
const FENCED: Duration = Duration::from_secs(1);
/// How long requests may take before new ones have to wait for them.
const POLITE: Duration = Duration::from_secs(1);
/// How long they may take after that before they are left behind.
const INSISTING: Duration = Duration::from_millis(1500);
/// How long input, answers and records on their way may take to arrive.
const ARRIVING: Duration = Duration::from_millis(300);
/// How much of that saving a chat's permission mode may still take, so that
/// what the chat changed to since is saved in the rest.
const SAVING: Duration = Duration::from_millis(100);
const LOOK_AGAIN: Duration = Duration::from_millis(2);

/// How often a daemon on trial looks whether everything goes on.
const HEALTH_CHECK: Duration = Duration::from_millis(250);
/// How long it may take a session whose helper lives to be taken up.
const TAKING_UP: Duration = Duration::from_secs(30);
/// How long it may take a window that still runs to connect again, and the
/// schedules, which are tried again and again, to be opened. The supervisor
/// hears why before its own patience ends.
const CONNECTING: Duration = Duration::from_secs(50);

/// A client's request that this thread carries out.
struct Request {
    in_hand: InHand,
    /// It got past the control gate, so it may have changed something.
    admitted: bool,
}

thread_local! {
    static REQUEST: RefCell<Option<Request>> = const { RefCell::new(None) };
}

/// The request is this thread's until this is dropped.
#[must_use = "the request counts as answered once this is dropped"]
pub(super) struct CarryingOut(PhantomData<*const ()>);

/// This thread carries out the request from now on.
pub(super) fn carry_out(in_hand: InHand) -> CarryingOut {
    let request = Request {
        in_hand,
        admitted: false,
    };
    let earlier = REQUEST.replace(Some(request));
    debug_assert!(earlier.is_none(), "a connection has one request at a time");
    CarryingOut(PhantomData)
}

impl Drop for CarryingOut {
    fn drop(&mut self) {
        // Freed outside the cell: it takes the queue's lock.
        drop(REQUEST.take());
    }
}

/// This thread's request, for whoever answers it later.
pub(super) fn hand_over() -> Option<InHand> {
    REQUEST.take().map(|request| request.in_hand)
}

/// This thread's request only waits for something to happen, or only looks. It
/// owes its client nothing: whoever is asked next can do it all again.
pub(super) fn owes_nothing() {
    drop(hand_over());
}

/// Whether this thread carries out a request, and nobody is let in any more, as
/// another daemon takes this one's place. A request that still waits then ends
/// at once, saying that it wasn't done: its answer has only [`ARRIVING`] to go
/// out, and without one the client can't tell. Work that isn't a client's is
/// the next daemon's to take up as it is.
pub(super) fn is_last_moment(host: &SharedHost) -> bool {
    REQUEST.with_borrow(Option::is_some) && host.control_gate().is_closed()
}

/// This thread was let past the control gate.
pub(super) fn admitted() {
    REQUEST.with_borrow_mut(|request| {
        if let Some(request) = request {
            request.admitted = true;
        }
    });
}

/// Ends this thread's work: this daemon admits nobody any more. A request that
/// was never admitted changed nothing, and its client may hear so. One that
/// was stays in hand for good.
pub(super) fn shut_out() -> ! {
    let untouched = REQUEST.with_borrow_mut(|request| request.take_if(|request| !request.admitted));
    drop(untouched);
    loop {
        thread::park();
    }
}

/// What a client hears last: whatever this daemon hasn't answered, it hasn't
/// done. One that doesn't know the name for that hears that the daemon ends,
/// which earlier daemons also said with work still in hand.
/// `by_name` is the protocol of a connection whose client knows that name.
pub(super) fn last_word(proof: HostSessionProof, by_name: Option<u16>) -> Outbound {
    if let Some(protocol) = by_name {
        match Leaving::envelope(protocol, proof.clone()) {
            Ok(leaving) => return Outbound::named(leaving),
            Err(error) => tracing::warn!(%error, "can't name the last word to a client"),
        }
    }
    ServerEnvelope {
        version: PROTOCOL_VERSION,
        request_id: None,
        proof,
        message: ServerMessage::HostShuttingDown,
    }
    .into()
}

/// The launch fence is this daemon's own.
static FENCE_IS_OURS: AtomicBool = AtomicBool::new(false);

/// Whether this daemon itself holds the launch fence, to let another take its
/// place. Nothing is being installed then, and it goes on taking work.
pub(super) fn holds_launch_fence() -> bool {
    FENCE_IS_OURS.load(Ordering::Relaxed)
}

/// The launch fence is this daemon's own while this lives.
struct FenceIsOurs;

impl FenceIsOurs {
    fn new() -> Self {
        FENCE_IS_OURS.store(true, Ordering::Relaxed);
        Self
    }
}

impl Drop for FenceIsOurs {
    fn drop(&mut self) {
        FENCE_IS_OURS.store(false, Ordering::Relaxed);
    }
}

/// Lets go of everything, and returns what the next daemon should find. One
/// that is stopping ends the sessions too, and nobody is to follow.
pub(super) fn let_go(host: &SharedHost) -> LetGo {
    // The second is set before whoever stops it lets go of the gate.
    let stopping = || SERVICE.leaving() || host.shutting_down();
    // The next daemon needs the fence to start, so this one doesn't leave
    // before it has it for that one.
    let patience = Instant::now() + FENCED;
    let (fence, ours) = loop {
        match AdmissionFence::acquire() {
            Ok(fence) => break (fence, FenceIsOurs::new()),
            Err(_) if stopping() => return LetGo::Stopping,
            Err(error) if error.kind() != io::ErrorKind::WouldBlock => {
                tracing::warn!(%error, "the launch fence can't be held");
                return LetGo::Cant("couldn't prepare to switch versions".into());
            }
            Err(_) if Instant::now() >= patience => {
                return LetGo::Cant("an update is running".into());
            }
            Err(_) => thread::sleep(LOOK_AGAIN),
        }
    };
    let started = Instant::now();
    let polite = started + POLITE;
    // One that is stopped after this ends at once, as if it had been killed
    // right after. The next start takes up its sessions.
    if stopping()
        || !host
            .control_gate()
            .close(polite, polite + INSISTING, stopping)
    {
        tracing::info!("this daemon is stopping, so no other takes its place");
        return LetGo::Stopping;
    }
    let closed = started.elapsed();
    // On its way to the disk while the rest is let go of, which can take all
    // the time there is.
    let unfinished = host.services().unfinished();
    if let Some(unfinished) = &unfinished {
        unfinished.stop_gathering();
    }

    // Before they hear the last word, after which they leave.
    let connected = host.client_standing().connected_pids();
    let (deliveries, terminals, chats, retiring, mut sessions, ending) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let deliveries: Vec<_> = state.clients.values().cloned().collect();
        let terminals: Vec<TerminalHandle> = state
            .terminals
            .values()
            .map(|record| record.handle.clone())
            .filter(|handle| !handle.is_completed())
            .collect();
        let chats: Vec<_> = state.chats.values().map(|chat| chat.handle()).collect();
        let retiring: Vec<_> = state.retiring_providers.values().cloned().collect();
        let sessions = held_sessions(&state);
        (
            deliveries,
            terminals,
            chats,
            retiring,
            sessions,
            ending_chats(&state),
        )
    };
    let modes = (!ending.is_empty()).then(|| save_modes(host, ending));
    for retirement in &retiring {
        retirement.wake();
    }
    for delivery in &deliveries {
        delivery.part(host.proof());
    }
    // Requests still waiting to admit an input to a retained helper must fail
    // cleanly within `ARRIVING` so their client hears that nothing was sent.
    for chat in &chats {
        chat.stop_waiting_for_input();
    }
    stop_reading_output();
    if host.lifecycle().taking_up().awaiting().is_some() {
        // It didn't get to all of them itself.
        sessions.extend(living_sessions().into_iter().map(TerminalId::from_uuid));
    }

    let deadline = Instant::now() + ARRIVING;
    let mut typing = terminals;
    loop {
        typing.retain(|terminal| !terminal.input_written() && !terminal.is_completed());
        if typing.is_empty() || Instant::now() >= deadline {
            break;
        }
        thread::sleep(LOOK_AGAIN);
    }
    let unheard = deliveries
        .iter()
        .filter(|delivery| !delivery.settled_by(deadline))
        .count();
    let remembered = unfinished.is_none_or(|unfinished| unfinished.written_by(deadline));
    let modes_saved = modes.is_none_or(|saved| {
        let left = deadline.saturating_duration_since(Instant::now());
        saved.recv_timeout(left).is_ok()
    });
    let note = Note {
        sessions: sessions.into_iter().map(TerminalId::as_uuid).collect(),
        windows: connected
            .into_iter()
            .filter(|pid| is_window(*pid))
            .collect(),
        unrestored: matches!(host.startup_state(), StartupState::Retained { .. }),
        // Before that it hasn't tried to open everything.
        without: match host.lifecycle().startup_state_for_clients() {
            StartupState::Ready => goes_without(host),
            _ => Vec::new(),
        },
    };
    tracing::info!(
        closed_ms = closed.as_millis() as u64,
        took_ms = started.elapsed().as_millis() as u64,
        sessions = note.sessions.len(),
        windows = note.windows.len(),
        without = ?note.without,
        unwritten_terminals = typing.len(),
        unfinished_connections = unheard,
        remembered,
        modes_saved,
        "let go for the daemon that takes this one's place"
    );
    // The next one goes on with it, and it is never free on the way: whoever
    // had it in between would find nobody serving.
    mem::forget(ours);
    LetGo::Done(note, fence.pass_on())
}

/// The conversations and terminals that go on in processes of their own.
fn held_sessions(state: &HostState) -> Vec<TerminalId> {
    let chats = state
        .chats
        .iter()
        .filter(|(_, record)| record.handle().owns_work() && !record.handle().is_completed())
        .map(|(id, _)| *id);
    let terminals = state
        .terminals
        .iter()
        .filter(|(_, record)| {
            record.handle.holder_identity().is_some() && !record.handle.is_completed()
        })
        .map(|(id, _)| *id);
    chats.chain(terminals).collect()
}

/// The conversations whose process ends with this daemon.
fn ending_chats(state: &HostState) -> Vec<TerminalId> {
    state
        .chats
        .iter()
        .filter(|(_, record)| {
            let handle = record.handle();
            handle.owns_work()
                && !handle.is_completed()
                && handle.native_continuity() == NativeContinuity::ReconnectOnly
        })
        .map(|(id, _)| *id)
        .collect()
}

/// Saves the permission mode each of `chats` has now, for its next process.
/// Says so once that is done: the disk can take longer than there is time.
fn save_modes(host: &SharedHost, chats: Vec<TerminalId>) -> mpsc::Receiver<()> {
    let (done, saved) = mpsc::channel();
    let host = Arc::clone(host);
    let saving = thread::Builder::new()
        .name("last-modes".into())
        .spawn(
            move || match continuation::last_looks(&host, &chats, SAVING) {
                // Nobody waits for it any more where it took too long.
                Ok(()) => drop(done.send(())),
                Err(error) => {
                    tracing::warn!(%error, "cannot save the permission modes chats had last");
                }
            },
        );
    if let Err(error) = saving {
        tracing::warn!(%error, "the permission modes chats had last aren't saved");
    }
    saved
}

/// The saved projects and chats.
const PROJECTS: &str = "projects";
/// The schedules. Whoever can't open them tries again and again.
const SCHEDULES: &str = "schedules";

/// What is saved here that this daemon can't open. It serves without it.
fn goes_without(host: &SharedHost) -> Vec<String> {
    let services = host.services();
    [
        (PROJECTS, services.workspace_registry().is_none()),
        (SCHEDULES, services.schedules().is_none()),
    ]
    .into_iter()
    .filter(|(_, missing)| *missing)
    .map(|(name, _)| name.to_owned())
    .collect()
}

/// Whether a window is connected.
pub(super) fn has_windows(host: &SharedHost) -> bool {
    host.client_standing()
        .connected_pids()
        .into_iter()
        .any(is_window)
}

fn is_window(pid: u32) -> bool {
    crate::process::program_of(pid).is_ok_and(|(program, _)| names_window(&program))
}

fn names_window(program: &Path) -> bool {
    program
        .file_name()
        .and_then(|name| name.to_str())
        // The kernel adds " (deleted)" once the file was replaced.
        .is_some_and(|name| name == "cagents-ui" || name.starts_with("cagents-ui "))
}

/// Sees whether what another daemon had in hand goes on in this one, and tells
/// the supervisor what that means.
pub(super) fn watch_health(
    host: &SharedHost,
    expected: Expected,
    line: Arc<Line>,
) -> io::Result<()> {
    let host = Arc::clone(host);
    thread::Builder::new()
        .name("cagents-trial".into())
        .spawn(move || {
            let in_doubt = matches!(expected, Expected::InDoubt(_));
            let mut waiting = Waiting::new(
                match expected {
                    Expected::ByTrial(Some(note)) | Expected::InDoubt(note) => note,
                    Expected::ByTrial(None) => Note {
                        sessions: living_sessions(),
                        ..Note::default()
                    },
                },
                in_doubt,
            );
            let health = loop {
                match waiting.look(&host) {
                    Health::Coming => thread::sleep(HEALTH_CHECK),
                    health => break health,
                }
            };
            let took_ms = waiting.started.elapsed().as_millis() as u64;
            match health {
                Health::Unwell(_) if in_doubt => {
                    if allow_excuse(&line) {
                        line.excuse();
                    } else {
                        tracing::warn!("doubted version reached the automatic retry limit");
                        line.blame();
                    }
                }
                _ if in_doubt => line.blame(),
                Health::Unwell(unwell) => {
                    tracing::error!(why = %unwell.why, took_ms, "this version doesn't do");
                    // The supervisor can stop this process as soon as it
                    // hears the verdict. Record only the trial that failed,
                    // never the version that came back to check the failure.
                    if !unwell.missing.sessions.is_empty() {
                        let failures = host
                            .lifecycle()
                            .taking_up()
                            .missing_adoptions(&unwell.missing.sessions);
                        crate::diagnostics::record_update_failures(failures);
                    }
                    line.unwell(unwell);
                }
                _ => {
                    tracing::info!(took_ms, "everything goes on in this version");
                    line.healthy();
                }
            }
        })
        .map(drop)
}

/// Records an automatic retry from `in_doubt` against the persisted try budget,
/// returning `false` when the doubted version has already exhausted its tries.
fn allow_excuse(line: &Line) -> bool {
    let Some(program) = line.doubted_program() else {
        return true;
    };
    let Ok((install, _)) = Install::of_running() else {
        return true;
    };
    let Some(root) = any_version::tree_of(program) else {
        return true;
    };
    let Some(name) = root.file_name().and_then(|name| name.to_str()) else {
        return true;
    };
    let Ok(tree) = install.tree(name) else {
        return true;
    };
    if tree.root() != root {
        return true;
    }
    let seen_tries = install
        .state()
        .wanted
        .as_ref()
        .filter(|wanted| !crate::install::network::later(&wanted.version, tree.version()))
        .map(|wanted| wanted.tries);
    if seen_tries.is_some_and(|tries| tries >= super::network::MAX_SWITCH_TRIES) {
        return false;
    }
    if seen_tries.is_some()
        && let Ok(lock) = install.lock()
        && let Ok(false) = install.count_try(&lock, &tree, super::network::MAX_SWITCH_TRIES, None)
    {
        return false;
    }
    true
}

/// The sessions that go on in processes of their own, whoever had them.
fn living_sessions() -> Vec<uuid::Uuid> {
    [Kind::Terminal, Kind::Native]
        .into_iter()
        .flat_map(|kind| {
            holder_registry::observed(kind).unwrap_or_else(|error| {
                tracing::warn!(%error, ?kind, "what still runs can't be read");
                Vec::new()
            })
        })
        .map(|record| record.terminal.as_uuid())
        .collect()
}

/// What is to come back.
struct Waiting {
    /// Without those that have.
    sessions: BTreeSet<TerminalId>,
    /// All that still run. One that is refused later is missing again.
    windows: BTreeSet<u32>,
    /// What failed in the other daemon: its start, and opening these.
    unrestored: bool,
    without: Vec<String>,
    /// Whether this one came back because of that, and looks for whether it
    /// fails here too. One on trial fails only by what didn't fail before it.
    in_doubt: bool,
    started: Instant,
}

#[derive(Debug, PartialEq, Eq)]
enum Health {
    Coming,
    Well,
    Unwell(Unwell),
}

impl Waiting {
    fn new(note: Note, in_doubt: bool) -> Self {
        Self {
            sessions: note
                .sessions
                .into_iter()
                .map(TerminalId::from_uuid)
                .collect(),
            windows: note.windows.into_iter().collect(),
            unrestored: note.unrestored,
            without: note.without,
            in_doubt,
            started: Instant::now(),
        }
    }

    fn look(&mut self, host: &SharedHost) -> Health {
        // Before that it hasn't tried to open everything.
        let startup = host.lifecycle().startup_state_for_clients();
        let open = host.lifecycle().taking_up().is_open();
        {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            self.sessions.retain(|&id| {
                !is_here(&state, Kind::Terminal, id) && !is_here(&state, Kind::Native, id)
            });
        }
        let connected = host.client_standing().connected_pids();
        // Not while the host is locked: each reads a file.
        let gone = self.check_liveness(&connected, helper_lives, is_window);
        let without = goes_without(host);
        self.judge(
            self.started.elapsed(),
            startup,
            open,
            &connected,
            without,
            gone,
        )
    }

    /// Drops helpers and windows that ended while on trial: their end is not
    /// the new version's fault. While in doubt, remembers windows that have
    /// already connected here, and returns whether any expected helper or
    /// window ended before this service could take it up.
    fn check_liveness(
        &mut self,
        connected: &BTreeSet<u32>,
        mut helper_lives: impl FnMut(TerminalId) -> bool,
        mut window_lives: impl FnMut(u32) -> bool,
    ) -> bool {
        if self.in_doubt {
            self.windows.retain(|pid| !connected.contains(pid));
            self.sessions.iter().any(|id| !helper_lives(*id))
                || self.windows.iter().any(|pid| !window_lives(*pid))
        } else {
            self.sessions.retain(|id| helper_lives(*id));
            self.windows.retain(|pid| window_lives(*pid));
            false
        }
    }

    fn judge(
        &self,
        elapsed: Duration,
        startup: StartupState,
        open: bool,
        connected: &BTreeSet<u32>,
        mut without: Vec<String>,
        gone: bool,
    ) -> Health {
        // A returned service in doubt holds its own launch fence and may still
        // be adopting sessions until its start is open; excusing earlier makes
        // `let_go` fail against its own fence and put off the retry.
        if self.in_doubt && !open {
            return Health::Coming;
        }
        if self.in_doubt && gone {
            return Health::Unwell(
                "what was waited for ended before this version took it up".into(),
            );
        }
        without.retain(|name| self.without.contains(name) == self.in_doubt);
        let windows: Vec<u32> = self.windows.difference(connected).copied().collect();
        let started = match startup {
            StartupState::Ready => true,
            StartupState::Restoring { .. } => false,
            StartupState::Retained { .. } if self.unrestored != self.in_doubt => true,
            StartupState::Retained { detail } => {
                return Health::Unwell(Unwell {
                    why: detail,
                    missing: Note {
                        unrestored: true,
                        ..Note::default()
                    },
                });
            }
        };
        if !started {
            // It may not have tried yet.
            without.clear();
        }
        if started && self.sessions.is_empty() && windows.is_empty() && without.is_empty() {
            return Health::Well;
        }
        let lacks = |name: &str| without.iter().any(|lacking| lacking == name);
        // Only what is the reason: the rest may just not have come yet.
        let lacking = |name: &str| Note {
            without: vec![name.to_owned()],
            ..Note::default()
        };
        let (why, missing) = if lacks(PROJECTS) {
            // Nothing tries that again.
            ("it can't open the saved projects".into(), lacking(PROJECTS))
        } else if elapsed >= TAKING_UP && !self.sessions.is_empty() {
            let why = match self.sessions.len() {
                1 => "a running chat or terminal couldn't carry over".into(),
                count => format!("{count} running chats or terminals couldn't carry over"),
            };
            let missing = Note {
                sessions: self.sessions.iter().map(|id| id.as_uuid()).collect(),
                ..Note::default()
            };
            (why, missing)
        } else if elapsed < CONNECTING {
            return Health::Coming;
        } else if lacks(SCHEDULES) {
            ("it can't open the schedules".into(), lacking(SCHEDULES))
        } else {
            let why = match windows.len() {
                0 => "it didn't finish starting".into(),
                1 => "a window didn't connect again".into(),
                count => format!("{count} windows didn't connect again"),
            };
            let missing = Note {
                windows,
                ..Note::default()
            };
            (why, missing)
        };
        Health::Unwell(Unwell { why, missing })
    }
}

/// Whether a process still holds the session. One whose record can't be read
/// counts as living, so that nothing is lost sight of.
fn helper_lives(id: TerminalId) -> bool {
    [Kind::Terminal, Kind::Native]
        .into_iter()
        .any(|kind| holding_process(id, kind).map_or(true, |process| process.is_some()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        host::{
            client::older_clients::OlderClient, control_gate::ControlGate, delivery::DeliveryQueue,
        },
        model::{BootId, HostIncarnation, HostSessionId},
        terminal_ipc::{FrameCodec, MAX_FRAME_BYTES, named::Frame},
    };

    fn queue() -> Arc<DeliveryQueue> {
        Arc::new(DeliveryQueue::new(1, 8))
    }

    fn proof() -> HostSessionProof {
        HostSessionProof {
            host_session_id: HostSessionId::new("session"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        }
    }

    /// What a client that is told `word` receives, before it is read as any
    /// last word is.
    fn read(word: &Outbound) -> Frame<ServerEnvelope> {
        let mut wire = Vec::new();
        word.write(&mut FrameCodec::new(MAX_FRAME_BYTES), &mut wire)
            .unwrap();
        FrameCodec::new(MAX_FRAME_BYTES)
            .read_decoding(&mut wire.as_slice(), Frame::decode)
            .unwrap()
            .unwrap()
    }

    /// Has a thread carry out a request that `act`s at a closed gate, and says
    /// whether its client may hear that it wasn't done.
    fn left_undone(act: impl FnOnce(&ControlGate) + Send + 'static) -> bool {
        let (gate, queue) = (Arc::new(ControlGate::default()), queue());
        let (at_gate, arrived) = mpsc::channel();
        let (close, closed) = mpsc::channel();
        let theirs = (Arc::clone(&gate), Arc::clone(&queue));
        thread::spawn(move || {
            let (gate, queue) = theirs;
            let _request = carry_out(queue.take().unwrap());
            act(&gate);
            at_gate.send(()).unwrap();
            closed.recv().unwrap();
            let _shared = gate.shared();
            unreachable!("the gate is closed");
        });
        arrived.recv().unwrap();
        assert!(gate.close(Instant::now(), Instant::now(), || false));
        close.send(()).unwrap();
        queue.part(&proof());
        // The thread never answers, so this waits for its place in the queue.
        let deadline = Instant::now() + Duration::from_millis(200);
        while !queue.is_closed() && Instant::now() < deadline {
            thread::sleep(LOOK_AGAIN);
        }
        queue.is_closed()
    }

    #[test]
    fn a_request_that_never_got_past_the_gate_was_left_undone() {
        assert!(left_undone(|_| {}));
    }

    #[test]
    fn a_request_that_got_past_the_gate_once_may_have_been_done() {
        assert!(!left_undone(|gate| drop(gate.shared())));
    }

    #[test]
    fn the_last_word_follows_the_answer_in_hand_and_ends_the_connection() {
        let queue = queue();
        let request = queue.take().unwrap();
        queue.part(&proof());
        assert!(!queue.is_closed());
        assert!(queue.take().is_none(), "nothing more is taken in hand");
        queue
            .push(ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(7),
                proof: proof(),
                message: ServerMessage::CandidatesChanged,
            })
            .unwrap();
        drop(request);

        assert_eq!(queue.pop().unwrap().wire().request_id, Some(7));
        assert!(matches!(
            read(&queue.pop().unwrap()),
            Frame::Baseline(word) if matches!(word.message, ServerMessage::HostShuttingDown)
        ));
        assert!(queue.pop().is_none());
    }

    #[test]
    fn a_client_that_knows_the_last_word_hears_it_by_name() {
        let queue = queue();
        // It is in the middle of its greeting, and its offer is read last.
        let greeting = queue.take().unwrap();
        queue.part(&proof());
        queue.knows_last_word();
        drop(greeting);

        assert!(matches!(
            read(&queue.pop().unwrap()),
            Frame::Named(word) if Leaving::is_said_by(&word) && word.version == PROTOCOL_VERSION
        ));
        assert!(queue.pop().is_none());
    }

    #[test]
    fn an_older_client_hears_the_last_word_in_its_own_protocol() {
        let queue = queue();
        queue.speak_older(OlderClient::knowing(7, 7, 2));
        queue.knows_last_word();
        queue.part(&proof());

        assert!(matches!(
            read(&queue.pop().unwrap()),
            Frame::Named(word) if Leaving::is_said_by(&word) && word.version == 7
        ));
        assert!(queue.pop().is_none());
    }

    #[test]
    fn a_version_is_well_once_every_session_and_window_is_back() {
        let id = TerminalId::new();
        let mut waiting = Waiting::new(
            Note {
                sessions: vec![id.as_uuid()],
                windows: vec![1],
                ..Note::default()
            },
            false,
        );
        let judge = |waiting: &Waiting, elapsed, connected: &[u32]| {
            let connected = connected.iter().copied().collect();
            waiting.judge(
                elapsed,
                StartupState::Ready,
                true,
                &connected,
                Vec::new(),
                false,
            )
        };
        assert_eq!(judge(&waiting, Duration::ZERO, &[1]), Health::Coming);
        assert_eq!(
            judge(&waiting, TAKING_UP, &[]),
            Health::Unwell(Unwell {
                why: "a running chat or terminal couldn't carry over".into(),
                missing: Note {
                    sessions: vec![id.as_uuid()],
                    ..Note::default()
                },
            })
        );
        let second = TerminalId::new();
        let multiple = Waiting::new(
            Note {
                sessions: vec![id.as_uuid(), second.as_uuid()],
                ..Note::default()
            },
            false,
        );
        let mut expected_sessions = vec![id.as_uuid(), second.as_uuid()];
        expected_sessions.sort();
        let mut actual = judge(&multiple, TAKING_UP, &[]);
        if let Health::Unwell(unwell) = &mut actual {
            unwell.missing.sessions.sort();
        }
        assert_eq!(
            actual,
            Health::Unwell(Unwell {
                why: "2 running chats or terminals couldn't carry over".into(),
                missing: Note {
                    sessions: expected_sessions,
                    ..Note::default()
                },
            })
        );
        waiting.sessions.clear();
        assert_eq!(judge(&waiting, TAKING_UP, &[2]), Health::Coming);
        assert_eq!(
            judge(&waiting, CONNECTING, &[2]),
            Health::Unwell(Unwell {
                why: "a window didn't connect again".into(),
                missing: Note {
                    windows: vec![1],
                    ..Note::default()
                },
            })
        );
        assert_eq!(judge(&waiting, Duration::ZERO, &[1, 2]), Health::Well);
        let restoring = StartupState::Restoring { awaiting: 1 };
        assert_eq!(
            waiting.judge(
                Duration::ZERO,
                restoring,
                false,
                &BTreeSet::from([1]),
                Vec::new(),
                false,
            ),
            Health::Coming
        );
    }

    #[test]
    fn a_start_that_failed_counts_unless_it_failed_before_too() {
        let judge = |unrestored, in_doubt| {
            let note = Note {
                unrestored,
                ..Note::default()
            };
            Waiting::new(note, in_doubt).judge(
                Duration::ZERO,
                StartupState::Retained {
                    detail: "a chat's helper is out of reach".into(),
                },
                true,
                &BTreeSet::new(),
                Vec::new(),
                false,
            )
        };
        let failed = Health::Unwell(Unwell {
            why: "a chat's helper is out of reach".into(),
            missing: Note {
                unrestored: true,
                ..Note::default()
            },
        });
        assert_eq!(judge(false, false), failed);
        assert_eq!(judge(true, false), Health::Well);
        // One that came back has the same failure, so the other wasn't at
        // fault for it. What was in the other's way is all that counts.
        assert_eq!(judge(true, true), failed);
        assert_eq!(judge(false, true), Health::Well);
    }

    #[test]
    fn a_version_that_cannot_open_what_the_one_before_could_does_not_do() {
        let judge = |theirs: &[&str], in_doubt, elapsed, startup, own: &[&str]| {
            let names = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
            let note = Note {
                without: names(theirs),
                ..Note::default()
            };
            Waiting::new(note, in_doubt).judge(
                elapsed,
                startup,
                true,
                &BTreeSet::new(),
                names(own),
                false,
            )
        };
        let lacks = |why: &str, name: &str| {
            Health::Unwell(Unwell {
                why: why.into(),
                missing: Note {
                    without: vec![name.into()],
                    ..Note::default()
                },
            })
        };
        let no_projects = lacks("it can't open the saved projects", PROJECTS);
        let ready = StartupState::Ready;
        let at_once = Duration::ZERO;
        assert_eq!(
            judge(&[], false, at_once, ready.clone(), &[PROJECTS]),
            no_projects
        );
        assert_eq!(
            judge(&[PROJECTS], false, at_once, ready.clone(), &[PROJECTS]),
            Health::Well
        );
        assert_eq!(
            judge(&[PROJECTS], true, at_once, ready.clone(), &[PROJECTS]),
            no_projects
        );
        assert_eq!(
            judge(&[PROJECTS], true, at_once, ready.clone(), &[SCHEDULES]),
            Health::Well
        );
        // They are opened last, and tried again.
        let restoring = StartupState::Restoring { awaiting: 1 };
        assert_eq!(
            judge(&[], false, at_once, restoring, &[SCHEDULES]),
            Health::Coming
        );
        assert_eq!(
            judge(&[], false, TAKING_UP, ready.clone(), &[SCHEDULES]),
            Health::Coming
        );
        assert_eq!(
            judge(&[], false, CONNECTING, ready, &[SCHEDULES]),
            lacks("it can't open the schedules", SCHEDULES)
        );
    }

    #[test]
    fn a_window_is_known_by_its_program() {
        assert!(names_window(Path::new("/a/bin/cagents-ui")));
        assert!(names_window(Path::new("/a/bin/cagents-ui (deleted)")));
        assert!(!names_window(Path::new("/a/bin/cagents")));
    }

    #[test]
    fn a_returned_service_in_doubt_waits_for_its_own_start_and_excuses_ended_work() {
        let id = TerminalId::new();
        let mut waiting = Waiting::new(
            Note {
                sessions: vec![id.as_uuid()],
                ..Note::default()
            },
            true,
        );
        // While its own start is not open yet (holding its launch fence), it
        // must not excuse early even past TAKING_UP.
        assert_eq!(
            waiting.judge(
                TAKING_UP,
                StartupState::Restoring { awaiting: 1 },
                false,
                &BTreeSet::new(),
                Vec::new(),
                false,
            ),
            Health::Coming
        );
        // If the missing helper died before this service took it up, it must
        // excuse the other version rather than blame it.
        let gone = waiting.check_liveness(&BTreeSet::new(), |_| false, |_| true);
        assert!(gone);
        assert_eq!(
            waiting.judge(
                Duration::ZERO,
                StartupState::Restoring { awaiting: 1 },
                false,
                &BTreeSet::new(),
                Vec::new(),
                gone,
            ),
            Health::Coming
        );
        assert!(matches!(
            waiting.judge(
                Duration::ZERO,
                StartupState::Ready,
                true,
                &BTreeSet::new(),
                Vec::new(),
                gone,
            ),
            Health::Unwell(_)
        ));

        // Same for a window that closed before reconnecting to the returned
        // service, whereas one that did connect proves the other version was
        // at fault even if closed later.
        let mut closed_before_connect = Waiting::new(
            Note {
                windows: vec![42],
                ..Note::default()
            },
            true,
        );
        let gone = closed_before_connect.check_liveness(&BTreeSet::new(), |_| true, |_| false);
        assert!(gone);
        assert!(matches!(
            closed_before_connect.judge(
                Duration::ZERO,
                StartupState::Ready,
                true,
                &BTreeSet::new(),
                Vec::new(),
                gone,
            ),
            Health::Unwell(_)
        ));

        let mut connected_then_closed = Waiting::new(
            Note {
                windows: vec![42],
                ..Note::default()
            },
            true,
        );
        assert!(!connected_then_closed.check_liveness(&BTreeSet::from([42]), |_| true, |_| true));
        assert!(!connected_then_closed.check_liveness(&BTreeSet::new(), |_| true, |_| false));
        assert_eq!(
            connected_then_closed.judge(
                Duration::ZERO,
                StartupState::Ready,
                true,
                &BTreeSet::new(),
                Vec::new(),
                false,
            ),
            Health::Well
        );
    }
}
