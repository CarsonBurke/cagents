//! Answers the questions that any version of cagents can ask; see
//! [`crate::terminal_ipc::any_version`].

use std::{
    cell::LazyCell,
    collections::{BTreeMap, BTreeSet},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::OnceLock,
    time::{Duration, Instant},
};

use super::{
    CustodyReply, HandshakeReader, Peer, control_gate, ensure_upgrade_cleanup_reconciled,
    process_wire_request, request_abandoned,
};
use crate::{
    agent::ActivityState,
    agent_execution::{self, directory::Surface},
    host::{
        agent_execution::{Live, everything_live, registry},
        chat::capacity::is_handed_work,
        network, next_version,
        parting::has_windows,
        state::{ClientId, SharedHost},
        taking_up::Needs,
    },
    install::Install,
    model::TerminalId,
    supervisor::CantReplace,
    terminal_ipc::{
        ClientRequest, OLDEST_PROTOCOL, PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode,
        SHUTDOWN_VERSION, ServerResponse, ShutdownOperation, ShutdownOutcome, ShutdownState,
        StartupState,
        any_version::{
            Accepted, Answer, Asked, HELLO, Hello, PREPARE, Refused, STATUS, STOP, Session, Status,
            UPDATE, UpdateFailed, WINDOW_FAILED, WORK, Work, read_ask, write_any_version,
        },
    },
};

/// How long a connection may go without its next question.
const PATIENCE: Duration = Duration::from_secs(5);

/// What this service can be asked.
const ASKS: [&str; 7] = [HELLO, STATUS, WORK, STOP, PREPARE, UPDATE, WINDOW_FAILED];

/// More than any person has open, and what one answer surely holds.
const MOST_SESSIONS: usize = 1000;
const NAME_BYTES: usize = 300;

/// How long a stop waits for the requests that are being answered, which may
/// start something.
const STOP_PATIENCE: Duration = Duration::from_millis(2500);

/// As much of a word this service doesn't know as is worth saying back.
const WORD_BYTES: usize = 60;

/// Answers `ask` and what follows it on the same connection. `peer` is looked
/// up only for a question that not everyone may ask, as `hello` can come many
/// times a second.
pub(super) fn serve<F: FnOnce() -> Peer>(
    host: &SharedHost,
    client: ClientId,
    stream: &UnixStream,
    mut asked: Asked,
    peer: &LazyCell<Peer, F>,
) {
    loop {
        let none = Answer::default();
        let ask = match asked {
            Ok(ask) => ask,
            Err(refused) => {
                reply(
                    stream,
                    &Answer {
                        refused: Some(refused),
                        ..none
                    },
                );
                return;
            }
        };
        // Which sessions there are, and which of them the peer runs in, is
        // known only once they are taken up.
        let admitted = match ask.ask.as_str() {
            WORK | STOP => host
                .lifecycle()
                .taking_up()
                .wait_for(host, Needs::Everything),
            _ => Ok(()),
        };
        let answer = match ask.ask.as_str() {
            WORK | STOP if admitted.is_err() => Answer {
                refused: admitted.err().map(Refused::from),
                ..none
            },
            HELLO => Answer {
                hello: Some(hello(host)),
                ..none
            },
            STATUS => {
                let mut status = status(host);
                if let Some(handle) = host.services().next_version() {
                    status.next = handle.next();
                    status.preparing = handle.preparing();
                }
                Answer {
                    status: Some(status),
                    ..none
                }
            }
            WORK | STOP | PREPARE | UPDATE | WINDOW_FAILED if peer.requires_session_authority => {
                Answer {
                    refused: Some(Refused::because(
                        Refused::CALLER,
                        "An agent's own programs can't ask for this; use the cagents command",
                    )),
                    ..none
                }
            }
            WORK => Answer {
                work: Some(work(host)),
                ..none
            },
            PREPARE => match prepare(host, ask.version.as_deref()) {
                Ok(()) => Answer {
                    prepare: Some(Accepted { accepted: true }),
                    ..none
                },
                Err(refused) => Answer {
                    refused: Some(refused),
                    ..none
                },
            },
            STOP => match stop(host, client, stream, ask.anyway) {
                Ok(()) => return,
                Err(refused) => Answer {
                    refused: Some(refused),
                    ..none
                },
            },
            UPDATE => match update(host, ask.to.as_deref()) {
                Ok(()) => Answer {
                    update: Some(Accepted { accepted: true }),
                    ..none
                },
                Err(refused) => Answer {
                    refused: Some(refused),
                    ..none
                },
            },
            WINDOW_FAILED => Answer {
                window_failed: Some(Accepted {
                    accepted: window_failed(host, ask.to.as_deref(), ask.why),
                }),
                ..none
            },
            _ => {
                let mut word = ask.ask;
                agent_execution::truncate(&mut word, WORD_BYTES);
                Answer {
                    unsupported: Some(word),
                    ..none
                }
            }
        };
        if !reply(stream, &answer) {
            return;
        }
        asked = match read_ask(&mut HandshakeReader {
            stream,
            deadline: Instant::now() + PATIENCE,
        }) {
            Ok(Some(asked)) => asked,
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
        oldest_protocol: OLDEST_PROTOCOL,
        tree: tree(),
        pid: std::process::id(),
        turn: host.turn(),
        serving: serving(host),
        asks: ASKS.map(str::to_owned).into(),
    }
}

/// Whether ordinary requests are admitted.
fn serving(host: &SharedHost) -> bool {
    host.lifecycle().startup_state_for_clients() == StartupState::Ready
        && host.shutdown_state() == ShutdownState::Running
}

/// The folder of the version that runs, whose `bin` holds this executable.
fn tree() -> Option<PathBuf> {
    static TREE: OnceLock<Option<PathBuf>> = OnceLock::new();
    TREE.get_or_init(|| tree_of(crate::process::current_executable().ok()?))
        .clone()
}

/// The folder of the version that `program` belongs to.
pub(in crate::host) fn tree_of(program: PathBuf) -> Option<PathBuf> {
    let bin = program.parent()?;
    if bin.file_name()? != "bin" {
        return None;
    }
    Some(bin.parent()?.to_owned())
}

/// Gets the newest version ready, or `version` first.
fn prepare(host: &SharedHost, version: Option<&str>) -> Result<(), Refused> {
    let refused = |why: String| Refused {
        why,
        retry: !serving(host),
        reason: None,
    };
    match host.services().next_version() {
        Some(handle) => handle.ask(version).map_err(refused),
        None if next_version::updates_itself() => Err(refused(
            "This cagents can't get a new version ready at the moment".into(),
        )),
        None => Err(Refused::because(
            Refused::INSTALLER,
            "This cagents wasn't installed by its own installer, so it can't get a new version \
             itself",
        )),
    }
}

/// What a stop needs to know. A question for the status also gets what is to
/// come after this version, which has to be read from the disk.
fn status(host: &SharedHost) -> Status {
    let (returning, startup_trouble) = match host.lifecycle().startup_state_for_clients() {
        StartupState::Ready => (0, None),
        StartupState::Restoring { awaiting } => (awaiting, None),
        StartupState::Retained { detail } => (0, Some(detail)),
    };
    let left = host.lifecycle().taking_up().still_left(host).len() as u64;
    let returning = returning + left;
    let shutdown = host.shutdown_state();
    let trouble = match shutdown {
        ShutdownState::CleanupFailed { .. } => {
            Some("It could not end everything it runs, so it could not stop".to_owned())
        }
        ShutdownState::Running | ShutdownState::Draining => startup_trouble
            .or_else(|| host.services().supervisor().trouble())
            .or_else(|| network::trouble(host)),
    };
    let mut status = Status {
        serving: serving(host),
        stopping: shutdown != ShutdownState::Running,
        returning,
        trouble,
        updating: host.services().supervisor().wanted().and_then(tree_of),
        update_failed: host
            .services()
            .supervisor()
            .unfit()
            .map(|unfit| UpdateFailed {
                to: tree_of(unfit.program),
                why: unfit.reason,
            }),
        ..Status::default()
    };
    let live = everything_live(host);
    for live in &live {
        match live.surface {
            Surface::Chat => status.chats += 1,
            Surface::Terminal => status.terminals += 1,
        }
    }
    for state in states(&live).into_values() {
        match state {
            Session::WORKING => status.working += 1,
            Session::WAITING => status.waiting += 1,
            Session::LEFT_RUNNING => status.left_running += 1,
            _ => {}
        }
    }
    status
}

/// What each agent does. A chat and the terminal that shows it have one.
fn states(live: &[Live]) -> BTreeMap<TerminalId, &'static str> {
    let mut states = BTreeMap::new();
    for live in live {
        if let Some(state) = state(live) {
            let known = states.entry(live.id).or_insert(state);
            *known = busier(known, state);
        }
    }
    states
}

/// Which of two things an agent is said to do counts.
fn busier(one: &'static str, other: &'static str) -> &'static str {
    [Session::WORKING, Session::WAITING, Session::LEFT_RUNNING]
        .into_iter()
        .find(|state| [one, other].contains(state))
        .unwrap_or(Session::IDLE)
}

/// What an agent does, in the contract's words.
fn state(live: &Live) -> Option<&'static str> {
    live.state
        .observed(live.provider)
        .map(|state| word(state, live.surface))
}

fn word(state: ActivityState, surface: Surface) -> &'static str {
    match state {
        ActivityState::Working | ActivityState::Background => Session::WORKING,
        ActivityState::Waiting
        | ActivityState::Approval
        | ActivityState::Question
        | ActivityState::Plan => Session::WAITING,
        ActivityState::LeftRunning => Session::LEFT_RUNNING,
        // One that is scheduled starts its turn also after a stop.
        ActivityState::Idle | ActivityState::Scheduled => Session::IDLE,
        // A chat whose process this service lost sight of may be in a turn.
        ActivityState::Unknown => match surface {
            Surface::Chat => Session::WORKING,
            Surface::Terminal => Session::IDLE,
        },
    }
}

fn work(host: &SharedHost) -> Work {
    let mut live = everything_live(host);
    let states = states(&live);
    // A chat, which comes first, stands for the terminal that shows it.
    let mut seen = BTreeSet::new();
    live.retain(|live| seen.insert(live.id));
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
                state: states.get(&live.id).map(|&state| state.to_owned()),
                agent: live.provider.map(|provider| provider.label().to_owned()),
                directory: Some(live.directory),
            })
            .collect(),
        more: more as u64,
    }
}

/// Checks whether the version in `to` can begin taking over right now without
/// starting the replacement or recording an attempt.
pub(in crate::host) fn can_update(host: &SharedHost, to: Option<&Path>) -> Result<(), Refused> {
    preflight_update(host, to).map(drop)
}

/// Has the version in the folder `to` take this one's place. This one serves
/// until that one is ready, and [`status`] says so if it never is.
pub(in crate::host) fn update(host: &SharedHost, to: Option<&Path>) -> Result<(), Refused> {
    let program = preflight_update(host, to)?;
    host.services()
        .supervisor()
        .replace(program)
        .map_err(cant_replace)
}

fn preflight_update(host: &SharedHost, to: Option<&Path>) -> Result<PathBuf, Refused> {
    let cant = |why: &str, retry| Refused {
        why: why.into(),
        retry,
        reason: None,
    };
    let program = to
        .map(|tree| tree.join("bin/cagentsd"))
        .filter(|program| program.is_absolute() && program.is_file())
        .ok_or_else(|| cant("There is no version of cagents in that folder", false))?;
    if host.shutdown_state() != ShutdownState::Running {
        return Err(cant("The background service is stopping", true));
    }
    // Until then it holds the launch fence itself, as an installer would.
    if !host.lifecycle().taking_up().is_open() {
        return Err(cant("The background service is still starting", true));
    }
    let underway = |why| Refused {
        retry: true,
        ..Refused::because(Refused::UPDATE, why)
    };
    // It keeps the next service from starting. This one sees to that itself
    // before it lets go, but it is no use to begin.
    if crate::instance::update_in_progress() {
        return Err(underway("An update is running just now"));
    }
    if !answers_windows(&program) && has_windows(host) {
        return Err(cant(
            "That version can't talk to the windows that are open. Close them and update again",
            false,
        ));
    }
    host.services()
        .supervisor()
        .can_replace(&program)
        .map_err(cant_replace)?;
    Ok(program)
}

fn cant_replace(error: CantReplace) -> Refused {
    match error {
        CantReplace::Unsupervised => Refused {
            why: "The background service can't be replaced while it runs".into(),
            retry: false,
            reason: None,
        },
        CantReplace::Underway => Refused {
            retry: true,
            ..Refused::because(Refused::UPDATE, "Another version is taking over just now")
        },
    }
}

/// Whether the version that `program` belongs to answers the windows of this
/// one, which stay open while it takes over. One that doesn't say, such as a
/// build from source, is tried.
fn answers_windows(program: &Path) -> bool {
    Install::of(program)
        .ok()
        .and_then(|(_, tree)| tree.serves(PROTOCOL_VERSION.into()))
        .unwrap_or(true)
}

/// A window of the version in the folder `to` crashed. If that is this one and
/// it is on trial, the version before it comes back, since a version whose
/// windows don't run is no use to anyone. Returns whether it does.
fn window_failed(host: &SharedHost, to: Option<&Path>, why: Option<String>) -> bool {
    if to.is_none() || to != tree().as_deref() {
        return false;
    }
    let mut why = why
        .filter(|why| !why.trim().is_empty())
        .unwrap_or_else(|| "its window crashed".into());
    agent_execution::truncate(&mut why, NAME_BYTES);
    host.services().supervisor().unwell(why.into())
}

/// Stops as `cagents daemon stop` does, and answers that it does.
fn stop(
    host: &SharedHost,
    client: ClientId,
    stream: &UnixStream,
    anyway: bool,
) -> Result<(), Refused> {
    let ends = || host.shutdown_state() == ShutdownState::Draining;
    if ends() {
        return ends_already(host, stream);
    }
    // The exit waits for this answer.
    let _reply = match CustodyReply::new(host, client) {
        Ok(reply) => reply,
        // Another stop came first, here and below.
        Err(_) if ends() => return ends_already(host, stream),
        Err(error) => return Err(error.into()),
    };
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
    let again = |why: &str| Refused {
        why: why.into(),
        retry: true,
        reason: None,
    };
    let outcome = if matches!(host.shutdown_state(), ShutdownState::CleanupFailed { .. }) {
        // It is to end, and this has it try again.
        ask(ShutdownOperation::Stop {
            require_empty: false,
            expected_generation: None,
        })
    } else {
        ask(ShutdownOperation::Preflight).and_then(|response| {
            let capability = match response {
                ServerResponse::ShutdownPreflight(preflight) => preflight.capability,
                outcome => return Ok(outcome),
            };
            // From here on nobody's request can begin a turn or a session, so
            // what is named below is all that ends.
            let gate = control_gate(host);
            let _exclusive = gate
                .exclusive_until_while_connected(Instant::now() + STOP_PATIENCE, || {
                    request_abandoned(stream, false)
                })
                .map_err(|_| again("The background service is busy"))?;
            ensure_upgrade_cleanup_reconciled(host, &gate, &mut None, true, true)?;
            if !anyway {
                if host
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .is_starting_sessions()
                {
                    return Err(again("A chat or terminal is just starting"));
                }
                // Before the chats are asked what they do: one sent by then
                // has made its chat say that it works.
                if is_sending(host) {
                    return Err(again("A message is just being sent"));
                }
                if let Some(why) = loss(&status(host)) {
                    return Err(Refused::because(Refused::WORK, why));
                }
            }
            let outcome = host
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .shutdown(ShutdownOperation::Confirm { capability }, Instant::now());
            Ok(ServerResponse::ShutdownOutcome(outcome))
        })
    };
    let response = match outcome {
        Err(refused) if refused.reason.is_none() && ends() => {
            return ends_already(host, stream);
        }
        outcome => outcome?,
    };
    match response {
        ServerResponse::ShutdownOutcome(ShutdownOutcome::Accepted { .. }) => {
            // Before the answer, since whoever has it may end the daemon at
            // once.
            host.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .stay_away();
            reply(stream, &accepted());
            host.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .request_shutdown();
            crate::daemon::wake();
            Ok(())
        }
        ServerResponse::ShutdownOutcome(ShutdownOutcome::AlreadyShuttingDown) => {
            ends_already(host, stream)
        }
        ServerResponse::ShutdownOutcome(ShutdownOutcome::InventoryChanged { .. }) => {
            Err(again("Something started or ended just now"))
        }
        _ => Err(again("The background service can't stop now")),
    }
}

/// Whether a message is on its way to a provider.
fn is_sending(host: &SharedHost) -> bool {
    let state = host.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    state
        .chats
        .iter()
        .any(|(&id, record)| is_handed_work(&state, id, record))
}

/// Answers for a service that ends without this question. One that ends
/// because another takes over is no service that stops.
fn ends_already(host: &SharedHost, stream: &UnixStream) -> Result<(), Refused> {
    if host
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .has_committed_upgrade()
    {
        return Err(Refused {
            why: "An update is being finished".into(),
            retry: true,
            reason: Some(Refused::UPDATE.into()),
        });
    }
    reply(stream, &accepted());
    Ok(())
}

fn accepted() -> Answer {
    Answer {
        stop: Some(Accepted { accepted: true }),
        ..Answer::default()
    }
}

/// What a stop would end for good or interrupt, in a sentence. A chat at rest
/// comes back with the next start, and so does its schedule.
fn loss(status: &Status) -> Option<String> {
    let counted = |count: u64, one: &str, many: &str| match count {
        0 => None,
        1 => Some(format!("1 {one}")),
        count => Some(format!("{count} {many}")),
    };
    let terminals = counted(status.terminals, "terminal", "terminals");
    let left = counted(
        status.left_running,
        "agent left running",
        "agents left running",
    )
    .map(|agents| format!("what {agents}"));
    let ended = [terminals, left].into_iter().flatten().collect::<Vec<_>>();
    let ended = (!ended.is_empty()).then(|| format!("end {}", ended.join(" and ")));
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
        .join(", and ");
    (!loss.is_empty()).then(|| format!("Stopping would {loss}"))
}

#[cfg(test)]
mod tests;
