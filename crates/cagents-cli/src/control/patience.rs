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

/// Asks `question`, and asks it again of the daemon that takes over whenever
/// the one `client` reached is stopping or gone, or has yet to finish taking
/// over, until `deadline`. That passing first is a timeout, as
/// [`is_timeout_error`] tells.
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
    let socket = daemon_socket_path().map_err(ControlError::Connect)?;
    client.repeated_by(&socket, |client, redial| {
        ask(
            client,
            deadline,
            ABSENCE,
            |until| redial.connect(until),
            question,
        )
    })
}

/// Connects to the daemon, waiting for one that is stopping or taking over,
/// until `deadline` or [`ABSENCE`]. Starts no daemon on this computer.
pub(super) fn connect_before(deadline: Instant) -> Result<ControlClient, ControlError> {
    let socket = daemon_socket_path().map_err(ControlError::Connect)?;
    let redial = Redial::to(&socket);
    connect_with(Some(deadline), ABSENCE, |until| redial.connect(until))
}

/// [`patiently`] for a change the daemon makes once however often it is asked,
/// as one with a key or an ID of its own.
pub(super) fn repeating<T>(
    client: &mut ControlClient,
    change: impl FnMut(&mut ControlClient) -> Result<T, ControlError>,
) -> Result<T, ControlError> {
    patiently(client, Some(Instant::now() + CHANGE), change)
}

fn ask<T>(
    client: &mut ControlClient,
    deadline: Option<Instant>,
    absence: Duration,
    mut reconnect: impl FnMut(Instant) -> Result<ControlClient, ControlError>,
    mut question: impl FnMut(&mut ControlClient) -> Result<T, ControlError>,
) -> Result<T, ControlError> {
    let mut lost = match question(client) {
        Err(error) if error.is_daemon_changing() => error,
        answered => return answered,
    };
    let mut search = Search::begin(deadline, absence);
    loop {
        *client = search.next(lost, &mut reconnect)?;
        match question(client) {
            Err(error) if error.is_daemon_changing() => lost = error,
            answered => return answered,
        }
    }
}

fn connect_with(
    deadline: Option<Instant>,
    absence: Duration,
    mut reconnect: impl FnMut(Instant) -> Result<ControlClient, ControlError>,
) -> Result<ControlClient, ControlError> {
    let mut search = Search::begin(deadline, absence);
    match reconnect(search.until()) {
        Err(error) if error.is_daemon_changing() || is_timeout_error(&error) => {
            search.next(error, &mut reconnect)
        }
        connected => connected,
    }
}

/// Looking for the daemon that takes over.
struct Search {
    deadline: Option<Instant>,
    given_up: Instant,
    pauses: Pauses,
}

impl Search {
    fn begin(deadline: Option<Instant>, absence: Duration) -> Self {
        Self {
            deadline,
            given_up: Instant::now() + absence,
            pauses: Pauses::begin(),
        }
    }

    fn until(&self) -> Instant {
        self.deadline
            .map_or(self.given_up, |deadline| deadline.min(self.given_up))
    }

    /// A connection to the next daemon that takes one. Without one in time,
    /// `lost` says what became of the last.
    fn next(
        &mut self,
        lost: ControlError,
        reconnect: &mut impl FnMut(Instant) -> Result<ControlClient, ControlError>,
    ) -> Result<ControlClient, ControlError> {
        let until = self.until();
        loop {
            self.pauses.pause(until);
            let now = Instant::now();
            if self.deadline.is_some_and(|deadline| now >= deadline) {
                return Err(cagents::terminal::ipc::FrameError::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the background service was away when the wait ended",
                ))
                .into());
            }
            if now >= self.given_up {
                return Err(lost);
            }
            match reconnect(until) {
                // No later attempt could speak to it either.
                Err(error @ ControlError::UnsupportedVersion { .. }) => return Err(error),
                // It isn't up yet, or not ready to answer.
                Err(_) => {}
                connected => return connected,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cagents::{
        agent_execution::{Operation, Reply},
        terminal::ipc::ProtocolError,
    };

    const LONG: Duration = Duration::from_secs(30);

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
            LONG,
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
            LONG,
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

    /// The wait's own deadline ends it as a timeout. Without one, or before
    /// it, a daemon that stays away ends it as the connection that was lost.
    #[test]
    fn a_wait_ends_at_its_deadline_or_once_the_daemon_stays_away() {
        let short = Duration::from_millis(20);
        let timed_out = ask(
            &mut daemon(None),
            Some(Instant::now() + short),
            LONG,
            |_| Err(absent()),
            list,
        );
        assert!(is_timeout_error(&timed_out.unwrap_err()));
        let lost = ask(&mut daemon(None), None, short, |_| Err(absent()), list).unwrap_err();
        assert!(lost.is_daemon_changing(), "{lost:?}");
        assert!(!is_timeout_error(&lost));
    }

    #[test]
    fn a_daemon_of_another_protocol_ends_the_wait() {
        let refusal = ask(
            &mut daemon(None),
            None,
            LONG,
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
    fn reconnect_waits_for_a_restarting_daemon_until_deadline() {
        let reply_timeout = || ControlError::ReplyTimeout {
            timeout: Duration::from_millis(5),
            error: cagents::terminal::ipc::FrameError::Io(io::ErrorKind::TimedOut.into()),
        };
        let mut attempts = vec![Ok(daemon(None)), Err(reply_timeout()), Err(absent())];
        let connected = connect_with(
            Some(Instant::now() + Duration::from_secs(30)),
            LONG,
            |_| attempts.pop().unwrap(),
        );
        assert!(connected.is_ok());
        assert!(attempts.is_empty());

        let incompatible = connect_with(
            Some(Instant::now() + Duration::from_secs(30)),
            LONG,
            |_| {
                Err(ControlError::UnsupportedVersion {
                    actual: PROTOCOL_VERSION + 1,
                })
            },
        )
        .unwrap_err();
        assert_eq!(protocol_error(incompatible).kind, "daemon_incompatible");

        let timed_out = connect_with(
            Some(Instant::now() + Duration::from_millis(20)),
            LONG,
            |_| Err(absent()),
        )
        .unwrap_err();
        assert!(is_timeout_error(&timed_out));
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
