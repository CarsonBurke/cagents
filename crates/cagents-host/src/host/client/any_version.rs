//! Answers the five questions that any version of cagents can ask; see
//! [`crate::terminal_ipc::any_version`].

use std::{
    cell::LazyCell,
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::OnceLock,
    time::{Duration, Instant},
};

use super::{CustodyReply, HandshakeReader, Peer, process_wire_request};
use crate::{
    agent_execution::{self, directory::Surface},
    host::{
        agent_execution::{Live, live_sessions, registry},
        state::{ClientId, SharedHost},
    },
    terminal_ipc::{
        ClientRequest, PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode, SHUTDOWN_VERSION,
        ServerResponse, ShutdownOperation, ShutdownOutcome, ShutdownState, StartupState,
        any_version::{
            Accepted, Answer, Ask, HELLO, Hello, Refused, STATUS, STOP, Session, Status, WORK,
            Work, read_ask, write_any_version,
        },
    },
};

/// How long a connection may go without its next question.
const PATIENCE: Duration = Duration::from_secs(5);

/// What this service can be asked.
const ASKS: [&str; 4] = [HELLO, STATUS, WORK, STOP];

/// More than any person has open, and what one answer surely holds.
const MOST_SESSIONS: usize = 1000;
const NAME_BYTES: usize = 300;

/// Answers `ask` and what follows it on the same connection. `peer` is looked
/// up only for a question that not everyone may ask, as `hello` can come many
/// times a second.
pub(super) fn serve<F: FnOnce() -> Peer>(
    host: &SharedHost,
    client: ClientId,
    stream: &UnixStream,
    mut ask: Ask,
    peer: &LazyCell<Peer, F>,
) {
    loop {
        let none = Answer::default();
        let answer = match ask.ask.as_str() {
            HELLO => Answer {
                hello: Some(hello(host)),
                ..none
            },
            STATUS => Answer {
                status: Some(status(host)),
                ..none
            },
            WORK | STOP if peer.requires_session_authority => Answer {
                refused: Some(Refused {
                    why: "An agent's own programs can't ask for this; use the cagents command"
                        .into(),
                    retry: false,
                }),
                ..none
            },
            WORK => Answer {
                work: Some(work(host)),
                ..none
            },
            STOP => match stop(host, client, stream, ask.anyway) {
                Ok(()) => return,
                Err(refused) => Answer {
                    refused: Some(refused),
                    ..none
                },
            },
            word => Answer {
                unsupported: Some(word.to_owned()),
                ..none
            },
        };
        if !reply(stream, &answer) {
            return;
        }
        ask = match read_ask(&mut HandshakeReader {
            stream,
            deadline: Instant::now() + PATIENCE,
        }) {
            Ok(Some(ask)) => ask,
            _ => return,
        };
    }
}

fn reply(mut stream: &UnixStream, answer: &Answer) -> bool {
    write_any_version(&mut stream, answer).is_ok()
}

fn hello(host: &SharedHost) -> Hello {
    Hello {
        version: crate::version().into(),
        protocol: PROTOCOL_VERSION,
        oldest_protocol: PROTOCOL_VERSION,
        tree: tree(),
        pid: std::process::id(),
        serving: serving(host),
        asks: ASKS.map(str::to_owned).into(),
    }
}

/// Whether ordinary requests are admitted.
fn serving(host: &SharedHost) -> bool {
    host.startup_state() == StartupState::Ready && host.shutdown_state() == ShutdownState::Running
}

/// The folder of the version that runs, whose `bin` holds this executable.
fn tree() -> Option<PathBuf> {
    static TREE: OnceLock<Option<PathBuf>> = OnceLock::new();
    TREE.get_or_init(|| {
        let executable = crate::process::current_executable().ok()?;
        let bin = executable.parent()?;
        if bin.file_name()? != "bin" {
            return None;
        }
        in_json(bin.parent()?.to_owned())
    })
    .clone()
}

/// JSON has no way to say a path that isn't Unicode.
fn in_json(path: PathBuf) -> Option<PathBuf> {
    path.to_str().is_some().then_some(path)
}

fn status(host: &SharedHost) -> Status {
    let (returning, startup_trouble) = match host.startup_state() {
        StartupState::Ready => (0, None),
        StartupState::Restoring { awaiting } => (awaiting, None),
        StartupState::Retained { detail } => (0, Some(detail)),
    };
    let shutdown = host.shutdown_state();
    let trouble = match shutdown {
        ShutdownState::CleanupFailed { .. } => {
            Some("It could not end everything it runs, so it could not stop".to_owned())
        }
        ShutdownState::Running | ShutdownState::Draining => startup_trouble,
    };
    let mut status = Status {
        serving: serving(host),
        stopping: shutdown != ShutdownState::Running,
        returning,
        trouble,
        ..Status::default()
    };
    for live in live_sessions(host) {
        match live.surface {
            Surface::Chat => status.chats += 1,
            Surface::Terminal => status.terminals += 1,
        }
        match state(&live) {
            Some(Session::WORKING) => status.working += 1,
            Some(Session::WAITING) => status.waiting += 1,
            _ => {}
        }
    }
    status
}

/// What is known of a session, in the contract's words.
fn state(live: &Live) -> Option<&'static str> {
    let state = live.state.observed(live.provider)?;
    if state.waits_on_user() {
        Some(Session::WAITING)
    } else if state.goes_on() {
        Some(Session::WORKING)
    } else if state.at_rest() {
        Some(Session::IDLE)
    } else {
        None
    }
}

fn work(host: &SharedHost) -> Work {
    let mut live = live_sessions(host);
    // What goes on comes first, should there be more than fit.
    live.sort_by_key(|live| !live.holds_work());
    let more = live.len().saturating_sub(MOST_SESSIONS);
    live.truncate(MOST_SESSIONS);
    // The chats' own names, without those the store has for them, are better
    // than no answer.
    let registry = registry(host).ok();
    let registry = registry
        .as_ref()
        .map(|registry| registry.lock().unwrap_or_else(|p| p.into_inner()));
    Work {
        sessions: live
            .into_iter()
            .map(|live| Session {
                id: live.id.to_string(),
                kind: match live.surface {
                    Surface::Chat => "chat",
                    Surface::Terminal => "terminal",
                }
                .into(),
                name: match &registry {
                    Some(registry) => live.shown_name(registry),
                    None => live.title.clone().or_else(|| live.terminal_title.clone()),
                }
                .map(|mut name| {
                    agent_execution::truncate(&mut name, NAME_BYTES);
                    name
                }),
                state: state(&live).map(str::to_owned),
                agent: live.provider.map(|provider| provider.label().to_owned()),
                directory: in_json(live.directory),
            })
            .collect(),
        more: more as u64,
    }
}

/// Stops as `cagents daemon stop` does, and answers that it does.
fn stop(
    host: &SharedHost,
    client: ClientId,
    stream: &UnixStream,
    anyway: bool,
) -> Result<(), Refused> {
    // The exit waits for this answer.
    let _reply = CustodyReply::new(host, client).map_err(Refused::from)?;
    let ask = |operation| {
        process_wire_request(
            host,
            client,
            ClientRequest::ShutdownV1 {
                version: SHUTDOWN_VERSION,
                operation,
            },
            Some(stream),
            None,
        )
        .map_err(|failure| failure.reply())
        .and_then(|(response, ..)| {
            response
                .decode()
                .map_err(|error| ProtocolError::new(ProtocolErrorCode::Internal, error, false))
        })
        .map_err(Refused::from)
    };
    let outcome = match host.shutdown_state() {
        // Already accepted.
        ShutdownState::Draining => {
            ServerResponse::ShutdownOutcome(ShutdownOutcome::AlreadyShuttingDown)
        }
        // It is to end, and this has it try again.
        ShutdownState::CleanupFailed { .. } => ask(ShutdownOperation::Stop {
            require_empty: false,
            expected_generation: None,
        })?,
        ShutdownState::Running => match ask(ShutdownOperation::Preflight)? {
            ServerResponse::ShutdownPreflight(preflight) => {
                // Read after the preflight, whose confirmation fails if a
                // session comes or goes from then on.
                if !anyway && let Some(why) = loss(&status(host)) {
                    return Err(Refused { why, retry: false });
                }
                ask(ShutdownOperation::Confirm {
                    capability: preflight.capability,
                })?
            }
            response => response,
        },
    };
    let why = match outcome {
        ServerResponse::ShutdownOutcome(ShutdownOutcome::Accepted { .. }) => {
            reply(stream, &accepted());
            host.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .request_shutdown();
            crate::daemon::wake();
            return Ok(());
        }
        ServerResponse::ShutdownOutcome(ShutdownOutcome::AlreadyShuttingDown) => {
            reply(stream, &accepted());
            return Ok(());
        }
        ServerResponse::ShutdownOutcome(ShutdownOutcome::InventoryChanged { .. }) => {
            "Something started or ended just now; ask again"
        }
        _ => "The background service can't stop now",
    };
    Err(Refused {
        why: why.into(),
        retry: true,
    })
}

fn accepted() -> Answer {
    Answer {
        stop: Some(Accepted { accepted: true }),
        ..Answer::default()
    }
}

/// What a stop would end for good or interrupt, in a sentence. A chat at rest
/// comes back with the next start.
fn loss(status: &Status) -> Option<String> {
    let counted = |count: u64, one: &str, many: &str| match count {
        0 => None,
        1 => Some(format!("1 {one}")),
        count => Some(format!("{count} {many}")),
    };
    let ended = counted(status.terminals, "terminal", "terminals")
        .map(|terminals| format!("end {terminals}"));
    let interrupted = counted(
        status.working + status.waiting,
        "agent that hasn't finished",
        "agents that haven't finished",
    )
    .map(|agents| format!("interrupt {agents}"));
    let loss = [ended, interrupted]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" and ");
    (!loss.is_empty()).then(|| format!("Stopping would {loss}"))
}

#[cfg(test)]
mod tests;
