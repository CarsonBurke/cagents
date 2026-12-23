//! `cagents daemon bridge --mobile`: the mobile API over standard input and
//! output.
//!
//! A phone reaches this computer over SSH and runs this command, ideally as
//! the forced command of its key, so the key can do nothing else. The bridge
//! speaks the stable [`cagents_mobile_api`] to the phone and the daemon's own
//! protocol to the daemon, which it was built with. Because the bridge ships
//! with the daemon, the daemon's protocol can change freely: only this
//! translation has to keep the mobile API's promises.
//!
//! The bridge acts for the person, like the CLI in their own terminal, and
//! refuses to run in an agent's shell. The API can watch sessions, notices
//! and conversations, and read their saved output, patches and images. It
//! can send messages and image attachments, interrupt turns and answer
//! requests.
//!
//! What the phone may do is what the person allowed it, which the daemon
//! keeps ([`cagents::mobile::access`]); the forced command says only which
//! phone this is.
//!
//! When the daemon stops, is replaced or is updated, or the person allows
//! the phone something else, the bridge says so and exits; reconnecting
//! starts the bridge that matches the daemon and the phone as they then are.

mod conversation;
mod details;
mod overview;
mod presence;
mod push;
mod terminal;
mod terminal_history;
mod translate;
mod work;

use std::{
    collections::HashMap,
    io::{self, BufRead, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
};

use cagents_mobile_api as api;

use cagents::{
    chat,
    control::{ControlClient, ControlError},
    mobile::access::{self, Ability, Allowed, Claim},
    model::TerminalId,
    terminal::{
        KeyModifiers,
        ipc::{MobileWatch, capabilities::Capability},
    },
};

/// How many reads of what can start one phone may have under way at once.
const MAX_OPTIONS_READS: usize = 4;

/// How many lines may wait for the phone before conversations stop reading
/// new publications. A slow link then gets fewer, larger updates rather than
/// a growing queue: each conversation sends what changed since what the
/// phone was last sent, however many publications that spans.
const MAX_BACKLOG: usize = 8;

/// How long a phone has to read why its bridge ended before the bridge goes,
/// read or not.
const CLOSING: std::time::Duration = std::time::Duration::from_secs(2);

/// What a phone may do beyond reading and answering, from what the person
/// allowed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scope {
    /// It may start work: create worktrees and channels and start agents in
    /// open projects.
    pub start_work: bool,
    /// It may act on the computer itself: type into terminal agents.
    pub operate: bool,
}

impl From<Allowed> for Scope {
    fn from(allowed: Allowed) -> Self {
        Self {
            start_work: allowed.allows(Ability::StartWork),
            operate: allowed.allows(Ability::TypeInTerminals),
        }
    }
}

impl Scope {
    /// Refuses a call the person hasn't allowed this phone. Every call passes here
    /// before anything is asked of the daemon.
    fn admit(self, call: &api::Call) -> Result<(), api::Error> {
        let (allowed, to) = match call.access() {
            api::Access::Read | api::Access::Attend | api::Access::Direct => return Ok(()),
            api::Access::StartWork => (self.start_work, "start work"),
            api::Access::Operate => (self.operate, "type into terminals"),
        };
        if allowed {
            return Ok(());
        }
        Err(api::Error {
            open_url: None,
            code: api::ErrorCode::NotAllowed,
            message: format!(
                "This phone isn't allowed to {to} on this computer. Allow it from the phone \
                 menu in cagents there."
            ),
        })
    }

    /// The features [`FEATURES`] lists that this pairing doesn't allow.
    fn withheld(self) -> Vec<api::Feature> {
        [
            (self.start_work, api::Feature::StartWork),
            (self.operate, api::Feature::TerminalInput),
        ]
        .into_iter()
        .filter_map(|(allowed, feature)| (!allowed).then_some(feature))
        .collect()
    }
}

/// Why a phone isn't served.
enum Unserved {
    /// To tell the phone, which isn't allowed.
    Refused(api::Error),
    Lost(String),
}

/// What the person allowed the phone that `claim` names, and the connection
/// that lasts as long as that holds. A daemon from before it kept that has
/// neither, and serves what the phone's line says, as it did.
fn admitted(socket: &Path, claim: Claim) -> Result<(Scope, Option<ControlClient>), Unserved> {
    let lost = |error: ControlError| match daemon_lost(error) {
        Failure::Refused(error) => Unserved::Refused(error),
        Failure::DaemonLost(message) => Unserved::Lost(message),
    };
    let mut lease = ControlClient::connect(socket).map_err(|error| {
        Unserved::Lost(format!(
            "Could not reach the computer's cagents daemon: {error}"
        ))
    })?;
    let request = access::Request::Connect {
        claim: claim.clone(),
    };
    match (lease.phone_access(request).map_err(lost)?, claim) {
        (Some(access::Reply::Connected(allowed)), _) => {
            let mut scope = Scope::from(allowed);
            // The bridge's own check isn't enough: the daemon has to refuse
            // what a phone types once the person takes that back.
            scope.operate &= lease.supports(Capability::PhoneTyping);
            Ok((scope, Some(lease)))
        }
        (None, Claim::Unnamed(allowed)) => Ok((allowed.into(), None)),
        (None, Claim::Phone(_)) => Err(Unserved::Lost(
            "The computer's cagents is still running an older version. Restart it there.".into(),
        )),
        (Some(_), _) => Err(Unserved::Lost(
            "The computer's cagents daemon gave an unexpected answer.".into(),
        )),
    }
}

/// Serve the phone that `claim` names until it disconnects, the person allows
/// it something else, or the daemon goes away.
pub fn serve_bridge(claim: Claim) -> io::Result<()> {
    let socket = cagents::device::bridge_socket()?;
    let (outbox, lines) = Outbox::new();
    let writer = thread::Builder::new()
        .name("mobile-write".into())
        .spawn(move || {
            write_lines(lines, io::stdout().lock());
            // Whatever ended the writing ends the bridge, including threads
            // still blocked on the daemon or on standard input.
            std::process::exit(0)
        })?;
    let mut input = io::stdin().lock();
    // A phone that stopped reading would otherwise keep a bridge that ended.
    let end = || {
        thread::sleep(CLOSING);
        std::process::exit(0)
    };
    let ssh = std::env::var("SSH_CONNECTION").ok();
    match serve(&socket, claim, ssh.as_deref(), &mut input, &outbox, end) {
        Ok(()) => outbox.exit(),
        Err(message) => outbox.close(message),
    }
    // The writer ends the process once it has written everything before the
    // exit.
    let _ = writer.join();
    Ok(())
}

/// The phone's side of the session: negotiate, then answer each request.
/// Returns the reason the bridge stops, when the phone isn't what ended it.
/// `ssh` is sshd's own account of the connection. `end` runs once what the phone may do has changed and it was told so.
fn serve(
    socket: &Path,
    claim: Claim,
    ssh: Option<&str>,
    input: &mut impl BufRead,
    outbox: &Outbox,
    end: impl FnOnce() + Send + 'static,
) -> Result<(), String> {
    let Some(hello) = read_hello(input, outbox)? else {
        return Ok(());
    };
    let Some(api_version) = negotiate(&hello) else {
        outbox.error(
            None,
            api::Error {
                open_url: None,
                code: api::ErrorCode::UnsupportedApi,
                message: format!(
                    "This computer's cagents speaks mobile API {}–{}; the app speaks {}–{}. Update {}.",
                    api::MIN_API_VERSION,
                    api::API_VERSION,
                    hello.api_min,
                    hello.api_max,
                    if hello.api_max < api::MIN_API_VERSION {
                        "the app"
                    } else {
                        "cagents on this computer"
                    }
                ),
            },
        );
        return Ok(());
    };
    let (scope, lease) = match admitted(socket, claim.clone()) {
        Ok(admitted) => admitted,
        Err(Unserved::Refused(error)) => {
            outbox.error(None, error);
            return Ok(());
        }
        Err(Unserved::Lost(message)) => return Err(message),
    };
    if let Some(lease) = lease {
        let outbox = outbox.clone();
        thread::Builder::new()
            .name("mobile-lease".into())
            .spawn(move || {
                lease.wait_until_closed();
                outbox.close("The computer's cagents ended the connection.".into());
                end();
            })
            .map_err(|error| format!("Could not watch the phone's connection: {error}"))?;
    }
    let mut control = ControlClient::connect(socket)
        .map_err(|error| format!("Could not reach the computer's cagents daemon: {error}"))?;
    if let Some(endpoints) = ssh.and_then(ssh_endpoints) {
        control
            .register_mobile_bridge(endpoints)
            .map_err(|error| format!("Could not register the phone connection: {error}"))?;
    }
    let offer = push::Offer::new();
    outbox.send(api::ServerLine::Welcome(welcome(
        api_version,
        scope,
        offer.as_ref().map(push::Offer::welcome),
        control.answers_pending(),
    )));
    let mut bridge = Bridge::new(
        socket.to_owned(),
        claim,
        scope,
        control,
        outbox.clone(),
        offer,
    );
    loop {
        let line = match read_line(input) {
            Ok(Some(line)) => line,
            Ok(None) => return Ok(()),
            Err(TooLong) => {
                outbox.error(None, bad_request("The line is too long."));
                return Ok(());
            }
        };
        if let Some(stop) = bridge.handle(&line) {
            return Err(stop);
        }
    }
}

fn ssh_endpoints(connection: &str) -> Option<cagents::terminal::ipc::MobileBridgeEndpoints> {
    fn address(text: &str) -> Option<std::net::IpAddr> {
        // SSH can include an interface scope on a link-local IPv6 address.
        let host = text.split_once('%').map_or(text, |(host, _)| host);
        host.parse().ok()
    }

    let mut fields = connection.split_ascii_whitespace();
    let from = address(fields.next()?)?;
    fields.next()?.parse::<u16>().ok()?;
    let to = address(fields.next()?)?;
    fields.next()?.parse::<u16>().ok()?;
    fields
        .next()
        .is_none()
        .then_some(cagents::terminal::ipc::MobileBridgeEndpoints { from, to })
}

fn read_hello(input: &mut impl BufRead, outbox: &Outbox) -> Result<Option<api::Hello>, String> {
    let line = match read_line(input) {
        Ok(Some(line)) => line,
        Ok(None) => return Ok(None),
        Err(TooLong) => {
            outbox.error(None, bad_request("The line is too long."));
            return Ok(None);
        }
    };
    match serde_json::from_slice::<api::ClientLine>(&line) {
        Ok(api::ClientLine::Hello(hello)) => Ok(Some(hello)),
        Ok(api::ClientLine::Request(_)) | Err(_) => {
            outbox.error(None, bad_request("Expected hello first."));
            Ok(None)
        }
    }
}

/// The optional capabilities this bridge serves, to a phone whose pairing
/// allows them all. A feature goes here in the change that makes the bridge
/// serve all of it.
const FEATURES: &[api::Feature] = &[
    api::Feature::ConversationDetails,
    api::Feature::Sidebar,
    api::Feature::TypedAnswers,
    api::Feature::ActionNotes,
    api::Feature::RequestSummaries,
    api::Feature::QueueControl,
    api::Feature::ChatSettings,
    api::Feature::SlashCommands,
    api::Feature::StartWork,
    api::Feature::MultipleImages,
    api::Feature::StepTitles,
    api::Feature::TerminalHistory,
    api::Feature::TerminalInput,
];

/// How long the computer waits to take an answer given outside its
/// conversation: one that reaches the session later, such as after the
/// phone lost its connection, is refused rather than taken late.
const UNWATCHED_ANSWER_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// The command a phone's `conversation.answer` sends. The host reads a note
/// to the agent as the answer to its reserved field, which the phone never
/// sees, so the phone sends the note only as `note`; `answerable` then checks
/// the action takes one.
fn answer_command(
    request: String,
    action: String,
    answers: Vec<api::FieldAnswer>,
    note: String,
) -> Result<chat::Command, api::Error> {
    Ok(chat::Command::Answer {
        request_id: request,
        action,
        answers: field_answers(answers, note)?,
    })
}

/// A phone's answers, with its note to the agent as the answer to the
/// reserved field the phone never sees.
fn field_answers(
    answers: Vec<api::FieldAnswer>,
    note: String,
) -> Result<Vec<chat::Answer>, api::Error> {
    if answers
        .iter()
        .any(|answer| answer.field == chat::DENIAL_NOTE)
    {
        return Err(bad_request(
            "Send a note to the agent as the answer's note.",
        ));
    }
    Ok(answers
        .into_iter()
        .map(|answer| chat::Answer {
            field: answer.field,
            values: answer.values,
        })
        .chain((!note.trim().is_empty()).then(|| chat::Answer {
            field: chat::DENIAL_NOTE.to_owned(),
            values: vec![note],
        }))
        .collect())
}

/// How the daemon sends a message the phone sent with `mode`.
fn prompt_mode(mode: api::SendMode) -> Result<chat::PromptMode, Failure> {
    match mode {
        api::SendMode::Send => Ok(chat::PromptMode::Send),
        api::SendMode::Steer => Ok(chat::PromptMode::Steer),
        api::SendMode::Queue => Ok(chat::PromptMode::Queue),
        api::SendMode::Unknown => Err(Failure::Refused(bad_request(
            "This computer's cagents doesn't know that way of sending; update it.",
        ))),
    }
}

/// The welcome, offering [`api::Feature::PushWake`] only with this
/// computer's VAPID key to name, without which a phone couldn't subscribe,
/// and [`api::Feature::AnswerUnwatched`] only when the daemon takes answers
/// outside a conversation. What `scope` doesn't allow is withheld.
fn welcome(
    api_version: u32,
    scope: Scope,
    push: Option<api::PushKey>,
    answers_pending: bool,
) -> api::Welcome {
    let withheld = scope.withheld();
    let mut features = FEATURES.to_vec();
    features.retain(|feature| !withheld.contains(feature));
    if answers_pending {
        features.push(api::Feature::AnswerUnwatched);
    }
    if push.is_some() {
        features.push(api::Feature::PushWake);
    }
    api::Welcome {
        api: api_version,
        server_version: cagents::version().into(),
        host: cagents::mobile::host_name(),
        conversation_details: features.contains(&api::Feature::ConversationDetails),
        features,
        push,
        withheld,
    }
}

/// The newest API version both sides speak.
fn negotiate(hello: &api::Hello) -> Option<u32> {
    let newest = hello.api_max.min(api::API_VERSION);
    (newest >= hello.api_min.max(api::MIN_API_VERSION)).then_some(newest)
}

/// A line longer than [`api::MAX_CLIENT_LINE_BYTES`].
struct TooLong;

/// One line without its newline, refusing one longer than the API allows
/// before buffering it whole. `None` once the phone's side has closed, which
/// a read error also means.
fn read_line(input: &mut impl BufRead) -> Result<Option<Vec<u8>>, TooLong> {
    let mut line = Vec::new();
    loop {
        let available = match input.fill_buf() {
            Ok(available) => available,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Ok(None),
        };
        if available.is_empty() {
            return Ok((!line.is_empty()).then_some(line));
        }
        let (taken, done) = match available.iter().position(|byte| *byte == b'\n') {
            Some(end) => (end + 1, true),
            None => (available.len(), false),
        };
        line.extend_from_slice(&available[..taken]);
        input.consume(taken);
        if line.len() > api::MAX_CLIENT_LINE_BYTES + 1 {
            return Err(TooLong);
        }
        if done {
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if line.iter().all(u8::is_ascii_whitespace) {
                line.clear();
                continue;
            }
            return Ok(Some(line));
        }
    }
}

type PendingScreen = Arc<Mutex<Option<api::TerminalScreen>>>;

enum Outgoing {
    Line(api::ServerLine),
    /// The screen can be replaced while this slot waits for the phone.
    TerminalScreen(PendingScreen),
    /// Flush what came before and end the process.
    Exit,
}

/// The writer's end of an [`Outbox`].
struct Lines {
    outgoing: Receiver<Outgoing>,
    backlog: Arc<Backlog>,
}

/// Write each line to the phone in order until an exit, the phone going
/// away, or every sender being gone.
fn write_lines(lines: Lines, mut output: impl Write) {
    for outgoing in lines.outgoing {
        let line = match outgoing {
            Outgoing::Line(line) => line,
            Outgoing::TerminalScreen(pending) => {
                let screen = pending
                    .lock()
                    .unwrap()
                    .take()
                    .expect("queued terminal screen");
                api::ServerLine::Event(api::Event::TerminalScreen(screen))
            }
            Outgoing::Exit => break,
        };
        let written = serde_json::to_vec(&line).map(|mut bytes| {
            bytes.push(b'\n');
            output.write_all(&bytes).and_then(|()| output.flush())
        });
        *lines.backlog.count.lock().unwrap() -= 1;
        lines.backlog.room.notify_all();
        match written {
            Ok(Ok(())) => {}
            // The phone is gone; nothing more can reach it.
            Ok(Err(_)) => return,
            Err(error) => {
                eprintln!("cagents daemon bridge --mobile: could not encode a message: {error}");
            }
        }
    }
    let _ = output.flush();
}

#[derive(Default)]
struct Backlog {
    count: Mutex<usize>,
    room: Condvar,
}

/// Where every thread's messages to the phone go, in order.
#[derive(Clone)]
pub struct Outbox {
    outgoing: Sender<Outgoing>,
    /// Lines sent but not yet written.
    backlog: Arc<Backlog>,
}

impl Outbox {
    fn new() -> (Self, Lines) {
        let (outgoing, received) = mpsc::channel();
        let backlog = Arc::new(Backlog::default());
        (
            Self {
                outgoing,
                backlog: backlog.clone(),
            },
            Lines {
                outgoing: received,
                backlog,
            },
        )
    }

    fn send(&self, line: api::ServerLine) {
        self.enqueue(
            &mut self.backlog.count.lock().unwrap(),
            Outgoing::Line(line),
        );
    }

    fn terminal_screen(&self, pending: &PendingScreen, screen: api::TerminalScreen) {
        if pending.lock().unwrap().replace(screen).is_none() {
            self.enqueue(
                &mut self.backlog.count.lock().unwrap(),
                Outgoing::TerminalScreen(pending.clone()),
            );
        }
    }

    fn enqueue(&self, backlog: &mut usize, outgoing: Outgoing) {
        if self.outgoing.send(outgoing).is_ok() {
            *backlog += 1;
        }
    }

    /// Whether the phone is behind enough that new publications should wait.
    pub fn congested(&self) -> bool {
        *self.backlog.count.lock().unwrap() >= MAX_BACKLOG
    }

    fn wait_for_room(&self, active: &AtomicBool) -> bool {
        drop(
            self.backlog
                .room
                .wait_while(self.backlog.count.lock().unwrap(), |count| {
                    *count >= MAX_BACKLOG && active.load(Ordering::Relaxed)
                })
                .unwrap(),
        );
        active.load(Ordering::Relaxed)
    }

    fn send_while_watched(&self, active: &AtomicBool, line: api::ServerLine) {
        let mut count = self.backlog.count.lock().unwrap();
        if active.load(Ordering::Relaxed) {
            self.enqueue(&mut count, Outgoing::Line(line));
        }
    }

    fn close_while_watched(&self, active: &AtomicBool, message: String) {
        let mut count = self.backlog.count.lock().unwrap();
        if active.load(Ordering::Relaxed) {
            self.enqueue(
                &mut count,
                Outgoing::Line(api::ServerLine::Event(api::Event::Closing { message })),
            );
            self.exit();
        }
    }

    fn stop_watch(&self, active: &AtomicBool) {
        let _count = self.backlog.count.lock().unwrap();
        active.store(false, Ordering::Relaxed);
        self.backlog.room.notify_all();
    }

    /// Tell the phone why the bridge stops, then stop it.
    pub fn close(&self, message: String) {
        self.event(api::Event::Closing { message });
        self.exit();
    }

    fn exit(&self) {
        let _ = self.outgoing.send(Outgoing::Exit);
    }

    pub fn ok(&self, id: u64) {
        self.send(api::ServerLine::Ok {
            id,
            reply: api::Reply::default(),
        });
    }

    pub fn error(&self, id: Option<u64>, error: api::Error) {
        self.send(api::ServerLine::Error { id, error });
    }

    pub fn event(&self, event: api::Event) {
        self.send(api::ServerLine::Event(event));
    }
}

fn bad_request(message: &str) -> api::Error {
    api::Error {
        open_url: None,
        code: api::ErrorCode::BadRequest,
        message: message.into(),
    }
}

/// A watcher can be stopped even before its socket finishes connecting.
#[derive(Clone, Default)]
struct WatchSocket(Arc<Mutex<WatchSocketState>>);

#[derive(Default)]
enum WatchSocketState {
    #[default]
    Connecting,
    Connected(UnixStream),
    Stopped,
}

impl WatchSocket {
    fn register(&self, stream: &UnixStream) -> io::Result<()> {
        let mut state = self.0.lock().unwrap();
        if matches!(*state, WatchSocketState::Stopped) {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        *state = WatchSocketState::Connected(stream.try_clone()?);
        Ok(())
    }

    fn stop(&self) {
        let previous = std::mem::replace(&mut *self.0.lock().unwrap(), WatchSocketState::Stopped);
        if let WatchSocketState::Connected(stream) = previous {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

/// The conversations the phone watches, each with the generation that tells
/// a watch apart from one that replaced it.
type Conversations = Arc<Mutex<HashMap<TerminalId, (u64, conversation::Watch)>>>;

struct Bridge {
    socket: PathBuf,
    control: ControlClient,
    sessions: Option<overview::Watch>,
    notifications: Option<overview::Watch>,
    conversations: Conversations,
    next_watch: u64,
    upload_slot: Arc<()>,
    /// Held while an unwatched answer is being given.
    answer_slot: Arc<()>,
    /// Which phone this serves, as its terminals' connections tell the daemon.
    claim: Claim,
    /// What the phone's pairing allows.
    scope: Scope,
    /// Held while work the phone asked to start is being started.
    work_slot: Arc<()>,
    /// Held by each read of what can start, apart from [`Self::work_slot`]:
    /// the phone asks again as the person changes checkout, without waiting
    /// for the read it no longer needs.
    options_slots: Arc<()>,
    /// The person's settings, read for each start.
    settings: work::LoadSettings,
    detail: Arc<details::Shared>,
    terminal: Option<terminal::Watch>,
    outbox: Outbox,
    /// What the welcome offered for push wake, if anything.
    push: Option<push::Offer>,
    /// What the daemon knows of the phone's watch.
    presence: presence::Presence,
}

impl Bridge {
    fn new(
        socket: PathBuf,
        claim: Claim,
        scope: Scope,
        control: ControlClient,
        outbox: Outbox,
        push: Option<push::Offer>,
    ) -> Self {
        Self {
            socket,
            claim,
            scope,
            control,
            sessions: None,
            notifications: None,
            conversations: Arc::default(),
            next_watch: 0,
            upload_slot: Arc::new(()),
            answer_slot: Arc::new(()),
            work_slot: Arc::new(()),
            options_slots: Arc::new(()),
            settings: work::installation_settings(),
            detail: Arc::default(),
            terminal: None,
            outbox,
            push,
            presence: presence::Presence::default(),
        }
    }

    /// Answer one line from the phone. Returns why the bridge must stop, if
    /// it must.
    fn handle(&mut self, line: &[u8]) -> Option<String> {
        let request = match parse_request(line) {
            Ok(request) => request,
            Err((id, error)) => {
                self.outbox.error(id, error);
                return None;
            }
        };
        let id = request.id;
        let stop = match self.call(id, request.call) {
            Ok(Answered::Now) => {
                self.outbox.ok(id);
                None
            }
            Ok(Answered::Later) => None,
            Err(failure) => failure.reply(id, &self.outbox),
        };
        if stop.is_none() {
            // Each line shows the phone is still there, which renews its
            // watch; a watch opened or closed is reported here too.
            self.presence.report(
                &mut self.control,
                self.notifications.is_some(),
                std::time::Instant::now(),
            );
        }
        stop
    }

    fn call(&mut self, id: u64, call: api::Call) -> Result<Answered, Failure> {
        self.scope.admit(&call).map_err(Failure::Refused)?;
        match call {
            api::Call::Ping {} => Ok(Answered::Now),
            api::Call::RegisterPush {
                phone,
                endpoint,
                p256dh,
                auth,
                signature,
            } => {
                push::register(
                    self.push.as_ref(),
                    &phone,
                    &endpoint,
                    &p256dh,
                    &auth,
                    &signature,
                )
                .map_err(Failure::Refused)?;
                // The signature over this connection's challenge proves the
                // phone holds that pairing key.
                self.presence.identified(&phone);
                Ok(Answered::Now)
            }
            api::Call::UnregisterPush { phone, signature } => {
                push::unregister(self.push.as_ref(), &phone, &signature)
                    .map(|()| Answered::Now)
                    .map_err(Failure::Refused)
            }
            api::Call::WatchSessions {} => {
                drop(self.sessions.take());
                self.sessions = Some(overview::Watch::start(
                    &self.socket,
                    self.control.proof(),
                    MobileWatch::Sessions,
                    id,
                    &self.outbox,
                )?);
                Ok(Answered::Later)
            }
            api::Call::UnwatchSessions {} => {
                drop(self.sessions.take());
                Ok(Answered::Now)
            }
            api::Call::WatchNotifications {} => {
                drop(self.notifications.take());
                self.notifications = Some(overview::Watch::start(
                    &self.socket,
                    self.control.proof(),
                    MobileWatch::Notifications,
                    id,
                    &self.outbox,
                )?);
                Ok(Answered::Later)
            }
            api::Call::UnwatchNotifications {} => {
                drop(self.notifications.take());
                Ok(Answered::Now)
            }
            api::Call::AcknowledgeNotification { id: notice } => {
                let notice = uuid::Uuid::parse_str(&notice)
                    .map_err(|_| Failure::Refused(not_found("No such notice.")))?;
                self.control
                    .acknowledge_notification(notice)
                    .map_err(daemon_lost)?;
                Ok(Answered::Now)
            }
            api::Call::WatchConversation { session } => {
                let session = parse_session(&session)?;
                self.watch_conversation(id, session)?;
                Ok(Answered::Later)
            }
            api::Call::UnwatchConversation { session } => {
                let session = parse_session(&session)?;
                self.conversations.lock().unwrap().remove(&session);
                Ok(Answered::Now)
            }
            api::Call::WatchTerminal { session } => {
                self.watch_terminal(id, parse_session(&session)?)?;
                Ok(Answered::Later)
            }
            api::Call::UnwatchTerminal { session } => {
                let session = parse_session(&session)?;
                if self
                    .terminal
                    .as_ref()
                    .is_some_and(|watch| watch.session == session)
                {
                    drop(self.terminal.take());
                }
                Ok(Answered::Now)
            }
            api::Call::ReadTerminalHistory { session, above } => {
                let session = parse_session(&session)?;
                self.terminal
                    .as_mut()
                    .filter(|watch| watch.session == session)
                    .ok_or_else(terminal::not_followed)
                    .and_then(|watch| watch.read_history(id, above.as_deref()))
                    .map_err(Failure::Refused)?;
                Ok(Answered::Later)
            }
            api::Call::PressTerminalKey {
                session,
                key,
                ctrl,
                alt,
                shift,
                screen,
            } => {
                let modifiers = KeyModifiers {
                    control: ctrl,
                    alt,
                    shift,
                    ..KeyModifiers::default()
                };
                let input =
                    terminal::Input::key(key, modifiers, screen).map_err(Failure::Refused)?;
                self.type_into(id, &session, input)
            }
            api::Call::PasteTerminal {
                session,
                text,
                submit,
                screen,
            } => {
                let input =
                    terminal::Input::paste(text, submit, screen).map_err(Failure::Refused)?;
                self.type_into(id, &session, input)
            }
            api::Call::ChooseInTerminal {
                session,
                prompt,
                number,
            } => self.type_into(id, &session, terminal::Input::Choose { prompt, number }),
            api::Call::RefreshReadCheckpoint { session } => self.to_conversation(
                &session,
                conversation::Command::RefreshReadCheckpoint { id },
            ),
            api::Call::ReadConversation {
                session,
                checkpoint,
            } => {
                let checkpoint = uuid::Uuid::parse_str(&checkpoint).map_err(|_| {
                    Failure::Refused(bad_request("Invalid conversation read checkpoint."))
                })?;
                self.to_conversation(&session, conversation::Command::Read { id, checkpoint })
            }
            api::Call::LoadEarlier { session } => {
                self.command(id, &session, chat::Command::LoadEarlier)
            }
            api::Call::ReadOutput {
                session,
                item,
                cursor,
            } => self.read_detail(id, &session, details::Request::Output { item, cursor }),
            api::Call::ReadDiff {
                session,
                item,
                path,
                cursor,
            } => self.read_detail(id, &session, details::Request::Diff { item, path, cursor }),
            api::Call::ReadImage {
                session,
                item,
                cursor,
            } => self.read_detail(id, &session, details::Request::Image { item, cursor }),
            api::Call::SendImage {
                session,
                text,
                name,
                png_base64,
                mode,
            } => self.send_images(
                id,
                session,
                text,
                vec![api::ImageUpload { name, png_base64 }],
                mode,
            ),
            api::Call::SendImages {
                session,
                text,
                images,
                mode,
            } => self.send_images(id, session, text, images, mode),
            api::Call::Send {
                session,
                text,
                mode,
            } => {
                if text.trim().is_empty() {
                    return Err(Failure::Refused(bad_request("The message is empty.")));
                }
                let mode = prompt_mode(mode)?;
                self.command(
                    id,
                    &session,
                    chat::Command::Prompt {
                        text,
                        attachments: Vec::new(),
                        mode,
                    },
                )
            }
            api::Call::Interrupt { session } => {
                self.command(id, &session, chat::Command::Interrupt)
            }
            api::Call::RemoveQueued {
                session,
                id: queued,
            } => self.command(id, &session, chat::Command::RemoveQueued { id: queued }),
            api::Call::SendQueuedNow { session } => {
                self.command(id, &session, chat::Command::SendQueuedNow)
            }
            api::Call::SetModel {
                session,
                model,
                reasoning,
            } => self.command(id, &session, chat::Command::SetModel { model, reasoning }),
            api::Call::SetPermissionMode { session, mode } => {
                self.command(id, &session, chat::Command::SetPermissionMode { mode })
            }
            api::Call::SetFastMode { session, enabled } => {
                self.command(id, &session, chat::Command::SetFastMode { enabled })
            }
            api::Call::Compact { session } => self.command(id, &session, chat::Command::Compact),
            api::Call::Answer {
                session,
                request,
                action,
                answers,
                note,
            } => {
                let command =
                    answer_command(request, action, answers, note).map_err(Failure::Refused)?;
                self.command(id, &session, command)
            }
            api::Call::AnswerRequest {
                session,
                token,
                action,
                answers,
                note,
            } => {
                let session = parse_session(&session)?;
                let answers = field_answers(answers, note).map_err(Failure::Refused)?;
                let expires_at_ms = chat::now_ms()
                    .ok_or_else(|| {
                        Failure::Refused(api::Error {
                            open_url: None,
                            code: api::ErrorCode::Internal,
                            message: "The computer's clock is unreadable.".into(),
                        })
                    })?
                    .saturating_add(UNWATCHED_ANSWER_WAIT.as_millis() as u64);
                self.answer_unwatched(id, session, token, action, answers, expires_at_ms)
            }
            call @ (api::Call::WorkOptions { .. }
            | api::Call::CreateWorktree { .. }
            | api::Call::CreateChannel { .. }
            | api::Call::StartSession { .. }) => {
                let request = work::Request::of(call)
                    .expect("a start-work call")
                    .map_err(Failure::Refused)?;
                self.start_work(id, request)
            }
            api::Call::ListCommands {} | api::Call::RunCommand { .. } => {
                Err(Failure::Refused(api::Error {
                    open_url: None,
                    code: api::ErrorCode::Unavailable,
                    message: "Saved commands are not yet supported over this connection.".into(),
                }))
            }
        }
    }

    fn watch_conversation(&mut self, id: u64, session: TerminalId) -> Result<(), Failure> {
        self.next_watch += 1;
        let generation = self.next_watch;
        // A second watch of the same conversation starts it over. The first
        // ends before the second starts, so nothing it sends can follow the
        // second's reset.
        let mut watching = self.conversations.lock().unwrap();
        drop(watching.remove(&session));
        let conversations = Arc::downgrade(&self.conversations);
        let outbox = self.outbox.clone();
        let watch = conversation::Watch::connect(
            id,
            session,
            self.socket.clone(),
            self.control.proof().clone(),
            self.outbox.clone(),
            self.detail.clone(),
            move |chat_id, unfollowable| {
                // Forget the watch, unless the phone has already replaced or
                // stopped it. Telling the phone under the same lock keeps the
                // notice ahead of any watch started after it.
                let Some(conversations) = conversations.upgrade() else {
                    return;
                };
                let mut conversations = conversations.lock().unwrap();
                if !conversations
                    .get(&chat_id)
                    .is_some_and(|(current, _)| *current == generation)
                {
                    return;
                }
                drop(conversations.remove(&chat_id));
                if let Some(message) = unfollowable {
                    outbox.event(api::Event::ConversationEnded {
                        session: chat_id.to_string(),
                        message,
                    });
                }
            },
        )
        .map_err(|error| {
            Failure::Refused(api::Error {
                open_url: None,
                code: api::ErrorCode::Unavailable,
                message: format!("Could not follow the conversation: {error}"),
            })
        })?;
        watching.insert(session, (generation, watch));
        Ok(())
    }

    fn watch_terminal(&mut self, id: u64, session: TerminalId) -> Result<(), Failure> {
        drop(self.terminal.take());
        self.terminal = Some(
            terminal::Watch::start(
                id,
                session,
                self.socket.clone(),
                self.control.proof().clone(),
                self.claim.clone(),
                self.outbox.clone(),
            )
            .map_err(|error| {
                Failure::Refused(api::Error {
                    open_url: None,
                    code: api::ErrorCode::Unavailable,
                    message: format!("Could not follow the terminal: {error}"),
                })
            })?,
        );
        Ok(())
    }

    /// Hand `input` to the terminal this phone watches; its watch answers.
    fn type_into(
        &self,
        id: u64,
        session: &str,
        input: terminal::Input,
    ) -> Result<Answered, Failure> {
        let session = parse_session(session)?;
        self.terminal
            .as_ref()
            .filter(|watch| watch.session == session)
            .ok_or_else(|| Failure::Refused(terminal::not_watching()))?
            .input(id, input);
        Ok(Answered::Later)
    }

    /// Send `command` to a watched conversation; its watch answers.
    fn command(&self, id: u64, session: &str, command: chat::Command) -> Result<Answered, Failure> {
        self.to_conversation(session, conversation::Command::Chat { id, command })
    }

    /// Send a message with `images` to a watched conversation, which stores
    /// them and answers; see [`details::upload`].
    fn send_images(
        &self,
        id: u64,
        session: String,
        text: String,
        images: Vec<api::ImageUpload>,
        mode: api::SendMode,
    ) -> Result<Answered, Failure> {
        if mode == api::SendMode::Unknown {
            return Err(Failure::Refused(bad_request(
                "This computer doesn't support that way of sending.",
            )));
        }
        // Only the input thread starts uploads. A watch holds this slot
        // until the daemon replies or the watch ends.
        if Arc::strong_count(&self.upload_slot) != 1 {
            return Err(Failure::Refused(api::Error {
                open_url: None,
                code: api::ErrorCode::Unavailable,
                message: "Another image is still sending.".into(),
            }));
        }
        self.to_conversation(
            &session,
            conversation::Command::ImagePrompt {
                id,
                text,
                images,
                mode,
                slot: self.upload_slot.clone(),
            },
        )
    }

    fn read_detail(
        &self,
        id: u64,
        session: &str,
        request: details::Request,
    ) -> Result<Answered, Failure> {
        request.validate().map_err(Failure::Refused)?;
        let slot = self.detail.reserve().ok_or_else(|| {
            Failure::Refused(api::Error {
                open_url: None,
                code: api::ErrorCode::Unavailable,
                message: "Another transcript detail is still loading.".into(),
            })
        })?;
        self.to_conversation(session, conversation::Command::Detail { id, request, slot })
    }

    /// Sends an unwatched answer on its own connection, so the phone's
    /// other requests go on while the session takes it, and answers the
    /// phone once the daemon has. One is sent at a time.
    fn answer_unwatched(
        &self,
        id: u64,
        session: TerminalId,
        token: String,
        action: String,
        answers: Vec<chat::Answer>,
        expires_at_ms: u64,
    ) -> Result<Answered, Failure> {
        if Arc::strong_count(&self.answer_slot) != 1 {
            return Err(Failure::Refused(api::Error {
                open_url: None,
                code: api::ErrorCode::Unavailable,
                message: "Another answer is still being given.".into(),
            }));
        }
        let slot = self.answer_slot.clone();
        let socket = self.socket.clone();
        let proof = self.control.proof().clone();
        let outbox = self.outbox.clone();
        thread::Builder::new()
            .name("mobile-answer".into())
            .spawn(move || {
                let _slot = slot;
                let answered =
                    ControlClient::connect(&socket)
                        .map_err(not_given)
                        .and_then(|mut control| {
                            if control.proof() != &proof {
                                return Err(api::Error {
                                    open_url: None,
                                    code: api::ErrorCode::Unavailable,
                                    message: "The computer's cagents daemon was replaced.".into(),
                                });
                            }
                            control
                                .answer_pending(session, token, action, answers, expires_at_ms)
                                .map_err(unconfirmed_answer)
                        });
                match answered {
                    Ok(()) => outbox.ok(id),
                    Err(error) => outbox.error(Some(id), error),
                }
            })
            .map_err(|error| {
                Failure::Refused(api::Error {
                    open_url: None,
                    code: api::ErrorCode::Unavailable,
                    message: format!("Could not send the answer: {error}"),
                })
            })?;
        Ok(Answered::Later)
    }

    /// Carries out a start-work request on its own connection, so that the
    /// daemon's work, such as creating a worktree, holds up nothing else.
    /// Changes go one at a time, which keeps a retry from racing the request
    /// it repeats; reads of what can start, a few at a time beside them.
    fn start_work(&self, id: u64, request: work::Request) -> Result<Answered, Failure> {
        let (slots, limit, busy) = if request.changes() {
            (
                &self.work_slot,
                1,
                "Something else is still being started; try again shortly.",
            )
        } else {
            (
                &self.options_slots,
                MAX_OPTIONS_READS,
                "The computer is still finding what can start; try again shortly.",
            )
        };
        // Each request under way holds a clone beside the bridge's own.
        if Arc::strong_count(slots) > limit {
            return Err(Failure::Refused(api::Error {
                open_url: None,
                code: api::ErrorCode::Unavailable,
                message: busy.into(),
            }));
        }
        let slot = slots.clone();
        let socket = self.socket.clone();
        let proof = self.control.proof().clone();
        let outbox = self.outbox.clone();
        let settings = self.settings.clone();
        thread::Builder::new()
            .name("mobile-work".into())
            .spawn(move || {
                let done =
                    ControlClient::connect(&socket)
                        .map_err(not_given)
                        .and_then(|mut control| {
                            if control.proof() != &proof {
                                return Err(api::Error {
                                    open_url: None,
                                    code: api::ErrorCode::Unavailable,
                                    message: "The computer's cagents daemon was replaced.".into(),
                                });
                            }
                            let _change = request
                                .changes()
                                .then(|| work::ChangeLock::take(&socket))
                                .transpose()?;
                            request.run(&mut control, &settings()?)
                        });
                // Free before the phone hears, so that it can ask again as
                // soon as it does.
                drop(slot);
                match done {
                    Ok(done) => outbox.send(api::ServerLine::Ok {
                        id,
                        reply: done.reply(),
                    }),
                    Err(error) => outbox.error(Some(id), error),
                }
            })
            .map_err(|error| {
                Failure::Refused(api::Error {
                    open_url: None,
                    code: api::ErrorCode::Unavailable,
                    message: format!("Could not start it: {error}"),
                })
            })?;
        Ok(Answered::Later)
    }

    fn to_conversation(
        &self,
        session: &str,
        command: conversation::Command,
    ) -> Result<Answered, Failure> {
        let session = parse_session(session)?;
        let conversations = self.conversations.lock().unwrap();
        let Some((_, watch)) = conversations.get(&session) else {
            return Err(Failure::Refused(api::Error {
                open_url: None,
                code: api::ErrorCode::NotWatching,
                message: "Open the conversation before acting on it.".into(),
            }));
        };
        if !watch.send(command) {
            return Err(Failure::Refused(api::Error {
                open_url: None,
                code: api::ErrorCode::NotWatching,
                message: "The conversation is no longer followed; open it again.".into(),
            }));
        }
        Ok(Answered::Later)
    }
}

enum Answered {
    /// Answer `ok` now.
    Now,
    /// Something else answers, once the daemon has.
    Later,
}

enum Failure {
    Refused(api::Error),
    /// The daemon connection failed; the bridge stops.
    DaemonLost(String),
}

impl Failure {
    /// Answer the triggering request. Return why the bridge must exit, if lost.
    fn reply(self, id: u64, outbox: &Outbox) -> Option<String> {
        match self {
            Self::Refused(error) => {
                outbox.error(Some(id), error);
                None
            }
            Self::DaemonLost(message) => {
                outbox.error(
                    Some(id),
                    api::Error {
                        open_url: None,
                        code: api::ErrorCode::Unavailable,
                        message: message.clone(),
                    },
                );
                Some(message)
            }
        }
    }
}

/// Why an unwatched answer failed, sent before the daemon had it: it was
/// not given.
fn not_given(error: ControlError) -> api::Error {
    api::Error {
        open_url: None,
        code: api::ErrorCode::Unavailable,
        message: format!("Couldn't reach the computer's cagents daemon: {error}"),
    }
}

/// Why an unwatched answer the daemon was sent failed. A refusal says
/// what it says; an answer the session took without confirming, or whose
/// reply never came, may or may not have been given. Any other
/// unavailability, such as a daemon draining, refused the answer before the
/// session saw it, as a failure before the daemon could read it did.
fn unconfirmed_answer(error: ControlError) -> api::Error {
    match error {
        ControlError::NotSent(error) => not_given(*error),
        ControlError::Remote {
            code: cagents::terminal::ipc::ProtocolErrorCode::TerminalUnavailable,
            message,
            retryable: false,
        } if message == cagents::chat::ANSWER_UNCONFIRMED => api::Error {
            open_url: None,
            code: api::ErrorCode::OutcomeUnknown,
            message,
        },
        ControlError::Remote {
            code,
            message,
            retryable,
        } => conversation::refused(&cagents::terminal::ipc::ProtocolError {
            code,
            message,
            retryable,
        }),
        error => api::Error {
            open_url: None,
            code: api::ErrorCode::OutcomeUnknown,
            message: format!(
                "The computer's cagents daemon didn't say whether the session took the answer: {error}"
            ),
        },
    }
}

fn daemon_lost(error: cagents::control::ControlError) -> Failure {
    use cagents::control::ControlError;
    match error {
        ControlError::Remote {
            code,
            message,
            retryable,
        } => Failure::Refused(conversation::refused(
            &cagents::terminal::ipc::ProtocolError {
                code,
                message,
                retryable,
            },
        )),
        error => Failure::DaemonLost(format!(
            "Lost the connection to the computer's cagents daemon: {error}"
        )),
    }
}

fn not_found(message: &str) -> api::Error {
    api::Error {
        open_url: None,
        code: api::ErrorCode::NotFound,
        message: message.into(),
    }
}

fn parse_session(session: &str) -> Result<TerminalId, Failure> {
    session
        .parse()
        .map_err(|_| Failure::Refused(not_found("No such session.")))
}

/// A request, or the error that answers a line that isn't one: its `id`
/// when the line has one, so the phone can match the refusal.
fn parse_request(line: &[u8]) -> Result<api::Request, (Option<u64>, api::Error)> {
    let value: serde_json::Value =
        serde_json::from_slice(line).map_err(|_| (None, bad_request("The line isn't JSON.")))?;
    let id = value.get("id").and_then(serde_json::Value::as_u64);
    match serde_json::from_value::<api::ClientLine>(value.clone()) {
        Ok(api::ClientLine::Request(request)) => Ok(request),
        Ok(api::ClientLine::Hello(_)) => Err((id, bad_request("hello was already sent."))),
        Err(error) => {
            let op = value.get("op").and_then(serde_json::Value::as_str);
            let known = op.is_some_and(|op| api::Call::OPS.contains(&op));
            Err((
                id,
                match op {
                    Some(op) if !known => api::Error {
                        open_url: None,
                        code: api::ErrorCode::UnknownOp,
                        message: format!("This computer's cagents doesn't know {op:?}."),
                    },
                    _ => bad_request(&format!("The request is malformed: {error}")),
                },
            ))
        }
    }
}

#[cfg(test)]
mod admission_tests;
#[cfg(test)]
#[path = "bridge_tests.rs"]
mod tests;
