//! Spike for issue #5557 phase 2 (throwaway): a DevTools pipe on fds 3 and 4
//! relayed to a unix socket, and a per-browser DevTools probe.
//!
//! `CAGENTS_SPIKE_CDP_SOCKET=PATH` makes the host create two pipes, put the
//! browser's ends on fds 3 (Chromium reads) and 4 (Chromium writes), and
//! relay them to one client at a time on PATH. The pipe switch itself comes
//! from the command line or from `CAGENTS_SPIKE_CDP_SWITCH` (see client.rs).

use std::{
    io::{Read, Write},
    os::{
        fd::{FromRawFd, OwnedFd},
        unix::net::UnixListener,
    },
    sync::{Arc, Mutex},
};

use cagents_browser::protocol::PaneId;
use cef::*;

/// Moves `fd` above 4 if it sits on 3 or 4, keeping it close-on-exec.
pub fn move_off_pipe_fds(fd: OwnedFd) -> OwnedFd {
    use std::os::fd::AsRawFd;
    let raw = fd.as_raw_fd();
    if raw != 3 && raw != 4 {
        return fd;
    }
    // SAFETY: duplicating a descriptor we own.
    let moved = unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 10) };
    assert!(moved >= 0, "dup the UI channel off fds 3/4");
    drop(fd);
    // SAFETY: fresh descriptor from fcntl.
    unsafe { OwnedFd::from_raw_fd(moved) }
}

/// Creates the pipes and starts the relay; call before CEF initializes.
pub fn setup_pipe() {
    let Some(path) = std::env::var_os("CAGENTS_SPIKE_CDP_SOCKET") else {
        return;
    };
    let mut to_browser = [0; 2];
    let mut from_browser = [0; 2];
    // SAFETY: plain pipe creation and descriptor moves on our own fds.
    let (writer, reader) = unsafe {
        assert_eq!(libc::pipe2(to_browser.as_mut_ptr(), libc::O_CLOEXEC), 0);
        assert_eq!(libc::pipe2(from_browser.as_mut_ptr(), libc::O_CLOEXEC), 0);
        // pipe2 may hand out 3 and 4 themselves; move every end above them
        // first, or dup2 clobbers the relay's own ends.
        for fd in to_browser.iter_mut().chain(from_browser.iter_mut()) {
            let moved = libc::fcntl(*fd, libc::F_DUPFD_CLOEXEC, 10);
            assert!(moved >= 10);
            libc::close(*fd);
            *fd = moved;
        }
        // dup2 clears close-on-exec on the target, as the pipe protocol has it.
        assert_eq!(libc::dup2(to_browser[0], 3), 3);
        assert_eq!(libc::dup2(from_browser[1], 4), 4);
        libc::close(to_browser[0]);
        libc::close(from_browser[1]);
        (
            std::fs::File::from_raw_fd(to_browser[1]),
            std::fs::File::from_raw_fd(from_browser[0]),
        )
    };
    eprintln!(
        "cagents-browser[spike]: DevTools pipe on fds 3/4, relayed at {}",
        path.to_string_lossy()
    );
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).expect("bind the spike socket");
    // The current client's write half; the pipe reader forwards to it.
    let client: Arc<Mutex<Option<std::os::unix::net::UnixStream>>> = Arc::default();
    let forward = client.clone();
    std::thread::Builder::new()
        .name("spike-cdp-out".into())
        .spawn(move || {
            let mut reader = reader;
            let mut buffer = vec![0; 1 << 16];
            let mut total = 0usize;
            loop {
                let read = match reader.read(&mut buffer) {
                    Ok(0) | Err(_) => {
                        eprintln!("cagents-browser[spike]: pipe from browser closed");
                        return;
                    }
                    Ok(read) => read,
                };
                total += read;
                let mut slot = forward.lock().unwrap();
                if let Some(stream) = slot.as_mut() {
                    if stream.write_all(&buffer[..read]).is_err() {
                        *slot = None;
                    }
                } else {
                    eprintln!(
                        "cagents-browser[spike]: dropped {read} bytes with no client ({total} total)"
                    );
                }
            }
        })
        .expect("start spike relay");
    std::thread::Builder::new()
        .name("spike-cdp-in".into())
        .spawn(move || {
            let mut writer = writer;
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                eprintln!("cagents-browser[spike]: client connected");
                *client.lock().unwrap() = stream.try_clone().ok();
                let mut buffer = vec![0; 1 << 16];
                loop {
                    match stream.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => {
                            if writer.write_all(&buffer[..read]).is_err() {
                                eprintln!("cagents-browser[spike]: pipe to browser closed");
                                return;
                            }
                        }
                    }
                }
                *client.lock().unwrap() = None;
                eprintln!("cagents-browser[spike]: client left");
            }
        })
        .expect("start spike relay");
}

#[derive(Clone)]
struct Probe(PaneId);

wrap_dev_tools_message_observer! {
    struct ObserverBuilder {
        probe: Probe,
    }

    impl DevToolsMessageObserver {
        fn on_dev_tools_method_result(
            &self,
            _browser: Option<&mut Browser>,
            message_id: ::std::os::raw::c_int,
            success: ::std::os::raw::c_int,
            result: Option<&[u8]>,
        ) {
            let text = result.map(String::from_utf8_lossy).unwrap_or_default();
            eprintln!(
                "cagents-browser[spike]: pane {} per-browser result id={message_id} ok={success}: {text}",
                self.probe.0.0
            );
        }

        fn on_dev_tools_agent_attached(&self, _browser: Option<&mut Browser>) {
            eprintln!("cagents-browser[spike]: pane {} per-browser agent attached", self.probe.0.0);
        }

        fn on_dev_tools_agent_detached(&self, _browser: Option<&mut Browser>) {
            eprintln!("cagents-browser[spike]: pane {} per-browser agent detached", self.probe.0.0);
        }
    }
}

static REGISTRATIONS: Mutex<Vec<SendRegistration>> = Mutex::new(Vec::new());

struct SendRegistration(#[allow(dead_code)] Registration);
// SAFETY: only held to keep the observer registered; dropped on the UI thread
// at exit, if ever.
unsafe impl Send for SendRegistration {}

/// Logs the browser's own ids and asks its per-browser DevTools session for
/// the target it is attached to, when `CAGENTS_SPIKE_PROBE` is set.
pub fn probe(pane: PaneId, browser: &Browser) {
    if std::env::var_os("CAGENTS_SPIKE_PROBE").is_none() {
        return;
    }
    let frame = browser
        .main_frame()
        .map(|frame| CefString::from(&frame.identifier()).to_string())
        .unwrap_or_default();
    eprintln!(
        "cagents-browser[spike]: pane {} created: browser id {} main frame id {frame}",
        pane.0,
        browser.identifier()
    );
    let Some(host) = browser.host() else { return };
    let mut observer = ObserverBuilder::new(Probe(pane));
    if let Some(registration) = host.add_dev_tools_message_observer(Some(&mut observer)) {
        REGISTRATIONS
            .lock()
            .unwrap()
            .push(SendRegistration(registration));
    }
    let sent = host.execute_dev_tools_method(
        1,
        Some(&CefString::from("Target.getTargetInfo")),
        None,
    );
    eprintln!("cagents-browser[spike]: pane {} execute_dev_tools_method -> {sent}", pane.0);
}

static PAINTS: Mutex<Option<std::collections::BTreeMap<u64, u64>>> = Mutex::new(None);

/// Counts CEF's accelerated paints per pane; a thread logs the counts each
/// second when `CAGENTS_SPIKE_PAINTS` is set.
pub fn painted(pane: PaneId) {
    let mut paints = PAINTS.lock().unwrap();
    let first = paints.is_none();
    *paints.get_or_insert_with(Default::default).entry(pane.0).or_default() += 1;
    if first && std::env::var_os("CAGENTS_SPIKE_PAINTS").is_some() {
        std::thread::spawn(|| loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let counts = PAINTS.lock().unwrap().clone().unwrap_or_default();
            eprintln!("cagents-browser[spike]: paints {counts:?}");
        });
    }
}
