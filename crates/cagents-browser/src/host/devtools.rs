//! The DevTools pipe agents drive their panes through, and which DevTools
//! target each agent pane is.
//!
//! The UI starts the host with the pipe on file descriptors 3 and 4, and its
//! other ends on those [`wire::DEVTOOLS_ENV`] names. The browser process takes
//! `--remote-debugging-pipe`, and Chromium serves the whole browser's DevTools
//! endpoint on it; the host's [`Relay`] passes that on to the daemon, which
//! confines each agent to its own panes. This module names those panes: once
//! an agent pane's browser exists, its own DevTools session is asked for the
//! target it is. A fresh load of a page the person took over from its agent
//! asks that session, too, to forget the origin's service workers first, and
//! while the person has the pane, the session keeps every service worker from
//! its pages.

use std::{
    collections::VecDeque,
    os::{
        fd::{FromRawFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    sync::{
        Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicI32, Ordering},
    },
};

use cagents_browser::{
    clients::ClientId,
    protocol::{self as wire, Event, PaneId},
};
use cagents_os::browser_devtools::Notice;
use cef::*;

use crate::{
    links,
    relay::{self, Relay},
};

/// The host's own ends of its DevTools pipe: what the browser writes, and
/// where to write to it.
pub struct Pipe {
    pub from_browser: OwnedFd,
    pub to_browser: OwnedFd,
}

/// Whether Chromium is to serve DevTools on descriptors 3 and 4.
static SERVED: OnceLock<bool> = OnceLock::new();

pub fn served() -> bool {
    SERVED.get().copied().unwrap_or(false)
}

/// The DevTools pipe the UI gave this host, if it did. Called once, before CEF
/// starts any thread, and the variable removed so no subprocess sees it.
pub fn take_pipe() -> Option<Pipe> {
    let ends = std::env::var(wire::DEVTOOLS_ENV).ok();
    // SAFETY: called on the main thread before CEF initializes, when no
    // other thread reads the environment.
    unsafe { std::env::remove_var(wire::DEVTOOLS_ENV) };
    let pipe = ends.and_then(|ends| {
        let (from, to) = ends.split_once(',')?;
        let (from, to) = (from.parse().ok()?, to.parse().ok()?);
        // Without its own two, Chromium would fail on the switch.
        let given = from != to
            && [(3, libc::O_RDONLY), (4, libc::O_WRONLY)]
                .into_iter()
                .chain([(from, libc::O_RDONLY), (to, libc::O_WRONLY)])
                .all(|(fd, mode)| fd > 2 && pipe_end(fd) == Some(mode))
            && from > 4
            && to > 4;
        if !given {
            eprintln!(
                "cagents-browser: {} names no DevTools pipe",
                wire::DEVTOOLS_ENV
            );
            return None;
        }
        // SAFETY: open pipe ends, as just shown, that the UI passed for this
        // and nothing else in this process owns.
        let [from_browser, to_browser] =
            [from, to].map(|fd: RawFd| unsafe { OwnedFd::from_raw_fd(fd) });
        for fd in [&from_browser, &to_browser] {
            // A subprocess that inherited one could drive every page.
            rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC).ok()?;
        }
        Some(Pipe {
            from_browser,
            to_browser,
        })
    });
    let _ = SERVED.set(pipe.is_some());
    pipe
}

/// The access mode of descriptor `fd`, if it is an end of a pipe.
fn pipe_end(fd: RawFd) -> Option<i32> {
    // SAFETY: querying the flags of a descriptor number.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `stat` is written by fstat before it is read.
    let is_pipe = unsafe { libc::fstat(fd, stat.as_mut_ptr()) } == 0
        && unsafe { stat.assume_init() }.st_mode & libc::S_IFMT == libc::S_IFIFO;
    (flags >= 0 && is_pipe).then_some(flags & libc::O_ACCMODE)
}

static RELAY: OnceLock<Relay> = OnceLock::new();

/// The windows that can hand the daemon a socket, the next to ask first.
static WINDOWS: Mutex<VecDeque<ClientId>> = Mutex::new(VecDeque::new());

fn windows() -> MutexGuard<'static, VecDeque<ClientId>> {
    WINDOWS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Relays `pipe` to the daemon for as long as the browser runs.
pub fn start_relay(pipe: Pipe) {
    let host = relay::Host {
        ask: Box::new(|| {
            let mut windows = windows();
            if let Some(window) = windows.pop_front() {
                windows.push_back(window);
                links::tell(window, Event::RelayWanted, Vec::new());
            }
        }),
        connected: Box::new(crate::host::post_connected),
    };
    match Relay::start(pipe, host) {
        Ok(relay) => drop(RELAY.set(relay)),
        Err(error) => eprintln!(
            "cagents-browser: could not start the DevTools relay; agents can't drive panes: {error}"
        ),
    }
}

/// Ends the relay, whose thread posts to the message loop, before CEF ends.
pub fn stop_relay() {
    if let Some(relay) = RELAY.get() {
        relay.stop();
    }
}

/// `client`'s window can hand the daemon a socket.
pub fn joined(client: ClientId) {
    let mut windows = windows();
    if !windows.contains(&client) {
        windows.push_front(client);
    }
    drop(windows);
    if let Some(relay) = RELAY.get() {
        relay.joined();
    }
}

pub fn left(client: ClientId) {
    windows().retain(|window| *window != client);
}

/// Takes the socket to the daemon `client` answered with.
pub fn link(client: ClientId, socket: Option<OwnedFd>) {
    if let (true, Some(relay), Some(socket)) = (windows().contains(&client), RELAY.get(), socket) {
        relay.link(UnixStream::from(socket));
    }
}

/// Tells the daemon what became of an agent's pane.
pub fn notice(notice: Notice) {
    if let Some(relay) = RELAY.get() {
        relay.notice(notice);
    }
}

/// The switch the browser process takes for the pipe.
pub const SWITCH: &str = "remote-debugging-pipe";

/// The longest DevTools target identifier taken.
const MAX_TARGET_ID: usize = 128;

/// The method id of the one call each observer makes.
const TARGET_INFO: i32 = 1;

#[derive(Clone, Copy)]
struct Asked(PaneId);

wrap_dev_tools_message_observer! {
    struct ObserverBuilder {
        asked: Asked,
    }

    impl DevToolsMessageObserver {
        fn on_dev_tools_method_result(
            &self,
            _browser: Option<&mut Browser>,
            message_id: ::std::os::raw::c_int,
            success: ::std::os::raw::c_int,
            result: Option<&[u8]>,
        ) {
            if message_id != TARGET_INFO {
                return;
            }
            let pane = self.asked.0;
            let target = (success == 1).then_some(result).flatten().and_then(target_id);
            if target.is_none() {
                eprintln!("cagents-browser: could not tell which DevTools target pane {} is", pane.0);
            }
            crate::host::target_known(pane, target);
        }
    }
}

/// The `targetInfo.targetId` of a `Target.getTargetInfo` result.
fn target_id(result: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(result).ok()?;
    let target = value.pointer("/targetInfo/targetId")?.as_str()?;
    (!target.is_empty() && target.len() <= MAX_TARGET_ID).then(|| target.to_owned())
}

/// Asks `browser`'s own DevTools session which target it is. The answer
/// arrives on the message loop; the registration returned must be kept
/// until then, and dropped after.
pub fn ask_target(pane: PaneId, browser: &BrowserHost) -> Option<Registration> {
    let mut observer = ObserverBuilder::new(Asked(pane));
    let registration = browser.add_dev_tools_message_observer(Some(&mut observer))?;
    let sent = browser.execute_dev_tools_method(
        TARGET_INFO,
        Some(&CefString::from("Target.getTargetInfo")),
        None,
    );
    (sent == TARGET_INFO).then_some(registration)
}

/// What a pane does once its origins' service workers are forgotten.
pub enum Then {
    Reload,
    Load(String),
}

/// A DevTools call a fresh load makes before it loads.
enum Step {
    /// Forgets an origin's service workers and the caches they serve from.
    Forget(String),
    /// Empties the profile's HTTP cache, which a reload otherwise bypasses.
    EmptyCache,
}

/// A fresh load waiting on one of the DevTools calls it makes first, and
/// the observer that hears that call's answer.
pub struct Forgetting {
    id: i32,
    rest: Vec<Step>,
    then: Then,
    _registration: Registration,
}

impl Forgetting {
    pub fn id(&self) -> i32 {
        self.id
    }

    /// Makes the next call, or the load once there is none, letting this
    /// call's observer go.
    pub fn finish(self, pane: PaneId) {
        let Self { rest, then, .. } = self;
        run(pane, rest, then);
    }
}

/// Method ids of the fresh loads' calls, after [`TARGET_INFO`]: each
/// observer hears every call's answer on its browser, and keeps only its
/// own.
static NEXT_FORGET: AtomicI32 = AtomicI32::new(TARGET_INFO + 1);

#[derive(Clone, Copy)]
struct Forget {
    pane: PaneId,
    id: i32,
}

wrap_dev_tools_message_observer! {
    struct ForgetBuilder {
        forget: Forget,
    }

    impl DevToolsMessageObserver {
        fn on_dev_tools_method_result(
            &self,
            _browser: Option<&mut Browser>,
            message_id: ::std::os::raw::c_int,
            success: ::std::os::raw::c_int,
            result: Option<&[u8]>,
        ) {
            if message_id != self.forget.id {
                return;
            }
            if success != 1 {
                let result = result.map(String::from_utf8_lossy).unwrap_or_default();
                eprintln!(
                    "cagents-browser: pane {} could not forget what its agent left: {result}",
                    self.forget.pane.0
                );
            }
            crate::host::forgot(self.forget.pane, message_id);
        }
    }
}

/// Does `then` in `pane` once the service workers, and the caches they
/// serve from, are gone for each of `origins`: those of the page it leaves
/// and the page it loads. A service worker an agent left there would
/// otherwise outlive the agent's scripts and serve the page again as the
/// agent chose. A reload then bypasses the HTTP cache, and with it any
/// service worker still there; an address loads once the profile's HTTP
/// cache is emptied, which is the agent's alone. A call that can't be made
/// or fails is passed over.
pub fn forget_workers(pane: PaneId, origins: impl IntoIterator<Item = String>, then: Then) {
    let mut steps: Vec<Step> = Vec::new();
    for origin in origins {
        if !steps
            .iter()
            .any(|step| matches!(step, Step::Forget(known) if *known == origin))
        {
            steps.push(Step::Forget(origin));
        }
    }
    if matches!(then, Then::Load(_)) {
        steps.push(Step::EmptyCache);
    }
    run(pane, steps, then);
}

/// Makes the first of `steps` in `pane`, waiting for its answer to make the
/// rest; with none left, does `then`.
fn run(pane: PaneId, mut steps: Vec<Step>, then: Then) {
    let Some(browser) = crate::host::browser_host(pane) else {
        return;
    };
    if steps.is_empty() {
        return load(pane, then);
    }
    let step = steps.remove(0);
    let id = NEXT_FORGET.fetch_add(1, Ordering::Relaxed);
    let mut observer = ForgetBuilder::new(Forget { pane, id });
    let (Some(registration), Some(mut params)) = (
        browser.add_dev_tools_message_observer(Some(&mut observer)),
        dictionary_value_create(),
    ) else {
        return run(pane, steps, then);
    };
    let method = match &step {
        Step::Forget(origin) => {
            params.set_string(
                Some(&CefString::from("origin")),
                Some(&CefString::from(origin.as_str())),
            );
            params.set_string(
                Some(&CefString::from("storageTypes")),
                Some(&CefString::from("service_workers,cache_storage")),
            );
            "Storage.clearDataForOrigin"
        }
        Step::EmptyCache => "Network.clearBrowserCache",
    };
    // Kept before the call, which may answer before it returns.
    crate::host::forgetting(
        pane,
        Forgetting {
            id,
            rest: steps,
            then,
            _registration: registration,
        },
    );
    let sent =
        browser.execute_dev_tools_method(id, Some(&CefString::from(method)), Some(&mut params));
    if sent != id {
        eprintln!(
            "cagents-browser: pane {} could not ask {method} to forget what its agent left",
            pane.0
        );
        crate::host::forgot(pane, id);
    }
}

/// The first method id of the calls that guard a pane's service workers, far
/// above [`NEXT_FORGET`]'s, so that a pane's guard tells its answers apart.
const GUARD_IDS: i32 = 1 << 30;
static NEXT_GUARD: AtomicI32 = AtomicI32::new(GUARD_IDS);

#[derive(Clone, Copy)]
struct Guarded(PaneId);

wrap_dev_tools_message_observer! {
    struct GuardBuilder {
        guarded: Guarded,
    }

    impl DevToolsMessageObserver {
        fn on_dev_tools_message(
            &self,
            _browser: Option<&mut Browser>,
            message: Option<&[u8]>,
        ) -> ::std::os::raw::c_int {
            let pane = self.guarded.0;
            match message.and_then(Heard::of) {
                // Told to run from within the notice of it, what Chromium
                // held stays held: it runs once the notice is done.
                Some(Heard::Attached(session)) => {
                    let mut task = AttachedTaskBuilder::new(Attached { pane, session });
                    post_task(ThreadId::UI, Some(&mut task));
                }
                Some(Heard::Refused(error)) => eprintln!(
                    "cagents-browser: pane {} could not keep service workers from the person: {error}",
                    pane.0
                ),
                None => {}
            }
            // Read, not consumed: CEF goes on to this observer's other
            // callbacks, which do nothing.
            0
        }
    }
}

/// A frame or worker a guard attached to, by its DevTools session.
#[derive(Clone)]
struct Attached {
    pane: PaneId,
    session: String,
}

wrap_task! {
    struct AttachedTaskBuilder {
        attached: Attached,
    }

    impl Task {
        fn execute(&self) {
            let Attached { pane, session } = &self.attached;
            if let Some(browser) = crate::host::browser_host(*pane) {
                guard_session(*pane, &browser, Some(session), true);
            }
        }
    }
}

/// What a guard hears on its pane's DevTools session.
enum Heard {
    /// A frame or worker the guard attached to, by its session, held until
    /// the guard lets it run.
    Attached(String),
    /// One of the guard's own calls failed, with the error.
    Refused(String),
}

impl Heard {
    fn of(message: &[u8]) -> Option<Self> {
        // Chromium writes an event's method first, and the network domain
        // sends many, so only this one is read whole.
        const ATTACHED: &[u8] = br#"{"method":"Target.attachedToTarget""#;
        if message.starts_with(ATTACHED) {
            let value: serde_json::Value = serde_json::from_slice(message).ok()?;
            let session = value.pointer("/params/sessionId")?.as_str()?;
            return Some(Self::Attached(session.to_owned()));
        }
        // A result names its call first: only the guard's, which are
        // small, are read whole.
        let digits = message.strip_prefix(br#"{"id":"#)?;
        let end = digits.iter().position(|byte| !byte.is_ascii_digit())?;
        let id: i64 = std::str::from_utf8(&digits[..end]).ok()?.parse().ok()?;
        if id < i64::from(GUARD_IDS) {
            return None;
        }
        let value: serde_json::Value = serde_json::from_slice(message).ok()?;
        Some(Self::Refused(value.get("error")?.to_string()))
    }
}

/// Has the pages of `pane`, and every frame and worker in them, load past
/// any service worker while `guard`, or no longer. A service worker the
/// agent registered, on any origin, would otherwise serve the person's
/// pages as the agent chose, and see what the person does in them. The
/// pane's own DevTools session holds the setting for its page; each frame
/// on another site, and each worker, has a target of its own, which the
/// session attaches to as it starts and holds until it carries the setting
/// too. The setting takes effect only while each session's network domain is
/// on, which keeps nothing of what it sees. The returned registration must
/// be kept while guarding, and lets the guard go when dropped.
pub fn guard_workers(pane: PaneId, browser: &BrowserHost, guard: bool) -> Option<Registration> {
    if !guard {
        for (method, params) in [
            (
                "Target.setAutoAttach",
                serde_json::json!({"autoAttach": false, "waitForDebuggerOnStart": false}),
            ),
            (
                "Network.setBypassServiceWorker",
                serde_json::json!({"bypass": false}),
            ),
            ("Network.disable", serde_json::json!({})),
        ] {
            call(pane, browser, None, method, params);
        }
        return None;
    }
    let mut observer = GuardBuilder::new(Guarded(pane));
    let registration = browser.add_dev_tools_message_observer(Some(&mut observer));
    if registration.is_none() {
        eprintln!(
            "cagents-browser: pane {} can't hold the frames and workers of its pages",
            pane.0
        );
    }
    // Attaching holds what starts until the guard lets it run, so only a
    // guard that hears of it attaches.
    let attach = registration.is_some();
    guard_session(pane, browser, None, attach);
    registration
}

/// Has the DevTools `session` of `pane`, or the pane's own, load past
/// service workers and, with `attach`, attach to the frames and workers it
/// starts. A session the guard attached to then runs.
fn guard_session(pane: PaneId, browser: &BrowserHost, session: Option<&str>, attach: bool) {
    let ask = |method, params| call(pane, browser, session, method, params);
    ask(
        "Network.enable",
        serde_json::json!({"maxTotalBufferSize": 0, "maxResourceBufferSize": 0, "maxPostDataSize": 0}),
    );
    ask(
        "Network.setBypassServiceWorker",
        serde_json::json!({"bypass": true}),
    );
    if attach {
        ask(
            "Target.setAutoAttach",
            serde_json::json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true}),
        );
    }
    // What was held runs even if a call failed: a frame left waiting never
    // loads.
    if session.is_some() {
        ask("Runtime.runIfWaitingForDebugger", serde_json::json!({}));
    }
}

/// Sends one of a guard's calls on `session` of `pane`, or the pane's own.
fn call(
    pane: PaneId,
    browser: &BrowserHost,
    session: Option<&str>,
    method: &str,
    params: serde_json::Value,
) {
    let id = NEXT_GUARD.fetch_add(1, Ordering::Relaxed);
    let mut message = serde_json::json!({"id": id, "method": method, "params": params});
    if let Some(session) = session {
        message["sessionId"] = session.into();
    }
    if browser.send_dev_tools_message(Some(message.to_string().as_bytes())) != 1 {
        eprintln!(
            "cagents-browser: pane {} could not ask {method} to keep service workers from the person",
            pane.0
        );
    }
}

/// Does `then` in `pane`; a reload, past the cache.
fn load(pane: PaneId, then: Then) {
    let Some(browser) = crate::host::browser(pane) else {
        return;
    };
    match then {
        Then::Reload => browser.reload_ignore_cache(),
        Then::Load(url) => {
            if let Some(frame) = browser.main_frame() {
                frame.load_url(Some(&CefString::from(url.as_str())));
            }
        }
    }
}
