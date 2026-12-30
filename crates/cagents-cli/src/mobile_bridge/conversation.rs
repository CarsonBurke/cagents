//! Following one native chat for a phone.
//!
//! Each watch holds its own daemon connection, as a window's chat pane does:
//! attaching subscribes the connection to the chat, and the daemon then says
//! when the chat changed. The watch reads each change as a presentation
//! delta, applies it to the snapshot it holds, and sends the phone only what
//! differs from what the phone already has ([`Mirror`]).
//!
//! The connection's own thread owns the snapshot and is the only writer to
//! the socket; a second thread only reads frames into the same queue the
//! phone's commands arrive on, so requests and their replies stay in order.
//!
//! A conversation whose idle provider the daemon let go is followed like any
//! other. What needs the provider back asks the daemon to resume it first,
//! and the watch goes on with the conversation the daemon answers with.
//!
//! Where the daemon can, each watch reads its own part of the conversation
//! ([`OwnWindow`]), so the phone keeps the newest messages and what it loaded
//! before them while a window on the computer goes elsewhere.
//!
//! Every request the phone sends a watch is answered, including those the
//! watch couldn't finish before it ended.

use std::{
    collections::HashMap,
    net::Shutdown,
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread,
    time::{Duration, Instant},
};

use cagents_mobile_api as api;

use super::{
    Failure, Outbox, WatchSocket, daemon_lost, details, files,
    own_window::{self, OwnWindow, Place},
    translate::{self, Mirror},
};
use cagents::{
    chat::{
        self,
        find::Earlier,
        own_window::{Ask, Reply, Scope},
    },
    control::{ControlClient, ControlError},
    model::{HostSessionProof, TerminalId},
    terminal::ipc::{
        ClientEnvelope, ClientRequest, FrameError, MobileWatch, ProtocolError, ProtocolErrorCode,
        ServerEnvelope, ServerMessage, ServerResponse,
        capabilities::Capability,
        decoding_from, encoding_for,
        named::{self, ChatOwnWindow, Frame, NamedEnvelope, Operation as _},
        write_frame,
    },
};

/// What the phone asked of a watched conversation.
pub enum Command {
    /// A chat command, answered on the phone's request `id`.
    Chat {
        id: u64,
        command: chat::Command,
        /// What a message is delivered once under.
        key: Option<chat::DeliveryKey>,
    },
    Detail {
        id: u64,
        request: details::Request,
        slot: Arc<()>,
    },
    /// A message with images, files or both.
    AttachedPrompt {
        id: u64,
        text: String,
        images: Vec<api::ImageUpload>,
        files: files::Taken,
        mode: api::SendMode,
        key: Option<chat::DeliveryKey>,
        slot: Arc<()>,
    },
    RefreshReadCheckpoint {
        id: u64,
    },
    Read {
        id: u64,
        checkpoint: uuid::Uuid,
    },
    /// Show the newest messages again.
    Latest {
        id: u64,
        /// The app asks by itself, for someone at the end.
        following: bool,
    },
    /// End the watch.
    Stop,
}

/// How long attaching may take: the daemon may first load a long
/// transcript, as it does for the desktop.
const ATTACH_TIMEOUT: Duration = Duration::from_secs(70);

/// How often a watch holding back for a slow phone checks whether it caught
/// up.
const CONGESTION_RECHECK: Duration = Duration::from_millis(100);

/// How often a watch looks whether the provider gave the earlier messages it
/// was asked for. Only their arrival is announced.
const LOADING_RECHECK: Duration = Duration::from_secs(2);

/// How long the phone's request for them stays open. They show when they come
/// after that too.
const LOADING_LIMIT: Duration = Duration::from_secs(30);

/// Where a watch starts.
#[derive(Default)]
pub struct Start {
    /// Where the phone was in the conversation, and is from now on.
    pub place: Place,
    /// Whether the person is returning to the conversation they had open,
    /// where the app says so.
    pub returning: Option<bool>,
    /// Whether the phone may start an agent that ended.
    pub starts_work: bool,
}

/// A running watch. Dropping it ends the watch, and nothing about the
/// conversation reaches the phone from it afterwards.
pub struct Watch {
    stop: WatchSocket,
    commands: Sender<Input>,
    current: Current,
}

#[cfg(test)]
impl Watch {
    /// A watch whose commands are read directly by a bridge test without
    /// spawning daemon threads.
    pub(super) fn for_test() -> (Self, Receiver<Command>) {
        let (tx, rx) = mpsc::channel();
        let (cmd_tx, cmd_rx) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(input) = rx.recv() {
                if let Input::Command(command) = input {
                    let stop = matches!(command, Command::Stop);
                    if cmd_tx.send(command).is_err() || stop {
                        break;
                    }
                }
            }
        });
        (
            Self {
                stop: WatchSocket::default(),
                commands: tx,
                current: Current(Arc::new(Mutex::new(true))),
            },
            cmd_rx,
        )
    }
}

/// Whether a watch still speaks for its conversation. Sending under its lock
/// means a watch that was replaced can't send after its replacement started.
#[derive(Clone)]
struct Current(Arc<Mutex<bool>>);

impl Current {
    fn send(&self, send: impl FnOnce()) -> bool {
        let current = self.0.lock().unwrap_or_else(|poison| poison.into_inner());
        if *current {
            send();
        }
        *current
    }

    fn active(&self) -> bool {
        *self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    fn end(&self) {
        *self.0.lock().unwrap_or_else(|poison| poison.into_inner()) = false;
    }
}

/// Only a phone allowed to start work can ask for an ended agent to restart.
/// Waking an idle provider is a separate request, even when the phone's last
/// view of that provider is out of date.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenFor<'a> {
    Read,
    ResumeParked,
    Restart(&'a str),
}

type Open = dyn FnMut(TerminalId, OpenFor<'_>) -> Result<Opening, Failure> + Send;

struct Opening {
    session: chat::Session,
    resume_note: Option<String>,
    notice: Option<uuid::Uuid>,
    stream: UnixStream,
    /// The protocol the daemon speaks on it.
    protocol: u16,
    proof: HostSessionProof,
    next_request_id: u64,
    /// Whether the daemon lets a reader have a window of its own.
    own_window: bool,
}

impl Watch {
    /// Resolve and attach on the watch's worker. The phone can issue an
    /// unwatch before any of the daemon requests in setup has answered.
    pub fn connect(
        id: u64,
        chat_id: TerminalId,
        socket: PathBuf,
        proof: HostSessionProof,
        outbox: Outbox,
        detail: Arc<details::Shared>,
        from: Start,
        ended: impl FnOnce(TerminalId, Option<String>) + Send + 'static,
    ) -> std::io::Result<Self> {
        Self::start(
            id,
            chat_id,
            outbox,
            detail,
            from,
            move |stop, chat_id, purpose| {
                let mut control = ControlClient::connect_observing_socket(&socket, |stream| {
                    stop.register(stream)
                })
                .map_err(daemon_lost)?;
                if control.proof() != &proof {
                    return Err(Failure::DaemonLost(
                        "The computer's cagents background service was replaced.".into(),
                    ));
                }
                let (session, resume_note) = match purpose {
                    OpenFor::Read => hosted(&mut control, chat_id)
                        .map_err(daemon_lost)?
                        .map(|session| (session, None)),
                    OpenFor::ResumeParked => control
                        .hosted_chat(chat_id, true)
                        .map_err(daemon_lost)?
                        .map(|session| (session, None)),
                    OpenFor::Restart(conversation) => control
                        .restart_hosted_chat(chat_id, conversation)
                        .map_err(daemon_lost)?
                        .map(|reply| (reply.session, reply.note)),
                }
                .ok_or_else(|| {
                    Failure::Refused(api_error(
                        api::ErrorCode::NotWatchable,
                        "Only a running chat can be followed from the phone.",
                    ))
                })?;
                // Capture the exact old notice before attaching and reading
                // the snapshot the phone will display. Later notices keep
                // their own identities, even for this same conversation.
                let notice = control
                    .read_notifications()
                    .ok()
                    .and_then(|snapshot| unread_session_notice(snapshot, chat_id));
                let own_window = control.supports(Capability::ChatOwnWindow);
                let protocol = control.protocol();
                let (stream, proof, next_request_id) = control.into_unsubscribed_stream();
                Ok(Opening {
                    session,
                    resume_note,
                    notice,
                    stream,
                    protocol,
                    proof,
                    next_request_id,
                    own_window,
                })
            },
            ended,
        )
    }

    fn start(
        id: u64,
        chat_id: TerminalId,
        outbox: Outbox,
        detail: Arc<details::Shared>,
        from: Start,
        mut open: impl FnMut(&WatchSocket, TerminalId, OpenFor<'_>) -> Result<Opening, Failure>
        + Send
        + 'static,
        ended: impl FnOnce(TerminalId, Option<String>) + Send + 'static,
    ) -> std::io::Result<Self> {
        let stop = WatchSocket::default();
        let worker_stop = stop.clone();
        let (commands, inputs) = mpsc::channel();
        let feed = commands.clone();
        let current = Current(Arc::new(Mutex::new(true)));
        let speaking = current.clone();
        thread::Builder::new()
            .name("mobile-conversation".into())
            .spawn(move || {
                let opening = worker_stop.clone();
                let mut open: Box<Open> =
                    Box::new(move |chat_id, resume| open(&opening, chat_id, resume));
                let Opening {
                    session,
                    resume_note: _,
                    notice,
                    stream,
                    protocol,
                    proof,
                    next_request_id,
                    own_window,
                } = match open(chat_id, OpenFor::Read) {
                    Ok(opening) => opening,
                    Err(failure) => {
                        let failure = if speaking.active() {
                            failure
                        } else {
                            Failure::Refused(stopped_during_attach())
                        };
                        let closing = failure.reply(id, &outbox);
                        worker_stop.stop();
                        ended(chat_id, None);
                        fail_requests(
                            waiting_requests(&inputs),
                            &outbox,
                            "The chat stopped being followed before it opened.",
                        );
                        if let Some(message) = closing {
                            outbox.close(message);
                        }
                        return;
                    }
                };
                let mut connection = Connection {
                    stream,
                    protocol,
                    proof,
                    next_request_id,
                    chat_id,
                    outbox,
                    current: speaking,
                    detail,
                    open,
                    socket: worker_stop.clone(),
                    link: 0,
                    feed,
                    inputs,
                    pending: HashMap::new(),
                    read_checkpoint_ready: None,
                    window: own_window.then(OwnWindow::new),
                    wanted: Vec::new(),
                    loading: None,
                    early: None,
                    place: from.place,
                    starts_work: from.starts_work,
                };
                let end = connection.run(id, session, notice, from.returning);
                worker_stop.stop();
                // Only a live watch can report an unexpected daemon loss.
                // An unwatch also shuts down this stream to interrupt setup.
                let end = if connection.current.active() {
                    end
                } else {
                    End::Phone
                };
                let unfollowable = match &end {
                    End::Conversation(message) => Some(message.clone()),
                    End::Phone | End::Daemon(_) => None,
                };
                ended(chat_id, unfollowable);
                connection.abandon(&end);
                if let End::Daemon(message) = end {
                    connection.outbox.close(message);
                }
            })?;
        Ok(Self {
            stop,
            commands,
            current,
        })
    }

    /// Whether the watch was still running to take `command`.
    pub fn send(&self, command: Command) -> bool {
        self.commands.send(Input::Command(command)).is_ok()
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.current.end();
        self.stop.stop();
        let _ = self.commands.send(Input::Command(Command::Stop));
    }
}

/// Why a watch ended.
enum End {
    /// The phone ended it.
    Phone,
    /// The conversation can't be followed any more.
    Conversation(String),
    /// The daemon went away; the bridge stops.
    Daemon(String),
}

enum Input {
    /// What arrived on the daemon connection numbered first.
    Frame(u64, Box<Result<Option<Arrived>, FrameError>>),
    Command(Command),
}

/// What the daemon sent.
struct Arrived {
    envelope: ServerEnvelope,
    /// Which window a read's answer shows, where the watch may have its own.
    scope: Option<Scope>,
}

impl Arrived {
    fn read(reader: &mut UnixStream, protocol: u16) -> Result<Option<Self>, FrameError> {
        Ok(
            match decoding_from(protocol, || named::read_response(reader))? {
                None => None,
                Some(Frame::Baseline(envelope)) => Some(Self {
                    envelope,
                    scope: None,
                }),
                // A watch asks for nothing else by name.
                Some(Frame::Named(named)) => {
                    let (scope, response) = named.decode_payload::<Reply>()?.decode()?;
                    Some(Self {
                        envelope: ServerEnvelope {
                            version: named.version,
                            request_id: Some(named.request_id),
                            proof: named.proof,
                            message: ServerMessage::Response { response },
                        },
                        scope: Some(scope),
                    })
                }
            },
        )
    }
}

/// What a daemon request in flight was for.
enum Pending {
    Read {
        final_read: bool,
        refresh: Option<ReadCheckpoint>,
        /// How many of [`Connection::wanted`] this answers.
        wanted: usize,
    },
    ReadCheckpoint {
        id: u64,
    },
    AcknowledgeChat {
        id: u64,
        notice: Option<uuid::Uuid>,
    },
    Chat {
        id: u64,
        attached: Option<Attached>,
        /// Whether it changes something, so that losing its answer leaves
        /// open whether it did.
        changes: bool,
        /// The request, while it may still be made once more of the
        /// conversation the daemon resumes in this one's place.
        again: Option<Box<ClientRequest>>,
    },
    Detail {
        id: u64,
        read: details::Read,
        slot: Arc<()>,
    },
}

/// What a message sent with photos or files holds until it is answered.
struct Attached {
    /// Lets the next such message go.
    _slot: Arc<()>,
    files: files::Sent,
}

struct ReadCheckpoint {
    id: u64,
    notification_request: u64,
    notice: Option<uuid::Uuid>,
}

/// What the phone asked its window to show.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Wanted {
    Earlier,
    Latest,
}

struct Connection {
    stream: UnixStream,
    /// The protocol its daemon speaks, which doesn't change: a watch ends once
    /// another daemon answers.
    protocol: u16,
    proof: HostSessionProof,
    next_request_id: u64,
    chat_id: TerminalId,
    outbox: Outbox,
    current: Current,
    detail: Arc<details::Shared>,
    open: Box<Open>,
    /// Lets the phone interrupt the connection in use.
    socket: WatchSocket,
    /// Which daemon connection this is, counted so that what an earlier one
    /// still delivers is told apart.
    link: u64,
    feed: Sender<Input>,
    inputs: Receiver<Input>,
    /// What each daemon request in flight was for.
    pending: HashMap<u64, Pending>,
    /// Attention captured before the next full presentation read.
    read_checkpoint_ready: Option<ReadCheckpoint>,
    /// The part of the conversation the phone has, unless the daemon only
    /// has the window every reader shares.
    window: Option<OwnWindow>,
    /// The phone's requests to show another part of the conversation, until
    /// a read of its window answers them.
    wanted: Vec<(u64, Wanted)>,
    /// When the phone stops waiting for earlier messages the provider was
    /// asked for.
    loading: Option<Instant>,
    /// What the daemon said about the chat while the phone's window was read
    /// for the first time.
    early: Option<Arrived>,
    /// Where the phone is, for when it comes back to the conversation.
    place: Place,
    /// Whether the phone may start an agent that ended.
    starts_work: bool,
}

/// What a watch holds of its conversation between daemon messages.
struct Followed {
    session: String,
    snapshot: chat::Snapshot,
    mirror: Mirror,
    detail: details::Scope,
    /// A change the held snapshot may predate.
    changed: bool,
    /// A publication read is in flight; one at a time keeps them in order.
    reading: bool,
    read_epoch: u64,
    read_checkpoint: uuid::Uuid,
    read_checkpoint_request: Option<u64>,
    read_notice: Option<uuid::Uuid>,
    /// The daemon removed the chat or its provider completed. Try one
    /// final presentation read before ending the watch.
    ending: bool,
}

impl Connection {
    /// Follow the chat until the phone, the conversation or the daemon ends
    /// the watch.
    fn run(
        &mut self,
        id: u64,
        session: chat::Session,
        notice: Option<uuid::Uuid>,
        returning: Option<bool>,
    ) -> End {
        let provider = session.launch.provider;
        let place = translate::Place::local(session.launch.recipe.working_directory.clone());
        let held = self.returned(returning);
        let snapshot = match self.attach(session, held.as_ref()) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let error = if self.current.active() {
                    error
                } else {
                    stopped_during_attach()
                };
                self.outbox.error(Some(id), error);
                return End::Phone;
            }
        };
        let mut followed = Followed {
            session: self.chat_id.to_string(),
            snapshot,
            detail: details::Scope::new(self.detail.clone(), place.directory.clone()),
            mirror: Mirror::new(provider, place, self.detail.files),
            // Attaching dropped the change notices that arrived during it,
            // so read once to begin with.
            changed: true,
            reading: false,
            read_epoch: 0,
            read_checkpoint: uuid::Uuid::new_v4(),
            read_checkpoint_request: None,
            read_notice: notice,
            ending: false,
        };
        // Before `send`, as in `publish`: finding the pictures reads the disk.
        let update = self.current.active().then(|| {
            followed
                .mirror
                .update(&followed.session, &followed.snapshot, true)
        });
        // The phone may have stopped or replaced this watch while it was
        // attaching; then neither the answer nor the conversation is wanted.
        let opened = self.current.send(|| {
            self.outbox.ok(id);
            if let Some(mut update) = update.flatten() {
                if update.reset {
                    update.read_checkpoint = Some(followed.read_checkpoint.to_string());
                }
                self.outbox
                    .event(api::Event::Conversation(Box::new(update)));
            }
        });
        if !opened {
            self.outbox.error(Some(id), stopped_during_attach());
            return End::Phone;
        }
        if let Err(error) = self.read_frames() {
            return End::Conversation(format!("Could not follow the chat: {error}"));
        }
        loop {
            // A phone that is behind gets the conversation as it stands once
            // it catches up, rather than every publication on the way.
            let due = followed.changed && !followed.reading;
            let held_back = due.then(|| self.hold_back(&followed)).flatten();
            if due && held_back.is_none() {
                match self.read_window(&followed) {
                    Ok(request_id) => {
                        self.pending.insert(
                            request_id,
                            Pending::Read {
                                final_read: followed.ending,
                                refresh: self.read_checkpoint_ready.take(),
                                wanted: self.wanted.len(),
                            },
                        );
                        followed.reading = true;
                        followed.changed = false;
                    }
                    Err(error) => return End::Daemon(lost(&error)),
                }
            }
            // A failure to give earlier messages is announced by nothing.
            let recheck = self
                .loading
                .filter(|_| !followed.changed && !followed.reading);
            let wait = held_back.or(recheck.map(|_| LOADING_RECHECK));
            let input = if let Some(wait) = wait {
                match self.inputs.recv_timeout(wait) {
                    Ok(input) => Ok(input),
                    Err(RecvTimeoutError::Timeout) => {
                        followed.changed = true;
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => Err(()),
                }
            } else {
                self.inputs.recv().map_err(|_| ())
            };
            let handled = match input {
                Err(()) | Ok(Input::Command(Command::Stop)) => return End::Phone,
                Ok(Input::Command(Command::Chat { id, command, key })) => {
                    self.command(&mut followed, id, command, key, None)
                }
                Ok(Input::Command(Command::Detail { id, request, slot })) => {
                    self.detail(&followed, id, request, slot)
                }
                Ok(Input::Command(Command::AttachedPrompt {
                    id,
                    text,
                    images,
                    files,
                    mode,
                    key,
                    slot,
                })) => {
                    let staged = files.attachments();
                    match details::upload(&followed.snapshot, text, images, staged, mode) {
                        Ok(command) => {
                            let attached = Attached {
                                _slot: slot,
                                files: files.sent(),
                            };
                            self.command(&mut followed, id, command, key, Some(attached))
                        }
                        Err(error) => {
                            // Staged again before the phone hears, so it can
                            // drop them.
                            drop(files);
                            self.outbox.error(Some(id), error);
                            Ok(())
                        }
                    }
                }
                Ok(Input::Command(Command::RefreshReadCheckpoint { id })) => {
                    self.refresh_read_checkpoint(&mut followed, id)
                }
                Ok(Input::Command(Command::Read { id, checkpoint })) => {
                    self.acknowledge_view(&mut followed, id, checkpoint)
                }
                Ok(Input::Command(Command::Latest { id, following })) => {
                    self.latest(&mut followed, id, following)
                }
                Ok(Input::Frame(link, _)) if link != self.link => Ok(()),
                Ok(Input::Frame(_, frame)) => match *frame {
                    Ok(Some(arrived)) => self.arrived(&mut followed, arrived),
                    Ok(None) => Err(End::Daemon(
                        "The computer's cagents background service stopped.".into(),
                    )),
                    Err(error) => Err(End::Daemon(lost(&error))),
                },
            };
            if let Err(end) = handled {
                return end;
            }
        }
    }

    /// How long the next read of the conversation waits, if it does.
    fn hold_back(&self, followed: &Followed) -> Option<Duration> {
        if self.outbox.congested() {
            return Some(CONGESTION_RECHECK);
        }
        let awaited = followed.ending
            || (!self.wanted.is_empty() && self.loading.is_none())
            || self.read_checkpoint_ready.is_some();
        self.window
            .as_ref()
            .filter(|_| !awaited)
            .and_then(OwnWindow::pause)
    }

    /// Ask for what changed, or for everything where nothing held is a base
    /// for that or a whole presentation is wanted.
    fn read_window(&mut self, followed: &Followed) -> Result<u64, FrameError> {
        let whole = self.read_checkpoint_ready.is_some();
        let chat_id = self.chat_id;
        if let Some(window) = &mut self.window {
            let mut ask = window.ask(chat_id, &followed.snapshot);
            if whole {
                ask.after = None;
            }
            return self.request_own(ask);
        }
        let generation = followed.snapshot.generation;
        self.request(ClientRequest::ChatRead {
            chat_id,
            after_generation: (!whole && generation != 0).then_some(generation),
        })
    }

    /// Have a thread read this connection's frames for as long as it lasts.
    fn read_frames(&mut self) -> std::io::Result<()> {
        self.stream.set_read_timeout(None)?;
        let mut reader = self.stream.try_clone()?;
        let feed = self.feed.clone();
        let (link, protocol) = (self.link + 1, self.protocol);
        if let Some(early) = self.early.take() {
            let _ = feed.send(Input::Frame(link, Box::new(Ok(Some(early)))));
        }
        thread::Builder::new()
            .name("mobile-conversation-read".into())
            .spawn(move || {
                loop {
                    let frame = Arrived::read(&mut reader, protocol);
                    let last = !matches!(frame, Ok(Some(_)));
                    if feed.send(Input::Frame(link, Box::new(frame))).is_err() || last {
                        return;
                    }
                }
            })?;
        self.link = link;
        Ok(())
    }

    /// Go on with the conversation as the daemon hosts it now, resuming it
    /// only for a command. The phone keeps its watch and hears only what
    /// changed, including a refused restart.
    ///
    /// What the previous connection was asked is left for [`Self::ask_again`].
    fn reopen(
        &mut self,
        followed: &mut Followed,
        command: Option<&chat::Command>,
    ) -> Result<(), api::Error> {
        let purpose = if command.is_none() {
            OpenFor::Read
        } else if self.starts_work
            && followed.snapshot.exited
            && !followed.snapshot.provider_parked
            && let Some(conversation) = followed.snapshot.session_id.as_deref()
        {
            OpenFor::Restart(conversation)
        } else {
            OpenFor::ResumeParked
        };
        let restarting = matches!(purpose, OpenFor::Restart(_));
        let attached = (self.open)(self.chat_id, purpose)
            .map_err(|failure| match failure {
                Failure::Refused(error) => error,
                Failure::DaemonLost(message) => api_error(api::ErrorCode::Unavailable, &message),
            })
            .and_then(|opening| {
                // What took its place can run another conversation, which
                // what is written here isn't meant for.
                let held = followed.snapshot.session_id.as_ref();
                let moved = opening.session.id != self.chat_id;
                let wrong_conversation = || {
                    api_error(
                        api::ErrorCode::NotWatchable,
                        "This chat's agent now runs another conversation.",
                    )
                };
                if opening.session.launch.provider != followed.mirror.provider
                    || ((moved || restarting)
                        && held.is_some()
                        && held != opening.session.launch.session_id.as_ref())
                {
                    return Err(wrong_conversation());
                }
                let previous = (
                    std::mem::replace(&mut self.stream, opening.stream),
                    std::mem::replace(&mut self.chat_id, opening.session.id),
                );
                // Numbered on, so no answer is taken for an earlier one's.
                self.next_request_id = self.next_request_id.max(opening.next_request_id);
                let attached = self
                    .attach(opening.session, Some(&followed.snapshot))
                    .and_then(|snapshot| {
                        if held.is_some()
                            && (moved || restarting || snapshot.session_id.is_some())
                            && held != snapshot.session_id.as_ref()
                        {
                            return Err(wrong_conversation());
                        }
                        self.read_frames().map_err(|error| unavailable(&error))?;
                        Ok(snapshot)
                    });
                match attached {
                    Ok(snapshot) => {
                        let _ = previous.0.shutdown(Shutdown::Both);
                        followed.mirror.resumed(opening.resume_note);
                        Ok(snapshot)
                    }
                    Err(error) => {
                        (self.stream, self.chat_id) = previous;
                        Err(error)
                    }
                }
            });
        match attached {
            Ok(snapshot) => {
                followed.snapshot = snapshot;
                followed.changed = true;
                followed.reading = false;
                followed.ending = false;
                self.publish(followed, None);
                Ok(())
            }
            Err(mut error) => {
                if restarting
                    && error.code != api::ErrorCode::NotWatchable
                    && let Some(command) = command
                {
                    self.restart_refused(followed, command, &mut error);
                }
                // Stopped meanwhile, which only reached the other connection.
                if self.socket.register(&self.stream).is_err() {
                    let _ = self.stream.shutdown(Shutdown::Both);
                }
                Err(error)
            }
        }
    }

    /// The app shows the reply briefly. Keep the same reason beside the
    /// conversation and unsent draft while the agent is still stopped.
    fn restart_refused(
        &self,
        followed: &mut Followed,
        command: &chat::Command,
        error: &mut api::Error,
    ) {
        followed.mirror.restart_refused(command, error);
        self.publish(followed, None);
    }

    /// Whether a message still starts the chat, whose provider ended, again.
    /// What is read of it doesn't say whether a pane shows it. Asked at each
    /// read, as the first can come before the daemon has noted the end. One
    /// that can't be asked about stays as it is: a message to it asks again.
    fn goes_on(&mut self) -> bool {
        let found = (self.open)(self.chat_id, OpenFor::Read);
        // The connection just opened took the place of the one in use.
        if self.socket.register(&self.stream).is_err() {
            let _ = self.stream.shutdown(Shutdown::Both);
        }
        !matches!(found, Err(Failure::Refused(error)) if error.code == api::ErrorCode::NotWatchable)
    }

    /// Settle what the connection before this one was asked and can't answer
    /// any more. `refused` says which request the daemon turned down only
    /// because the conversation was paused.
    fn ask_again(&mut self, followed: &mut Followed, refused: Option<u64>) -> Result<(), End> {
        let mut unanswered: Vec<_> = std::mem::take(&mut self.pending).into_iter().collect();
        unanswered.sort_unstable_by_key(|(request_id, _)| *request_id);
        let mut unanswered = unanswered.into_iter();
        while let Some((request_id, pending)) = unanswered.next() {
            let asked = match pending {
                Pending::Chat {
                    id,
                    attached,
                    changes,
                    again: Some(request),
                } if refused == Some(request_id)
                    // Taken once, however often it is delivered.
                    || matches!(*request, ClientRequest::ChatDeliver { .. }) =>
                {
                    let request = readdressed(*request, self.chat_id);
                    match self.request(request) {
                        Ok(request_id) => {
                            self.pending.insert(
                                request_id,
                                Pending::Chat {
                                    id,
                                    attached,
                                    changes,
                                    again: None,
                                },
                            );
                            Ok(())
                        }
                        Err(error) => {
                            self.outbox.error(Some(id), unavailable(&error));
                            Err(End::Daemon(lost(&error)))
                        }
                    }
                }
                Pending::Chat {
                    id, changes: true, ..
                } => {
                    self.outbox.error(Some(id), outcome_unknown());
                    Ok(())
                }
                // The next read answers what the phone asked its window to
                // show too.
                Pending::Read { refresh, .. } => {
                    if let Some(refresh) = refresh {
                        if self.read_checkpoint_ready.is_none() {
                            self.read_checkpoint_ready = Some(refresh);
                        } else {
                            self.outbox.ok(refresh.id);
                        }
                    }
                    Ok(())
                }
                Pending::ReadCheckpoint { id } => self.refresh_read_checkpoint(followed, id),
                Pending::Chat { id, .. }
                | Pending::AcknowledgeChat { id, .. }
                | Pending::Detail { id, .. } => {
                    self.outbox.error(
                        Some(id),
                        api_error(
                            api::ErrorCode::Unavailable,
                            "The chat was resuming. Try again.",
                        ),
                    );
                    Ok(())
                }
            };
            if let Err(end) = asked {
                // Answered with everything else the watch leaves open.
                self.pending.extend(unanswered);
                return Err(end);
            }
        }
        Ok(())
    }

    /// Send the phone what changed since it was last sent anything.
    fn publish(&self, followed: &mut Followed, refresh: Option<ReadCheckpoint>) {
        // Finding the pictures reads the disk, which ending the watch must not
        // wait for.
        let update = self.current.active().then(|| {
            followed
                .mirror
                .update(&followed.session, &followed.snapshot, refresh.is_some())
        });
        let place = self
            .window
            .as_ref()
            .filter(|window| !window.opening())
            .map(|window| (window.clone(), followed.snapshot.clone()));
        let publication = self.current.send(|| {
            // Not after a watch that replaced this one took it.
            *self.place.lock().unwrap_or_else(|p| p.into_inner()) = place;
            if let Some(refresh) = &refresh {
                followed.read_checkpoint = uuid::Uuid::new_v4();
                followed.read_notice = refresh.notice;
                self.outbox.ok(refresh.id);
            }
            if let Some(mut update) = update.flatten() {
                if update.reset {
                    update.read_checkpoint = Some(followed.read_checkpoint.to_string());
                }
                self.outbox
                    .event(api::Event::Conversation(Box::new(update)));
            }
        });
        if !publication && let Some(refresh) = refresh {
            self.outbox.error(Some(refresh.id), stopped_during_attach());
        }
    }

    /// Answer every phone request the watch is ending without finishing:
    /// those sent to the daemon and those still waiting behind the end. Only
    /// a change the daemon was given may have been made.
    fn abandon(&mut self, end: &End) {
        let message = match end {
            End::Phone => "The chat stopped being followed before the computer answered.",
            End::Conversation(_) => "The chat ended before the computer answered.",
            End::Daemon(_) => {
                "The computer's cagents background service stopped before it answered."
            }
        };
        let pending = std::mem::take(&mut self.pending);
        let (given, pending): (Vec<_>, Vec<_>) = pending
            .into_values()
            .partition(|pending| matches!(pending, Pending::Chat { changes: true, .. }));
        // The daemon has these, and may still carry them out.
        for pending in given {
            if let Pending::Chat { id, .. } = pending {
                self.outbox.error(Some(id), outcome_unknown());
            }
        }
        let requests = pending
            .into_iter()
            .filter_map(|pending| match pending {
                Pending::Chat { id, .. }
                | Pending::ReadCheckpoint { id }
                | Pending::AcknowledgeChat { id, .. }
                | Pending::Detail { id, .. } => Some(id),
                Pending::Read { refresh, .. } => refresh.map(|refresh| refresh.id),
            })
            .chain(self.read_checkpoint_ready.take().map(|refresh| refresh.id))
            .chain(
                std::mem::take(&mut self.wanted)
                    .into_iter()
                    .map(|(id, _)| id),
            )
            .chain(waiting_requests(&self.inputs));
        fail_requests(requests, &self.outbox, message);
    }

    fn refresh_read_checkpoint(&mut self, followed: &mut Followed, id: u64) -> Result<(), End> {
        match self.request(ClientRequest::ReadNotifications) {
            Ok(request) => {
                followed.read_checkpoint_request = Some(request);
                self.pending.insert(request, Pending::ReadCheckpoint { id });
                if let Some(previous) = self.read_checkpoint_ready.take() {
                    self.outbox.ok(previous.id);
                }
                Ok(())
            }
            Err(error) => {
                self.outbox.error(Some(id), unavailable(&error));
                Err(End::Daemon(lost(&error)))
            }
        }
    }

    fn acknowledge_view(
        &mut self,
        followed: &mut Followed,
        id: u64,
        checkpoint: uuid::Uuid,
    ) -> Result<(), End> {
        if checkpoint != followed.read_checkpoint {
            self.outbox.error(
                Some(id),
                api_error(
                    api::ErrorCode::NotWatching,
                    "That chat presentation has been replaced.",
                ),
            );
            return Ok(());
        }
        followed.read_epoch = followed.read_epoch.saturating_add(1);
        match self.request(ClientRequest::ChatAcknowledge {
            chat_id: self.chat_id,
            epoch: followed.read_epoch,
        }) {
            Ok(request) => {
                self.pending.insert(
                    request,
                    Pending::AcknowledgeChat {
                        id,
                        notice: followed.read_notice,
                    },
                );
                Ok(())
            }
            Err(error) => {
                self.outbox.error(Some(id), unavailable(&error));
                Err(End::Daemon(lost(&error)))
            }
        }
    }

    fn command(
        &mut self,
        followed: &mut Followed,
        id: u64,
        command: chat::Command,
        key: Option<chat::DeliveryKey>,
        attached: Option<Attached>,
    ) -> Result<(), End> {
        if command == chat::Command::LoadEarlier
            && let Some(window) = self.window.as_mut().filter(|window| window.goes_back())
        {
            window.earlier(&followed.snapshot);
            self.loading = None;
            self.wanted.push((id, Wanted::Earlier));
            followed.changed = true;
            return Ok(());
        }
        let admitted = admissible(&followed.snapshot, command).and_then(|command| {
            let resumed = translate::resumable(&followed.snapshot) && command.resumes_parked();
            if resumed {
                // Going on with what was only paused starts nothing new.
                if !followed.snapshot.provider_parked && !self.starts_work {
                    let mut error = super::not_allowed("start work");
                    self.restart_refused(followed, &command, &mut error);
                    return Err(error);
                }
                self.reopen(followed, Some(&command))?;
            }
            Ok((command, resumed))
        });
        let command = match admitted {
            Ok((command, resumed)) => {
                if resumed && let Err(end) = self.ask_again(followed, None) {
                    if let Some(attached) = attached {
                        attached.files.refused();
                    }
                    self.outbox
                        .error(Some(id), unavailable(&"the connection closed"));
                    return Err(end);
                }
                command
            }
            Err(error) => {
                if let Some(attached) = attached {
                    attached.files.refused();
                }
                self.outbox.error(Some(id), error);
                return Ok(());
            }
        };
        // Whoever sends a message wants to see it and its answer.
        if matches!(
            command,
            chat::Command::Prompt { .. } | chat::Command::Slash { .. } | chat::Command::Compact
        ) && self
            .window
            .as_mut()
            .is_some_and(|window| window.latest(&followed.snapshot))
        {
            followed.changed = true;
        }
        let changes = !matches!(
            command,
            chat::Command::LoadEarlier | chat::Command::Seek { .. }
        );
        let chat_id = self.chat_id;
        let request = match key {
            Some(delivery) => ClientRequest::ChatDeliver {
                chat_id,
                command,
                delivery,
            },
            None => ClientRequest::ChatCommand { chat_id, command },
        };
        match self.send(request) {
            Ok((request_id, request)) => {
                self.pending.insert(
                    request_id,
                    Pending::Chat {
                        id,
                        attached,
                        changes,
                        again: Some(Box::new(request)),
                    },
                );
                Ok(())
            }
            Err(error) => {
                // The daemon never reads a frame that wasn't written whole.
                self.outbox.error(Some(id), unavailable(&error));
                Err(End::Daemon(lost(&error)))
            }
        }
    }

    /// Show the newest messages again, where they are left out. Someone who
    /// only follows the conversation moves no window that others read.
    fn latest(&mut self, followed: &mut Followed, id: u64, following: bool) -> Result<(), End> {
        if following && !self.window.as_ref().is_some_and(OwnWindow::moves_alone) {
            self.outbox.ok(id);
            return Ok(());
        }
        match self.window.as_mut().filter(|window| window.goes_back()) {
            Some(window) => {
                if window.latest(&followed.snapshot) {
                    self.loading = None;
                    self.wanted.push((id, Wanted::Latest));
                    followed.changed = true;
                } else {
                    self.outbox.ok(id);
                }
                Ok(())
            }
            None => self.shared_latest(followed, id),
        }
    }

    /// Have the window that all its readers share show the newest messages.
    fn shared_latest(&mut self, followed: &mut Followed, id: u64) -> Result<(), End> {
        let snapshot = &followed.snapshot;
        if !snapshot.has_later {
            self.outbox.ok(id);
            return Ok(());
        }
        let last = snapshot
            .history
            .total(snapshot.items.len())
            .saturating_sub(1);
        self.command(
            followed,
            id,
            chat::Command::Seek { index: last },
            None,
            None,
        )
    }

    fn detail(
        &mut self,
        followed: &Followed,
        id: u64,
        request: details::Request,
        slot: Arc<()>,
    ) -> Result<(), End> {
        if self.outbox.congested() {
            drop(slot);
            self.outbox.error(
                Some(id),
                api_error(
                    api::ErrorCode::Unavailable,
                    "The connection is busy. Try again.",
                ),
            );
            return Ok(());
        }
        match details::read(request, &followed.snapshot, &followed.detail) {
            Ok(details::Page::Local(page)) => {
                drop(slot);
                self.finish_detail(id, Ok(page));
            }
            Ok(details::Page::Daemon(read)) => match self.request(read.request(self.chat_id)) {
                Ok(request_id) => {
                    self.pending
                        .insert(request_id, Pending::Detail { id, read, slot });
                }
                Err(error) => {
                    drop(slot);
                    self.outbox.error(Some(id), unavailable(&error));
                    return Err(End::Daemon(lost(&error)));
                }
            },
            Err(error) => {
                drop(slot);
                self.outbox.error(Some(id), error);
            }
        }
        Ok(())
    }

    fn finish_detail(&self, id: u64, result: Result<api::DetailPage, api::Error>) {
        match result {
            Ok(page) => {
                if !self.current.send(|| {
                    self.outbox.send(api::ServerLine::Ok {
                        id,
                        reply: api::Reply {
                            page: Some(Box::new(page)),
                            ..api::Reply::default()
                        },
                    })
                }) {
                    self.outbox.error(
                        Some(id),
                        api_error(
                            api::ErrorCode::Unavailable,
                            "The chat stopped being followed before the computer answered.",
                        ),
                    );
                }
            }
            Err(error) => self.outbox.error(Some(id), error),
        }
    }

    fn arrived(&mut self, followed: &mut Followed, arrived: Arrived) -> Result<(), End> {
        let Arrived { envelope, scope } = arrived;
        if envelope.version != self.protocol || envelope.proof != self.proof {
            return Err(End::Daemon(
                "The computer's cagents background service was replaced.".into(),
            ));
        }
        let Some(request_id) = envelope.request_id else {
            return match envelope.message {
                ServerMessage::ChatChanged { chat_id } if chat_id == self.chat_id => {
                    followed.changed = true;
                    Ok(())
                }
                ServerMessage::MobileChanged {
                    topic: MobileWatch::Conversation(chat_id),
                } if chat_id == self.chat_id => {
                    // A paused conversation may have been resumed elsewhere
                    // under the same identity.
                    if translate::resumable(&followed.snapshot)
                        && self.reopen(followed, None).is_ok()
                    {
                        return self.ask_again(followed, None);
                    }
                    followed.ending = true;
                    followed.changed = true;
                    Ok(())
                }
                ServerMessage::HostShuttingDown => Err(End::Daemon(
                    "The computer's cagents background service is stopping.".into(),
                )),
                // The daemon is dropping this connection, such as for falling
                // too far behind.
                ServerMessage::Error(error) => Err(End::Conversation(error.message)),
                // Activity, usage, model and address edges arrive in the next
                // publication the phone is sent.
                _ => Ok(()),
            };
        };
        match self.pending.remove(&request_id) {
            Some(Pending::Read {
                final_read,
                refresh,
                wanted,
            }) => {
                followed.reading = false;
                let first = followed.snapshot.items.first().map(|item| item.id.clone());
                let mut failed = None;
                let mut refresh = refresh.filter(|refresh| {
                    if followed.read_checkpoint_request != Some(refresh.notification_request) {
                        self.outbox.ok(refresh.id);
                        return false;
                    }
                    true
                });
                if !followed.ending
                    && matches!(
                        &envelope.message,
                        ServerMessage::Error(error)
                            if error.retryable && error.code != ProtocolErrorCode::TerminalNotFound
                    )
                    && let Some(refresh) = refresh.take()
                {
                    // A retained actor schedules its own reread signal after
                    // a transient failure. Keep the exact capture for that
                    // next full read without retrying on our own timer.
                    self.read_checkpoint_ready = Some(refresh);
                    return Ok(());
                }
                if refresh.is_some() {
                    followed.read_checkpoint_request = None;
                }
                if let Some(presentation) = &refresh
                    && !matches!(
                        &envelope.message,
                        ServerMessage::Response {
                            response: ServerResponse::ChatSnapshot {
                                chat_id,
                                snapshot: Some(snapshot),
                            },
                        } if *chat_id == self.chat_id && snapshot.generation >= followed.snapshot.generation
                    )
                {
                    let error = match &envelope.message {
                        ServerMessage::Error(error) => refused(error),
                        _ => internal(
                            "The background service did not return a fresh chat presentation.",
                        ),
                    };
                    self.outbox.error(Some(presentation.id), error);
                    refresh = None;
                }
                match envelope.message {
                    ServerMessage::Response {
                        response: ServerResponse::ChatSnapshot { chat_id, snapshot },
                    } if chat_id == self.chat_id => {
                        let window = self.window.as_mut().zip(scope);
                        match (snapshot, window) {
                            (Some(snapshot), window)
                                if snapshot.generation >= followed.snapshot.generation =>
                            {
                                followed.snapshot = match window {
                                    Some((window, scope)) => {
                                        window.adopt(&followed.snapshot, snapshot, scope)
                                    }
                                    None => snapshot,
                                };
                            }
                            (Some(_), Some((window, scope))) => window.outdated(scope),
                            (None, Some((window, scope))) => window.changed(scope),
                            (_, None) => {}
                        }
                    }
                    ServerMessage::Response {
                        response: ServerResponse::ChatUpdate { chat_id, update },
                    } if chat_id == self.chat_id => match update.apply(&followed.snapshot) {
                        Ok(snapshot) => {
                            followed.snapshot = snapshot;
                            if let (Some(window), Some(scope)) = (&mut self.window, scope) {
                                window.changed(scope);
                            }
                        }
                        // A delta that doesn't fit what is held: read the
                        // whole snapshot again.
                        Err(_) => {
                            followed.snapshot.generation = 0;
                            followed.changed = true;
                        }
                    },
                    ServerMessage::Error(error)
                        if error.code.legacy_code() == ProtocolErrorCode::TerminalNotFound
                            || (followed.ending
                                && error.code.legacy_code()
                                    == ProtocolErrorCode::TerminalUnavailable) =>
                    {
                        let message = if followed.ending {
                            "The chat was closed.".into()
                        } else {
                            error.message
                        };
                        return Err(End::Conversation(message));
                    }
                    // A read can fail and succeed next time, as when the
                    // provider is busy. As the desktop does, keep what is
                    // held, read everything on the next change, and show
                    // the failure unless the daemon says it will pass.
                    ServerMessage::Error(error) => {
                        failed = Some(refused(&error));
                        followed.snapshot.generation = 0;
                        if !error.retryable {
                            followed.snapshot.error = Some(error.message);
                        }
                    }
                    _ => {
                        return Err(End::Conversation(
                            "The background service answered a chat read unexpectedly.".into(),
                        ));
                    }
                }
                let over = !followed.snapshot.provider_parked
                    && translate::resumable(&followed.snapshot)
                    && !self.goes_on();
                if over {
                    // Nothing resumes it, so it is shown as ended.
                    followed.snapshot.session_id = None;
                }
                self.publish(followed, refresh);
                if wanted > 0 {
                    self.shown(followed, wanted, first.as_deref(), failed)?;
                }
                if over || (final_read && !followed.changed) {
                    return Err(End::Conversation("The chat ended.".into()));
                }
            }
            Some(Pending::ReadCheckpoint { id }) => {
                if followed.read_checkpoint_request != Some(request_id) {
                    self.outbox.ok(id);
                    return Ok(());
                }
                match envelope.message {
                    ServerMessage::Response {
                        response: ServerResponse::Notifications { snapshot },
                    } => {
                        self.read_checkpoint_ready = Some(ReadCheckpoint {
                            id,
                            notification_request: request_id,
                            notice: unread_session_notice(snapshot, self.chat_id),
                        });
                        followed.changed = true;
                    }
                    ServerMessage::Error(error) => {
                        followed.read_checkpoint_request = None;
                        self.outbox.error(Some(id), refused(&error));
                    }
                    _ => {
                        followed.read_checkpoint_request = None;
                        self.outbox.error(
                            Some(id),
                            internal(
                                "The background service answered a read checkpoint unexpectedly.",
                            ),
                        );
                    }
                }
            }
            Some(Pending::AcknowledgeChat { id, notice }) => match envelope.message {
                ServerMessage::Response {
                    response: ServerResponse::Accepted,
                } => {
                    if let Some(notice) = notice {
                        match self.request(ClientRequest::AcknowledgeNotification { id: notice }) {
                            Ok(request) => {
                                self.pending.insert(
                                    request,
                                    Pending::Chat {
                                        id,
                                        attached: None,
                                        changes: false,
                                        again: None,
                                    },
                                );
                            }
                            Err(error) => {
                                self.outbox.error(Some(id), unavailable(&error));
                                return Err(End::Daemon(lost(&error)));
                            }
                        }
                    } else {
                        self.outbox.ok(id);
                    }
                }
                ServerMessage::Error(error) => self.outbox.error(Some(id), refused(&error)),
                _ => self.outbox.error(
                    Some(id),
                    internal("The background service answered a read unexpectedly."),
                ),
            },
            // The provider paused before the message reached it.
            Some(Pending::Chat {
                id,
                attached,
                changes,
                again: Some(request),
            }) if matches!(
                &envelope.message,
                ServerMessage::Error(error)
                    if error.code == ProtocolErrorCode::NotAdmitted
                        && error.message == chat::failure::PARKED_BEFORE_INPUT
            ) =>
            {
                let command = match request.as_ref() {
                    ClientRequest::ChatDeliver { command, .. }
                    | ClientRequest::ChatCommand { command, .. } => command,
                    _ => unreachable!("only a chat command is retried after a pause"),
                };
                if let Err(error) = self.reopen(followed, Some(command)) {
                    if let Some(attached) = attached {
                        attached.files.refused();
                    }
                    self.outbox.error(Some(id), error);
                    return Ok(());
                }
                self.pending.insert(
                    request_id,
                    Pending::Chat {
                        id,
                        attached,
                        changes,
                        again: Some(request),
                    },
                );
                return self.ask_again(followed, Some(request_id));
            }
            Some(Pending::Chat { id, attached, .. }) => match envelope.message {
                ServerMessage::Response { .. } => {
                    if let Some(attached) = attached {
                        attached.files.delivered();
                    }
                    self.outbox.ok(id);
                }
                ServerMessage::Error(error) => {
                    // Staged again before the phone hears, so it can drop
                    // them. Any other failure leaves it open whether the
                    // agent has the message, and with it the files.
                    if let Some(attached) = attached
                        && matches!(
                            error.code,
                            ProtocolErrorCode::NotAdmitted | ProtocolErrorCode::InvalidRequest
                        )
                    {
                        attached.files.refused();
                    }
                    // The window readers share has no page before it, but the
                    // phone is shown that there are messages before its own.
                    let withheld = error.message == chat::failure::NO_EARLIER_TRANSCRIPT
                        && followed.snapshot.exited
                        && followed.snapshot.has_earlier;
                    let refusal = if withheld {
                        earlier_withheld(&followed.snapshot)
                    } else {
                        not_done(&error)
                    };
                    self.outbox.error(Some(id), refusal);
                }
                _ => self.outbox.error(
                    Some(id),
                    internal("The background service answered unexpectedly."),
                ),
            },
            Some(Pending::Detail { id, read, slot }) => {
                let result = match envelope.message {
                    ServerMessage::Response { response } => read.finish(response, &followed.detail),
                    ServerMessage::Error(error) => Err(read.refused(refused(&error))),
                    _ => Err(internal("The background service answered unexpectedly.")),
                };
                drop(slot);
                self.finish_detail(id, result);
            }
            None => {}
        }
        Ok(())
    }

    /// Answer the first `count` requests to show another part of the
    /// conversation, now that a read was answered that asked for it. Before
    /// it the phone's window began at `first`.
    fn shown(
        &mut self,
        followed: &mut Followed,
        count: usize,
        first: Option<&str>,
        failed: Option<api::Error>,
    ) -> Result<(), End> {
        let Some(window) = &mut self.window else {
            return Ok(());
        };
        let goes_back = self
            .wanted
            .iter()
            .take(count)
            .any(|(_, it)| *it == Wanted::Earlier);
        let gained = followed.snapshot.items.first().map(|item| item.id.as_str()) != first;
        if failed.is_none() && goes_back && !gained {
            if !window.starts_over() && window.stuck(first, &followed.snapshot) {
                // It filled up without coming any further, so it moves.
                window.earlier(&followed.snapshot);
                followed.changed = true;
                return Ok(());
            }
            let limit = Instant::now() + LOADING_LIMIT;
            if window.loading() && *self.loading.get_or_insert(limit) > Instant::now() {
                return Ok(());
            }
        }
        self.loading = None;
        let shared = !window.goes_back();
        let no_earlier = failed.clone().or_else(|| {
            (!gained)
                .then(|| nothing_earlier(window, &followed.snapshot))
                .flatten()
        });
        let no_later = failed.or_else(|| {
            (window.ended() && followed.snapshot.has_later).then(|| {
                api_error(
                    api::ErrorCode::NotAllowed,
                    if translate::resumable(&followed.snapshot) {
                        "Send a message to resume this chat at its newest messages."
                    } else if followed.snapshot.exited {
                        "This chat ended while its newest messages weren't shown."
                    } else {
                        "The newest messages can't be loaded right now. Try again."
                    },
                )
            })
        });
        for _ in 0..count {
            let (id, wanted) = self.wanted.remove(0);
            let failed = match wanted {
                Wanted::Earlier => &no_earlier,
                Wanted::Latest => &no_later,
            };
            match (failed, wanted) {
                (Some(error), _) => self.outbox.error(Some(id), error.clone()),
                // What keeps the chat has one window, which moves for all its
                // readers.
                (None, Wanted::Earlier) if shared => {
                    self.command(followed, id, chat::Command::LoadEarlier, None, None)?;
                }
                (None, Wanted::Latest) if shared => self.shared_latest(followed, id)?,
                (None, _) => self.outbox.ok(id),
            }
        }
        Ok(())
    }

    /// Where the phone left off in the conversation, with the rows it had,
    /// if that is where it goes on.
    fn returned(&mut self, returning: Option<bool>) -> Option<chat::Snapshot> {
        let place = self.place.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let (window, held) = place?;
        // An app that doesn't say has no way back to the newest messages but
        // to open the chat again.
        if self.window.is_none() || !returning.unwrap_or(!held.has_later) {
            return None;
        }
        self.window = Some(window);
        Some(held)
    }

    /// Attach and make the chat visible, so the daemon publishes its full
    /// presentation to this connection. `held` is what the phone has of it.
    fn attach(
        &mut self,
        session: chat::Session,
        held: Option<&chat::Snapshot>,
    ) -> Result<chat::Snapshot, api::Error> {
        self.early = None;
        self.stream
            .set_read_timeout(Some(ATTACH_TIMEOUT))
            .map_err(|error| unavailable(&error))?;
        let snapshot = match self.call(ClientRequest::ChatAttach { session })? {
            ServerResponse::ChatAttached { snapshot, .. } => snapshot,
            _ => {
                return Err(internal(
                    "The background service answered an attach unexpectedly.",
                ));
            }
        };
        match self.call(ClientRequest::ChatVisibility {
            chat_id: self.chat_id,
            visible: true,
        })? {
            ServerResponse::Accepted => {}
            _ => {
                return Err(internal(
                    "The background service answered visibility unexpectedly.",
                ));
            }
        }
        let topic = MobileWatch::Conversation(self.chat_id);
        match self.call(ClientRequest::WatchMobile { topic })? {
            ServerResponse::Accepted => Ok(self.own_place(snapshot, held)),
            _ => Err(internal(
                "The background service answered the watch unexpectedly.",
            )),
        }
    }

    /// The phone's own window in place of `attached`, the one readers share,
    /// where they differ. Only before the reader starts. When it can't be read
    /// the phone keeps the rows `held`, or gets `attached`, until the next
    /// read.
    fn own_place(
        &mut self,
        attached: chat::Snapshot,
        held: Option<&chat::Snapshot>,
    ) -> chat::Snapshot {
        let Some(window) = &mut self.window else {
            return attached;
        };
        window.attached();
        if window.opening() && !attached.has_later {
            return attached;
        }
        let ask = window.ask(self.chat_id, &attached);
        let answer = self
            .request_own(ask)
            .map_err(|error| unavailable(&error))
            .and_then(|request_id| self.answer(request_id));
        match (&mut self.window, answer) {
            (
                Some(window),
                Ok((
                    ServerResponse::ChatSnapshot {
                        snapshot: Some(own),
                        ..
                    },
                    Some(scope),
                )),
            ) => window.adopt(held.unwrap_or(&attached), own, scope),
            _ => match held {
                Some(held) => own_window::with_rows_of(held, attached),
                None => attached,
            },
        }
    }

    /// Send `request` and wait for its answer. Only for the setup before the
    /// reader starts; the chat's own notifications that arrive meanwhile are
    /// covered by the publication read after it.
    fn call(&mut self, request: ClientRequest) -> Result<ServerResponse, api::Error> {
        let request_id = self.request(request).map_err(|error| unavailable(&error))?;
        self.answer(request_id).map(|(response, _)| response)
    }

    /// Wait for the answer to a request made before the reader starts.
    fn answer(&mut self, request_id: u64) -> Result<(ServerResponse, Option<Scope>), api::Error> {
        loop {
            let arrived = Arrived::read(&mut self.stream, self.protocol)
                .map_err(|error| unavailable(&error))?
                .ok_or_else(|| {
                    api_error(
                        api::ErrorCode::Unavailable,
                        "The computer's cagents background service stopped.",
                    )
                })?;
            if arrived.envelope.proof != self.proof {
                return Err(api_error(
                    api::ErrorCode::Unavailable,
                    "The computer's cagents background service was replaced.",
                ));
            }
            if arrived.envelope.request_id != Some(request_id) {
                if matches!(arrived.envelope.message,
                    ServerMessage::MobileChanged { topic: MobileWatch::Conversation(chat_id) }
                    if chat_id == self.chat_id
                ) {
                    // A watch that goes on without the answer acts on it.
                    self.early = Some(arrived);
                    return Err(api_error(api::ErrorCode::NotFound, "The chat was closed."));
                }
                continue;
            }
            let Arrived { envelope, scope } = arrived;
            return match envelope.message {
                ServerMessage::Response { response } => Ok((response, scope)),
                ServerMessage::Error(error) => Err(refused(&error)),
                _ => Err(internal("The background service answered unexpectedly.")),
            };
        }
    }

    fn request(&mut self, request: ClientRequest) -> Result<u64, FrameError> {
        self.send(request).map(|(request_id, _)| request_id)
    }

    /// Ask for the phone's own window.
    fn request_own(&mut self, ask: Ask) -> Result<u64, FrameError> {
        let request_id = self.next_request_id;
        self.next_request_id += 1;
        let envelope = NamedEnvelope::new(
            self.protocol,
            request_id,
            self.proof.clone(),
            ChatOwnWindow::CAPABILITY,
            ChatOwnWindow(ask),
        )?;
        write_frame(&mut self.stream, &envelope.wire())?;
        Ok(request_id)
    }

    /// As [`Self::request`], handing the request back.
    fn send(&mut self, request: ClientRequest) -> Result<(u64, ClientRequest), FrameError> {
        let request_id = self.next_request_id;
        self.next_request_id += 1;
        let envelope = ClientEnvelope {
            version: self.protocol,
            request_id,
            proof: Some(self.proof.clone()),
            request,
        };
        encoding_for(self.protocol, || write_frame(&mut self.stream, &envelope))?;
        Ok((request_id, envelope.request))
    }
}

/// Ask about this conversation alone. The general inventory omits parked
/// chats and can include a failed chat that no pane shows. Only an older
/// daemon that lacks the dedicated lookup needs that fallback.
fn hosted(
    control: &mut ControlClient,
    chat_id: TerminalId,
) -> Result<Option<chat::Session>, ControlError> {
    match control.hosted_chat(chat_id, false) {
        Ok(None) => Ok(control
            .list_chats()?
            .into_iter()
            .find(|session| session.id == chat_id)),
        Err(ControlError::Remote {
            code: ProtocolErrorCode::TerminalNotFound,
            ..
        }) => Ok(None),
        found => found,
    }
}

/// `request` made of the conversation `chat_id` instead.
fn readdressed(request: ClientRequest, chat_id: TerminalId) -> ClientRequest {
    match request {
        ClientRequest::ChatDeliver {
            command, delivery, ..
        } => ClientRequest::ChatDeliver {
            chat_id,
            command,
            delivery,
        },
        ClientRequest::ChatCommand { command, .. } => {
            ClientRequest::ChatCommand { chat_id, command }
        }
        request => request,
    }
}

fn unread_session_notice(
    snapshot: cagents::notifications::Snapshot,
    chat_id: TerminalId,
) -> Option<uuid::Uuid> {
    snapshot
        .notices
        .into_iter()
        .find(|notice| {
            !notice.acknowledged
                && notice.event.target == cagents::notifications::Target::Session(chat_id)
        })
        .map(|notice| notice.id)
}

fn waiting_requests(inputs: &Receiver<Input>) -> impl Iterator<Item = u64> + '_ {
    inputs.try_iter().filter_map(|input| match input {
        Input::Command(
            Command::Chat { id, .. }
            | Command::Detail { id, .. }
            | Command::AttachedPrompt { id, .. }
            | Command::RefreshReadCheckpoint { id }
            | Command::Read { id, .. }
            | Command::Latest { id, .. },
        ) => Some(id),
        _ => None,
    })
}

fn fail_requests(requests: impl Iterator<Item = u64>, outbox: &Outbox, message: &str) {
    for id in requests {
        outbox.error(Some(id), api_error(api::ErrorCode::Unavailable, message));
    }
}

/// Why the phone gained nothing by going back, unless it is at the start.
/// Messages still loading by now took longer than the phone is kept waiting.
fn nothing_earlier(window: &OwnWindow, snapshot: &chat::Snapshot) -> Option<api::Error> {
    let (code, message) = match window.earlier_messages() {
        Some(Earlier::NeedsResume) => return Some(earlier_withheld(snapshot)),
        Some(Earlier::Failed) => (
            api::ErrorCode::Unavailable,
            "The earlier messages couldn't be loaded. Try again.",
        ),
        Some(Earlier::Loading) => (
            api::ErrorCode::Unavailable,
            "The earlier messages are still loading. They show here if they come.",
        ),
        None if window.ended() && snapshot.has_earlier => {
            if snapshot.exited || translate::resumable(snapshot) {
                return Some(earlier_withheld(snapshot));
            } else {
                // It is moving to another process, such as for an update.
                (
                    api::ErrorCode::Unavailable,
                    "The earlier messages can't be loaded right now. Try again.",
                )
            }
        }
        Some(Earlier::None) | None => return None,
    };
    Some(api_error(code, message))
}

fn stopped_during_attach() -> api::Error {
    api_error(
        api::ErrorCode::NotWatching,
        "The chat was closed on the phone before it opened.",
    )
}

/// `command` as the daemon should get it, or why the conversation can't
/// take it now: the phone may act on a state the computer has moved past, or
/// a newer phone on a provider without the control. A message is resolved as
/// the desktop composer resolves a draft, so the same words do the same
/// thing from either.
pub(super) fn admissible(
    snapshot: &chat::Snapshot,
    command: chat::Command,
) -> Result<chat::Command, api::Error> {
    use chat::Command;
    let capabilities = &snapshot.capabilities;
    let refuse = |message: &str| Err(api_error(api::ErrorCode::NotAllowed, message));
    let settles = matches!(
        command,
        Command::RemoveQueued { .. }
            | Command::SendQueuedNow
            | Command::SetModel { .. }
            | Command::SetPermissionMode { .. }
            | Command::SetFastMode { .. }
            | Command::Compact
    );
    if settles
        && ((snapshot.exited && !translate::resumable(snapshot))
            || snapshot.read_only_reason.is_some())
    {
        return refuse("This chat is read-only.");
    }
    match command {
        Command::Prompt {
            text,
            attachments,
            mode,
        } => submission(snapshot, &text, &attachments, mode),
        Command::Answer {
            request_id,
            action,
            answers,
        } => answerable(snapshot, request_id, action, answers),
        Command::RemoveQueued { id } => {
            if !capabilities.queue_remove {
                return refuse("This chat can't take back a queued message.");
            }
            match snapshot
                .queued_messages
                .iter()
                .find(|message| message.id == id)
            {
                None => Err(api_error(
                    api::ErrorCode::NotFound,
                    "That message already left the queue.",
                )),
                Some(message) if message.delivery == chat::QueueDelivery::WithAgent => {
                    refuse("The agent already has that message; it reads it at its next step.")
                }
                Some(_) => Ok(Command::RemoveQueued { id }),
            }
        }
        Command::SendQueuedNow => {
            if !(capabilities.send_queued_now || capabilities.queue_holds) {
                return refuse("This chat can't send its queue early.");
            }
            // What is already with the agent has nowhere earlier to go.
            if snapshot
                .queued_messages
                .iter()
                .all(|message| message.delivery == chat::QueueDelivery::WithAgent)
            {
                return Err(api_error(api::ErrorCode::NotFound, "Nothing is queued."));
            }
            if !snapshot.send_now_askable() {
                return refuse(match snapshot.send_now {
                    Some(chat::SendNow::Declined) => {
                        "Nothing queued could go early; it goes when this turn ends."
                    }
                    Some(_) => "The queue is already on its way.",
                    None if snapshot.stopping() && capabilities.queue_holds => {
                        "The turn is stopping; the queue then waits for you."
                    }
                    None if snapshot.stopping() => {
                        "The turn is stopping; the queue goes once it has."
                    }
                    None => "The queue goes when this turn ends.",
                });
            }
            Ok(Command::SendQueuedNow)
        }
        Command::SetModel { model, reasoning } => {
            if !capabilities.model_selection {
                return refuse("This chat's model can't be changed.");
            }
            let Some(offered) = snapshot.models.iter().find(|offered| offered.id == model) else {
                return Err(api_error(
                    api::ErrorCode::BadRequest,
                    "This chat doesn't offer that model.",
                ));
            };
            // Each model offers its own levels, whatever the current one does.
            if let Some(level) = &reasoning
                && !offered.reasoning.contains(level)
            {
                return Err(api_error(
                    api::ErrorCode::BadRequest,
                    "That model doesn't offer this reasoning level.",
                ));
            }
            Ok(Command::SetModel { model, reasoning })
        }
        Command::SetPermissionMode { mode } => {
            if !capabilities.permission_modes.contains(&mode) {
                return Err(api_error(
                    api::ErrorCode::BadRequest,
                    "This chat doesn't offer those permissions.",
                ));
            }
            Ok(Command::SetPermissionMode { mode })
        }
        Command::SetFastMode { enabled } => {
            if !capabilities.fast_mode {
                return refuse("This chat has no fast mode.");
            }
            if enabled
                && let Some(reason) = snapshot
                    .fast_mode
                    .as_ref()
                    .filter(|mode| !mode.changeable())
                    .and_then(chat::FastMode::unavailable_reason)
            {
                return refuse(&reason);
            }
            Ok(Command::SetFastMode { enabled })
        }
        Command::Compact => {
            if !capabilities.compact {
                return refuse("This chat can't be compacted.");
            }
            if snapshot.busy {
                return refuse(BETWEEN_TURNS);
            }
            Ok(Command::Compact)
        }
        command => Ok(command),
    }
}

/// Why a command waits for the running turn to end.
const BETWEEN_TURNS: &str =
    "Commands run between turns. Send it once this turn ends, or send it now as words.";

/// What the phone's message asks of the conversation, as
/// [`chat::compose::submission`] decides it for the desktop, or why it
/// can't be sent.
pub(super) fn submission(
    snapshot: &chat::Snapshot,
    text: &str,
    attachments: &[chat::Attachment],
    mode: chat::PromptMode,
) -> Result<chat::Command, api::Error> {
    use chat::compose::Unsendable;
    let command =
        chat::compose::submission(text, snapshot, attachments, mode).map_err(|refusal| {
            api_error(
                api::ErrorCode::BadRequest,
                match refusal {
                    Unsendable::Permissions | Unsendable::PermissionsArguments => {
                        "Manage permissions from the chat's settings or on the computer."
                    }
                    Unsendable::CommandWithAttachments | Unsendable::CompactWithAttachments => {
                        "Commands can't take photos or files. Remove them to send."
                    }
                },
            )
        })?;
    // Sent outright during a turn, as a provider that neither steers nor
    // queues takes messages, a command would be refused once it arrived.
    if snapshot.busy
        && matches!(
            command,
            chat::Command::Slash { .. } | chat::Command::Compact
        )
    {
        return Err(api_error(api::ErrorCode::NotAllowed, BETWEEN_TURNS));
    }
    Ok(command)
}

/// An answer completed as the desktop completes it, to a request the
/// conversation still shows; see [`chat::Request::complete_answer`].
fn answerable(
    snapshot: &chat::Snapshot,
    request_id: String,
    action: String,
    answers: Vec<chat::Answer>,
) -> Result<chat::Command, api::Error> {
    let request = snapshot
        .requests
        .iter()
        .find(|request| request.id == request_id)
        .ok_or_else(|| api_error(api::ErrorCode::NotFound, chat::PROMPT_GONE))?;
    request
        .complete_answer(action, answers)
        .map_err(|error| unanswerable(&error))
}

/// How an answer that doesn't fit its request reads on the phone.
pub(super) fn unanswerable(error: &chat::AnswerError) -> api::Error {
    api_error(api::ErrorCode::BadRequest, &error.to_string())
}

/// How a refusal from the daemon reads on the phone.
pub fn refused(error: &ProtocolError) -> api::Error {
    let code = match error.code {
        ProtocolErrorCode::PermissionDenied
        | ProtocolErrorCode::NotAdmitted
        | ProtocolErrorCode::AccountRemoved
        | ProtocolErrorCode::ManagedAccountRemoved(_) => api::ErrorCode::NotAllowed,
        ProtocolErrorCode::TerminalNotFound | ProtocolErrorCode::TerminalCloseSourceAbsent => {
            api::ErrorCode::NotFound
        }
        ProtocolErrorCode::InvalidRequest
        | ProtocolErrorCode::AccountRegistryBusy
        | ProtocolErrorCode::AccountLifecycleBusy
        | ProtocolErrorCode::UnprovenChatOwner
        | ProtocolErrorCode::UntraceableChatOwner
        | ProtocolErrorCode::TerminalCloseSourceConflict => api::ErrorCode::BadRequest,
        ProtocolErrorCode::Internal
        | ProtocolErrorCode::UnsupportedVersion
        | ProtocolErrorCode::HandshakeRequired
        | ProtocolErrorCode::AlreadyConnected
        | ProtocolErrorCode::DaemonBusy
        | ProtocolErrorCode::ProofMismatch => api::ErrorCode::Internal,
        ProtocolErrorCode::TerminalAlreadyExists
        | ProtocolErrorCode::TerminalUnavailable
        | ProtocolErrorCode::AccountSwitchSourceClosed
        | ProtocolErrorCode::TerminalHandoffSourceClosed
        | ProtocolErrorCode::QueueFull
        | ProtocolErrorCode::ViewConflict
        | ProtocolErrorCode::ChatCapacity
        | ProtocolErrorCode::DaemonShutdownCommitted
        | ProtocolErrorCode::StartupRecoveryHeld
        | ProtocolErrorCode::UpdateRestartStopped
        | ProtocolErrorCode::TerminalInputWorkerClosed
        | ProtocolErrorCode::TerminalOutputCompleted
        | ProtocolErrorCode::StoreBusy => api::ErrorCode::Unavailable,
    };
    api_error(code, &error.message)
}

const RESUME_FOR_EARLIER: &str = "Send a message to resume this chat, then load earlier messages.";

/// Why the messages before those of `snapshot`, whose provider is gone, can't
/// be loaded.
fn earlier_withheld(snapshot: &chat::Snapshot) -> api::Error {
    let message = if snapshot.exited && !translate::resumable(snapshot) {
        "This chat ended. Its earlier messages can't be loaded here."
    } else {
        RESUME_FOR_EARLIER
    };
    api_error(api::ErrorCode::NotAllowed, message)
}

/// How a chat command the daemon didn't carry out reads on the phone: the
/// provider may still have taken one it never confirmed, which read as a
/// refusal would be asked for twice.
fn not_done(error: &ProtocolError) -> api::Error {
    let unknown = error.code == ProtocolErrorCode::TerminalUnavailable
        && chat::failure::unacknowledged(&error.message);
    if unknown {
        outcome_unknown()
    } else if error.message == chat::PROMPT_GONE {
        // As one already gone from what the phone was shown is.
        api_error(api::ErrorCode::NotFound, chat::PROMPT_GONE)
    } else {
        refused(error)
    }
}

fn outcome_unknown() -> api::Error {
    api_error(
        api::ErrorCode::OutcomeUnknown,
        "The computer didn't confirm it, so it may have gone through. Check the chat before trying again.",
    )
}

fn unavailable(error: &dyn std::fmt::Display) -> api::Error {
    api_error(
        api::ErrorCode::Unavailable,
        &format!("Lost the chat: {error}"),
    )
}

fn lost(error: &dyn std::fmt::Display) -> String {
    format!("Lost the chat: {error}")
}

fn internal(message: &str) -> api::Error {
    api_error(api::ErrorCode::Internal, message)
}

fn api_error(code: api::ErrorCode, message: &str) -> api::Error {
    api::Error {
        open_url: None,
        code,
        message: message.into(),
    }
}

#[cfg(test)]
#[path = "conversation_tests.rs"]
pub(super) mod tests;
