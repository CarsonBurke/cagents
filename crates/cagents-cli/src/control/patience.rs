//! Waits that outlast the background service. An update, a crash or
//! `cagents daemon restart` replaces the daemon under a command that waits,
//! while what it waits for goes on: the daemon that takes over knows the same
//! runs, messages and proposals.

use super::*;
use cagents::control::{Pauses, Redial};

/// How long a wait goes on with no daemon to ask. An update replaces it
/// within about a minute, or longer where its chats are slow to close. After
/// this nobody is likely to be bringing it back.
const ABSENCE: Duration = Duration::from_secs(5 * 60);
/// How long a change that may be asked again looks for the daemon that takes
/// over. An update replaces it within about a minute, and the shells agents
/// run commands in often end them after two.
#[cfg(not(test))]
pub(super) const CHANGE: Duration = Duration::from_secs(90);
#[cfg(test)]
pub(super) const CHANGE: Duration = Duration::from_secs(3);

/// Bounds one remote wait poll by [`io_timeout`] so a silent link fails and
/// retries before a long wait deadline expires.
pub(super) fn poll_deadline(deadline: Instant) -> Instant {
    if cagents::device::is_remote() {
        deadline.min(Instant::now() + io_timeout())
    } else {
        deadline
    }
}

/// Asks `question`, and asks it again of the daemon that takes over whenever
/// the one `client` reached is stopping or gone, or has yet to finish taking
/// over, until `deadline`. If the connection is not regained before `deadline`
/// or [`ABSENCE`], returns a connection error rather than a timeout.
///
/// `question` may be asked any number of times, so it must only read, or do
/// what repeating leaves as it was. This starts no daemon on this computer:
/// whoever stopped it may mean it to stay stopped. Another device's is reached
/// as the command itself reached it, which may start it there.
pub(super) fn patiently<T>(
    client: &mut ControlClient,
    deadline: Option<Instant>,
    question: impl FnMut(&mut ControlClient) -> Result<T, ControlError>,
) -> Result<T, ControlError> {
    outlast(
        client,
        deadline,
        Patience {
            absence: ABSENCE,
            retry_reply_timeout: cagents::device::is_remote(),
            poll_timeout: io_timeout(),
        },
        question,
    )
}

/// Connects to the daemon, waiting for one that is stopping or taking over,
/// until `deadline` or [`ABSENCE`]. Starts no daemon on this computer.
pub(super) fn connect_before(deadline: Instant) -> Result<ControlClient, ControlError> {
    let socket = daemon_socket_path().map_err(ControlError::Connect)?;
    let redial = Redial::to(&socket);
    connect_with(
        Some(deadline),
        Patience {
            absence: ABSENCE,
            retry_reply_timeout: true,
            poll_timeout: Duration::ZERO,
        },
        |until| redial.connect(until),
    )
}

/// [`patiently`] for a change the daemon makes once however often it is asked,
/// as one with a key or an ID of its own.
pub(super) fn repeating<T>(
    client: &mut ControlClient,
    change: impl FnMut(&mut ControlClient) -> Result<T, ControlError>,
) -> Result<T, ControlError> {
    outlast(
        client,
        Some(Instant::now() + CHANGE),
        Patience {
            absence: ABSENCE,
            retry_reply_timeout: false,
            poll_timeout: Duration::ZERO,
        },
        change,
    )
}

/// Asks for a stop, or for what confirms one, and asks again for up to
/// `patience` while the daemon refuses only because it is still taking up the
/// sessions an earlier one left. Then that refusal is the answer.
///
/// The daemon gives it before it does anything, so nothing was stopped. After
/// any other answer, or none, the stop may be under way or was turned down for
/// good, and `ask` isn't called again.
pub(super) fn until_taken_up<T>(
    patience: Duration,
    mut ask: impl FnMut() -> Result<T, ControlError>,
) -> Result<T, ControlError> {
    let mut search = None;
    loop {
        let refused = match ask() {
            Err(error) if error.is_taking_over() => error,
            answered => return answered,
        };
        let (pauses, until) = search.get_or_insert_with(|| {
            if let Some(notice) = taking_up_notice(human_output(), patience) {
                eprintln!("{notice}");
            }
            (Pauses::begin(), Instant::now() + patience)
        });
        pauses.pause(*until);
        if Instant::now() >= *until {
            return Err(refused);
        }
    }
}

/// What a person reads while [`until_taken_up`] waits. Under `--json` the
/// answer is all there is to read, on either stream.
fn taking_up_notice(human: bool, patience: Duration) -> Option<String> {
    (human && !patience.is_zero()).then(|| {
        format!(
            "The background service is still reconnecting chats and terminals; asking again for up to {} seconds…",
            patience.as_secs()
        )
    })
}

fn outlast<T>(
    client: &mut ControlClient,
    deadline: Option<Instant>,
    patience: Patience,
    question: impl FnMut(&mut ControlClient) -> Result<T, ControlError>,
) -> Result<T, ControlError> {
    let socket = daemon_socket_path().map_err(ControlError::Connect)?;
    client.repeated_by(&socket, |client, redial| {
        ask(
            client,
            deadline,
            patience,
            |until| redial.connect(until),
            question,
        )
    })
}

#[derive(Clone, Copy)]
struct Patience {
    absence: Duration,
    retry_reply_timeout: bool,
    poll_timeout: Duration,
}

fn is_reply_timeout(error: &ControlError) -> bool {
    match error {
        ControlError::NotSent(inner) => is_reply_timeout(inner),
        ControlError::ReplyTimeout { .. } => true,
        ControlError::Frame(cagents::terminal::ipc::FrameError::Io(error)) => matches!(
            error.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ),
        _ => false,
    }
}

fn is_connection_loss(error: &ControlError, retry_reply_timeout: bool) -> bool {
    error.is_daemon_changing() || (retry_reply_timeout && is_reply_timeout(error))
}

fn is_permanent_reconnect_error(error: &ControlError) -> bool {
    matches!(
        error,
        ControlError::UnsupportedVersion { .. }
            | ControlError::DeviceAccess(_)
            | ControlError::DeviceIdentity(_)
    )
}

/// Reports the connection loss that kept a wait from reaching the daemon,
/// never as a timeout that callers would mistake for work still running.
fn connection_lost(lost: ControlError, wait_ended: bool) -> ControlError {
    if !wait_ended && !is_timeout_error(&lost) {
        return lost;
    }
    let detail = match &lost {
        ControlError::Connect(error) => error.to_string(),
        _ => lost.to_string(),
    };
    ControlError::Connect(io::Error::new(
        io::ErrorKind::NotConnected,
        format!("lost connection to the background service before the wait ended ({detail})"),
    ))
}

fn ask<T>(
    client: &mut ControlClient,
    deadline: Option<Instant>,
    patience: Patience,
    mut reconnect: impl FnMut(Instant) -> Result<ControlClient, ControlError>,
    mut question: impl FnMut(&mut ControlClient) -> Result<T, ControlError>,
) -> Result<T, ControlError> {
    let retry_initial_reply_timeout = patience.retry_reply_timeout
        && deadline.is_none_or(|deadline| {
            deadline.saturating_duration_since(Instant::now()) >= patience.poll_timeout
        });
    let lost = match question(client) {
        Err(error) if is_connection_loss(&error, retry_initial_reply_timeout) => error,
        answered => return answered,
    };
    let mut search = Search::begin(deadline, patience.absence, lost);
    loop {
        *client = search.next(&mut reconnect)?;
        match question(client) {
            Err(error) if is_connection_loss(&error, patience.retry_reply_timeout) => {
                search.lost_again(error);
            }
            answered => return answered,
        }
    }
}

fn connect_with(
    deadline: Option<Instant>,
    patience: Patience,
    mut reconnect: impl FnMut(Instant) -> Result<ControlClient, ControlError>,
) -> Result<ControlClient, ControlError> {
    let given_up = Instant::now() + patience.absence;
    match reconnect(deadline.map_or(given_up, |deadline| deadline.min(given_up))) {
        Err(error) if is_connection_loss(&error, patience.retry_reply_timeout) => {
            Search::begin(deadline, patience.absence, error).next(&mut reconnect)
        }
        connected => connected,
    }
}

/// Looking for the daemon that takes over.
struct Search {
    deadline: Option<Instant>,
    given_up: Instant,
    pauses: Pauses,
    /// What became of the last connection.
    lost: ControlError,
}

impl Search {
    fn begin(deadline: Option<Instant>, absence: Duration, lost: ControlError) -> Self {
        Self {
            deadline,
            given_up: Instant::now() + absence,
            pauses: Pauses::begin(),
            lost,
        }
    }

    /// Keeps the error that says most: a timeout only follows from the loss.
    fn lost_again(&mut self, error: ControlError) {
        if !is_timeout_error(&error) || is_timeout_error(&self.lost) {
            self.lost = error;
        }
    }

    /// A connection to the next daemon that takes one.
    fn next(
        &mut self,
        reconnect: &mut impl FnMut(Instant) -> Result<ControlClient, ControlError>,
    ) -> Result<ControlClient, ControlError> {
        let until = self
            .deadline
            .map_or(self.given_up, |deadline| deadline.min(self.given_up));
        loop {
            self.pauses.pause(until);
            if Instant::now() >= until {
                return Err(self.gone());
            }
            match reconnect(until) {
                Ok(_)
                    if self
                        .deadline
                        .is_some_and(|deadline| Instant::now() >= deadline) =>
                {
                    return Err(self.gone());
                }
                Ok(connected) => return Ok(connected),
                // No later attempt could speak to it either.
                Err(error) if is_permanent_reconnect_error(&error) => return Err(error),
                // It isn't up yet, or not ready to answer.
                Err(error) => self.lost_again(error),
            }
        }
    }

    fn gone(&mut self) -> ControlError {
        connection_lost(
            std::mem::replace(&mut self.lost, ControlError::ConnectionClosed),
            self.deadline
                .is_some_and(|deadline| Instant::now() >= deadline),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cagents::{
        agent_execution::{Operation, Reply},
        terminal::ipc::ProtocolError,
    };

    const QUICK: Patience = Patience {
        absence: Duration::from_secs(30),
        retry_reply_timeout: false,
        poll_timeout: Duration::ZERO,
    };
    const QUICK_REMOTE: Patience = Patience {
        retry_reply_timeout: true,
        poll_timeout: Duration::from_millis(20),
        ..QUICK
    };

    fn respond(stream: &mut UnixStream, message: ServerMessage) {
        let request: ClientEnvelope = read_frame(stream).unwrap().unwrap();
        write_frame(
            stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request.request_id),
                proof: proof(),
                message,
            },
        )
        .unwrap();
    }

    fn proof() -> HostSessionProof {
        HostSessionProof {
            host_session_id: cagents::model::HostSessionId::new("patience"),
            boot_id: cagents::model::BootId::new("boot"),
            host_incarnation: cagents::model::HostIncarnation::new("incarnation"),
        }
    }

    /// A connection to a daemon that answers its one question with `answer`,
    /// or goes away without one.
    fn daemon(answer: Option<ServerMessage>) -> ControlClient {
        let (client, mut server) = UnixStream::pair().unwrap();
        thread::spawn(move || {
            respond(
                &mut server,
                ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof(),
                        resumed: Vec::new(),
                    },
                },
            );
            match answer {
                Some(answer) => respond(&mut server, answer),
                None => {
                    let _: Option<ClientEnvelope> = read_frame(&mut server).unwrap();
                }
            }
        });
        ControlClient::from_stream(client).unwrap()
    }

    /// A connection that completes handshake and then stays silently open
    /// without answering until the returned release handle is dropped.
    fn silent_daemon() -> (ControlClient, std::sync::mpsc::Sender<()>) {
        let (client, mut server) = UnixStream::pair().unwrap();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            respond(
                &mut server,
                ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof(),
                        resumed: Vec::new(),
                    },
                },
            );
            let _ = read_frame::<ClientEnvelope>(&mut server);
            let _ = release_rx.recv();
        });
        (ControlClient::from_stream(client).unwrap(), release_tx)
    }

    fn list(client: &mut ControlClient) -> Result<Reply, ControlError> {
        client.agent(Authority::default(), Operation::List)
    }

    fn listed() -> Option<ServerMessage> {
        Some(ServerMessage::Response {
            response: ServerResponse::Agent(Reply::Listed(Vec::new())),
        })
    }

    fn refused(code: ProtocolErrorCode, message: &str) -> Option<ServerMessage> {
        Some(ServerMessage::Error(ProtocolError::new(
            code, message, false,
        )))
    }

    fn absent() -> ControlError {
        ControlError::Connect(io::ErrorKind::ConnectionRefused.into())
    }

    /// The connection breaks, then nothing listens, then the old daemon says
    /// that it is stopping, then its successor that it is still taking over,
    /// and then the successor answers.
    #[test]
    fn a_question_reaches_the_daemon_that_takes_over() {
        let mut client = daemon(None);
        let mut attempts = vec![
            Ok(daemon(listed())),
            Ok(daemon(refused(
                ProtocolErrorCode::TerminalUnavailable,
                cagents::terminal::ipc::DAEMON_TAKING_OVER,
            ))),
            Ok(daemon(refused(
                ProtocolErrorCode::TerminalUnavailable,
                cagents::terminal::ipc::DAEMON_DRAINING,
            ))),
            Err(absent()),
        ];
        let reply = ask(
            &mut client,
            Some(Instant::now() + Duration::from_secs(30)),
            QUICK,
            |_| attempts.pop().unwrap(),
            list,
        );
        assert_eq!(reply.unwrap(), Reply::Listed(Vec::new()));
        assert!(attempts.is_empty());
    }

    #[test]
    fn a_daemon_s_own_refusal_is_the_answer() {
        let mut client = daemon(refused(ProtocolErrorCode::InvalidRequest, "no such run"));
        let refusal = ask(
            &mut client,
            None,
            QUICK,
            |_| panic!("the daemon is there"),
            list,
        );
        assert!(matches!(
            refusal,
            Err(ControlError::Remote {
                code: ProtocolErrorCode::InvalidRequest,
                ..
            })
        ));
    }

    /// A wait that loses the daemon and cannot regain it by its deadline
    /// reports a connection failure rather than a false wait timeout, and
    /// stops near its deadline. Without a deadline, absence ends with the lost
    /// connection error too.
    #[test]
    fn a_wait_ends_at_its_deadline_or_once_the_daemon_stays_away() {
        let short = Duration::from_millis(20);
        let started = Instant::now();
        let disconnected = ask(
            &mut daemon(None),
            Some(started + short),
            QUICK,
            |_| Err(absent()),
            list,
        )
        .unwrap_err();
        let elapsed = started.elapsed();
        assert!(!is_timeout_error(&disconnected), "{disconnected:?}");
        let app = protocol_error(disconnected);
        assert_eq!(app.kind, "connection");
        assert_eq!(error_exit_code(&app), ExitCode::FAILURE);
        assert!(
            elapsed < Duration::from_millis(500),
            "disconnect wait overshot deadline: {elapsed:?}"
        );

        let brief = Patience {
            absence: short,
            ..QUICK
        };
        let lost = ask(&mut daemon(None), None, brief, |_| Err(absent()), list).unwrap_err();
        assert!(lost.is_daemon_changing(), "{lost:?}");
        assert!(!is_timeout_error(&lost));
    }

    #[test]
    fn a_daemon_of_another_protocol_ends_the_wait() {
        let refusal = ask(
            &mut daemon(None),
            None,
            QUICK,
            |_| {
                Err(ControlError::UnsupportedVersion {
                    actual: PROTOCOL_VERSION + 1,
                })
            },
            list,
        )
        .unwrap_err();
        assert_eq!(protocol_error(refusal).kind, "daemon_incompatible");
    }

    #[test]
    fn silent_remote_poll_recovers_before_deadline_or_reports_connection_loss() {
        let reply_timeout = || ControlError::ReplyTimeout {
            timeout: Duration::from_millis(5),
            error: cagents::terminal::ipc::FrameError::Io(io::ErrorKind::TimedOut.into()),
        };

        // A blackholed remote poll reconnects before the wait deadline and
        // reads the real answer from the fresh connection.
        let (mut silent, _release_a) = silent_daemon();
        let mut attempts = vec![Ok(daemon(listed())), Err(reply_timeout())];
        let mut calls = 0usize;
        let recovered = ask(
            &mut silent,
            Some(Instant::now() + Duration::from_secs(30)),
            QUICK_REMOTE,
            |_| attempts.pop().unwrap(),
            |client| {
                calls += 1;
                let poll = if calls == 1 {
                    Duration::from_millis(20)
                } else {
                    Duration::from_secs(5)
                };
                client.agent_before(
                    Authority::default(),
                    Operation::List,
                    Some(Instant::now() + poll),
                )
            },
        );
        assert_eq!(recovered.unwrap(), Reply::Listed(Vec::new()));
        assert!(attempts.is_empty());

        // A blackholed remote poll that stays silent through the deadline
        // reports a connection failure, not exit-3 timeout.
        let (mut silent, _release_b) = silent_daemon();
        let started = Instant::now();
        let deadline = started + Duration::from_millis(50);
        let lost = ask(
            &mut silent,
            Some(deadline),
            QUICK_REMOTE,
            |_| Err(reply_timeout()),
            |client| {
                let poll = deadline.min(Instant::now() + QUICK_REMOTE.poll_timeout);
                client.agent_before(Authority::default(), Operation::List, Some(poll))
            },
        )
        .unwrap_err();
        let elapsed = started.elapsed();
        assert!(!is_timeout_error(&lost), "{lost:?}");
        let app = protocol_error(lost);
        assert_eq!(app.kind, "connection");
        assert_eq!(error_exit_code(&app), ExitCode::FAILURE);
        assert!(
            elapsed < Duration::from_millis(500),
            "blackhole wait overshot deadline: {elapsed:?}"
        );

        // A permanent device-access error stops reconnecting immediately.
        let started = Instant::now();
        let denied = ask(
            &mut daemon(None),
            Some(started + Duration::from_secs(30)),
            QUICK_REMOTE,
            |_| Err(ControlError::DeviceAccess("device access denied".into())),
            list,
        )
        .unwrap_err();
        assert_eq!(protocol_error(denied).kind, "permission_denied");
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn deadline_truncated_remote_poll_timeout_stays_exit_three() {
        // A final poll on a healthy remote link that starts with less than
        // `poll_timeout` remaining and crosses the wait deadline must stay a
        // wait timeout (exit 3), not a false connection loss (exit 1).
        let (mut silent, _release_a) = silent_daemon();
        let near_deadline = Instant::now() + Duration::from_millis(5);
        let truncated = ask(
            &mut silent,
            Some(near_deadline),
            QUICK_REMOTE,
            |_| panic!("deadline-truncated poll must not reconnect"),
            |client| {
                client.agent_before(Authority::default(), Operation::List, Some(near_deadline))
            },
        )
        .unwrap_err();
        assert!(is_timeout_error(&truncated), "{truncated:?}");
        let app = protocol_error(truncated);
        assert_eq!(app.kind, "timeout");
        assert_eq!(error_exit_code(&app), ExitCode::from(3));

        // A poll starting at or after the deadline also stays a timeout.
        let past_deadline = Instant::now();
        let elapsed_error = ask(
            &mut daemon(listed()),
            Some(past_deadline),
            QUICK_REMOTE,
            |_| panic!("post-deadline poll must not reconnect"),
            |client| {
                client.agent_before(Authority::default(), Operation::List, Some(past_deadline))
            },
        )
        .unwrap_err();
        assert!(is_timeout_error(&elapsed_error), "{elapsed_error:?}");
        let app = protocol_error(elapsed_error);
        assert_eq!(app.kind, "timeout");
        assert_eq!(error_exit_code(&app), ExitCode::from(3));

        // An explicit disconnect still reports connection loss even when less
        // than `poll_timeout` remains before the deadline.
        let disconnected = ask(
            &mut daemon(None),
            Some(Instant::now() + Duration::from_millis(5)),
            QUICK_REMOTE,
            |_| Err(absent()),
            list,
        )
        .unwrap_err();
        assert!(!is_timeout_error(&disconnected), "{disconnected:?}");
        let app = protocol_error(disconnected);
        assert_eq!(app.kind, "connection");
        assert_eq!(error_exit_code(&app), ExitCode::FAILURE);
    }

    #[test]
    fn genuine_terminal_wait_timeout_stays_exit_three_even_on_remote() {
        let error = ask::<()>(
            &mut daemon(None),
            Some(Instant::now() + Duration::from_secs(30)),
            QUICK_REMOTE,
            |_| panic!("reachable daemon wait timeout must not reconnect"),
            |_| {
                Err(ControlError::WaitTimeout {
                    terminal_id: TerminalId::new(),
                    text: "ready".into(),
                })
            },
        )
        .unwrap_err();
        assert!(is_timeout_error(&error), "{error:?}");
        let app = protocol_error(error);
        assert_eq!(app.kind, "timeout");
        assert_eq!(error_exit_code(&app), ExitCode::from(3));
    }

    #[test]
    fn reconnect_waits_for_a_restarting_daemon_until_deadline() {
        let reply_timeout = || ControlError::ReplyTimeout {
            timeout: Duration::from_millis(5),
            error: cagents::terminal::ipc::FrameError::Io(io::ErrorKind::TimedOut.into()),
        };
        let mut attempts = vec![Ok(daemon(None)), Err(reply_timeout()), Err(absent())];
        let connected = connect_with(
            Some(Instant::now() + Duration::from_secs(30)),
            QUICK_REMOTE,
            |_| attempts.pop().unwrap(),
        );
        assert!(connected.is_ok());
        assert!(attempts.is_empty());

        let incompatible = connect_with(
            Some(Instant::now() + Duration::from_secs(30)),
            QUICK_REMOTE,
            |_| {
                Err(ControlError::UnsupportedVersion {
                    actual: PROTOCOL_VERSION + 1,
                })
            },
        )
        .unwrap_err();
        assert_eq!(protocol_error(incompatible).kind, "daemon_incompatible");

        let failures: [fn() -> ControlError; 2] = [absent, reply_timeout];
        for failure in failures {
            let lost = connect_with(
                Some(Instant::now() + Duration::from_millis(20)),
                QUICK_REMOTE,
                |_| Err(failure()),
            )
            .unwrap_err();
            assert!(!is_timeout_error(&lost), "{lost:?}");
            let app = protocol_error(lost);
            assert_eq!(app.kind, "connection");
            assert_eq!(error_exit_code(&app), ExitCode::FAILURE);
        }
    }

    /// A daemon that answers one stop after another on the same connection,
    /// and goes away after the last. Its thread returns how many it read.
    fn stopping(answers: Vec<ServerMessage>) -> (ControlClient, thread::JoinHandle<usize>) {
        let (client, mut server) = UnixStream::pair().unwrap();
        let daemon = thread::spawn(move || {
            respond(
                &mut server,
                ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof(),
                        resumed: Vec::new(),
                    },
                },
            );
            let mut answers = answers.into_iter();
            let mut read = 0;
            while let Ok(Some(request)) = read_frame::<ClientEnvelope>(&mut server) {
                assert!(matches!(request.request, ClientRequest::ShutdownV1 { .. }));
                read += 1;
                let Some(message) = answers.next() else { break };
                let answer = ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof: proof(),
                    message,
                };
                write_frame(&mut server, &answer).unwrap();
            }
            read
        });
        (ControlClient::from_stream(client).unwrap(), daemon)
    }

    fn refusal(code: ProtocolErrorCode, message: &str, retryable: bool) -> ServerMessage {
        ServerMessage::Error(ProtocolError::new(code, message, retryable))
    }

    fn taking_up() -> ServerMessage {
        refusal(
            ProtocolErrorCode::TerminalUnavailable,
            cagents::terminal::ipc::DAEMON_TAKING_OVER,
            true,
        )
    }

    #[test]
    fn a_stop_is_asked_for_again_until_the_daemon_has_taken_up_its_sessions() {
        let accepted = ShutdownOutcome::Accepted {
            live_terminals_before: 0,
            termination_requested: true,
        };
        let (mut client, daemon) = stopping(vec![
            taking_up(),
            taking_up(),
            ServerMessage::Response {
                response: ServerResponse::ShutdownOutcome(accepted.clone()),
            },
        ]);
        let outcome = until_taken_up(Duration::from_secs(30), || {
            client.shutdown_with_policy(true, None)
        });
        assert_eq!(outcome.unwrap(), accepted);
        drop(client);
        assert_eq!(daemon.join().unwrap(), 3);
    }

    #[test]
    fn a_stop_that_stays_refused_ends_with_the_daemon_s_refusal() {
        let (mut client, daemon) = stopping(vec![taking_up(); 100]);
        let patience = Duration::from_millis(500);
        let started = Instant::now();
        let refused =
            until_taken_up(patience, || client.shutdown_with_policy(true, None)).unwrap_err();
        assert!(started.elapsed() >= patience);
        let error = protocol_error(refused);
        assert_eq!(error.kind, "protocol");
        assert_eq!(error.message, cagents::terminal::ipc::DAEMON_TAKING_OVER);
        assert_eq!(error.details.unwrap()["retryable"], true);
        drop(client);
        assert!(daemon.join().unwrap() > 1);
    }

    /// Without an answer the stop may have been accepted. Every other refusal,
    /// retryable or not, is the answer, as is one in an older daemon's words.
    #[test]
    fn a_stop_is_sent_once_whatever_else_becomes_of_it() {
        use ProtocolErrorCode::{DaemonBusy, TerminalUnavailable};
        use cagents::terminal::ipc::{DAEMON_BUSY, DAEMON_DRAINING, DAEMON_TAKING_OVER};
        for answer in [
            None,
            Some(ServerMessage::HostShuttingDown),
            Some(refusal(DaemonBusy, DAEMON_BUSY, true)),
            Some(refusal(TerminalUnavailable, DAEMON_DRAINING, false)),
            Some(refusal(TerminalUnavailable, DAEMON_TAKING_OVER, false)),
            Some(refusal(
                TerminalUnavailable,
                "The application update is still restoring its terminals",
                true,
            )),
        ] {
            let said = format!("{answer:?}");
            let (mut client, daemon) = stopping(answer.into_iter().collect());
            let mut asked = 0;
            let refused = until_taken_up(Duration::from_secs(30), || {
                asked += 1;
                client.shutdown_with_policy(true, None)
            });
            assert!(refused.is_err(), "{said}");
            // The daemon hangs up after its last answer, so only this counts
            // an attempt that didn't reach it.
            assert_eq!(asked, 1, "{said}");
            drop(client);
            assert_eq!(daemon.join().unwrap(), 1, "{said}");
        }
    }

    /// A session's own command can be refused as it connects, which answers
    /// its request. An error that answers none says nothing of a stop.
    #[test]
    fn only_a_refusal_that_answers_the_request_is_asked_again() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let daemon = thread::spawn(move || respond(&mut server, taking_up()));
        let refused = ControlClient::from_stream(client).err().unwrap();
        daemon.join().unwrap();
        assert!(refused.is_taking_over(), "{refused:?}");

        let unasked = ControlError::ConnectionRejected {
            code: ProtocolErrorCode::TerminalUnavailable,
            message: cagents::terminal::ipc::DAEMON_TAKING_OVER.into(),
            retryable: true,
        };
        assert!(!unasked.is_taking_over());
    }

    #[test]
    fn a_wait_for_sessions_is_told_to_a_person_and_never_under_json() {
        let patience = Duration::from_secs(30);
        assert_eq!(taking_up_notice(false, patience), None);
        assert!(
            taking_up_notice(true, patience)
                .unwrap()
                .contains("30 seconds")
        );
    }

    #[test]
    fn a_change_that_may_have_been_made_says_so() {
        let error = protocol_error(ControlError::Unacknowledged(Box::new(
            ControlError::ConnectionClosed,
        )));
        assert_eq!(error.kind, "connection");
        assert!(error.message.contains("may have been done"), "{error:?}");
    }
}
