//! A read-only, connection-scoped subscription to what one of a phone's
//! overviews shows: its sessions and notices here, its work in progress in
//! [`board`](super::board).

use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use cagents_mobile_api as api;

use super::{Failure, Outbox, WatchSocket, daemon_lost, translate};
use cagents::{
    agent::standing::Standing,
    agent_execution::{Authority, directory},
    control::{ControlClient, ControlError},
    model::{HostSessionProof, TerminalId},
    terminal::ipc::{
        MobileWatch,
        named::{AgentStanding, LimitWaitView, LimitWaits},
    },
    workspace_model::WorkspaceModel,
};

/// How long the sessions rest between two reads. Each lists every session,
/// holding up the daemon's other work while it does, and with many agents one
/// changes nearly always. Short enough that a question still seems to arrive
/// at once.
const SESSIONS_REST: Duration = Duration::from_millis(500);

/// What a [`Watch`] keeps the phone's copy of.
pub(super) trait Topic: Send + 'static {
    /// Subscribes `control` to changes, then reads what to send first, so that
    /// a change that races the read is still announced.
    fn open(&mut self, control: &mut ControlClient) -> Result<api::Event, Failure>;

    /// Blocks until the daemon announces a change.
    fn changed(&mut self, control: &mut ControlClient) -> Result<(), ControlError>;

    /// What to send now.
    fn read(&mut self, control: &mut ControlClient) -> Result<api::Event, ControlError>;

    /// How long to leave between reading one change and reading the next.
    fn rest(&self) -> Duration {
        Duration::ZERO
    }
}

pub(super) struct Watch {
    stop: WatchSocket,
    active: Arc<AtomicBool>,
    outbox: Outbox,
}

impl Watch {
    pub(super) fn start(
        socket: &Path,
        proof: &HostSessionProof,
        mut topic: impl Topic,
        id: u64,
        outbox: &Outbox,
    ) -> Result<Self, Failure> {
        let socket = socket.to_owned();
        let proof = proof.clone();
        let stop = WatchSocket::default();
        let worker_stop = stop.clone();
        let active = Arc::new(AtomicBool::new(true));
        let watching = active.clone();
        let publish = outbox.clone();
        thread::Builder::new()
            .name("mobile-overview".into())
            .spawn(move || {
                let stopped = || api::Error {
                    open_url: None,
                    code: api::ErrorCode::Unavailable,
                    message: "The watch stopped before it opened.".into(),
                };
                if !publish.wait_for_room(&watching) {
                    publish.error(Some(id), stopped());
                    return;
                }
                let mut open = || -> Result<_, Failure> {
                    let mut control = ControlClient::connect_observing_socket(&socket, |stream| {
                        worker_stop.register(stream)
                    })
                    .map_err(daemon_lost)?;
                    if control.proof() != &proof {
                        return Err(Failure::DaemonLost(
                            "The computer's cagents background service was replaced.".into(),
                        ));
                    }
                    let initial = topic.open(&mut control)?;
                    Ok((control, initial))
                };
                match open() {
                    Ok((mut control, event)) => {
                        publish.ok(id);
                        publish
                            .send_while_watched(&watching, api::ServerLine::Event(event.clone()));
                        if let Err(error) =
                            follow(&mut control, &mut topic, event, &publish, &watching)
                        {
                            publish.close_while_watched(&watching, lost(&error));
                        }
                    }
                    Err(_) if !watching.load(Ordering::Relaxed) => {
                        publish.error(Some(id), stopped())
                    }
                    Err(failure) => {
                        if let Some(message) = failure.reply(id, &publish) {
                            publish.close_while_watched(&watching, message);
                        }
                    }
                }
                worker_stop.stop();
            })
            .map_err(|error| {
                Failure::Refused(api::Error {
                    open_url: None,
                    code: api::ErrorCode::Unavailable,
                    message: format!("Could not start following changes: {error}"),
                })
            })?;
        Ok(Self {
            stop,
            active,
            outbox: outbox.clone(),
        })
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.outbox.stop_watch(&self.active);
        self.stop.stop();
    }
}

/// The sessions or the notices.
pub(super) struct Overview {
    topic: MobileWatch,
    /// The shared model the last sessions snapshot arranged its projects by.
    /// Most sessions changes are session activity, which leaves the model
    /// alone, so a snapshot reads the model again only once its identity or
    /// sequence moves on.
    model: Option<WorkspaceModel>,
}

impl Overview {
    pub(super) fn sessions() -> Self {
        Self {
            topic: MobileWatch::Sessions,
            model: None,
        }
    }

    pub(super) fn notifications() -> Self {
        Self {
            topic: MobileWatch::Notifications,
            model: None,
        }
    }
}

impl Topic for Overview {
    fn open(&mut self, control: &mut ControlClient) -> Result<api::Event, Failure> {
        control.watch_mobile(self.topic).map_err(daemon_lost)?;
        self.read(control)
            .map_err(|error| Failure::DaemonLost(lost(&error)))
    }

    fn changed(&mut self, control: &mut ControlClient) -> Result<(), ControlError> {
        control.next_mobile_change()
    }

    fn read(&mut self, control: &mut ControlClient) -> Result<api::Event, ControlError> {
        match self.topic {
            MobileWatch::Sessions => sessions(control, &mut self.model),
            MobileWatch::Notifications => {
                let notices = translate::notices(&control.read_notifications()?);
                Ok(api::Event::Notifications(api::Notifications { notices }))
            }
            MobileWatch::Conversation(_) | MobileWatch::BridgePresence => {
                unreachable!("only the sessions and the notices are an overview")
            }
        }
    }

    fn rest(&self) -> Duration {
        match self.topic {
            MobileWatch::Sessions => SESSIONS_REST,
            _ => Duration::ZERO,
        }
    }
}

fn sessions(
    control: &mut ControlClient,
    model: &mut Option<WorkspaceModel>,
) -> Result<api::Event, ControlError> {
    let mut members = read_sessions(control)?;
    let doing: HashMap<_, _> = read_doing(control)?
        .into_iter()
        .map(|agent| (agent.session, agent))
        .collect();
    for member in &mut members {
        member.standing = doing
            .get(&member.session.id)
            .and_then(|agent| Standing::named(&agent.standing));
    }
    let waits = read_limit_waits(control, &members)?;
    // The daemon announces a sessions change for every model edit, so
    // a renamed, reordered or new channel reaches the phone too. The
    // sidebar's arrangement refines the list: without it the phone
    // groups sessions by project name, so failing to read it mustn't
    // cost the list itself. Worktree names come from each checkout's HEAD,
    // which no model edit announces, so they're resolved on every snapshot
    // even when the model is the one held.
    let model = current_model(control, model);
    let mut names = HashMap::new();
    let mut name = |repository: &Path, checkout: &Path| {
        names
            .entry(checkout.to_owned())
            .or_insert_with(|| translate::worktree_name(repository, checkout))
            .clone()
    };
    let sessions = members
        .iter()
        .map(|member| {
            let asks = doing
                .get(&member.session.id)
                .and_then(|agent| agent.saved_request.as_deref());
            translate::session(member, asks, waits.get(&member.session.id), &mut name)
        })
        .collect();
    let projects = model.map(|model| translate::projects(model, &mut name));
    Ok(api::Event::Sessions(api::Sessions { sessions, projects }))
}

fn read_sessions(control: &mut ControlClient) -> Result<Vec<directory::Member>, ControlError> {
    if let Some(members) = control.mobile_sessions_with_requests()? {
        return Ok(members);
    }
    let mut members = control.mobile_sessions()?;
    if !control.answers_pending() || members.iter().all(|member| member.request.is_none()) {
        return Ok(members);
    }
    let Ok(Some(requests)) = control.pending_requests() else {
        return Ok(members);
    };
    // The separate read can race an answer or request replacement. Use the
    // whole new summary or keep the listing's line without an answer token.
    let mut requests: HashMap<_, _> = requests.into_iter().collect();
    for member in &mut members {
        if let Some(request) = member.request.as_mut()
            && let Some(whole) = requests.remove(&member.session.id)
        {
            *request = whole;
        }
    }
    Ok(members)
}

/// What the daemon says each agent is doing. The list stands without it, in
/// the words of a daemon that can't say.
fn read_doing(control: &mut ControlClient) -> Result<Vec<AgentStanding>, ControlError> {
    match control.agents_doing(Authority::default()) {
        Err(error @ ControlError::Remote { .. }) => {
            tracing::debug!(%error, "cannot read what each agent is doing");
            Ok(Vec::new())
        }
        read => read,
    }
}

/// How each limited session waits for usage. An older daemon, or one that
/// refuses the read, leaves every limited session as not going on by itself.
fn read_limit_waits(
    control: &mut ControlClient,
    members: &[directory::Member],
) -> Result<HashMap<TerminalId, LimitWaitView>, ControlError> {
    if !control.tells_limit_waits() {
        return Ok(HashMap::new());
    }
    let chats: Vec<_> = members
        .iter()
        .filter(|member| {
            !member.exited && (member.standing == Some(Standing::Limited) || member.limit.is_some())
        })
        .map(|member| member.session.id)
        .collect();
    if chats.is_empty() {
        return Ok(HashMap::new());
    }
    match control.limit_waits(LimitWaits {
        chats,
        change: None,
    }) {
        Ok(Some(reply)) => Ok(reply
            .waits
            .into_iter()
            .map(|wait| (wait.chat, wait))
            .collect()),
        Ok(None) => Ok(HashMap::new()),
        Err(error @ ControlError::Remote { .. }) => {
            tracing::debug!(%error, "cannot read usage-limit waits");
            Ok(HashMap::new())
        }
        Err(error) => Err(error),
    }
}

/// The standings of [`read_doing`], without those this build doesn't know.
pub(super) fn read_standings(
    control: &mut ControlClient,
) -> Result<BTreeMap<TerminalId, Standing>, ControlError> {
    Ok(read_doing(control)?
        .into_iter()
        .filter_map(|agent| Some((agent.session, Standing::named(&agent.standing)?)))
        .collect())
}

/// The shared model as it is now: `held` while the daemon names it current,
/// else read again. A sequence read follows the sessions read that rearmed
/// the watch, so an edit it misses announces another change. A daemon that
/// can't name its sequence, or a read that fails, costs only the full read.
fn current_model<'a>(
    control: &mut ControlClient,
    held: &'a mut Option<WorkspaceModel>,
) -> Option<&'a WorkspaceModel> {
    let current = control.read_workspace_sequence().ok().flatten();
    if current.is_none() || held.as_ref().map(|model| (model.identity, model.sequence)) != current {
        *held = control.read_workspace_model().ok();
    }
    held.as_ref()
}

/// Sends the topic again as it changes: the first change at once, later ones
/// no sooner than its rest after the last read. The daemon announces nothing
/// more until a read begins, so the read after a rest covers all that changed
/// during it.
fn follow(
    control: &mut ControlClient,
    topic: &mut impl Topic,
    mut last: api::Event,
    outbox: &Outbox,
    active: &AtomicBool,
) -> Result<(), ControlError> {
    let mut read_at: Option<Instant> = None;
    loop {
        topic.changed(control)?;
        if let Some(read_at) = read_at {
            thread::sleep(topic.rest().saturating_sub(read_at.elapsed()));
        }
        if !outbox.wait_for_room(active) {
            return Ok(());
        }
        let event = topic.read(control)?;
        read_at = Some(Instant::now());
        if event != last {
            last = event.clone();
            outbox.send_while_watched(active, api::ServerLine::Event(event));
        }
    }
}

fn lost(error: &ControlError) -> String {
    format!("Lost the connection to the computer's cagents background service: {error}")
}

#[cfg(test)]
mod tests {
    use std::{
        os::unix::net::{UnixListener, UnixStream},
        sync::mpsc,
    };

    use super::*;
    use crate::mobile_bridge::Outgoing;
    use cagents::{
        model::{BootId, HostIncarnation, HostSessionId},
        notifications,
        terminal::ipc::{
            ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
            ServerResponse, read_frame, write_frame,
        },
    };

    #[test]
    fn unwatch_can_interrupt_the_daemon_handshake() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("daemon");
        let listener = UnixListener::bind(&path).unwrap();
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("fixture-session"),
            boot_id: BootId::new("fixture-boot"),
            host_incarnation: HostIncarnation::new("fixture-daemon"),
        };
        let (outbox, lines) = Outbox::new();
        let deadline = Duration::from_secs(5);
        let watch = Watch::start(&path, &proof, Overview::notifications(), 1, &outbox)
            .unwrap_or_else(|_| panic!("the watch started"));
        let (mut socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(deadline)).unwrap();
        let hello = read_frame::<ClientEnvelope>(&mut socket).unwrap().unwrap();
        assert!(matches!(hello.request, ClientRequest::Connect { .. }));

        // Keep the handshake pending. An unwatch closes the connection
        // without requiring the daemon to finish opening it.
        drop(watch);
        assert!(read_frame::<ClientEnvelope>(&mut socket).unwrap().is_none());
        assert!(matches!(
            lines.outgoing.recv_timeout(deadline).unwrap(),
            Outgoing::Line(line) if matches!(*line, api::ServerLine::Error { id: Some(1), .. })
        ));
        assert!(lines.outgoing.try_recv().is_err());
    }

    #[test]
    fn notification_watch_reads_on_change_and_closes_its_socket_on_unwatch() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("daemon");
        let listener = UnixListener::bind(&path).unwrap();
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("fixture-session"),
            boot_id: BootId::new("fixture-boot"),
            host_incarnation: HostIncarnation::new("fixture-daemon"),
        };
        let (outbox, lines) = Outbox::new();
        let (changed, change) = mpsc::channel();
        let deadline = Duration::from_secs(5);
        let daemon_proof = proof.clone();
        let daemon = thread::spawn(move || {
            let (mut wire, _) = listener.accept().unwrap();
            wire.set_read_timeout(Some(deadline)).unwrap();
            let request =
                |wire: &mut UnixStream| read_frame::<ClientEnvelope>(wire).unwrap().unwrap();
            let reply = |wire: &mut UnixStream, id: Option<u64>, message| {
                write_frame(
                    wire,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: id,
                        proof: daemon_proof.clone(),
                        message,
                    },
                )
                .unwrap();
            };
            let response = |wire: &mut UnixStream, id, response| {
                reply(wire, Some(id), ServerMessage::Response { response });
            };
            let connect = request(&mut wire);
            response(
                &mut wire,
                connect.request_id,
                ServerResponse::Connected {
                    proof: daemon_proof.clone(),
                    resumed: Vec::new(),
                },
            );
            let subscribe = request(&mut wire);
            let topic = MobileWatch::Notifications;
            assert_eq!(subscribe.request, ClientRequest::WatchMobile { topic });
            response(&mut wire, subscribe.request_id, ServerResponse::Accepted);
            let read = request(&mut wire);
            assert_eq!(read.request, ClientRequest::ReadNotifications);

            // Invalidate while the initial read is pending. The bridge must
            // keep the edge even if it lands ahead of the correlated reply.
            reply(&mut wire, None, ServerMessage::MobileChanged { topic });
            response(
                &mut wire,
                read.request_id,
                ServerResponse::Notifications {
                    snapshot: notifications::Snapshot::default(),
                },
            );
            let reread = request(&mut wire);
            assert_eq!(reread.request, ClientRequest::ReadNotifications);
            response(
                &mut wire,
                reread.request_id,
                ServerResponse::Notifications {
                    snapshot: notifications::Snapshot {
                        notices: vec![notifications::Notice {
                            id: uuid::Uuid::new_v4(),
                            event: notifications::Event::session(
                                TerminalId::new(),
                                cagents::agent::Provider::Claude,
                                "/fixture".into(),
                                notifications::Evidence {
                                    key: "request".into(),
                                    kind: notifications::Kind::Waiting,
                                },
                            ),
                            delivered: false,
                            acknowledged: false,
                            window: None,
                        }],
                        diagnostic: None,
                    },
                },
            );
            changed.send(()).unwrap();
            // After those two snapshots, nothing else is requested. Dropping
            // the watch shuts down the stream and unregisters it at the host.
            assert!(read_frame::<ClientEnvelope>(&mut wire).unwrap().is_none());
        });

        let watch = Watch::start(&path, &proof, Overview::notifications(), 1, &outbox)
            .unwrap_or_else(|_| panic!("the watch opened"));
        change.recv_timeout(deadline).unwrap();
        let line = || match lines.outgoing.recv_timeout(deadline).unwrap() {
            Outgoing::Line(line) => *line,
            Outgoing::Exit => panic!("the bridge exited"),
            Outgoing::TerminalScreen(_) => panic!("unexpected terminal screen"),
        };
        assert_eq!(
            line(),
            api::ServerLine::Ok {
                id: 1,
                reply: api::Reply::default()
            }
        );
        assert!(
            matches!(line(), api::ServerLine::Event(api::Event::Notifications(event))
            if event.notices.is_empty())
        );
        assert!(
            matches!(line(), api::ServerLine::Event(api::Event::Notifications(event))
            if event.notices.len() == 1)
        );
        drop(watch);
        daemon.join().unwrap();
        assert!(lines.outgoing.try_recv().is_err());
    }

    /// Session activity, the most frequent sessions change, leaves the model
    /// alone: the bridge asks for its sequence and reuses the model it holds.
    /// An edit advances the sequence and the model is read again, and a
    /// failed read leaves the sidebar's arrangement out but keeps the watch.
    /// Changes after the first are read only once the sessions have rested.
    #[test]
    fn sessions_watch_rereads_the_model_only_after_it_changes() {
        use cagents::{
            agent_execution::{Reply, directory},
            terminal::ipc::{ProtocolError, ProtocolErrorCode},
            workspace_model::{ModelProject, metadata},
        };

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("daemon");
        let listener = UnixListener::bind(&path).unwrap();
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("fixture-session"),
            boot_id: BootId::new("fixture-boot"),
            host_incarnation: HostIncarnation::new("fixture-daemon"),
        };
        let (outbox, lines) = Outbox::new();
        let (finished, finish) = mpsc::channel();
        let deadline = Duration::from_secs(5);
        let identity = uuid::Uuid::from_u128(7);
        let model = move |sequence, name: &str| WorkspaceModel {
            identity,
            sequence,
            projects: vec![ModelProject {
                repository: "/p/app".into(),
                name: name.into(),
                kind: Default::default(),
                ordinal: 1,
            }],
            ..Default::default()
        };
        let daemon_proof = proof.clone();
        let daemon = thread::spawn(move || {
            let (mut wire, _) = listener.accept().unwrap();
            wire.set_read_timeout(Some(deadline)).unwrap();
            let request =
                |wire: &mut UnixStream| read_frame::<ClientEnvelope>(wire).unwrap().unwrap();
            let reply = |wire: &mut UnixStream, id: Option<u64>, message| {
                write_frame(
                    wire,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: id,
                        proof: daemon_proof.clone(),
                        message,
                    },
                )
                .unwrap();
            };
            let respond = |wire: &mut UnixStream, id, response| {
                reply(wire, Some(id), ServerMessage::Response { response });
            };
            let connect = request(&mut wire);
            respond(
                &mut wire,
                connect.request_id,
                ServerResponse::Connected {
                    proof: daemon_proof.clone(),
                    resumed: Vec::new(),
                },
            );
            let topic = MobileWatch::Sessions;
            let subscribe = request(&mut wire);
            assert_eq!(subscribe.request, ClientRequest::WatchMobile { topic });
            respond(&mut wire, subscribe.request_id, ServerResponse::Accepted);
            // Each snapshot lists the sessions, then asks which model is
            // current, answered here with `sequence`.
            let sessions_then_sequence = |wire: &mut UnixStream, sequence| {
                let list = request(wire);
                assert!(
                    matches!(list.request, ClientRequest::Agent { .. }),
                    "{:?}",
                    list.request
                );
                respond(
                    wire,
                    list.request_id,
                    ServerResponse::Agent(Reply::Context(directory::Context {
                        sessions: directory::Sessions {
                            caller: None,
                            scope: directory::Scope::All,
                            sessions: Vec::new(),
                        },
                        lineage_channel: None,
                    })),
                );
                let current = request(wire);
                assert_eq!(
                    current.request,
                    ClientRequest::ReadWorkspaceMetadata {
                        query: metadata::Query::Sequence
                    }
                );
                respond(
                    wire,
                    current.request_id,
                    ServerResponse::WorkspaceMetadata(metadata::Reply::Sequence {
                        identity,
                        sequence,
                    }),
                );
            };
            let read_model = |wire: &mut UnixStream| {
                let read = request(wire);
                assert_eq!(read.request, ClientRequest::ReadWorkspaceModel);
                read.request_id
            };

            sessions_then_sequence(&mut wire, 1);
            let read = read_model(&mut wire);
            respond(
                &mut wire,
                read,
                ServerResponse::WorkspaceModel {
                    model: model(1, "App"),
                },
            );

            // A session went idle: the model is still at 1, so the next
            // request is the following change's session list, not a model read.
            reply(&mut wire, None, ServerMessage::MobileChanged { topic });
            let reading_since = Instant::now();
            sessions_then_sequence(&mut wire, 1);

            // The project was renamed right after that read.
            reply(&mut wire, None, ServerMessage::MobileChanged { topic });
            sessions_then_sequence(&mut wire, 2);
            assert!(reading_since.elapsed() >= SESSIONS_REST);
            let read = read_model(&mut wire);
            respond(
                &mut wire,
                read,
                ServerResponse::WorkspaceModel {
                    model: model(2, "Renamed"),
                },
            );

            // Another edit, whose read fails.
            reply(&mut wire, None, ServerMessage::MobileChanged { topic });
            sessions_then_sequence(&mut wire, 3);
            let read = read_model(&mut wire);
            reply(
                &mut wire,
                Some(read),
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::Internal,
                    "the model is unreadable",
                    false,
                )),
            );

            // Nothing is held after the failure, so even an unchanged
            // sequence reads the model again.
            reply(&mut wire, None, ServerMessage::MobileChanged { topic });
            sessions_then_sequence(&mut wire, 3);
            let read = read_model(&mut wire);
            respond(
                &mut wire,
                read,
                ServerResponse::WorkspaceModel {
                    model: model(3, "Renamed"),
                },
            );
            finished.send(()).unwrap();
            assert!(read_frame::<ClientEnvelope>(&mut wire).unwrap().is_none());
        });

        let watch = Watch::start(&path, &proof, Overview::sessions(), 1, &outbox)
            .unwrap_or_else(|_| panic!("the watch opened"));
        let line = || match lines.outgoing.recv_timeout(deadline).unwrap() {
            Outgoing::Line(line) => *line,
            Outgoing::Exit => panic!("the bridge exited"),
            Outgoing::TerminalScreen(_) => panic!("unexpected terminal screen"),
        };
        let projects = || match line() {
            api::ServerLine::Event(api::Event::Sessions(sessions)) => sessions
                .projects
                .map(|projects| projects.into_iter().map(|project| project.name).collect()),
            other => panic!("expected sessions, got {other:?}"),
        };
        assert!(matches!(line(), api::ServerLine::Ok { id: 1, .. }));
        assert_eq!(projects(), Some(vec!["App".to_owned()]));
        // The idle flip changed nothing the phone shows, so the next event is
        // the rename.
        assert_eq!(projects(), Some(vec!["Renamed".to_owned()]));
        assert_eq!(projects(), None);
        assert_eq!(projects(), Some(vec!["Renamed".to_owned()]));
        finish.recv_timeout(deadline).unwrap();
        drop(watch);
        daemon.join().unwrap();
        assert!(lines.outgoing.try_recv().is_err());
    }

    #[test]
    fn sessions_read_answers_in_one_request_when_negotiated() {
        use cagents::{
            agent::{ActivityState, Provider},
            agent_execution::{Lineage, Reply, directory},
            chat::{self, RequestKind, RequestSummary},
            terminal::ipc::{
                FrameCodec, MAX_FRAME_BYTES,
                named::{
                    ChatPendingRequests, ChatPendingRequestsReply, Frame, MobileSession,
                    MobileSessions, NamedEnvelope, Operation, PendingRequestLine, Recorded,
                },
            },
        };

        let member = |id: TerminalId, request: Option<RequestSummary>| directory::Member {
            session: directory::Entry {
                id,
                surface: directory::Surface::Chat,
                provider: Some(Provider::Claude),
                title: None,
                channel: None,
                view_scope: None,
                channel_repository: None,
                lineage_channel: None,
                state: ActivityState::Approval,
                directory: None,
                worktree: None,
                project: None,
                project_name: None,
                delegation: None,
                relation: directory::Relation::Peer,
                lineage: Lineage(id),
            },
            exited: false,
            failure: None,
            active_at: None,
            limit: None,
            account: None,
            cache: None,
            context: None,
            request,
            background: None,
            standing: None,
        };
        let line = |summary: &str| RequestSummary {
            kind: RequestKind::Approval,
            summary: summary.into(),
            id: String::new(),
            token: String::new(),
            quick: Vec::new(),
            asked_at_ms: None,
        };
        let whole = RequestSummary {
            id: "call-1".into(),
            token: "token-1".into(),
            quick: vec![chat::QuickAnswer {
                label: "Allow".into(),
                action: "allow".into(),
                answers: Vec::new(),
                declines: false,
            }],
            ..line("Run ls")
        };
        let (waiting, answered, idle) = (TerminalId::new(), TerminalId::new(), TerminalId::new());
        let listed = || {
            vec![
                member(waiting, Some(line("Run old"))),
                member(answered, Some(line("Run pwd"))),
                member(idle, None),
            ]
        };
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("fixture-session"),
            boot_id: BootId::new("fixture-boot"),
            host_incarnation: HostIncarnation::new("fixture-daemon"),
        };
        let daemon = |offer: &'static str,
                      combined: Option<Option<Vec<MobileSession>>>,
                      legacy: Option<Vec<PendingRequestLine>>| {
            let (stream, mut wire) = UnixStream::pair().unwrap();
            let proof = proof.clone();
            let baseline = listed();
            let daemon = thread::spawn(move || {
                wire.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let hello = read_frame::<ClientEnvelope>(&mut wire).unwrap().unwrap();
                let welcome = ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(hello.request_id),
                    proof: proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: proof.clone(),
                            resumed: Vec::new(),
                        },
                    },
                };
                write_frame(&mut wire, &(welcome, *b"CAC1", offer)).unwrap();
                let request = |wire: &mut UnixStream| {
                    FrameCodec::new(MAX_FRAME_BYTES)
                        .read_decoding(wire, Frame::<ClientEnvelope>::decode)
                        .unwrap()
                        .unwrap()
                };
                if let Some(sessions) = combined {
                    let Frame::Named(list) = request(&mut wire) else {
                        panic!("expected one named session listing");
                    };
                    assert_eq!(list.capability(), Some(MobileSessions::CAPABILITY));
                    let fallback = sessions.is_none();
                    let sessions: <MobileSessions as Operation>::Reply = Recorded(sessions);
                    let reply = NamedEnvelope::new(
                        PROTOCOL_VERSION,
                        list.request_id,
                        proof.clone(),
                        MobileSessions::CAPABILITY,
                        sessions,
                    )
                    .unwrap();
                    write_frame(&mut wire, &reply.wire()).unwrap();
                    if !fallback {
                        assert!(read_frame::<ClientEnvelope>(&mut wire).unwrap().is_none());
                        return;
                    }
                }

                let Frame::Baseline(list) = request(&mut wire) else {
                    panic!("expected the baseline session listing");
                };
                assert!(matches!(
                    list.request,
                    ClientRequest::Agent {
                        operation: cagents::agent_execution::Operation::Context {
                            scope: directory::Scope::All,
                            standing: false,
                        },
                        ..
                    }
                ));
                write_frame(
                    &mut wire,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(list.request_id),
                        proof: proof.clone(),
                        message: ServerMessage::Response {
                            response: ServerResponse::Agent(Reply::Context(directory::Context {
                                sessions: directory::Sessions {
                                    caller: None,
                                    scope: directory::Scope::All,
                                    sessions: baseline,
                                },
                                lineage_channel: None,
                            })),
                        },
                    },
                )
                .unwrap();
                if let Some(requests) = legacy {
                    let Frame::Named(pending) = request(&mut wire) else {
                        panic!("expected the legacy pending-requests read");
                    };
                    assert_eq!(pending.capability(), Some(ChatPendingRequests::CAPABILITY));
                    let reply = NamedEnvelope::new(
                        PROTOCOL_VERSION,
                        pending.request_id,
                        proof,
                        ChatPendingRequests::CAPABILITY,
                        ChatPendingRequestsReply { requests },
                    )
                    .unwrap();
                    write_frame(&mut wire, &reply.wire()).unwrap();
                }
                // Nothing more is asked.
                assert!(read_frame::<ClientEnvelope>(&mut wire).unwrap().is_none());
            });
            (ControlClient::from_stream(stream).unwrap(), daemon)
        };

        let read = |(mut control, served): (ControlClient, thread::JoinHandle<()>)| {
            let members = read_sessions(&mut control).unwrap();
            drop(control);
            served.join().unwrap();
            members
                .into_iter()
                .map(|member| (member.session.id, member.request))
                .collect::<Vec<_>>()
        };

        let combined = vec![
            member(waiting, Some(whole.clone())).into(),
            member(idle, None).into(),
        ];
        assert_eq!(
            read(daemon(
                "chat.answer_pending.v1\nmobile.sessions.v1",
                Some(Some(combined)),
                None
            )),
            [(waiting, Some(whole.clone())), (idle, None)]
        );

        // The older daemon and an oversized combined result use two reads.
        // A request answered between those reads keeps its line without a token.
        for (offer, combined) in [
            ("chat.answer_pending.v1\nchat.pending_requests.v1", None),
            (
                "chat.answer_pending.v1\nchat.pending_requests.v1\nmobile.sessions.v1",
                Some(None),
            ),
        ] {
            assert_eq!(
                read(daemon(
                    offer,
                    combined,
                    Some(vec![PendingRequestLine::new(waiting, whole.clone())])
                )),
                [
                    (waiting, Some(whole.clone())),
                    (answered, Some(line("Run pwd"))),
                    (idle, None)
                ]
            );
        }

        // A daemon without answer support is only asked for the baseline list.
        assert_eq!(
            read(daemon("mobile.sessions.v1", None, None)),
            listed()
                .into_iter()
                .map(|member| (member.session.id, member.request))
                .collect::<Vec<_>>()
        );
    }
}
