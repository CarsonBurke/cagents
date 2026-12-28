//! What each agent's CDP connection sees of the windows' browsers, and how
//! its messages reach them.
//!
//! A window's browser serves one DevTools connection, the relay, which every
//! agent shares. Each agent instead sees a browser of its own: a browser
//! session whose targets are only the pages it controls now, with their
//! frames and workers, and the sessions it attached to them. Its root
//! commands are answered here; what reaches the browser is an attach to one
//! of its pages, a detach of one of its sessions, and the commands it sends
//! on its sessions, each checked by [`super::policy`].
//!
//! Visibility is default-deny. A page is visible when the window named it
//! as an agent pane's, the model lists that pane under the agent's control,
//! and the connection's lineage controls the pane's lineage. Any other
//! target, a frame or a worker, is visible only when its browser context is
//! one whose every page is visible, so nothing of the person's panes, or of
//! a pane the person took over, is ever reported. When a page stops being
//! visible, as when the person takes it over, the agent's sessions on it are
//! detached and answer that the person took it over.
//!
//! Downloads are the agent's like the rest of its pages. The window saves
//! them in the person's Downloads folder; the hub hears every download's
//! progress on the relay's root and passes it to the connections that see
//! the page it began in and asked for it. An agent's own download setting,
//! which Chromium would apply to the person's profile, is sent as its
//! pages' setting instead.
//!
//! Nothing does I/O under the hub's lock: the relays' and agents' links are
//! queues their threads drain, opening or closing a pane is [`Work`] the caller
//! runs once the lock is released, and [`path_fault`] looks at the paths a
//! command names before it is taken.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{SyncSender, TrySendError},
    },
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};

use super::{endpoint::Grant, policy};
use crate::{
    agent_execution::Lineage,
    browser_agent::{
        BrowserAgent, BrowserControl,
        devtools::{self, Notice, Report},
    },
    model::{BrowserId, TerminalId},
};

pub(super) type RelayId = u64;
pub(super) type ClientKey = u64;

/// What an agent's session answers once the person took its page over.
pub(super) const TAKEN_OVER: &str =
    "Session with given id not found: the person took over this page";
/// What it answers once the page stopped being its for another reason: its
/// session ended, or the pane closed.
const NO_LONGER_YOURS: &str = "Session with given id not found: this page is no longer yours";
const NO_SESSION: &str = "Session with given id not found.";
/// Why a connection closes when its lineage's last session ended.
pub(super) const SESSION_ENDED: &str = "The agent session this endpoint was minted for ended";
/// Why a connection closes when its session may no longer drive browsers:
/// it runs in a sandbox now, or one can't be ruled out.
pub(super) const NOW_SANDBOXED: &str =
    "This agent may run in a sandbox now, so it can no longer drive browser panes";
const NO_TARGET: &str = "No target with given id found";
/// Why a command was not sent to the browser.
const BUSY: &str = "The browser is not keeping up";
const TOO_LARGE: &str = "This command is too large to send to the browser";

/// The target id of each agent's virtual browser.
const BROWSER_TARGET: &str = "cagents-browser";

/// Connections one lineage may hold at once.
const CONNECTIONS_PER_LINEAGE: usize = 8;

/// Requests one lineage may have in flight to the browser, across its
/// connections; the person's connections share another such allowance.
const CALLS_PER_LINEAGE: usize = 1024;
/// Sessions one lineage may attach, across its connections, counting
/// attaches under way. Each is a detach the hub sends when the connection
/// closes or the person takes the page, so this keeps a few lineages'
/// detaches well within the hub's share of the relay.
const SESSIONS_PER_LINEAGE: usize = 128;
/// Messages that may wait for a window to read them before its relay is
/// ended as stuck.
pub(super) const RELAY_QUEUE: usize = 4096;
/// Agents' messages that may wait for a window to read them. The rest of
/// [`RELAY_QUEUE`] is the hub's own, for the detaches that keep the
/// browser's sessions in step with the hub, so agents filling theirs are
/// refused rather than ending the relay for everyone.
const RELAY_AGENT_MESSAGES: usize = RELAY_QUEUE - 1024;
/// Panes one connection may be opening or closing at once.
const OPERATIONS_PER_CLIENT: usize = 4;
/// Sessions an agent's detached sessions are remembered for, per connection.
const TOMBSTONES: usize = 256;
/// Root attach events kept while their attach's answer is awaited.
const UNCLAIMED: usize = 64;
/// Downloads whose page is remembered, so their progress reaches whoever
/// sees it.
const DOWNLOADS: usize = 256;

/// Bytes that may wait for an agent's connection to read them before it is
/// closed as too slow: room for many screenshots.
const CLIENT_BYTES: usize = 256 << 20;
/// Bytes that may wait for a window to read them; a command beyond them is
/// refused until the window catches up.
const RELAY_BYTES: usize = 128 << 20;
/// What the hub's own messages may take beyond [`RELAY_BYTES`], as the rest
/// of [`RELAY_QUEUE`] is theirs: each is a few hundred bytes at most, and a
/// detach that isn't sent would leave an agent's session on a page the
/// person took over.
const RELAY_RESERVE: usize = 1 << 20;

/// The bytes a queue holds, taken as a message is queued and given back as
/// its reader writes it out.
#[derive(Clone, Default)]
pub(super) struct Budget(Arc<AtomicUsize>);

impl Budget {
    /// Takes `bytes`, unless the queue would then hold more than `limit`.
    fn take(&self, bytes: usize, limit: usize) -> bool {
        self.0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |held| {
                held.checked_add(bytes).filter(|total| *total <= limit)
            })
            .is_ok()
    }

    pub(super) fn give(&self, bytes: usize) {
        self.0.fetch_sub(bytes, Ordering::AcqRel);
    }
}

/// The error code CDP uses for a refused command.
const SERVER_ERROR: i64 = -32000;

/// A message for an agent's connection, or that it must close.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outgoing {
    Text(String),
    Close(String),
}

/// The hub's end of an agent's connection.
pub(super) struct ClientLink {
    pub(super) sender: SyncSender<Outgoing>,
    /// Set when the connection fell too far behind to catch up: its thread
    /// closes it.
    pub(super) overflow: Arc<AtomicBool>,
    /// Wakes the connection's thread to send what was queued.
    pub(super) wake: Box<dyn Fn() + Send>,
    /// The bytes of text queued for it.
    pub(super) queued: Budget,
}

impl ClientLink {
    fn send(&self, message: Outgoing) {
        let bytes = match &message {
            Outgoing::Text(text) => text.len(),
            Outgoing::Close(_) => 0,
        };
        if !self.queued.take(bytes, CLIENT_BYTES) {
            self.overflow.store(true, Ordering::Release);
        } else if self.sender.try_send(message).is_err() {
            self.queued.give(bytes);
            self.overflow.store(true, Ordering::Release);
        }
        (self.wake)();
    }
}

/// What the hub sends a window.
#[derive(Debug)]
pub(super) enum ToWindow {
    /// A DevTools message for its browser.
    Cdp(Vec<u8>),
    /// Write the report in [`RelayLink::report`]: whichever is latest when
    /// the writer gets to it.
    Report,
}

/// The hub's end of a window's relay.
pub(super) struct RelayLink {
    pub(super) sender: SyncSender<ToWindow>,
    /// Ends the relay's socket, so both its threads stop.
    pub(super) end: Box<dyn Fn() + Send>,
    /// The bytes queued for the window.
    pub(super) queued: Budget,
    /// The messages queued for the window, given back as its writer takes
    /// each.
    pub(super) waiting: Budget,
    /// The report the window is to be sent next, while a
    /// [`ToWindow::Report`] for it is queued. A newer one replaces it, so
    /// the queue holds one at most.
    pub(super) report: Arc<std::sync::Mutex<Option<Report>>>,
}

/// Work the caller runs outside the hub's lock, then reports with
/// [`Hub::opened`] or [`Hub::reply`].
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Work {
    /// `Target.createTarget`: opens a pane beside `session` for `lineage`.
    Open {
        client: ClientKey,
        id: i64,
        lineage: Lineage,
        session: TerminalId,
        url: url::Url,
    },
    /// `Target.closeTarget`: closes `browser` as `lineage` would, or as the
    /// person.
    Close {
        client: ClientKey,
        id: i64,
        lineage: Option<Lineage>,
        browser: BrowserId,
    },
}

impl Work {
    /// The connection that asked for it, and the id of its command.
    pub(super) fn asker(&self) -> (ClientKey, i64) {
        match self {
            Self::Open { client, id, .. } | Self::Close { client, id, .. } => (*client, *id),
        }
    }
}

#[derive(Default)]
pub(super) struct Hub {
    relays: HashMap<RelayId, Relay>,
    clients: HashMap<ClientKey, Client>,
    /// Every agent pane, and who controls it, as the model lists them.
    owners: HashMap<BrowserId, (Lineage, BrowserControl)>,
    /// The panes the person took over, each with the [`Hub::epoch`] it
    /// happened at: an owners read begun before then may predate it, so the
    /// take-over holds until a read begun after.
    taken: HashMap<BrowserId, u64>,
    epoch: u64,
    next: u64,
}

struct Relay {
    link: RelayLink,
    next_call: i64,
    calls: HashMap<i64, Call>,
    /// The calls in `calls` each connection asked for, itself or through its
    /// auto-attach.
    in_flight: HashMap<ClientKey, usize>,
    targets: HashMap<String, Target>,
    /// Which agent pane each page target is, as the window says.
    panes: HashMap<String, BrowserId>,
    sessions: HashMap<String, Session>,
    /// Root attach events whose attach has not been answered yet.
    unclaimed: VecDeque<(String, String)>,
    /// The session that set each page's emulation: Chromium shares it
    /// between a page's sessions, so only one may.
    emulation: HashMap<String, String>,
    /// Recent downloads, until they finish.
    downloads: VecDeque<Download>,
    version: Option<Value>,
    /// Its targets are reported once the sessions a previous daemon left in
    /// the browser are detached.
    ready: bool,
    /// Targets whose leftover sessions are being detached.
    cleaning: usize,
    /// Its socket ended: its targets are being taken from the connections
    /// that saw them, and the browser is sent nothing more.
    gone: bool,
    /// The window reads [`Report`]s.
    reports: bool,
    /// The panes agents are connected to, as last reported to the window.
    reported: Vec<BrowserId>,
    /// Sessions or panes changed since: the report may be out of date.
    report_stale: bool,
}

struct Target {
    info: Value,
    kind: String,
    context: Option<String>,
}

/// Which of a client's pages a change to its download settings reaches.
#[derive(Clone, Copy)]
enum Reach<'a> {
    /// The page session just attached.
    Session(&'a str),
    /// Every page in this context, or in every context.
    Context(Option<&'a str>),
}

/// A download, by its guid: the page or frame it began in, and the
/// connections told it began, once it did.
struct Download {
    guid: String,
    target: String,
    recipients: Option<Vec<ClientKey>>,
}

struct Session {
    client: ClientKey,
    target: String,
    /// The session it was attached through, for a page's frame or worker.
    parent: Option<String>,
}

enum Call {
    /// A command of a client's, answered to it under its own id.
    Client {
        client: ClientKey,
        id: i64,
        session: Option<String>,
    },
    /// An attach for a client: one it asked for, or one its auto-attach
    /// made.
    Attach {
        client: ClientKey,
        id: Option<i64>,
        target: String,
    },
    /// `Target.setDiscoverTargets` on the relay's root, when it connects.
    Discover,
    Version,
    /// A detach of a session a previous daemon left on `target`, repeated
    /// until none is left.
    Leftover {
        target: String,
    },
    /// A call made for a client, such as its download setting on a page it
    /// attached to, whose answer no one waits for.
    Quiet {
        client: ClientKey,
    },
    /// A detach whose answer no one waits for.
    Ignored,
}

impl Call {
    /// The connection the call is for, when one asked for it.
    fn asker(&self) -> Option<ClientKey> {
        match self {
            Self::Client { client, .. } | Self::Attach { client, .. } | Self::Quiet { client } => {
                Some(*client)
            }
            Self::Discover | Self::Version | Self::Leftover { .. } | Self::Ignored => None,
        }
    }
}

struct Client {
    grant: Grant,
    directory: Option<PathBuf>,
    link: ClientLink,
    /// The lineages whose panes it controls, as of the last reconcile.
    controls: HashSet<Lineage>,
    discover: bool,
    auto_attach: bool,
    /// The targets it was last told of, or could see.
    visible: HashSet<(RelayId, String)>,
    tombstones: VecDeque<(String, &'static str)>,
    operations: usize,
    /// It was told to close, and its thread has yet to remove it.
    closing: bool,
    /// Where it asked `Browser.download*` events be sent: its browser
    /// session, `None`, or one of its page sessions.
    download_events: HashSet<Option<String>>,
    /// The `Page.setDownloadBehavior` it set from its browser session for
    /// the pages of each context it named, or of every one, `None`, which
    /// each page it attaches to is given: Chromium keeps a page session's
    /// setting only while that session lasts.
    downloads: HashMap<Option<String>, Value>,
}

/// A message from an agent.
#[derive(Deserialize)]
struct Command<'a> {
    id: i64,
    method: String,
    #[serde(default, borrow)]
    params: Option<&'a RawValue>,
    #[serde(default, rename = "sessionId")]
    session: Option<String>,
    /// What [`path_fault`] said of it.
    #[serde(skip)]
    path_fault: Option<String>,
}

/// What is wrong with a file or directory that an agent's message names, for
/// [`Hub::client_message`]. It asks the disk, and a mount whose server is
/// gone never answers, so it is asked before the hub is taken.
pub(super) fn path_fault(text: &str, directory: Option<&Path>) -> Option<String> {
    let command = serde_json::from_str::<Command<'_>>(text).ok()?;
    policy::named_paths(&command.method)?.fault(&strict(command.params).ok()?, directory)
}

/// A message from the browser.
#[derive(Deserialize)]
struct Incoming<'a> {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default, rename = "sessionId")]
    session: Option<String>,
    #[serde(default, borrow)]
    params: Option<&'a RawValue>,
    #[serde(default, borrow)]
    result: Option<&'a RawValue>,
    #[serde(default, borrow)]
    error: Option<&'a RawValue>,
}

#[derive(Serialize)]
struct Answer<'a> {
    id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a RawValue>,
    #[serde(rename = "sessionId", skip_serializing_if = "Option::is_none")]
    session: Option<&'a str>,
}

#[derive(Serialize)]
struct Request<'a> {
    id: i64,
    method: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<&'a RawValue>,
    #[serde(rename = "sessionId", skip_serializing_if = "Option::is_none")]
    session: Option<&'a str>,
}

fn reply(id: i64, session: Option<&str>, result: &Value) -> String {
    let mut message = json!({ "id": id, "result": result });
    if let Some(session) = session {
        message["sessionId"] = session.into();
    }
    message.to_string()
}

fn error(id: i64, session: Option<&str>, message: &str) -> String {
    let mut reply = json!({ "id": id, "error": { "code": SERVER_ERROR, "message": message } });
    if let Some(session) = session {
        reply["sessionId"] = session.into();
    }
    reply.to_string()
}

fn event(method: &str, params: Value, session: Option<&str>) -> String {
    let mut message = json!({ "method": method, "params": params });
    if let Some(session) = session {
        message["sessionId"] = session.into();
    }
    message.to_string()
}

/// `params` parsed, or an empty object.
fn parsed(params: Option<&RawValue>) -> Value {
    params
        .and_then(|params| serde_json::from_str(params.get()).ok())
        .unwrap_or_else(|| json!({}))
}

/// An agent's `params`, which must be an object if present. Commands whose
/// params don't parse are refused rather than read as empty, so the browser
/// is never sent parameters other than those the hub checked.
fn strict(params: Option<&RawValue>) -> Result<Value, String> {
    let Some(params) = params else {
        return Ok(json!({}));
    };
    match serde_json::from_str::<Value>(params.get()) {
        Ok(value @ Value::Object(_)) => Ok(value),
        Ok(_) => Err("params must be an object".into()),
        Err(error) => Err(format!("params could not be read: {error}")),
    }
}

fn string<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params.get(key).and_then(Value::as_str)
}

impl Relay {
    fn new(link: RelayLink) -> Self {
        // Calls a previous daemon made may still be answered; numbering from
        // a random point keeps their answers from matching this one's.
        let mut seed = [0; 4];
        let _ = getrandom::fill(&mut seed);
        Self {
            link,
            next_call: FIRST_CALL + i64::from(u32::from_le_bytes(seed) % (1 << 28)),
            calls: HashMap::new(),
            in_flight: HashMap::new(),
            targets: HashMap::new(),
            panes: HashMap::new(),
            sessions: HashMap::new(),
            unclaimed: VecDeque::new(),
            emulation: HashMap::new(),
            downloads: VecDeque::new(),
            version: None,
            ready: false,
            cleaning: 0,
            gone: false,
            reports: false,
            reported: Vec::new(),
            report_stale: false,
        }
    }

    /// Sends `method` on `session`, numbered for `call`, or says why the
    /// relay can't take it.
    fn call(
        &mut self,
        call: Call,
        method: &str,
        params: Option<&RawValue>,
        session: Option<&str>,
    ) -> Result<(), &'static str> {
        if self.gone {
            return Err(BUSY);
        }
        let asker = call.asker();
        let (messages, room) = if asker.is_some() {
            (RELAY_AGENT_MESSAGES, RELAY_BYTES)
        } else {
            (RELAY_QUEUE, RELAY_BYTES + RELAY_RESERVE)
        };
        if !self.link.waiting.take(1, messages) {
            // The window stopped reading even the hub's own calls: the
            // relay ends, and its reader removes it.
            if asker.is_none() {
                (self.link.end)();
            }
            return Err(BUSY);
        }
        let id = self.next_call;
        self.next_call = if id >= LAST_CALL { FIRST_CALL } else { id + 1 };
        let message = Request {
            id,
            method,
            params,
            session,
        };
        let Ok(message) = serde_json::to_vec(&message) else {
            self.link.waiting.give(1);
            return Err(BUSY);
        };
        let bytes = message.len();
        // The hub's own session and number may take a command past what a
        // frame carries, and one the relay can't write ends it for everyone.
        if devtools::header(devtools::Kind::Cdp, bytes).is_err() {
            self.link.waiting.give(1);
            return Err(TOO_LARGE);
        }
        if !self.link.queued.take(bytes, room) {
            self.link.waiting.give(1);
            if asker.is_none() {
                (self.link.end)();
            }
            return Err(BUSY);
        }
        match self.link.sender.try_send(ToWindow::Cdp(message)) {
            Ok(()) => {
                if let Some(asker) = asker {
                    *self.in_flight.entry(asker).or_default() += 1;
                }
                self.calls.insert(id, call);
                Ok(())
            }
            Err(TrySendError::Full(_)) => {
                self.link.queued.give(bytes);
                self.link.waiting.give(1);
                (self.link.end)();
                Err(BUSY)
            }
            Err(TrySendError::Disconnected(_)) => {
                self.link.queued.give(bytes);
                self.link.waiting.give(1);
                Err(BUSY)
            }
        }
    }

    fn call_value(
        &mut self,
        call: Call,
        method: &str,
        params: Value,
        session: Option<&str>,
    ) -> bool {
        let params = serde_json::value::to_raw_value(&params).ok();
        self.call(call, method, params.as_deref(), session).is_ok()
    }

    /// Removes `session` and the sessions attached through it, answering
    /// each with its client and target.
    fn remove_session(&mut self, session: &str) -> Vec<(String, Session)> {
        let mut removed = Vec::new();
        let mut pending = vec![session.to_owned()];
        while let Some(id) = pending.pop() {
            let Some(found) = self.sessions.remove(&id) else {
                continue;
            };
            pending.extend(
                self.sessions
                    .iter()
                    .filter(|(_, child)| child.parent.as_deref() == Some(id.as_str()))
                    .map(|(child, _)| child.clone()),
            );
            self.emulation.retain(|_, owner| *owner != id);
            removed.push((id, found));
        }
        self.report_stale |= !removed.is_empty();
        // The browser may never answer what was waiting on them: their
        // answers, if any come, find no call and are dropped.
        self.forget_calls(|call| {
            matches!(call, Call::Client { session: Some(session), .. }
                if removed.iter().any(|(id, _)| id == session))
        });
        removed
    }

    /// The call answered as `id`, no longer in flight.
    fn take_call(&mut self, id: i64) -> Option<Call> {
        let call = self.calls.remove(&id)?;
        self.landed(&call);
        Some(call)
    }

    /// Stops awaiting the calls `matches` picks, whose answers no one needs.
    fn forget_calls(&mut self, matches: impl Fn(&Call) -> bool) {
        let forgotten: Vec<i64> = self
            .calls
            .iter()
            .filter(|(_, call)| matches(call))
            .map(|(id, _)| *id)
            .collect();
        for id in forgotten {
            self.take_call(id);
        }
    }

    fn landed(&mut self, call: &Call) {
        if let Some(asker) = call.asker()
            && let Some(count) = self.in_flight.get_mut(&asker)
        {
            *count -= 1;
            if *count == 0 {
                self.in_flight.remove(&asker);
            }
        }
    }
}

/// The range of call ids, within the 32 bits Chromium reads.
const FIRST_CALL: i64 = 1 << 24;
const LAST_CALL: i64 = i32::MAX as i64 - 1;

impl Hub {
    /// Adds a window's relay and asks its browser for its targets.
    pub(super) fn add_relay(&mut self, link: RelayLink) -> RelayId {
        self.next += 1;
        let id = self.next;
        let mut relay = Relay::new(link);
        // The browser's DevTools connection outlives a daemon's, and it lists
        // the targets it has only as discovery turns on: left on by the daemon
        // before this one, it would list none.
        relay.call_value(
            Call::Ignored,
            "Target.setDiscoverTargets",
            json!({ "discover": false }),
            None,
        );
        relay.call_value(
            Call::Discover,
            "Target.setDiscoverTargets",
            json!({ "discover": true }),
            None,
        );
        relay.call_value(Call::Version, "Browser.getVersion", json!({}), None);
        // Reports each download's progress, with the file it was saved to,
        // to the hub, which passes it to whoever sees the page. Without a
        // `browserContextId` this sets the person's profile, to the
        // behavior it already has.
        relay.call_value(
            Call::Ignored,
            "Browser.setDownloadBehavior",
            json!({ "behavior": "default", "eventsEnabled": true }),
            None,
        );
        self.relays.insert(id, relay);
        id
    }

    /// Forgets a relay whose socket ended: its targets and sessions with it.
    pub(super) fn remove_relay(&mut self, relay: RelayId) {
        // Its targets go from every connection that saw them, as any that
        // closed would, so a window that relays again shows them anew.
        let Some(found) = self.relays.get_mut(&relay) else {
            return;
        };
        found.gone = true;
        self.refresh();
        let Some(gone) = self.relays.remove(&relay) else {
            return;
        };
        // Sessions on targets no connection saw, such as an attach answered
        // as the page stopped being visible, end too.
        for (session, found) in gone.sessions {
            if let Some(client) = self.clients.get(&found.client) {
                client.link.send(Outgoing::Text(event(
                    "Target.detachedFromTarget",
                    json!({ "sessionId": session, "targetId": found.target }),
                    found.parent.as_deref(),
                )));
            }
        }
        for call in gone.calls.into_values() {
            let (client, id, session) = match call {
                Call::Client {
                    client,
                    id,
                    session,
                } => (client, id, session),
                Call::Attach {
                    client,
                    id: Some(id),
                    ..
                } => (client, id, None),
                _ => continue,
            };
            self.answer(client, error(id, session.as_deref(), "The browser closed"));
        }
    }

    /// Adds an agent's connection, which reaches the panes of `controls`.
    /// `None` when its lineage already holds as many connections as it may.
    pub(super) fn add_client(
        &mut self,
        grant: Grant,
        directory: Option<PathBuf>,
        controls: HashSet<Lineage>,
        link: ClientLink,
    ) -> Option<ClientKey> {
        if let Grant::Lineage { lineage, .. } = grant {
            let held = self
                .clients
                .values()
                .filter(|client| {
                    matches!(client.grant, Grant::Lineage { lineage: theirs, .. } if theirs == lineage)
                })
                .count();
            if held >= CONNECTIONS_PER_LINEAGE {
                return None;
            }
        }
        self.next += 1;
        let key = self.next;
        let mut visible = HashSet::new();
        self.clients.insert(
            key,
            Client {
                grant,
                directory,
                link,
                controls,
                discover: false,
                auto_attach: false,
                visible: HashSet::new(),
                tombstones: VecDeque::new(),
                operations: 0,
                closing: false,
                download_events: HashSet::new(),
                downloads: HashMap::new(),
            },
        );
        for (relay, target) in self.visible_targets(key) {
            visible.insert((relay, target));
        }
        if let Some(client) = self.clients.get_mut(&key) {
            client.visible = visible;
        }
        Some(key)
    }

    /// Forgets a connection that closed, detaching its sessions.
    pub(super) fn remove_client(&mut self, key: ClientKey) {
        if self.clients.remove(&key).is_none() {
            return;
        }
        for relay in self.relays.values_mut() {
            let mine: Vec<String> = relay
                .sessions
                .iter()
                .filter(|(_, session)| session.client == key && session.parent.is_none())
                .map(|(id, _)| id.clone())
                .collect();
            for session in mine {
                relay.remove_session(&session);
                relay.call_value(
                    Call::Ignored,
                    "Target.detachFromTarget",
                    json!({ "sessionId": session }),
                    None,
                );
            }
            // An attach still under way stays: its answer finds the client
            // gone and detaches the session.
            relay
                .forget_calls(|call| matches!(call, Call::Client { client, .. } if *client == key));
        }
    }

    /// The lineage each connection acts for, to reconcile.
    pub(super) fn lineages(&self) -> Vec<(ClientKey, Lineage)> {
        self.clients
            .iter()
            .filter_map(|(key, client)| match client.grant {
                Grant::Lineage { lineage, .. } => Some((*key, lineage)),
                Grant::Person => None,
            })
            .collect()
    }

    /// When an owners read begins, to give [`Hub::set_owners`].
    pub(super) fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Takes the model's agent panes as read from `read_at`, which lineages
    /// each connection controls, and the connections that must close, with
    /// why.
    pub(super) fn set_owners(
        &mut self,
        owners: &[BrowserAgent],
        controls: HashMap<ClientKey, HashSet<Lineage>>,
        ended: &[(ClientKey, &str)],
        read_at: u64,
    ) {
        self.owners = owners
            .iter()
            .map(|agent| (agent.browser, (agent.lineage, agent.control)))
            .collect();
        self.taken.retain(|_, at| *at > read_at);
        for browser in self.taken.keys() {
            if let Some((_, control)) = self.owners.get_mut(browser) {
                *control = BrowserControl::Person;
            }
        }
        for (key, controls) in controls {
            if let Some(client) = self.clients.get_mut(&key) {
                client.controls = controls;
            }
        }
        self.end(ended);
    }

    /// Closes each of `ended`'s connections, with why, hiding every page
    /// from it at once.
    pub(super) fn end(&mut self, ended: &[(ClientKey, &str)]) {
        for (key, reason) in ended {
            if let Some(client) = self.clients.get_mut(key)
                && !std::mem::replace(&mut client.closing, true)
            {
                client.controls.clear();
                client.link.send(Outgoing::Close((*reason).to_owned()));
            }
        }
        self.refresh();
    }

    /// The person took pane `browser` over: its agents' sessions end now,
    /// rather than at the next reconcile, which a quick return of the pane
    /// could otherwise leave unaware it was ever taken.
    pub(super) fn taken_over(&mut self, browser: BrowserId) {
        self.epoch += 1;
        self.taken.insert(browser, self.epoch);
        if let Some((_, control)) = self.owners.get_mut(&browser) {
            *control = BrowserControl::Person;
            self.refresh();
        }
    }

    /// Hides every pane from every connection, until the next reconcile
    /// reads who controls them.
    pub(super) fn forget_owners(&mut self) {
        self.owners.clear();
        for client in self.clients.values_mut() {
            client.controls.clear();
        }
        self.refresh();
    }

    /// The grant each connection was admitted with.
    pub(super) fn grants(&self) -> Vec<(ClientKey, Grant)> {
        self.clients
            .iter()
            .map(|(key, client)| (*key, client.grant))
            .collect()
    }

    /// Tells each window that reads reports which of its panes agents are
    /// connected to, when that changed. A person's own connection is not an
    /// agent's. A report the window's queue can't take waits for the next
    /// call.
    pub(super) fn report(&mut self) {
        for relay in self.relays.values_mut() {
            if !relay.report_stale || !relay.reports || relay.gone {
                continue;
            }
            let mut connected: Vec<BrowserId> = relay
                .sessions
                .values()
                .filter(|session| {
                    session.parent.is_none()
                        && self
                            .clients
                            .get(&session.client)
                            .is_some_and(|client| matches!(client.grant, Grant::Lineage { .. }))
                })
                .filter_map(|session| relay.panes.get(&session.target).copied())
                .collect();
            connected.sort_unstable();
            connected.dedup();
            if connected == relay.reported {
                relay.report_stale = false;
                continue;
            }
            let report = Report::Connected {
                browsers: connected.clone(),
            };
            let mut pending = relay
                .link
                .report
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Queued as one of the hub's own messages, which the window must
            // keep up with or lose its relay; one waiting is replaced.
            let queued = pending.is_some()
                || (relay.link.waiting.take(1, RELAY_QUEUE)
                    && match relay.link.sender.try_send(ToWindow::Report) {
                        Ok(()) => true,
                        Err(_) => {
                            relay.link.waiting.give(1);
                            false
                        }
                    });
            if queued {
                *pending = Some(report);
                drop(pending);
                relay.reported = connected;
                relay.report_stale = false;
            }
        }
    }

    /// A [`Notice`] from relay `relay`'s window.
    pub(super) fn notice(&mut self, relay: RelayId, notice: Notice) {
        let Some(found) = self.relays.get_mut(&relay) else {
            return;
        };
        match notice {
            Notice::Target { browser, target } => {
                found.panes.retain(|_, pane| *pane != browser);
                found.panes.insert(target, browser);
            }
            Notice::Gone { browser } => found.panes.retain(|_, pane| *pane != browser),
            Notice::Reports => found.reports = true,
        }
        found.report_stale = true;
        self.refresh();
    }

    /// The target that is pane `browser` now, when `client` may see it.
    pub(super) fn target_of(&self, client: ClientKey, browser: BrowserId) -> Option<String> {
        self.relays.iter().find_map(|(relay, found)| {
            found
                .panes
                .iter()
                .find(|(_, pane)| **pane == browser)
                .map(|(target, _)| target.clone())
                .filter(|target| self.visible(client, *relay, target))
        })
    }

    /// Answers a [`Work`] item, or anything else, to `client`.
    pub(super) fn reply(&mut self, client: ClientKey, message: String, operation: bool) {
        if operation && let Some(found) = self.clients.get_mut(&client) {
            found.operations = found.operations.saturating_sub(1);
        }
        self.answer(client, message);
    }

    pub(super) fn reply_result(client_id: i64, result: Value) -> String {
        reply(client_id, None, &result)
    }

    pub(super) fn reply_error(client_id: i64, message: &str) -> String {
        error(client_id, None, message)
    }

    fn answer(&self, client: ClientKey, message: String) {
        if let Some(found) = self.clients.get(&client) {
            found.link.send(Outgoing::Text(message));
        }
    }

    // ----- What each connection may see -----

    fn page_visible(&self, client: &Client, relay: &Relay, target: &str) -> bool {
        let Some(browser) = relay.panes.get(target) else {
            return false;
        };
        let Some((lineage, control)) = self.owners.get(browser) else {
            return false;
        };
        *control == BrowserControl::Agent
            && match client.grant {
                Grant::Person => true,
                Grant::Lineage { .. } => client.controls.contains(lineage),
            }
    }

    fn visible(&self, key: ClientKey, relay: RelayId, target: &str) -> bool {
        let (Some(client), Some(found)) = (self.clients.get(&key), self.relays.get(&relay)) else {
            return false;
        };
        if !found.ready || found.gone {
            return false;
        }
        let Some(info) = found.targets.get(target) else {
            return false;
        };
        if info.kind == "page" {
            return self.page_visible(client, found, target);
        }
        // A frame or worker shows only in a context that is all the
        // client's pages.
        let Some(context) = &info.context else {
            return false;
        };
        let mut pages = found
            .targets
            .iter()
            .filter(|(_, other)| other.kind == "page" && other.context.as_ref() == Some(context))
            .peekable();
        pages.peek().is_some() && pages.all(|(page, _)| self.page_visible(client, found, page))
    }

    fn visible_targets(&self, key: ClientKey) -> Vec<(RelayId, String)> {
        self.relays
            .iter()
            .flat_map(|(relay, found)| found.targets.keys().map(move |target| (*relay, target)))
            .filter(|(relay, target)| self.visible(key, *relay, target))
            .map(|(relay, target)| (relay, target.clone()))
            .collect()
    }

    /// Brings every connection up to date with what it may see: reports
    /// targets that appeared to those discovering them, attaches those
    /// auto-attaching, and detaches sessions on pages no longer theirs.
    fn refresh(&mut self) {
        let keys: Vec<ClientKey> = self.clients.keys().copied().collect();
        for key in keys {
            let now: HashSet<(RelayId, String)> = self.visible_targets(key).into_iter().collect();
            let Some(client) = self.clients.get_mut(&key) else {
                continue;
            };
            let before = std::mem::take(&mut client.visible);
            client.visible = now.clone();
            let (discover, auto_attach) = (client.discover, client.auto_attach);
            for (relay, target) in before.difference(&now) {
                self.hide(key, *relay, target, discover);
            }
            for (relay, target) in now.difference(&before) {
                self.show(key, *relay, target, discover, auto_attach);
            }
        }
    }

    fn show(&mut self, key: ClientKey, relay: RelayId, target: &str, discover: bool, attach: bool) {
        let Some(found) = self.relays.get_mut(&relay) else {
            return;
        };
        let Some(info) = found.targets.get(target) else {
            return;
        };
        if discover && let Some(client) = self.clients.get(&key) {
            client.link.send(Outgoing::Text(event(
                "Target.targetCreated",
                json!({ "targetInfo": info.info }),
                None,
            )));
        }
        if attach && info.kind == "page" {
            found.call_value(
                Call::Attach {
                    client: key,
                    id: None,
                    target: target.to_owned(),
                },
                "Target.attachToTarget",
                json!({ "targetId": target, "flatten": true }),
                None,
            );
        }
    }

    fn hide(&mut self, key: ClientKey, relay: RelayId, target: &str, discover: bool) {
        let owners = &self.owners;
        let Some(found) = self.relays.get_mut(&relay) else {
            return;
        };
        let exists = found.targets.contains_key(target) && !found.gone;
        // A frame or dedicated worker is one page's alone. One the client
        // attached through that page's auto-attach goes only with the page:
        // another page in its context, still opening or taken over, hides it
        // from discovery but leaves the page's own sessions be. A service or
        // shared worker serves the whole context, so it goes when any page
        // there stops being the client's.
        let follows_page = exists
            && found
                .targets
                .get(target)
                .is_some_and(|info| matches!(info.kind.as_str(), "iframe" | "worker"));
        let reason = match found.panes.get(target).and_then(|pane| owners.get(pane)) {
            Some((_, BrowserControl::Person)) => TAKEN_OVER,
            _ => NO_LONGER_YOURS,
        };
        let mine: Vec<String> = found
            .sessions
            .iter()
            .filter(|(_, session)| {
                session.client == key
                    && session.target == target
                    && !(follows_page && session.parent.is_some())
            })
            .map(|(id, _)| id.clone())
            .collect();
        let mut detached = Vec::new();
        for session in mine {
            let removed = found.remove_session(&session);
            if removed.is_empty() {
                continue;
            }
            if exists {
                found.call_value(
                    Call::Ignored,
                    "Target.detachFromTarget",
                    json!({ "sessionId": session }),
                    None,
                );
            }
            detached.extend(removed);
        }
        let Some(client) = self.clients.get_mut(&key) else {
            return;
        };
        for (session, found) in detached {
            client.link.send(Outgoing::Text(event(
                "Target.detachedFromTarget",
                json!({ "sessionId": session, "targetId": found.target }),
                found.parent.as_deref(),
            )));
            if exists {
                client.tombstones.push_back((session, reason));
                if client.tombstones.len() > TOMBSTONES {
                    client.tombstones.pop_front();
                }
            }
        }
        if discover {
            client.link.send(Outgoing::Text(event(
                "Target.targetDestroyed",
                json!({ "targetId": target }),
                None,
            )));
        }
    }

    // ----- Messages from the browser -----

    /// A message relay `relay`'s browser sent.
    pub(super) fn relay_message(&mut self, relay: RelayId, message: &[u8]) {
        let Ok(text) = std::str::from_utf8(message) else {
            return;
        };
        let Ok(incoming) = serde_json::from_str::<Incoming<'_>>(text) else {
            tracing::debug!("ignored a DevTools message that isn't JSON");
            return;
        };
        match (incoming.id, incoming.method.as_deref()) {
            (Some(id), _) => self.relay_answer(relay, id, &incoming),
            (None, Some(method)) => match incoming.session.as_deref() {
                None => self.root_event(relay, method, incoming.params, text),
                Some(session) => self.session_event(relay, session, method, incoming.params, text),
            },
            (None, None) => {}
        }
    }

    fn relay_answer(&mut self, relay: RelayId, id: i64, incoming: &Incoming<'_>) {
        let Some(found) = self.relays.get_mut(&relay) else {
            return;
        };
        let Some(call) = found.take_call(id) else {
            return;
        };
        match call {
            Call::Client {
                client,
                id,
                session,
            } => {
                let answer = Answer {
                    id,
                    result: incoming.result,
                    error: incoming.error,
                    session: session.as_deref(),
                };
                if let Ok(answer) = serde_json::to_string(&answer) {
                    self.answer(client, answer);
                }
            }
            Call::Attach { client, id, target } => {
                self.attached(relay, client, id, target, incoming)
            }
            Call::Discover => self.discovered(relay),
            Call::Version => {
                found.version = incoming
                    .result
                    .and_then(|result| serde_json::from_str(result.get()).ok());
            }
            Call::Leftover { target } => {
                if incoming.error.is_none() {
                    // Another may be left.
                    found.call_value(
                        Call::Leftover {
                            target: target.clone(),
                        },
                        "Target.detachFromTarget",
                        json!({ "targetId": target }),
                        None,
                    );
                } else {
                    found.cleaning = found.cleaning.saturating_sub(1);
                    if found.cleaning == 0 && !found.ready {
                        found.ready = true;
                        self.refresh();
                    }
                }
            }
            Call::Quiet { .. } | Call::Ignored => {}
        }
    }

    /// The relay's browser reported its targets: sessions a previous daemon
    /// left attached through this relay are detached before any is shown.
    fn discovered(&mut self, relay: RelayId) {
        let Some(found) = self.relays.get_mut(&relay) else {
            return;
        };
        let attached: Vec<String> = found
            .targets
            .iter()
            .filter(|(_, target)| target.info.get("attached") == Some(&Value::Bool(true)))
            .map(|(id, _)| id.clone())
            .collect();
        for target in attached {
            if found.call_value(
                Call::Leftover {
                    target: target.clone(),
                },
                "Target.detachFromTarget",
                json!({ "targetId": target }),
                None,
            ) {
                found.cleaning += 1;
            }
        }
        if found.cleaning == 0 {
            found.ready = true;
            self.refresh();
        }
    }

    fn attached(
        &mut self,
        relay: RelayId,
        client: ClientKey,
        id: Option<i64>,
        target: String,
        incoming: &Incoming<'_>,
    ) {
        let session = incoming
            .result
            .and_then(|result| serde_json::from_str::<Value>(result.get()).ok())
            .and_then(|result| string(&result, "sessionId").map(str::to_owned));
        let Some(session) = session else {
            if let (Some(id), Some(error)) = (id, incoming.error) {
                let answer = Answer {
                    id,
                    result: None,
                    error: Some(error),
                    session: None,
                };
                if let Ok(answer) = serde_json::to_string(&answer) {
                    self.answer(client, answer);
                }
            }
            return;
        };
        let still = self.clients.contains_key(&client) && self.visible(client, relay, &target);
        let Some(found) = self.relays.get_mut(&relay) else {
            return;
        };
        let event = found
            .unclaimed
            .iter()
            .position(|(id, _)| *id == session)
            .and_then(|index| found.unclaimed.remove(index))
            .map(|(_, event)| event);
        if !still {
            // The page stopped being the client's while it attached.
            found.call_value(
                Call::Ignored,
                "Target.detachFromTarget",
                json!({ "sessionId": session }),
                None,
            );
            if let Some(id) = id {
                self.answer(client, error(id, None, NO_TARGET));
            }
            return;
        }
        found.sessions.insert(
            session.clone(),
            Session {
                client,
                target,
                parent: None,
            },
        );
        found.report_stale = true;
        if let Some(event) = event {
            self.answer(client, event);
        }
        if let Some(id) = id {
            self.answer(client, reply(id, None, &json!({ "sessionId": session })));
        }
        self.set_downloads(client, Reach::Session(&session));
    }

    /// Gives `client`'s pages the download settings it made from its
    /// browser session: the page just attached, or every page in the context
    /// whose setting changed, which a page with no setting left is told too.
    /// Pages in other contexts keep what they have, including a setting one
    /// of the client's page sessions made for its own page.
    fn set_downloads(&mut self, client: ClientKey, reach: Reach<'_>) {
        let Some(settings) = self
            .clients
            .get(&client)
            .map(|found| found.downloads.clone())
        else {
            return;
        };
        for relay in self.relays.values_mut() {
            let sessions: Vec<(String, Value)> = relay
                .sessions
                .iter()
                .filter(|(_, session)| session.client == client && session.parent.is_none())
                .filter_map(|(id, session)| {
                    let context = relay
                        .targets
                        .get(&session.target)
                        .and_then(|target| target.context.clone());
                    let reached = match reach {
                        Reach::Session(only) => only == id.as_str(),
                        Reach::Context(None) => true,
                        Reach::Context(Some(changed)) => context.as_deref() == Some(changed),
                    };
                    if !reached {
                        return None;
                    }
                    let setting = settings
                        .get(&context)
                        .filter(|_| context.is_some())
                        .or_else(|| settings.get(&None))
                        .cloned();
                    match (setting, reach) {
                        (Some(setting), _) => Some((id.clone(), setting)),
                        (None, Reach::Session(_)) => None,
                        (None, Reach::Context(_)) => {
                            Some((id.clone(), json!({ "behavior": "default" })))
                        }
                    }
                })
                .collect();
            for (session, setting) in sessions {
                relay.call_value(
                    Call::Quiet { client },
                    "Page.setDownloadBehavior",
                    setting,
                    Some(&session),
                );
            }
        }
    }

    fn remember_download(relay: &mut Relay, guid: &str, target: &str) {
        if relay.downloads.iter().any(|download| download.guid == guid) {
            return;
        }
        relay.downloads.push_back(Download {
            guid: guid.to_owned(),
            target: target.to_owned(),
            recipients: None,
        });
        if relay.downloads.len() > DOWNLOADS {
            relay.downloads.pop_front();
        }
    }

    /// A root `Browser.download*` event. A download is reported to the
    /// connections that saw the page it began in, as it began, and asked
    /// for these events; its progress goes on reaching them, where they
    /// asked for it, even after the page closed or the person took it.
    fn download_event(&mut self, relay: RelayId, method: &str, params: &Value) {
        let Some(guid) = string(params, "guid") else {
            return;
        };
        let Some(found) = self.relays.get_mut(&relay) else {
            return;
        };
        let index = found
            .downloads
            .iter()
            .position(|download| download.guid == guid);
        let recipients = if method == "Browser.downloadWillBegin" {
            // A main frame's id is its page's target id; a frame's download
            // is known from its page's own event.
            let target = index
                .map(|index| found.downloads[index].target.clone())
                .or_else(|| {
                    string(params, "frameId")
                        .filter(|frame| found.targets.contains_key(*frame))
                        .map(str::to_owned)
                });
            let Some(target) = target else {
                return;
            };
            Self::remember_download(found, guid, &target);
            let recipients: Vec<ClientKey> = self
                .clients
                .iter()
                .filter(|(_, client)| !client.download_events.is_empty())
                .map(|(key, _)| *key)
                .filter(|key| self.visible(*key, relay, &target))
                .collect();
            let found = self.relays.get_mut(&relay).expect("the relay");
            if let Some(download) = found
                .downloads
                .iter_mut()
                .find(|download| download.guid == guid)
            {
                download.recipients = Some(recipients.clone());
            }
            recipients
        } else {
            let Some(index) = index else {
                return;
            };
            let recipients = found.downloads[index]
                .recipients
                .clone()
                .unwrap_or_default();
            if !matches!(string(params, "state"), Some("inProgress")) {
                found.downloads.remove(index);
            }
            recipients
        };
        let found = &self.relays[&relay];
        for key in recipients {
            let Some(client) = self.clients.get(&key) else {
                continue;
            };
            for place in &client.download_events {
                let reachable = place.as_ref().is_none_or(|session| {
                    found
                        .sessions
                        .get(session)
                        .is_some_and(|owner| owner.client == key)
                });
                if reachable {
                    client.link.send(Outgoing::Text(event(
                        method,
                        params.clone(),
                        place.as_deref(),
                    )));
                }
            }
        }
    }

    fn root_event(&mut self, relay: RelayId, method: &str, params: Option<&RawValue>, raw: &str) {
        let params = parsed(params);
        let Some(found) = self.relays.get_mut(&relay) else {
            return;
        };
        match method {
            "Target.targetCreated" | "Target.targetInfoChanged" => {
                let Some(info) = params.get("targetInfo") else {
                    return;
                };
                let Some(id) = string(info, "targetId") else {
                    return;
                };
                let target = Target {
                    kind: string(info, "type").unwrap_or_default().to_owned(),
                    context: string(info, "browserContextId").map(str::to_owned),
                    info: info.clone(),
                };
                let id = id.to_owned();
                let changed = found.targets.insert(id.clone(), target).is_some();
                self.refresh();
                if changed && method == "Target.targetInfoChanged" {
                    self.to_discoverers(relay, &id, raw, true);
                }
            }
            "Target.targetDestroyed" => {
                let Some(id) = string(&params, "targetId") else {
                    return;
                };
                found.targets.remove(id);
                found.report_stale |= found.panes.remove(id).is_some();
                found.emulation.remove(id);
                self.refresh();
            }
            "Target.targetCrashed" => {
                if let Some(id) = string(&params, "targetId") {
                    self.to_discoverers(relay, id, raw, false);
                }
            }
            "Target.attachedToTarget" => {
                let Some(session) = string(&params, "sessionId") else {
                    return;
                };
                match found.sessions.get(session) {
                    Some(claimed) => {
                        let client = claimed.client;
                        self.answer(client, raw.to_owned());
                    }
                    None => {
                        found
                            .unclaimed
                            .push_back((session.to_owned(), raw.to_owned()));
                        if found.unclaimed.len() > UNCLAIMED {
                            found.unclaimed.pop_front();
                        }
                    }
                }
            }
            "Browser.downloadWillBegin" | "Browser.downloadProgress" => {
                self.download_event(relay, method, &params);
            }
            "Target.detachedFromTarget" => {
                let Some(session) = string(&params, "sessionId") else {
                    return;
                };
                for (id, removed) in found.remove_session(session) {
                    let event = event(
                        "Target.detachedFromTarget",
                        json!({ "sessionId": id, "targetId": removed.target }),
                        removed.parent.as_deref(),
                    );
                    self.answer(removed.client, event);
                }
            }
            _ => {}
        }
    }

    /// Passes a root event about `target` to the connections discovering
    /// targets that see it, or to every one that sees it.
    fn to_discoverers(&self, relay: RelayId, target: &str, raw: &str, discovering: bool) {
        for client in self.clients.values() {
            if (!discovering || client.discover)
                && client.visible.contains(&(relay, target.to_owned()))
            {
                client.link.send(Outgoing::Text(raw.to_owned()));
            }
        }
    }

    fn session_event(
        &mut self,
        relay: RelayId,
        session: &str,
        method: &str,
        params: Option<&RawValue>,
        raw: &str,
    ) {
        let Some(found) = self.relays.get_mut(&relay) else {
            return;
        };
        let Some(owner) = found.sessions.get(session) else {
            return;
        };
        let client = owner.client;
        if method == "Page.downloadWillBegin"
            && let Some(guid) = string(&parsed(params), "guid")
        {
            let target = owner.target.clone();
            Self::remember_download(found, guid, &target);
        }
        if let Some(name) = method.strip_prefix("Target.") {
            let params = parsed(params);
            match name {
                // A frame or worker of the client's page, through its
                // auto-attach.
                "attachedToTarget" => {
                    let (Some(child), Some(target)) = (
                        string(&params, "sessionId"),
                        params
                            .pointer("/targetInfo/targetId")
                            .and_then(Value::as_str),
                    ) else {
                        return;
                    };
                    found.sessions.insert(
                        child.to_owned(),
                        Session {
                            client,
                            target: target.to_owned(),
                            parent: Some(session.to_owned()),
                        },
                    );
                }
                "detachedFromTarget" => {
                    if let Some(child) = string(&params, "sessionId") {
                        found.remove_session(child);
                    }
                }
                // Discovery on a page session is answered by the hub, and
                // reports nothing; messages to targets aren't flattened.
                _ => return,
            }
        }
        self.answer(client, raw.to_owned());
    }

    // ----- Messages from an agent -----

    /// A message agent connection `key` sent, with what [`path_fault`] says
    /// of it. Answers the work it asks for.
    pub(super) fn client_message(
        &mut self,
        key: ClientKey,
        text: &str,
        path_fault: Option<String>,
    ) -> Option<Work> {
        let mut command = match serde_json::from_str::<Command<'_>>(text) {
            Ok(command) => command,
            Err(parse) => {
                let id = serde_json::from_str::<Value>(text)
                    .ok()
                    .and_then(|value| value.get("id").and_then(Value::as_i64));
                let message = format!("Message must be a CDP command with an integer id: {parse}");
                match id {
                    Some(id) => self.answer(key, error(id, None, &message)),
                    None => self.answer(
                        key,
                        json!({ "error": { "code": -32700, "message": message } }).to_string(),
                    ),
                }
                return None;
            }
        };
        command.path_fault = path_fault;
        self.clients.get(&key)?;
        if self.lineage_calls(key) >= CALLS_PER_LINEAGE {
            let session = command.session.as_deref();
            self.answer(
                key,
                error(
                    command.id,
                    session,
                    "Too many commands are waiting for the browser",
                ),
            );
            return None;
        }
        match command.session.clone() {
            None => self.root_command(key, command),
            Some(session) => {
                self.session_command(key, &session, command);
                None
            }
        }
    }

    fn session_command(&mut self, key: ClientKey, session: &str, command: Command<'_>) {
        let Command {
            id,
            method,
            params,
            path_fault,
            ..
        } = command;
        let refuse = |hub: &Self, message: &str| hub.answer(key, error(id, Some(session), message));
        let Some(client) = self.clients.get(&key) else {
            return;
        };
        if let Some((_, reason)) = client.tombstones.iter().find(|(id, _)| id == session) {
            return refuse(self, reason);
        }
        let Some((relay, target)) = self.relays.iter().find_map(|(relay, found)| {
            found
                .sessions
                .get(session)
                .filter(|owner| owner.client == key)
                .map(|owner| (*relay, owner.target.clone()))
        }) else {
            return refuse(self, NO_SESSION);
        };
        let checked = match strict(params) {
            Ok(checked) => checked,
            Err(message) => return refuse(self, &message),
        };
        let mut rewritten = None;
        match method.as_str() {
            // A page session's discovery would report the whole browser.
            "Target.setDiscoverTargets" => {
                return self.answer(key, reply(id, Some(session), &json!({})));
            }
            "Target.getTargetInfo" => {
                if let Some(other) = string(&checked, "targetId")
                    && !self.visible(key, relay, other)
                {
                    return refuse(self, NO_TARGET);
                }
            }
            "Target.detachFromTarget" => {
                let child = string(&checked, "sessionId");
                let found = &self.relays[&relay];
                if !child.is_some_and(|child| {
                    found
                        .sessions
                        .get(child)
                        .is_some_and(|owner| owner.client == key)
                }) {
                    return refuse(self, NO_SESSION);
                }
            }
            "Target.setAutoAttach" => {
                if checked.get("autoAttach") == Some(&Value::Bool(true))
                    && checked.get("flatten") != Some(&Value::Bool(true))
                {
                    return refuse(
                        self,
                        "Only flattened sessions are served: pass flatten: true",
                    );
                }
            }
            // Chromium would apply it to the person's profile rather than
            // this page's: it is sent as the page's own setting instead.
            "Browser.setDownloadBehavior" => {
                let found = &self.relays[&relay];
                let context = found
                    .targets
                    .get(&target)
                    .and_then(|t| t.context.as_deref());
                if let Some(named) = string(&checked, "browserContextId")
                    && Some(named) != context
                {
                    return refuse(
                        self,
                        &format!("Failed to find browser context for id {named}"),
                    );
                }
                let page = match policy::download_behavior(&checked, client.directory.as_deref())
                    .and_then(|page| path_fault.map_or(Ok(page), Err))
                {
                    Ok(page) => page,
                    Err(message) => return refuse(self, &message),
                };
                let events = checked.get("eventsEnabled") == Some(&Value::Bool(true));
                let live: HashSet<String> = self
                    .relays
                    .values()
                    .flat_map(|relay| &relay.sessions)
                    .filter(|(_, owner)| owner.client == key)
                    .map(|(id, _)| id.clone())
                    .collect();
                let client = self.clients.get_mut(&key).expect("the client");
                // Sessions that ended since are forgotten here, so the set
                // holds no more than the connection's sessions.
                client
                    .download_events
                    .retain(|place| place.as_ref().is_none_or(|session| live.contains(session)));
                if events {
                    client.download_events.insert(Some(session.to_owned()));
                } else {
                    client.download_events.remove(&Some(session.to_owned()));
                }
                let call = Call::Client {
                    client: key,
                    id,
                    session: Some(session.to_owned()),
                };
                let found = self.relays.get_mut(&relay).expect("the session's relay");
                if !found.call_value(call, "Page.setDownloadBehavior", page, Some(session)) {
                    refuse(self, BUSY);
                }
                return;
            }
            method if method.starts_with("Emulation.") => {
                let found = &self.relays[&relay];
                if let Some(owner) = found.emulation.get(&target)
                    && owner != session
                    && found.sessions.contains_key(owner)
                {
                    return refuse(
                        self,
                        "Another session sets this page's emulation, which a page's sessions share; detach it first",
                    );
                }
            }
            _ => {}
        }
        let decision = policy::page_command(&method, &checked, client.directory.as_deref());
        let decision = match (decision, path_fault) {
            (policy::Verdict::Rewrite(_), Some(fault)) => policy::Verdict::Refuse(fault),
            (decision, _) => decision,
        };
        // What the hub read is what the browser gets: a command the policy
        // or the hub inspects is sent as parsed, so neither duplicate keys
        // nor anything the parse dropped reach the browser unchecked.
        let inspected = policy::inspects(&method) || method.starts_with("Target.");
        match decision {
            policy::Verdict::Forward if inspected => {
                rewritten = serde_json::value::to_raw_value(&checked).ok();
            }
            policy::Verdict::Forward => {}
            policy::Verdict::Rewrite(value) => {
                rewritten = serde_json::value::to_raw_value(&value).ok();
            }
            policy::Verdict::Refuse(message) => return refuse(self, &message),
        }
        let found = self.relays.get_mut(&relay).expect("the session's relay");
        let params = rewritten.as_deref().or(params);
        let call = Call::Client {
            client: key,
            id,
            session: Some(session.to_owned()),
        };
        match found.call(call, &method, params, Some(session)) {
            // Only what the browser is sent makes the page's emulation this
            // session's.
            Ok(()) if method.starts_with("Emulation.") => {
                found.emulation.insert(target, session.to_owned());
            }
            Ok(()) => {}
            Err(reason) => refuse(self, reason),
        }
    }

    fn root_command(&mut self, key: ClientKey, command: Command<'_>) -> Option<Work> {
        let Command {
            id,
            method,
            params,
            path_fault,
            ..
        } = command;
        let answer = |hub: &Self, result: Value| hub.answer(key, reply(id, None, &result));
        let refuse = |hub: &Self, message: &str| hub.answer(key, error(id, None, message));
        let params = match strict(params) {
            Ok(params) => params,
            Err(message) => {
                refuse(self, &message);
                return None;
            }
        };
        match method.as_str() {
            "Browser.getVersion" => {
                let real = self
                    .relays
                    .values()
                    .find_map(|relay| relay.version.clone().filter(Value::is_object));
                let product = real
                    .as_ref()
                    .and_then(|version| string(version, "product"))
                    .unwrap_or("Chrome");
                let mut version = real.clone().unwrap_or_else(|| {
                    json!({ "protocolVersion": "1.3", "revision": "", "userAgent": "", "jsVersion": "" })
                });
                version["product"] =
                    format!("cagents/{} {product}", crate::build_version::PRODUCT).into();
                answer(self, version);
            }
            "Target.getTargets" => {
                let infos: Vec<Value> = self
                    .visible_targets(key)
                    .iter()
                    .filter_map(|(relay, target)| {
                        self.relays[relay]
                            .targets
                            .get(target)
                            .map(|t| t.info.clone())
                    })
                    .collect();
                answer(self, json!({ "targetInfos": infos }));
            }
            "Target.getTargetInfo" => match string(&params, "targetId") {
                None => answer(
                    self,
                    json!({ "targetInfo": {
                        "targetId": BROWSER_TARGET, "type": "browser", "title": "", "url": "",
                        "attached": true, "canAccessOpener": false,
                    }}),
                ),
                Some(target) => match self.find_visible(key, target) {
                    Some((relay, _)) => {
                        let info = self.relays[&relay].targets[target].info.clone();
                        answer(self, json!({ "targetInfo": info }));
                    }
                    None => refuse(self, NO_TARGET),
                },
            },
            "Target.setDiscoverTargets" => {
                let discover = params.get("discover") == Some(&Value::Bool(true));
                let client = self.clients.get_mut(&key)?;
                let was = std::mem::replace(&mut client.discover, discover);
                if discover && !was {
                    let visible: Vec<_> = client.visible.iter().cloned().collect();
                    for (relay, target) in visible {
                        self.show(key, relay, &target, true, false);
                    }
                }
                answer(self, json!({}));
            }
            "Target.setAutoAttach" => {
                let on = params.get("autoAttach") == Some(&Value::Bool(true));
                if on && params.get("flatten") != Some(&Value::Bool(true)) {
                    refuse(
                        self,
                        "Only flattened sessions are served: pass flatten: true",
                    );
                    return None;
                }
                let client = self.clients.get_mut(&key)?;
                let was = std::mem::replace(&mut client.auto_attach, on);
                answer(self, json!({}));
                if on && !was {
                    let visible: Vec<_> = self.clients[&key].visible.iter().cloned().collect();
                    for (relay, target) in visible {
                        let attached = self.relays[&relay]
                            .sessions
                            .values()
                            .any(|session| session.client == key && session.target == target);
                        if !attached {
                            self.show(key, relay, &target, false, true);
                        }
                    }
                }
            }
            "Target.attachToTarget" => {
                let Some(target) = string(&params, "targetId") else {
                    refuse(self, "targetId is required");
                    return None;
                };
                if params.get("flatten") != Some(&Value::Bool(true)) {
                    refuse(
                        self,
                        "Only flattened sessions are served: pass flatten: true",
                    );
                    return None;
                }
                let Some((relay, kind)) = self.find_visible(key, target) else {
                    refuse(self, NO_TARGET);
                    return None;
                };
                if kind != "page" {
                    refuse(
                        self,
                        "Attach to a frame or worker through its page's Target.setAutoAttach",
                    );
                    return None;
                }
                if self.lineage_sessions(key) >= SESSIONS_PER_LINEAGE {
                    refuse(
                        self,
                        "Too many sessions are attached: detach some before attaching more",
                    );
                    return None;
                }
                let call = Call::Attach {
                    client: key,
                    id: Some(id),
                    target: target.to_owned(),
                };
                let sent = self.relays.get_mut(&relay)?.call_value(
                    call,
                    "Target.attachToTarget",
                    json!({ "targetId": target, "flatten": true }),
                    None,
                );
                if !sent {
                    refuse(self, BUSY);
                }
            }
            "Target.detachFromTarget" => {
                let session = string(&params, "sessionId").map(str::to_owned).or_else(|| {
                    // The deprecated form names the target.
                    let target = string(&params, "targetId")?;
                    self.relays.values().find_map(|relay| {
                        relay
                            .sessions
                            .iter()
                            .find(|(_, s)| {
                                s.client == key && s.target == target && s.parent.is_none()
                            })
                            .map(|(id, _)| id.clone())
                    })
                });
                let relay = session.as_ref().and_then(|session| {
                    self.relays.iter().find_map(|(relay, found)| {
                        found
                            .sessions
                            .get(session)
                            .is_some_and(|owner| owner.client == key)
                            .then_some(*relay)
                    })
                });
                let (Some(session), Some(relay)) = (session, relay) else {
                    refuse(self, "No session with given id");
                    return None;
                };
                let call = Call::Client {
                    client: key,
                    id,
                    session: None,
                };
                if !self.relays.get_mut(&relay)?.call_value(
                    call,
                    "Target.detachFromTarget",
                    json!({ "sessionId": session }),
                    None,
                ) {
                    refuse(self, BUSY);
                }
            }
            "Target.activateTarget" => match string(&params, "targetId")
                .and_then(|target| self.find_visible(key, target))
            {
                Some(_) => answer(self, json!({})),
                None => refuse(self, NO_TARGET),
            },
            "Target.getBrowserContexts" => {
                let contexts = self.visible_contexts(key);
                answer(self, json!({ "browserContextIds": contexts }));
            }
            "Target.createTarget" => return self.create_target(key, id, &params),
            "Browser.setDownloadBehavior" => {
                let context = string(&params, "browserContextId").map(str::to_owned);
                if let Some(context) = &context
                    && !self.visible_contexts(key).contains(context)
                {
                    refuse(
                        self,
                        &format!("Failed to find browser context for id {context}"),
                    );
                    return None;
                }
                let directory = self.clients.get(&key)?.directory.clone();
                let page = match policy::download_behavior(&params, directory.as_deref())
                    .and_then(|page| path_fault.map_or(Ok(page), Err))
                {
                    Ok(page) => page,
                    Err(message) => {
                        refuse(self, &message);
                        return None;
                    }
                };
                let client = self.clients.get_mut(&key)?;
                if params.get("eventsEnabled") == Some(&Value::Bool(true)) {
                    client.download_events.insert(None);
                } else {
                    client.download_events.remove(&None);
                }
                // A setting for every context replaces those for one.
                if context.is_none() {
                    client.downloads.clear();
                }
                if string(&page, "behavior") == Some("default") {
                    client.downloads.remove(&context);
                } else {
                    client.downloads.insert(context.clone(), page);
                }
                self.set_downloads(key, Reach::Context(context.as_deref()));
                answer(self, json!({}));
            }
            "Target.closeTarget" => {
                let browser = string(&params, "targetId").and_then(|target| {
                    let (relay, kind) = self.find_visible(key, target)?;
                    (kind == "page").then(|| self.relays[&relay].panes.get(target).copied())?
                });
                let Some(browser) = browser else {
                    refuse(self, NO_TARGET);
                    return None;
                };
                let client = self.clients.get_mut(&key)?;
                if client.operations >= OPERATIONS_PER_CLIENT {
                    refuse(self, "Too many panes are opening or closing at once");
                    return None;
                }
                client.operations += 1;
                let lineage = match client.grant {
                    Grant::Lineage { lineage, .. } => Some(lineage),
                    Grant::Person => None,
                };
                return Some(Work::Close {
                    client: key,
                    id,
                    lineage,
                    browser,
                });
            }
            "Target.createBrowserContext" | "Target.disposeBrowserContext" => refuse(
                self,
                "Each agent has one browser context of its own, which its pages already run in; it makes no others",
            ),
            "Target.attachToBrowserTarget" => refuse(
                self,
                "The browser target is not available to agents: you already have a browser session of your own",
            ),
            "Target.sendMessageToTarget" | "Target.exposeDevToolsProtocol" => refuse(
                self,
                &format!("{method} is not available to agents: use flattened sessions"),
            ),
            method => refuse(
                self,
                &format!(
                    "{method} is not available on the browser session, which reaches only your pages: attach to a page with Target.attachToTarget and send commands there"
                ),
            ),
        }
        None
    }

    fn create_target(&mut self, key: ClientKey, id: i64, params: &Value) -> Option<Work> {
        let refuse = |hub: &Self, message: &str| hub.answer(key, error(id, None, message));
        let client = self.clients.get(&key)?;
        let (lineage, session) = match client.grant {
            Grant::Person => {
                refuse(
                    self,
                    "People open pages from the app; Target.createTarget opens a pane for the agent session whose endpoint this is",
                );
                return None;
            }
            Grant::Lineage {
                lineage, session, ..
            } => (lineage, session),
        };
        let Some(session) = session else {
            refuse(self, crate::browser_agent::refusals::SESSION_CLOSED);
            return None;
        };
        let url = string(params, "url").unwrap_or(crate::browser_agent::BLANK_PAGE);
        let url = match url::Url::parse(url) {
            Ok(url) => url,
            Err(parse) => {
                refuse(self, &format!("{url} is not an address: {parse}"));
                return None;
            }
        };
        if client.operations >= OPERATIONS_PER_CLIENT {
            refuse(self, "Too many panes are opening or closing at once");
            return None;
        }
        self.clients.get_mut(&key)?.operations += 1;
        Some(Work::Open {
            client: key,
            id,
            lineage,
            session,
            url,
        })
    }

    /// Whose allowance `key` draws on: its lineage's, or the person's.
    fn group(&self, key: ClientKey) -> Option<Option<Lineage>> {
        self.clients.get(&key).map(|client| match client.grant {
            Grant::Lineage { lineage, .. } => Some(lineage),
            Grant::Person => None,
        })
    }

    /// The calls in flight for every connection of `key`'s lineage, or of
    /// the person's when it is theirs.
    fn lineage_calls(&self, key: ClientKey) -> usize {
        let mine = self.group(key);
        self.relays
            .values()
            .flat_map(|relay| &relay.in_flight)
            .filter(|(other, _)| self.group(**other) == mine)
            .map(|(_, count)| count)
            .sum()
    }

    /// The pages `key`'s lineage, or the person, attached or is attaching.
    fn lineage_sessions(&self, key: ClientKey) -> usize {
        let mine = self.group(key);
        self.relays
            .values()
            .map(|relay| {
                let attached = relay.sessions.values().filter(|session| {
                    session.parent.is_none() && self.group(session.client) == mine
                });
                let attaching = relay.calls.values().filter(|call| {
                    matches!(call, Call::Attach { client, id: Some(_), .. }
                        if self.group(*client) == mine)
                });
                attached.count() + attaching.count()
            })
            .sum()
    }

    /// The browser contexts of the pages `key` sees.
    fn visible_contexts(&self, key: ClientKey) -> Vec<String> {
        let mut contexts: Vec<String> = self
            .visible_targets(key)
            .iter()
            .filter_map(|(relay, target)| self.relays[relay].targets.get(target))
            .filter(|target| target.kind == "page")
            .filter_map(|target| target.context.clone())
            .collect();
        contexts.sort();
        contexts.dedup();
        contexts
    }

    fn find_visible(&self, key: ClientKey, target: &str) -> Option<(RelayId, String)> {
        self.relays.iter().find_map(|(relay, found)| {
            let info = found.targets.get(target)?;
            self.visible(key, *relay, target)
                .then(|| (*relay, info.kind.clone()))
        })
    }
}

#[cfg(test)]
mod tests;
