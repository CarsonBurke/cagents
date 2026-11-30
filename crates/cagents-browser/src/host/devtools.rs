//! The DevTools pipe agents drive their panes through, and which DevTools
//! target each agent pane is.
//!
//! The UI starts the host with the pipe on file descriptors 3 and 4 and says
//! so in [`wire::DEVTOOLS_ENV`]; the browser process then takes
//! `--remote-debugging-pipe`, and Chromium serves the whole browser's
//! DevTools endpoint on it. The UI relays it to the daemon, which confines
//! each agent to its own panes. This module only names those panes: once an
//! agent pane's browser exists, its own DevTools session is asked for the
//! target it is, and the answer goes to the UI as [`Event::Target`].

use std::sync::OnceLock;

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
