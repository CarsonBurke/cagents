//! The DevTools pipe agents drive their panes through, and which DevTools
//! target each agent pane is.
//!
//! The UI starts the host with the pipe on file descriptors 3 and 4 and says
//! so in [`wire::DEVTOOLS_ENV`]; the browser process then takes
//! `--remote-debugging-pipe`, and Chromium serves the whole browser's
//! DevTools endpoint on it. The UI relays it to the daemon, which confines
//! each agent to its own panes. This module only names those panes: once an
//! agent pane's browser exists, its own DevTools session is asked for the
//! target it is, and the answer goes to the UI as [`Event::Target`]. A
//! fresh load of a page the person took over from its agent asks that
//! session, too, to forget the origin's service workers first.

use std::sync::{
    OnceLock,
    atomic::{AtomicI32, Ordering},
};

use cagents_browser::protocol::{self as wire, Event, PaneId};
use cef::*;

/// Whether the UI gave this host a DevTools pipe. Read once, before CEF
/// starts any thread, and the variable removed so no subprocess sees it.
pub fn take_pipe() -> bool {
    static PIPE: OnceLock<bool> = OnceLock::new();
    *PIPE.get_or_init(|| {
        let pipe = std::env::var_os(wire::DEVTOOLS_ENV).is_some_and(|value| value == "pipe");
        // SAFETY: called on the main thread before CEF initializes, when no
        // other thread reads the environment.
        unsafe { std::env::remove_var(wire::DEVTOOLS_ENV) };
        pipe && pipe_open()
    })
}

/// Whether descriptors 3 and 4 are a pipe's read and write ends, as the UI
/// passes them. Without them Chromium would fail on the switch.
fn pipe_open() -> bool {
    let mode = |fd: i32| {
        // SAFETY: querying the flags of a descriptor number.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `stat` is written by fstat before it is read.
        let is_pipe = unsafe { libc::fstat(fd, stat.as_mut_ptr()) } == 0
            && unsafe { stat.assume_init() }.st_mode & libc::S_IFMT == libc::S_IFIFO;
        (flags >= 0 && is_pipe).then_some(flags & libc::O_ACCMODE)
    };
    mode(3) == Some(libc::O_RDONLY) && mode(4) == Some(libc::O_WRONLY)
}

/// The switch the browser process takes for the pipe.
pub const SWITCH: &str = "remote-debugging-pipe";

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
            match target {
                Some(target) => crate::host::send(Event::Target { pane, target }, Vec::new()),
                None => eprintln!("cagents-browser: could not tell which DevTools target pane {} is", pane.0),
            }
            crate::host::target_known(pane);
        }
    }
}

/// The `targetInfo.targetId` of a `Target.getTargetInfo` result.
fn target_id(result: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(result).ok()?;
    let target = value.pointer("/targetInfo/targetId")?.as_str()?;
    (!target.is_empty() && target.len() <= wire::MAX_TARGET_ID).then(|| target.to_owned())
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

/// Has the pages of `pane` load past any service worker, or no longer. The
/// pane's own DevTools session holds the setting, for its page's requests
/// and the first load of each frame in it. The setting takes effect only
/// while that session's network domain is on, which keeps nothing of what
/// it sees: none of its events has an observer.
pub fn bypass_workers(pane: PaneId, browser: &BrowserHost, bypass: bool) {
    let call = |method: &str, params: &[(&str, Option<bool>)]| {
        let Some(mut dictionary) = dictionary_value_create() else {
            return false;
        };
        for (key, value) in params {
            let key = CefString::from(*key);
            match value {
                Some(value) => dictionary.set_bool(Some(&key), (*value).into()),
                None => dictionary.set_int(Some(&key), 0),
            };
        }
        let id = NEXT_FORGET.fetch_add(1, Ordering::Relaxed);
        browser.execute_dev_tools_method(id, Some(&CefString::from(method)), Some(&mut dictionary))
            == id
    };
    let sent = if bypass {
        call(
            "Network.enable",
            &[
                ("maxTotalBufferSize", None),
                ("maxResourceBufferSize", None),
            ],
        ) && call("Network.setBypassServiceWorker", &[("bypass", Some(true))])
    } else {
        call("Network.setBypassServiceWorker", &[("bypass", Some(false))])
            && call("Network.disable", &[])
    };
    if !sent {
        eprintln!(
            "cagents-browser: pane {} could not set whether it loads past service workers",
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
