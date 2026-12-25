//! Letting go of everything for the daemon that takes this one's place, and
//! seeing that everything goes on there.
//!
//! Terminals and conversations run in processes of their own, and saved data
//! is as a crash would leave it at every moment, so there is nothing to take
//! apart. What a crash would lose is what this daemon had only in its hands:
//! requests it was carrying out, input on its way to a terminal, output
//! between the terminal and its record. [`let_go`] finishes those, or tells
//! the client that a request wasn't taken, so that it can ask the next daemon
//! the same. Whatever doesn't finish in time is left as a crash leaves it.

use super::{
    delivery::InHand,
    state::{ClientId, SharedHost},
};
use crate::{
    daemon::{
        holder_registry::{self, Kind, holding_process},
        supervision::SERVICE,
    },
    model::{HostSessionProof, TerminalId},
    supervisor::{Expected, Line, Note, Unwell},
    terminal::{TerminalHandle, stop_reading_output},
    terminal_ipc::{PROTOCOL_VERSION, ServerEnvelope, ServerMessage, StartupState},
};
use std::{
    cell::RefCell,
    collections::BTreeSet,
    io,
    marker::PhantomData,
    path::Path,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

/// How long requests may take before new ones have to wait for them.
const POLITE: Duration = Duration::from_secs(1);
/// How long they may take after that before they are left behind.
const INSISTING: Duration = Duration::from_millis(1500);
/// How long input, answers and records on their way may take to arrive.
const ARRIVING: Duration = Duration::from_millis(300);
const LOOK_AGAIN: Duration = Duration::from_millis(2);

/// How often a daemon on trial looks whether everything goes on.
const HEALTH_CHECK: Duration = Duration::from_millis(250);
/// How long it may take a session whose helper lives to be taken up.
const TAKING_UP: Duration = Duration::from_secs(30);
/// How long it may take a window that still runs to connect again. The
/// supervisor hears why before its own patience ends.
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

/// What a client hears last. From a daemon that lets go it means that whatever
/// this one hasn't answered, it hasn't done.
pub(super) fn last_word(proof: &HostSessionProof) -> ServerEnvelope {
    ServerEnvelope {
        version: PROTOCOL_VERSION,
        request_id: None,
        proof: proof.clone(),
        message: ServerMessage::HostShuttingDown,
    }
}

/// Lets go of everything, and returns what the next daemon should find. This
/// process has to end afterwards. `None` if it is stopping: then it ends the
/// sessions too, and nobody is to follow.
pub(super) fn let_go(host: &SharedHost) -> Option<Note> {
    let started = Instant::now();
    let polite = started + POLITE;
    // The second is set before whoever stops it lets go of the gate.
    let stopping = || SERVICE.leaving() || host.shutting_down();
    // One that is stopped after this ends at once, as if it had been killed
    // right after. The next start takes up its sessions.
    if stopping()
        || !host
            .control_gate()
            .close(polite, polite + INSISTING, stopping)
    {
        tracing::info!("this daemon is stopping, so no other takes its place");
        return None;
    }
    let closed = started.elapsed();

    let (deliveries, terminals, sessions, clients) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let deliveries: Vec<_> = state.clients.values().cloned().collect();
        let clients: Vec<_> = state.clients.keys().copied().collect();
        let terminals: Vec<TerminalHandle> = state
            .terminals
            .values()
            .map(|record| record.handle.clone())
            .filter(|handle| !handle.is_completed())
            .collect();
        let sessions = held_sessions(&state);
        (deliveries, terminals, sessions, clients)
    };
    for delivery in &deliveries {
        delivery.part(last_word(host.proof()));
    }
    stop_reading_output();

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
    let remembered = host
        .services()
        .unfinished()
        .is_none_or(|unfinished| unfinished.written_by(deadline));
    let note = Note {
        sessions: sessions.into_iter().map(TerminalId::as_uuid).collect(),
        windows: windows(host, &clients).into_iter().collect(),
    };
    tracing::info!(
        closed_ms = closed.as_millis() as u64,
        took_ms = started.elapsed().as_millis() as u64,
        sessions = note.sessions.len(),
        windows = note.windows.len(),
        unwritten_terminals = typing.len(),
        unfinished_connections = unheard,
        remembered,
        "let go for the daemon that takes this one's place"
    );
    Some(note)
}

/// The conversations and terminals that go on in processes of their own.
fn held_sessions(state: &super::state::HostState) -> Vec<TerminalId> {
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

/// The processes of the windows among `clients`.
fn windows(host: &SharedHost, clients: &[ClientId]) -> BTreeSet<u32> {
    clients
        .iter()
        .filter_map(|client| host.client_standing().peer_pid(*client))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|pid| is_window(*pid))
        .collect()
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
            let mut waiting = Waiting::new(match expected {
                Expected::ByTrial(Some(note)) | Expected::InDoubt(note) => note,
                Expected::ByTrial(None) => Note {
                    sessions: living_sessions(),
                    windows: Vec::new(),
                },
            });
            let health = loop {
                match waiting.look(&host) {
                    Health::Coming => thread::sleep(HEALTH_CHECK),
                    health => break health,
                }
            };
            let took_ms = waiting.started.elapsed().as_millis() as u64;
            match health {
                Health::Unwell(_) if in_doubt => line.excuse(),
                _ if in_doubt => line.blame(),
                Health::Unwell(unwell) => {
                    tracing::error!(why = %unwell.why, took_ms, "this version doesn't do");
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

/// What is still to come back.
struct Waiting {
    sessions: BTreeSet<TerminalId>,
    windows: BTreeSet<u32>,
    started: Instant,
}

#[derive(Debug, PartialEq, Eq)]
enum Health {
    Coming,
    Well,
    Unwell(Unwell),
}

impl Waiting {
    fn new(note: Note) -> Self {
        Self {
            sessions: note
                .sessions
                .into_iter()
                .map(TerminalId::from_uuid)
                .collect(),
            windows: note.windows.into_iter().collect(),
            started: Instant::now(),
        }
    }

    fn look(&mut self, host: &SharedHost) -> Health {
        if let StartupState::Retained { detail } = host.startup_state() {
            return Health::Unwell(detail.into());
        }
        {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            self.sessions
                .retain(|id| !state.chats.contains_key(id) && !state.terminals.contains_key(id));
        }
        // Not while the host is locked: each reads a file.
        self.sessions.retain(|id| helper_lives(*id));
        let connected = host.client_standing().peer_pids();
        self.windows
            .retain(|pid| !connected.contains(pid) && is_window(*pid));
        self.judge(
            self.started.elapsed(),
            host.startup_state() == StartupState::Ready,
        )
    }

    fn judge(&self, elapsed: Duration, ready: bool) -> Health {
        if ready && self.sessions.is_empty() && self.windows.is_empty() {
            return Health::Well;
        }
        let why = if elapsed >= TAKING_UP && !self.sessions.is_empty() {
            match self.sessions.len() {
                1 => "a running session wasn't taken up".into(),
                count => format!("{count} running sessions weren't taken up"),
            }
        } else if elapsed >= CONNECTING {
            match self.windows.len() {
                0 => "it didn't finish starting".into(),
                1 => "a window didn't connect again".into(),
                count => format!("{count} windows didn't connect again"),
            }
        } else {
            return Health::Coming;
        };
        Health::Unwell(Unwell {
            why,
            missing: Note {
                sessions: self.sessions.iter().map(|id| id.as_uuid()).collect(),
                windows: self.windows.iter().copied().collect(),
            },
        })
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
        host::{control_gate::ControlGate, delivery::DeliveryQueue},
        model::{BootId, HostIncarnation, HostSessionId},
    };
    use std::sync::mpsc;

    fn queue() -> Arc<DeliveryQueue> {
        Arc::new(DeliveryQueue::new(1, 8))
    }

    fn word() -> ServerEnvelope {
        last_word(&HostSessionProof {
            host_session_id: HostSessionId::new("session"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        })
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
        queue.part(word());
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
        queue.part(word());
        assert!(!queue.is_closed());
        assert!(queue.take().is_none(), "nothing more is taken in hand");
        queue
            .push(ServerEnvelope {
                request_id: Some(7),
                message: ServerMessage::CandidatesChanged,
                ..word()
            })
            .unwrap();
        drop(request);

        assert_eq!(queue.pop().unwrap().wire().request_id, Some(7));
        assert!(matches!(
            queue.pop().unwrap().into_message(),
            ServerMessage::HostShuttingDown
        ));
        assert!(queue.pop().is_none());
    }

    #[test]
    fn a_version_is_well_once_every_session_and_window_is_back() {
        let id = TerminalId::new();
        let mut waiting = Waiting::new(Note {
            sessions: vec![id.as_uuid()],
            windows: vec![1],
        });
        assert_eq!(waiting.judge(Duration::ZERO, true), Health::Coming);
        assert_eq!(
            waiting.judge(TAKING_UP, true),
            Health::Unwell(Unwell {
                why: "a running session wasn't taken up".into(),
                missing: Note {
                    sessions: vec![id.as_uuid()],
                    windows: vec![1],
                },
            })
        );
        waiting.sessions.clear();
        assert_eq!(waiting.judge(TAKING_UP, true), Health::Coming);
        assert_eq!(
            waiting.judge(CONNECTING, true),
            Health::Unwell(Unwell {
                why: "a window didn't connect again".into(),
                missing: Note {
                    sessions: Vec::new(),
                    windows: vec![1],
                },
            })
        );
        waiting.windows.clear();
        assert_eq!(waiting.judge(Duration::ZERO, false), Health::Coming);
        assert_eq!(waiting.judge(Duration::ZERO, true), Health::Well);
    }

    #[test]
    fn a_window_is_known_by_its_program() {
        assert!(names_window(Path::new("/a/bin/cagents-ui")));
        assert!(names_window(Path::new("/a/bin/cagents-ui (deleted)")));
        assert!(!names_window(Path::new("/a/bin/cagents")));
    }
}
