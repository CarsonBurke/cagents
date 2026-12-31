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
//! can send messages with images and files, interrupt turns and answer
//! requests.
//!
//! What the phone may do is what the person allowed it, which the daemon
//! keeps ([`cagents::mobile::access`]); the forced command says only which
//! phone this is.
//!
//! When the daemon stops, is replaced or is updated, or the person allows
//! the phone something else, the bridge says so and exits; reconnecting
//! starts the bridge that matches the daemon and the phone as they then are.

mod account_view;
mod board;
mod conversation;
mod details;
mod files;
mod history;
mod merge;
mod overview;
mod own_window;
mod partials;
mod pictures;
mod presence;
mod publish;
mod push;
mod sent;
mod steward;
mod terminal;
mod terminal_history;
mod translate;
mod usage;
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
    mobile::{
        access::{self, Ability, Allowed, Claim},
        introductions,
    },
    model::{HostSessionProof, TerminalId},
    terminal::ipc::capabilities::Capability::{
        DeviceDraftCommands, PullRequestMerge, StewardQueue,
    },
};

/// How many reads of what can start one phone may have under way at once.
const MAX_OPTIONS_READS: usize = 4;

/// How many of those that wait for provider CLIs, which are counted apart so
/// that they never keep the phone from an answer the computer already has.
const MAX_FRESH_READS: usize = 2;

/// How many of those of a new chat's commands, which may wait for a CLI too
/// and only spare typing, so that they never keep the phone from what can
/// start.
const MAX_COMMANDS_READS: usize = 4;

/// How many reads of branches and pull requests one phone may have under way
/// at once: enough to open files while a page is still being read.
const MAX_BOARD_READS: usize = 4;

/// How many reads of accounts, and of how conversations that ran out of
/// usage go on, one phone may have under way at once.
const MAX_USAGE_READS: usize = 4;

/// How many messages whose answers were lost one phone may ask after at once.
const MAX_OUTCOME_READS: usize = 4;

/// How many lines may wait for the phone before conversations stop reading
/// new publications. A slow link then gets fewer, larger updates rather than
/// a growing queue: each conversation sends what changed since what the
/// phone was last sent, however many publications that spans.
const MAX_BACKLOG: usize = 8;

/// How long a phone has to read why its bridge ended before the bridge goes,
/// read or not.
const CLOSING: std::time::Duration = std::time::Duration::from_secs(2);

/// How often to look whether the computers that let the phone in changed.
const COMPUTERS_CHECK: std::time::Duration =
    std::time::Duration::from_millis(if cfg!(test) { 20 } else { 3_000 });

/// Who is at the other end.
struct Caller<'a> {
    claim: Claim,
    /// sshd's own account of the connection.
    ssh: Option<&'a str>,
}

/// What a phone may do beyond reading and answering, from what the person
/// allowed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scope {
    /// It may start work: create worktrees and channels and start agents in
    /// open projects.
    pub start_work: bool,
    /// It may commit, push and open pull requests.
    pub publish: bool,
    /// It may merge pull requests.
    pub merge: bool,
}

impl From<Allowed> for Scope {
    fn from(allowed: Allowed) -> Self {
        Self {
            start_work: allowed.allows(Ability::StartWork),
            publish: allowed.allows(Ability::Publish),
            merge: allowed.allows(Ability::Merge),
        }
    }
}

/// Why a phone that may not do `what` here is refused.
fn not_allowed(what: &str) -> api::Error {
    api::Error {
        open_url: None,
        code: api::ErrorCode::NotAllowed,
        message: format!(
            "This phone isn't allowed to {what} on this computer. Allow it from the phone \
             menu in cagents there."
        ),
    }
}

impl Scope {
    /// Refuses a call the person hasn't allowed this phone. Every call passes here
    /// before anything is asked of the daemon.
    fn admit(self, call: &api::Call) -> Result<(), api::Error> {
        let (allowed, what) = match call.access() {
            api::Access::Read | api::Access::Attend | api::Access::Direct => return Ok(()),
            api::Access::StartWork => (self.start_work, "start work"),
            api::Access::Publish => (self.publish, "commit, push or open pull requests"),
            api::Access::Merge => (self.merge, "merge pull requests"),
        };
        if allowed {
            return Ok(());
        }
        Err(not_allowed(what))
    }

    /// The features this bridge knows that this pairing doesn't allow.
    fn withheld(self) -> Vec<api::Feature> {
        [
            (self.start_work, api::Feature::StartWork),
            (self.publish, api::Feature::Publish),
            (self.merge, api::Feature::Merge),
            // Files an agent names, which it could be led to name.
            (self.start_work, api::Feature::Pictures),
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
            "Could not reach the computer's cagents background service: {error}"
        ))
    })?;
    let request = access::Request::Connect {
        claim: claim.clone(),
    };
    match (lease.phone_access(request).map_err(lost)?, claim) {
        (Some(access::Reply::Connected(allowed)), _) => Ok((allowed.into(), Some(lease))),
        (None, Claim::Unnamed(allowed)) => Ok((allowed.into(), None)),
        (None, Claim::Phone(_)) => Err(Unserved::Lost(
            cagents::device_service::older_service_on_phone(
                "The computer's cagents is still running an older version.",
            ),
        )),
        (Some(_), _) => Err(Unserved::Lost(
            "The computer's cagents background service gave an unexpected answer.".into(),
        )),
    }
}

/// Serve the phone that `claim` names until it disconnects, the person allows
/// it something else, or the daemon goes away.
pub fn serve_bridge(claim: Claim) -> io::Result<()> {
    let socket = cagents::device::bridge_socket()?;
    let (outbox, lines) = Outbox::new();
    let files = Arc::new(files::Ledger::default());
    files.forget_abandoned();
    let unsent = files.clone();
    let writer = thread::Builder::new()
        .name("mobile-write".into())
        .spawn(move || {
            write_lines(lines, io::stdout().lock());
            unsent.close();
            // Whatever ended the writing ends the bridge, including threads
            // still blocked on the daemon or on standard input.
            std::process::exit(0)
        })?;
    let mut input = io::stdin().lock();
    // A phone that stopped reading would otherwise keep a bridge that ended.
    let unsent = files.clone();
    let end = move || {
        unsent.close();
        thread::sleep(CLOSING);
        std::process::exit(0)
    };
    let ssh = std::env::var("SSH_CONNECTION").ok();
    let mut computers = introductions::Computers::of(&claim);
    let caller = Caller {
        claim,
        ssh: ssh.as_deref(),
    };
    match serve(
        &socket,
        caller,
        move || computers.changed(),
        &mut input,
        &outbox,
        files,
        end,
    ) {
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
/// `computers` reads which others let the phone in, if that may have changed,
/// and `files` holds what it sends to go with a message. `end` runs once what
/// the phone may do has changed and it was told so.
fn serve(
    socket: &Path,
    caller: Caller<'_>,
    mut computers: impl FnMut() -> Option<Vec<api::IntroducedComputer>> + Send + 'static,
    input: &mut impl BufRead,
    outbox: &Outbox,
    files: Arc<files::Ledger>,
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
    let introducible = matches!(caller.claim, Claim::Phone(_));
    let (scope, lease) = match admitted(socket, caller.claim) {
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
    let mut control = ControlClient::connect(socket).map_err(|error| {
        format!("Could not reach the computer's cagents background service: {error}")
    })?;
    if let Some(endpoints) = caller.ssh.and_then(ssh_endpoints) {
        control
            .register_mobile_bridge(endpoints)
            .map_err(|error| format!("Could not register the phone connection: {error}"))?;
    }
    let offer = push::Offer::new();
    let mut welcome = welcome(
        api_version,
        scope,
        offer.as_ref().map(push::Offer::welcome),
        Daemon::of(&control),
    );
    if welcome.features.contains(&api::Feature::MessageKeys) {
        welcome.service = sent::service(control.run());
    }
    if introducible {
        welcome.computers = computers().unwrap_or_default();
    }
    let mut told = welcome.computers.clone();
    outbox.send(api::ServerLine::Welcome(welcome));
    if introducible {
        let outbox = outbox.clone();
        thread::Builder::new()
            .name("mobile-computers".into())
            .spawn(move || {
                loop {
                    thread::sleep(COMPUTERS_CHECK);
                    if let Some(now) = computers()
                        && now != told
                    {
                        told.clone_from(&now);
                        outbox.event(api::Event::Computers { computers: now });
                    }
                }
            })
            .map_err(|error| format!("Could not watch the phone's computers: {error}"))?;
    }
    let mut bridge = Bridge::new(socket.to_owned(), scope, control, outbox.clone(), offer);
    bridge.files = files::Files::new(files);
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
    api::Feature::StartChoices,
    api::Feature::Work,
    api::Feature::Publish,
    api::Feature::Usage,
    api::Feature::AccountDefault,
    api::Feature::Pictures,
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

/// What the daemon behind the bridge can do that an older one can't.
#[derive(Debug, Clone, Copy, Default)]
struct Daemon {
    /// It takes answers outside a conversation.
    answers_pending: bool,
    /// It searches conversations' histories and goes on with one.
    continues_saved: bool,
    /// It says how conversations that ran out of usage go on.
    limit_waits: bool,
    /// It stores files sent to it in parts.
    stages_files: bool,
    /// It says what became of a message whose answer was lost.
    tells_what_was_sent: bool,
    /// It starts an agent whose first message carries files.
    starts_attached: bool,
    /// It merges pull requests.
    merges: bool,
    /// It keeps the queue that stewarding automations work through.
    stewards: bool,
    /// It says which commands a new chat can begin with.
    offers_commands: bool,
}

impl Daemon {
    fn of(control: &ControlClient) -> Self {
        Self {
            answers_pending: control.answers_pending(),
            continues_saved: control.continues_saved_conversations(),
            limit_waits: control.tells_limit_waits(),
            stages_files: control.stages_files(),
            tells_what_was_sent: control.tells_what_was_sent(),
            starts_attached: control.starts_attached(),
            merges: control.supports(PullRequestMerge),
            stewards: control.supports(StewardQueue),
            offers_commands: control.supports(DeviceDraftCommands),
        }
    }
}

/// The welcome, offering [`api::Feature::PushWake`] only with this
/// computer's VAPID key to name, without which a phone couldn't subscribe,
/// and [`api::Feature::AnswerUnwatched`], [`api::Feature::History`],
/// [`api::Feature::LimitWaits`], [`api::Feature::AttachFiles`],
/// [`api::Feature::ResumeUploads`], [`api::Feature::MessageKeys`],
/// [`api::Feature::StartAttachments`], [`api::Feature::Merge`],
/// [`api::Feature::Steward`] and [`api::Feature::StartCommands`] only when the
/// daemon serves them. What `scope` doesn't allow is withheld, unless the
/// daemon couldn't do it anyway.
fn welcome(
    api_version: u32,
    scope: Scope,
    push: Option<api::PushKey>,
    daemon: Daemon,
) -> api::Welcome {
    let mut withheld = scope.withheld();
    let mut features = FEATURES.to_vec();
    if daemon.merges {
        features.push(api::Feature::Merge);
    } else {
        withheld.retain(|feature| *feature != api::Feature::Merge);
    }
    features.retain(|feature| !withheld.contains(feature));
    if daemon.answers_pending {
        features.push(api::Feature::AnswerUnwatched);
    }
    if daemon.continues_saved {
        features.push(api::Feature::History);
    }
    if daemon.limit_waits {
        features.push(api::Feature::LimitWaits);
    }
    if daemon.stages_files {
        features.push(api::Feature::AttachFiles);
        features.push(api::Feature::ResumeUploads);
    }
    if daemon.tells_what_was_sent {
        features.push(api::Feature::MessageKeys);
    }
    if daemon.starts_attached && daemon.stages_files && scope.start_work {
        features.push(api::Feature::StartAttachments);
    }
    if daemon.stewards && scope.start_work {
        features.push(api::Feature::Steward);
    }
    if daemon.offers_commands && scope.start_work {
        features.push(api::Feature::StartCommands);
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
        service: None,
        now: chat::now_ms(),
        computers: Vec::new(),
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
    Line(Box<api::ServerLine>),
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

#[cfg(test)]
impl Lines {
    /// Takes the next line as a phone that keeps up does. One only taken from
    /// `outgoing` still counts as unwritten, and holds publications back.
    fn next(&self, within: std::time::Duration) -> Result<Outgoing, mpsc::RecvTimeoutError> {
        let line = self.outgoing.recv_timeout(within)?;
        if !matches!(line, Outgoing::Exit) {
            self.backlog.written();
        }
        Ok(line)
    }
}

/// Write each line to the phone in order until an exit, the phone going
/// away, or every sender being gone.
fn write_lines(lines: Lines, mut output: impl Write) {
    for outgoing in lines.outgoing {
        let line = match outgoing {
            Outgoing::Line(line) => *line,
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
        lines.backlog.written();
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

impl Backlog {
    /// A line left for the phone.
    fn written(&self) {
        *self.count.lock().unwrap() -= 1;
        self.room.notify_all();
    }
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
            Outgoing::Line(Box::new(line)),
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
            self.enqueue(&mut count, Outgoing::Line(Box::new(line)));
        }
    }

    fn close_while_watched(&self, active: &AtomicBool, message: String) {
        let mut count = self.backlog.count.lock().unwrap();
        if active.load(Ordering::Relaxed) {
            self.enqueue(
                &mut count,
                Outgoing::Line(Box::new(api::ServerLine::Event(api::Event::Closing {
                    message,
                }))),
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

    /// Answers the request `id` with what became of it.
    fn answer(&self, id: u64, done: Result<api::Reply, api::Error>) {
        match done {
            Ok(reply) => self.send(api::ServerLine::Ok { id, reply }),
            Err(error) => self.error(Some(id), error),
        }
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

/// The searches of the computer's histories. The phone asks again as the
/// person types, so one runs at a time, and of those that wait for it only the
/// newest is ever run.
#[derive(Default)]
struct Searches {
    running: bool,
    next: Option<(u64, work::Request)>,
}

struct Bridge {
    socket: PathBuf,
    control: ControlClient,
    sessions: Option<overview::Watch>,
    notifications: Option<overview::Watch>,
    board: Option<overview::Watch>,
    conversations: Conversations,
    /// Where the phone is in those it followed last.
    places: own_window::Places,
    next_watch: u64,
    upload_slot: Arc<()>,
    /// The files staged for a message.
    files: files::Files,
    /// Held while an unwatched answer is being given.
    answer_slot: Arc<()>,
    /// What the phone's pairing allows.
    scope: Scope,
    /// Held while work the phone asked to start is being started.
    work_slot: Arc<()>,
    /// Held while a saved conversation is being gone on with, apart from
    /// [`Self::work_slot`]: finding it and seeing it start can take over a
    /// minute, and nothing else has to wait for that.
    resume_slot: Arc<()>,
    /// Held by each read of what can start, apart from [`Self::work_slot`]:
    /// the phone asks again as the person changes checkout, without waiting
    /// for the read it no longer needs.
    options_slots: Arc<()>,
    /// [`Self::options_slots`] for the reads that wait for provider CLIs.
    fresh_slots: Arc<()>,
    /// Held by each read of the commands a new chat can begin with.
    commands_slots: Arc<()>,
    /// Held by each read of a branch or pull request.
    board_slots: Arc<()>,
    /// Held by a commit, a push or a new pull request: one at a time, so that
    /// none is judged against what another is changing.
    publish_slot: Arc<()>,
    /// One clone per request of the steward queue, which a page asks beside
    /// its board reads.
    steward_slots: Arc<()>,
    /// Held by each read of accounts, or of how a conversation goes on.
    usage_slots: Arc<()>,
    /// Held while a conversation is told how to go on.
    limit_slot: Arc<()>,
    /// Held by each question after a message whose answer was lost.
    outcome_slots: Arc<()>,
    searches: Arc<Mutex<Searches>>,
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

/// The daemon the phone was welcomed to, for work away from the bridge on a
/// connection of its own.
struct Welcomed {
    socket: PathBuf,
    proof: HostSessionProof,
}

impl Welcomed {
    fn connect(&self) -> Result<ControlClient, api::Error> {
        let control = ControlClient::connect(&self.socket).map_err(not_given)?;
        if control.proof() != &self.proof {
            return Err(work::error(
                api::ErrorCode::Unavailable,
                "The computer's cagents background service was replaced.",
            ));
        }
        Ok(control)
    }
}

/// Carries out `request` on `control`, a connection to the daemon at `socket`.
fn carry_out(
    request: work::Request,
    control: &mut ControlClient,
    socket: &Path,
    settings: &work::LoadSettings,
) -> Result<api::Reply, api::Error> {
    let _change = request
        .takes_turns()
        .then(|| work::ChangeLock::take(socket))
        .transpose()?;
    Ok(request.run(control, &settings()?)?.reply())
}

impl Bridge {
    fn new(
        socket: PathBuf,
        scope: Scope,
        control: ControlClient,
        outbox: Outbox,
        push: Option<push::Offer>,
    ) -> Self {
        Self {
            socket,
            scope,
            control,
            sessions: None,
            notifications: None,
            board: None,
            conversations: Arc::default(),
            places: own_window::Places::default(),
            next_watch: 0,
            upload_slot: Arc::new(()),
            files: files::Files::default(),
            answer_slot: Arc::new(()),
            work_slot: Arc::new(()),
            resume_slot: Arc::new(()),
            options_slots: Arc::new(()),
            fresh_slots: Arc::new(()),
            commands_slots: Arc::new(()),
            board_slots: Arc::new(()),
            publish_slot: Arc::new(()),
            steward_slots: Arc::new(()),
            usage_slots: Arc::new(()),
            limit_slot: Arc::new(()),
            outcome_slots: Arc::new(()),
            searches: Arc::default(),
            settings: work::installation_settings(),
            detail: Arc::new(details::Shared::new(scope.start_work)),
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
                    overview::Overview::sessions(),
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
                    overview::Overview::notifications(),
                    id,
                    &self.outbox,
                )?);
                Ok(Answered::Later)
            }
            api::Call::UnwatchNotifications {} => {
                drop(self.notifications.take());
                Ok(Answered::Now)
            }
            api::Call::WatchWork {} => {
                drop(self.board.take());
                self.board = Some(overview::Watch::start(
                    &self.socket,
                    self.control.proof(),
                    board::Topic::default(),
                    id,
                    &self.outbox,
                )?);
                Ok(Answered::Later)
            }
            api::Call::UnwatchWork {} => {
                drop(self.board.take());
                Ok(Answered::Now)
            }
            call @ (api::Call::ReadPullRequest { .. }
            | api::Call::ReadWorkChanges { .. }
            | api::Call::ReadWorkFile { .. }) => {
                let request = board::Read::of(call)
                    .expect("a read of work")
                    .map_err(Failure::Refused)?;
                self.apart(
                    id,
                    "mobile-board",
                    Slot::take(
                        &self.board_slots,
                        MAX_BOARD_READS,
                        "The computer is still reading other work; try again shortly.",
                    )?,
                    move |control, _| request.run(control),
                )
            }
            call @ (api::Call::ReadWorkNext { .. }
            | api::Call::CommitWork { .. }
            | api::Call::PushWork { .. }
            | api::Call::OpenPullRequest { .. }) => {
                let request = publish::Request::of(call).expect("a step of work");
                let slot = if request.changes() {
                    Slot::take(
                        &self.publish_slot,
                        1,
                        "The computer is still committing or pushing other work; try again \
                         shortly.",
                    )
                } else {
                    Slot::take(
                        &self.board_slots,
                        MAX_BOARD_READS,
                        "The computer is still reading other work; try again shortly.",
                    )
                }?;
                let daemon = self.welcomed();
                self.apart(id, "mobile-publish", slot, move |control, _| {
                    let opens = request.opens_pull_request();
                    let done = request.run(control)?;
                    if opens {
                        // The daemon sees commits and pushes by itself, but
                        // asks GitHub only now and then.
                        thread::spawn(move || {
                            if let Ok(mut control) = daemon.connect() {
                                board::refresh(&mut control);
                            }
                        });
                    }
                    Ok(done)
                })
            }
            call @ (api::Call::AskMerge { .. } | api::Call::MergePullRequest { .. }) => {
                let request = merge::Request::of(call).expect("a merge");
                let slot = if request.merges() {
                    Slot::take(
                        &self.publish_slot,
                        1,
                        "The computer is still merging or pushing other work; try again \
                         shortly.",
                    )
                } else {
                    Slot::take(
                        &self.board_slots,
                        MAX_BOARD_READS,
                        "The computer is still reading other work; try again shortly.",
                    )
                }?;
                self.apart(id, "mobile-merge", slot, move |control, _| {
                    request.run(control)
                })
            }
            call @ (api::Call::ReadStewarding { .. }
            | api::Call::StewardWork { .. }
            | api::Call::UnstewardWork { .. }) => {
                let request = steward::Request::of(call).expect("a queue request");
                let slot = Slot::take(
                    &self.steward_slots,
                    MAX_BOARD_READS,
                    "The computer is still reading other work; try again shortly.",
                )?;
                self.apart(id, "mobile-steward", slot, move |control, _| {
                    request.run(control)
                })
            }
            api::Call::AcknowledgeNotification { id: notice } => {
                let notice = uuid::Uuid::parse_str(&notice)
                    .map_err(|_| Failure::Refused(not_found("No such notice.")))?;
                self.control
                    .acknowledge_notification(notice)
                    .map_err(daemon_lost)?;
                Ok(Answered::Now)
            }
            api::Call::WatchConversation { session, returning } => {
                let session = parse_session(&session)?;
                self.watch_conversation(id, session, returning)?;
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
            api::Call::RefreshReadCheckpoint { session } => self.to_conversation(
                &session,
                conversation::Command::RefreshReadCheckpoint { id },
            ),
            api::Call::ReadConversation {
                session,
                checkpoint,
            } => {
                let checkpoint = uuid::Uuid::parse_str(&checkpoint)
                    .map_err(|_| Failure::Refused(bad_request("Invalid chat read checkpoint.")))?;
                self.to_conversation(&session, conversation::Command::Read { id, checkpoint })
            }
            api::Call::LoadEarlier { session } => {
                self.command(id, &session, chat::Command::LoadEarlier)
            }
            api::Call::ShowLatest { session, following } => self.to_conversation(
                &session,
                conversation::Command::Latest {
                    id,
                    following: following.unwrap_or(false),
                },
            ),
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
                picture,
                cursor,
            } => self.read_detail(
                id,
                &session,
                details::Request::Image {
                    item,
                    picture,
                    cursor,
                },
            ),
            api::Call::SendImage {
                session,
                text,
                name,
                png_base64,
                mode,
                key,
            } => self.send_attached(
                id,
                session,
                text,
                vec![api::ImageUpload { name, png_base64 }],
                files::Taken::default(),
                mode,
                key,
            ),
            api::Call::SendImages {
                session,
                text,
                images,
                mode,
                key,
            } => self.send_attached(
                id,
                session,
                text,
                images,
                files::Taken::default(),
                mode,
                key,
            ),
            api::Call::StageFile(part) => {
                let daemon = self.welcomed();
                self.files
                    .stage(id, part, daemon, &self.outbox)
                    .map_err(Failure::Refused)?;
                Ok(Answered::Later)
            }
            api::Call::ResumeFile(file) => {
                let daemon = self.welcomed();
                self.files
                    .resume(id, file, daemon, &self.outbox)
                    .map_err(Failure::Refused)?;
                Ok(Answered::Later)
            }
            api::Call::DiscardFiles { uploads } => {
                self.files.discard(&uploads).map_err(Failure::Refused)?;
                Ok(Answered::Now)
            }
            api::Call::SendFiles {
                session,
                text,
                images,
                files,
                mode,
                key,
            } => {
                let files = self.files.take(&files).map_err(Failure::Refused)?;
                self.send_attached(id, session, text, images, files, mode, key)
            }
            api::Call::MessageOutcome { key, service } => {
                let question = sent::question(&key, &service).map_err(Failure::Refused)?;
                let slot = Slot::take(
                    &self.outcome_slots,
                    MAX_OUTCOME_READS,
                    "The computer is still finding out about other messages; try again shortly.",
                )?;
                self.apart(id, "mobile-outcome", slot, move |control, _| {
                    sent::ask(control, question)
                })
            }
            api::Call::Send {
                session,
                text,
                mode,
                key,
            } => {
                if text.trim().is_empty() {
                    return Err(Failure::Refused(bad_request("The message is empty.")));
                }
                let command = chat::Command::Prompt {
                    text,
                    attachments: Vec::new(),
                    mode: prompt_mode(mode)?,
                };
                let key = sent::key(key.as_deref()).map_err(Failure::Refused)?;
                self.to_conversation(&session, conversation::Command::Chat { id, command, key })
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
            | api::Call::WorkCommands { .. }
            | api::Call::CreateWorktree { .. }
            | api::Call::CreateChannel { .. }
            | api::Call::StartSession { .. }
            | api::Call::StartAttached(_)
            | api::Call::ReopenConversation { .. }
            | api::Call::ResumeConversation { .. }
            | api::Call::SearchHistory { .. }) => {
                let mut request = work::Request::of(call)
                    .expect("a call about work to start or go on with")
                    .map_err(Failure::Refused)?;
                request.take_files(&self.files);
                if matches!(request, work::Request::SearchHistory(_)) {
                    self.search(id, request)
                } else {
                    self.start_work(id, request)
                }
            }
            api::Call::ReadAccounts {} => {
                self.apart(id, "mobile-usage", self.usage_slot()?, |control, _| {
                    usage::read(control)
                })
            }
            api::Call::SetDefaultAccount {
                provider,
                account,
                login,
                revision,
            } => {
                let choice =
                    usage::DefaultChoice::of(&provider, account.as_deref(), login, revision)
                        .map_err(Failure::Refused)?;
                self.apart(id, "mobile-usage", self.usage_slot()?, move |control, _| {
                    usage::set_default(control, choice)
                })
            }
            api::Call::ReadLimitWait { session } => {
                let session = parse_session(&session)?;
                let named = self.scope.start_work;
                self.apart(id, "mobile-usage", self.usage_slot()?, move |control, _| {
                    usage::read_wait(control, session, named)
                })
            }
            api::Call::ChangeLimitWait { session, change } => {
                let session = parse_session(&session)?;
                let change = usage::change(change).map_err(Failure::Refused)?;
                let slot = Slot::take(
                    &self.limit_slot,
                    1,
                    "Another chat is still being asked to go on; try again shortly.",
                )?;
                self.apart(id, "mobile-limit", slot, move |control, _| {
                    usage::change_wait(control, session, change)
                })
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

    fn watch_conversation(
        &mut self,
        id: u64,
        session: TerminalId,
        returning: Option<bool>,
    ) -> Result<(), Failure> {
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
            conversation::Start {
                place: self.places.of(session),
                returning,
                starts_work: self.scope.start_work,
            },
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
                message: format!("Could not follow the chat: {error}"),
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

    /// Send `command` to a watched conversation; its watch answers.
    fn command(&self, id: u64, session: &str, command: chat::Command) -> Result<Answered, Failure> {
        let key = None;
        self.to_conversation(session, conversation::Command::Chat { id, command, key })
    }

    /// Send a message with `images`, which are stored first, and `files` to a
    /// watched conversation, which answers; see [`details::upload`].
    #[allow(clippy::too_many_arguments)]
    fn send_attached(
        &self,
        id: u64,
        session: String,
        text: String,
        images: Vec<api::ImageUpload>,
        files: files::Taken,
        mode: api::SendMode,
        key: Option<String>,
    ) -> Result<Answered, Failure> {
        let key = sent::key(key.as_deref()).map_err(Failure::Refused)?;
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
                message: "Another photo or file is still sending.".into(),
            }));
        }
        self.to_conversation(
            &session,
            conversation::Command::AttachedPrompt {
                id,
                text,
                images,
                files,
                mode,
                key,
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

    /// Sends an unwatched answer, and answers the phone once the session has
    /// taken it. One is sent at a time.
    fn answer_unwatched(
        &self,
        id: u64,
        session: TerminalId,
        token: String,
        action: String,
        answers: Vec<chat::Answer>,
        expires_at_ms: u64,
    ) -> Result<Answered, Failure> {
        let slot = Slot::take(&self.answer_slot, 1, "Another answer is still being given.")?;
        self.apart(id, "mobile-answer", slot, move |control, _| {
            control
                .answer_pending(session, token, action, answers, expires_at_ms)
                .map_err(unconfirmed_answer)?;
            Ok(api::Reply::default())
        })
    }

    /// Carries out a start-work request. Changes go one at a time, which
    /// keeps a retry from racing the request it repeats; going on with a
    /// saved conversation, one at a time beside those; and reads of what can
    /// start, a few at a time beside them all.
    fn start_work(&self, id: u64, request: work::Request) -> Result<Answered, Failure> {
        let slot = if request.goes_on() {
            Slot::take(
                &self.resume_slot,
                1,
                "Another chat is still being resumed; try again shortly.",
            )
        } else if request.changes() {
            Slot::take(
                &self.work_slot,
                1,
                "Something else is still being started; try again shortly.",
            )
        } else if request.waits_for_providers() {
            Slot::take(
                &self.fresh_slots,
                MAX_FRESH_READS,
                "The computer is still reading the current models; try again shortly.",
            )
        } else if request.reads_commands() {
            Slot::take(
                &self.commands_slots,
                MAX_COMMANDS_READS,
                "The computer is still reading the commands; try again shortly.",
            )
        } else {
            Slot::take(
                &self.options_slots,
                MAX_OPTIONS_READS,
                "The computer is still finding what can start; try again shortly.",
            )
        }?;
        let settings = self.settings.clone();
        self.apart(id, "mobile-work", slot, move |control, socket| {
            carry_out(request, control, socket, &settings)
        })
    }

    /// Carries out request `id` on its own thread and daemon connection, so
    /// that however long the daemon takes over it, such as to create a
    /// worktree, it holds up nothing else the phone asks. The phone is
    /// answered when it is done.
    fn apart(
        &self,
        id: u64,
        name: &str,
        slot: Slot,
        work: impl FnOnce(&mut ControlClient, &Path) -> Result<api::Reply, api::Error> + Send + 'static,
    ) -> Result<Answered, Failure> {
        let daemon = self.welcomed();
        let outbox = self.outbox.clone();
        thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let done = daemon
                    .connect()
                    .and_then(|mut control| work(&mut control, &daemon.socket));
                // Free before the phone hears, so that it can ask again as
                // soon as it does.
                drop(slot);
                outbox.answer(id, done);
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

    fn usage_slot(&self) -> Result<Slot, Failure> {
        Slot::take(
            &self.usage_slots,
            MAX_USAGE_READS,
            "The computer is still reading its accounts; try again shortly.",
        )
    }

    /// Searches the histories on a connection of its own, after the search
    /// under way and instead of one that still waits for it.
    fn search(&self, id: u64, request: work::Request) -> Result<Answered, Failure> {
        let mut searches = self.searches.lock().unwrap();
        if searches.running {
            if let Some((replaced, _)) = searches.next.replace((id, request)) {
                let error = work::error(
                    api::ErrorCode::Unavailable,
                    "A newer search replaced this one.",
                );
                self.outbox.error(Some(replaced), error);
            }
            return Ok(Answered::Later);
        }
        let daemon = self.welcomed();
        let settings = self.settings.clone();
        let outbox = self.outbox.clone();
        let shared = self.searches.clone();
        thread::Builder::new()
            .name("mobile-search".into())
            .spawn(move || {
                let mut next = Some((id, request));
                while let Some((id, request)) = next {
                    let found = daemon.connect().and_then(|mut control| {
                        carry_out(request, &mut control, &daemon.socket, &settings)
                    });
                    outbox.answer(id, found);
                    let mut searches = shared.lock().unwrap();
                    next = searches.next.take();
                    searches.running = next.is_some();
                }
            })
            .map_err(|error| {
                Failure::Refused(work::error(
                    api::ErrorCode::Unavailable,
                    &format!("Could not search: {error}"),
                ))
            })?;
        searches.running = true;
        Ok(Answered::Later)
    }

    fn welcomed(&self) -> Welcomed {
        Welcomed {
            socket: self.socket.clone(),
            proof: self.control.proof().clone(),
        }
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
                message: "Open the chat before acting on it.".into(),
            }));
        };
        if !watch.send(command) {
            return Err(Failure::Refused(api::Error {
                open_url: None,
                code: api::ErrorCode::NotWatching,
                message: "The chat is no longer followed; open it again.".into(),
            }));
        }
        Ok(Answered::Later)
    }
}

/// One of the few requests of a kind that a phone may have under way at once,
/// until it is dropped.
struct Slot {
    _held: Arc<()>,
}

impl Slot {
    /// One of `slots`, refused as `busy` while `limit` are taken. Each one
    /// taken holds a clone beside the bridge's own.
    fn take(slots: &Arc<()>, limit: usize, busy: &str) -> Result<Self, Failure> {
        if Arc::strong_count(slots) > limit {
            return Err(Failure::Refused(api::Error {
                open_url: None,
                code: api::ErrorCode::Unavailable,
                message: busy.into(),
            }));
        }
        Ok(Self {
            _held: slots.clone(),
        })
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
        message: format!("Couldn't reach the computer's cagents background service: {error}"),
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
                "The computer's cagents background service didn't say whether the chat took the answer: {error}"
            ),
        },
    }
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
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
            "Lost the connection to the computer's cagents background service: {error}"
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
        .map_err(|_| Failure::Refused(not_found("No such chat or terminal.")))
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
