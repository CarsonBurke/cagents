//! Preserve the original UI request context before any resolver, future or
//! watcher thread. Work envelopes use connection authentication.
use super::super::request_failure::{Activity, Failure};
use crate::{agent_execution::Authority, control::ControlClient};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy)]
pub(in crate::app) enum Purpose {
    Read,
    Mutation,
}

impl Purpose {
    /// What a Work request of this purpose is, in a failure's words.
    fn work(self) -> Activity {
        match self {
            Self::Read => Activity::ViewWork,
            Self::Mutation => Activity::PinWork,
        }
    }
}

pub(in crate::app) struct Context {
    authority: Authority,
    remote: bool,
    no_start: bool,
}

impl Context {
    pub(in crate::app) fn capture() -> Self {
        Self {
            authority: Authority::from_environment(),
            remote: crate::device::is_remote(),
            no_start: crate::control::daemon_autostart_disabled(),
        }
    }

    pub(in crate::app) fn is_scoped(&self) -> bool {
        self.authority.token().is_some()
    }

    /// The captured caller, for a request that carries its authority in its
    /// envelope, as candidates' do.
    pub(in crate::app) fn authority(&self) -> Authority {
        self.authority.clone()
    }

    pub(in crate::app) fn connect(
        &self,
        may_start: bool,
        purpose: Purpose,
    ) -> Result<ControlClient, String> {
        self.connect_for(may_start, purpose, purpose.work())
    }

    /// [`Self::connect`] for a request other than Work's, whose failures
    /// speak of `activity`.
    pub(in crate::app) fn connect_for(
        &self,
        may_start: bool,
        purpose: Purpose,
        activity: Activity,
    ) -> Result<ControlClient, String> {
        self.connect_as(
            may_start,
            purpose,
            activity,
            || {
                crate::terminal::existing_daemon_socket_path()
                    .map_err(|error| Failure::of(activity, error).into_text())
            },
            || super::super::request_failure::connect_ready(activity),
            |socket| {
                ControlClient::connect(socket).map_err(|error| {
                    super::super::request_failure::message(error, activity, self.is_scoped())
                })
            },
        )
    }

    #[cfg(test)]
    fn connect_with(
        &self,
        may_start: bool,
        purpose: Purpose,
        existing: impl FnOnce() -> Result<PathBuf, String>,
        start: impl FnOnce() -> Result<ControlClient, String>,
        connect: impl FnOnce(&Path) -> Result<ControlClient, String>,
    ) -> Result<ControlClient, String> {
        self.connect_as(may_start, purpose, purpose.work(), existing, start, connect)
    }

    /// `start` connects to a daemon it may start, on the connection that
    /// proved it ready; `connect` reaches the `existing` one.
    fn connect_as(
        &self,
        may_start: bool,
        purpose: Purpose,
        activity: Activity,
        existing: impl FnOnce() -> Result<PathBuf, String>,
        start: impl FnOnce() -> Result<ControlClient, String>,
        connect: impl FnOnce(&Path) -> Result<ControlClient, String>,
    ) -> Result<ControlClient, String> {
        let scoped = self.authority.token().is_some();
        // Local-session authority must never enter a selected remote bridge,
        // including its resolver/SSH discovery, merely to obtain a refusal.
        if scoped && self.remote {
            return Err(Failure::remote(activity));
        }
        let mut client = if may_start && !scoped && !self.no_start {
            start()?
        } else {
            connect(&existing()?)?
        };
        if scoped && matches!(purpose, Purpose::Mutation) {
            // A mutation binds its connection to the window's own session,
            // which the daemon then answers as that session. Work's reads
            // (Board/WatchWork) intentionally stay open even for an
            // invalid or empty inherited scope, matching the CLI's policy.
            client
                .authenticate(self.authority.clone())
                .map_err(|error| super::super::request_failure::message(error, activity, scoped))?;
        }
        Ok(client)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{BootId, HostIncarnation, HostSessionId, HostSessionProof, TerminalId},
        terminal_ipc::{
            ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode,
            ServerEnvelope, ServerMessage, ServerResponse, read_frame, write_frame,
        },
        work::{
            Board, Column, ConversationPullRequests, ItemKey, Request, Response, Scope,
            TranscriptCoverage,
        },
    };
    use cagents_work_client::{self as work_client, BOARD_TIMEOUT};
    use std::{cell::Cell, os::unix::net::UnixStream, thread, time::Duration};

    fn context(scoped: bool, remote: bool, no_start: bool) -> Context {
        Context {
            authority: if scoped {
                Authority::session("fixture-original-scope".into())
            } else {
                Authority::default()
            },
            remote,
            no_start,
        }
    }

    fn streams() -> (UnixStream, UnixStream) {
        let pair = UnixStream::pair().unwrap();
        for stream in [&pair.0, &pair.1] {
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
        }
        pair
    }

    fn proof() -> HostSessionProof {
        HostSessionProof {
            host_session_id: HostSessionId::new("work-transport"),
            boot_id: BootId::new("work-boot"),
            host_incarnation: HostIncarnation::new("work-incarnation"),
        }
    }

    fn read(peer: &mut UnixStream) -> ClientEnvelope {
        read_frame(peer)
            .unwrap()
            .expect("one actual framed request")
    }

    fn answer(peer: &mut UnixStream, request: &ClientEnvelope, message: ServerMessage) {
        write_frame(
            peer,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request.request_id),
                proof: proof(),
                message,
            },
        )
        .unwrap();
    }

    fn response(peer: &mut UnixStream, request: &ClientEnvelope, response: ServerResponse) {
        answer(peer, request, ServerMessage::Response { response });
    }

    fn handshake(peer: &mut UnixStream) {
        let hello = read(peer);
        assert!(
            matches!(hello.request, ClientRequest::Connect { expected_host: None, ref resume } if resume.is_empty())
        );
        response(
            peer,
            &hello,
            ServerResponse::Connected {
                proof: proof(),
                resumed: vec![],
            },
        );
    }

    fn captured_client(
        context: &Context,
        purpose: Purpose,
        stream: UnixStream,
    ) -> Result<ControlClient, String> {
        context.connect_with(
            false,
            purpose,
            || Ok("/fixture/existing.sock".into()),
            || panic!("watch/scoped request must not start"),
            |path| {
                assert_eq!(path, Path::new("/fixture/existing.sock"));
                ControlClient::from_stream(stream).map_err(|error| error.to_string())
            },
        )
    }

    fn board() -> Board {
        Board {
            generated_at_unix_ms: 7,
            stale_after_days: 7,
            projects: vec![],
            items: vec![],
            linear_unavailable: None,
        }
    }

    #[test]
    fn scoped_remote_refuses_before_resolver_start_or_connect_for_requests_and_watchers() {
        for may_start in [false, true] {
            for purpose in [Purpose::Read, Purpose::Mutation] {
                let result = context(true, true, false).connect_with(
                    may_start,
                    purpose,
                    || panic!("must not resolve remote socket/SSH"),
                    || panic!("must not start remote daemon"),
                    |_| panic!("must not connect remote endpoint"),
                );
                assert!(result.err().unwrap().contains("on another device"));
            }
        }
    }

    #[test]
    fn scoped_or_no_start_local_uses_only_existing_socket_and_user_start_policy_is_preserved() {
        for (scoped, remote, no_start, may_start, expects_start) in [
            (true, false, false, true, false),
            (false, false, true, true, false),
            (false, false, false, false, false),
            (false, false, false, true, true),
            (false, true, false, true, true),
        ] {
            let resolved = Cell::new(0);
            let started = Cell::new(0);
            let connected = Cell::new(0);
            // Ordinary no-token remote users keep the original selected-device
            // start path too; no blanket remote policy is introduced.
            let context = context(scoped, remote, no_start);
            let result = context.connect_with(
                may_start,
                Purpose::Read,
                || {
                    resolved.set(resolved.get() + 1);
                    Err("existing socket unavailable".into())
                },
                || {
                    started.set(started.get() + 1);
                    Err("ordinary start result".into())
                },
                |_| {
                    connected.set(connected.get() + 1);
                    panic!("failed resolver cannot connect")
                },
            );
            assert!(result.is_err());
            assert_eq!(started.get(), usize::from(expects_start));
            assert_eq!(resolved.get(), usize::from(!expects_start));
            assert_eq!(
                connected.get(),
                0,
                "no fallback or retry after a resolver failure"
            );
        }
    }

    #[test]
    fn scoped_pin_authenticates_first_then_preserves_the_exact_work_envelope_and_refusal() {
        let (stream, mut peer) = streams();
        let server = thread::spawn(move || {
            handshake(&mut peer);
            let auth = read(&mut peer);
            assert!(
                matches!(&auth.request, ClientRequest::Authenticate { authority } if authority == &context(true,false,false).authority)
            );
            response(&mut peer, &auth, ServerResponse::Accepted);
            let pin = read(&mut peer);
            assert!(
                matches!(&pin.request, ClientRequest::Work(Request::PinCard { repository, key: ItemKey::Branch(branch), column: Some(Column::Stale) }) if repository == Path::new("/fixture/project") && branch == "original-item")
            );
            assert_eq!(pin.proof.as_ref(), Some(&proof()));
            answer(
                &mut peer,
                &pin,
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "scoped Work pin refused",
                    false,
                )),
            );
            assert!(
                read_frame::<ClientEnvelope>(&mut peer).unwrap().is_none(),
                "no User retry after refusal"
            );
        });
        let mut client =
            captured_client(&context(true, false, false), Purpose::Mutation, stream).unwrap();
        let failure = work_client::pin_work_card(
            &mut client,
            "/fixture/project".into(),
            ItemKey::Branch("original-item".into()),
            Some(Column::Stale),
        )
        .unwrap_err();
        assert!(failure.to_string().contains("scoped Work pin refused"));
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn refused_authentication_never_sends_a_work_request_or_retries_as_user() {
        let (stream, mut peer) = streams();
        let server = thread::spawn(move || {
            handshake(&mut peer);
            let auth = read(&mut peer);
            assert!(matches!(auth.request, ClientRequest::Authenticate { .. }));
            answer(
                &mut peer,
                &auth,
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "original capability unavailable",
                    false,
                )),
            );
            assert!(
                read_frame::<ClientEnvelope>(&mut peer).unwrap().is_none(),
                "no Work request or default reconnect after failed auth"
            );
        });
        // The headline says what didn't happen; the daemon's own text stays
        // beneath it as the report, never as the headline.
        let failure = captured_client(&context(true, false, false), Purpose::Mutation, stream)
            .err()
            .unwrap();
        let (headline, report) = crate::design::failure_parts(&failure);
        assert_eq!(headline, "Couldn't pin this card.");
        assert!(
            report.is_some_and(|report| report.contains("original capability unavailable")),
            "{failure}"
        );
        server.join().unwrap();
    }

    #[test]
    fn global_watch_never_authenticates_even_invalid_or_empty_scope_and_keeps_user_pin() {
        for authority in [
            Authority::default(),
            Authority::session("fixture-original-scope".into()),
            Authority::session("invalid-present-scope".into()),
            Authority::session(String::new()),
        ] {
            let scoped = authority.token().is_some();
            let (stream, mut peer) = streams();
            let server = thread::spawn(move || {
                handshake(&mut peer);
                // Any Authenticate would be the first frame here and fail:
                // read compatibility does not require a valid capability.
                if !scoped {
                    let pin = read(&mut peer);
                    assert!(
                        matches!(&pin.request, ClientRequest::Work(Request::Pin { scope: Scope::Project(project), item, column: None }) if project == Path::new("/fixture/project") && item == "original-item")
                    );
                    response(
                        &mut peer,
                        &pin,
                        ServerResponse::Work(Response::Pinned(Box::new(crate::work::Item {
                            project: "/fixture/project".into(),
                            project_name: "Fixture".into(),
                            key: crate::work::ItemKey::Branch("original-item".into()),
                            branch: Some("original-item".into()),
                            worktree: None,
                            head: None,
                            comparison: None,
                            dirty: None,
                            pull_request: None,
                            linear: None,
                            sessions: vec![],
                            last_activity: None,
                            error: None,
                            column: Column::Active,
                            derived: Column::Active,
                            pinned: false,
                            head_comparison: None,
                            subject: None,
                            summary: None,
                            size: None,
                            record: Default::default(),
                        }))),
                    );
                }
                let watch = read(&mut peer);
                assert!(matches!(watch.request, ClientRequest::WatchWork));
                response(
                    &mut peer,
                    &watch,
                    ServerResponse::Work(Response::Watching {
                        revision: 4,
                        board: Box::new(board()),
                    }),
                );
                assert!(
                    read_frame::<ClientEnvelope>(&mut peer).unwrap().is_none(),
                    "existing hangup closes the same scoped/user stream"
                );
            });
            let context = Context {
                authority,
                remote: false,
                no_start: false,
            };
            let mut client = captured_client(&context, Purpose::Read, stream).unwrap();
            if !scoped {
                work_client::request(
                    &mut client,
                    Request::Pin {
                        scope: Scope::Project("/fixture/project".into()),
                        item: "original-item".into(),
                        column: None,
                    },
                    BOARD_TIMEOUT,
                )
                .unwrap();
            }
            let (revision, current) = work_client::watch_work(&mut client).unwrap();
            assert_eq!(revision, 4);
            assert_eq!(current, board());
            let hangup = client.hangup().unwrap();
            hangup.hang_up();
            assert!(work_client::next_work_board(&mut client, revision).is_err());
            drop(client);
            server.join().unwrap();
        }
    }

    #[test]
    fn work_watch_keeps_the_newest_early_board_and_skips_stale_pushes() {
        let (stream, mut peer) = streams();
        let server = thread::spawn(move || {
            handshake(&mut peer);
            let watch = read(&mut peer);
            assert!(matches!(watch.request, ClientRequest::WatchWork));
            let push = |peer: &mut UnixStream, message| {
                write_frame(
                    peer,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: None,
                        proof: proof(),
                        message,
                    },
                )
                .unwrap();
            };
            let push_board = |peer: &mut UnixStream, revision, timestamp| {
                push(
                    peer,
                    ServerMessage::WorkBoard {
                        revision,
                        board: Box::new(Board {
                            generated_at_unix_ms: timestamp,
                            ..board()
                        }),
                    },
                );
            };
            push_board(&mut peer, 6, 60);
            push_board(&mut peer, 5, 50);
            response(
                &mut peer,
                &watch,
                ServerResponse::Work(Response::Watching {
                    revision: 4,
                    board: Box::new(board()),
                }),
            );
            push_board(&mut peer, 6, 61);
            push_board(&mut peer, 7, 70);
            push(&mut peer, ServerMessage::HostShuttingDown);
            push_board(&mut peer, 8, 80);
        });

        let mut client =
            captured_client(&context(false, false, false), Purpose::Read, stream).unwrap();
        let (revision, _) = work_client::watch_work(&mut client).unwrap();
        assert_eq!(revision, 4);
        let (revision, early) = work_client::next_work_board(&mut client, revision).unwrap();
        assert_eq!((revision, early.generated_at_unix_ms), (6, 60));
        let (revision, live) = work_client::next_work_board(&mut client, revision).unwrap();
        assert_eq!((revision, live.generated_at_unix_ms), (7, 70));
        assert!(matches!(
            work_client::next_work_board(&mut client, revision),
            Err(crate::control::ControlError::ConnectionClosed)
        ));
        server.join().unwrap();
    }

    #[test]
    fn conversation_watch_rejects_a_push_from_a_different_daemon() {
        let conversation = TerminalId::new();
        let pull_requests = ConversationPullRequests {
            issues: Vec::new(),
            generated_at_unix_ms: 100,
            repository: None,
            pull_requests: vec![],
            transcript: TranscriptCoverage::Complete,
            forge_error: None,
            worktrees: vec![],
        };
        let (stream, mut peer) = streams();
        let server = thread::spawn(move || {
            handshake(&mut peer);
            let watch = read(&mut peer);
            assert!(matches!(
                watch.request,
                ClientRequest::WatchConversationPullRequests { conversation: watched }
                    if watched == conversation
            ));
            response(
                &mut peer,
                &watch,
                ServerResponse::Work(Response::WatchingConversation {
                    revision: 1,
                    pull_requests: Box::new(pull_requests.clone()),
                }),
            );
            write_frame(
                &mut peer,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: None,
                    proof: HostSessionProof {
                        host_incarnation: HostIncarnation::new("different-daemon"),
                        ..proof()
                    },
                    message: ServerMessage::ConversationPullRequests {
                        conversation,
                        revision: 2,
                        pull_requests: Box::new(pull_requests),
                    },
                },
            )
            .unwrap();
        });

        let mut client =
            captured_client(&context(false, false, false), Purpose::Read, stream).unwrap();
        let (revision, _) =
            work_client::watch_conversation_pull_requests(&mut client, conversation).unwrap();
        assert_eq!(revision, 1);
        assert!(matches!(
            work_client::next_conversation_pull_requests(&mut client, revision),
            Err(crate::control::ControlError::ProofMismatch)
        ));
        server.join().unwrap();
    }
}
