//! Windows the pages open, run for real against a local server: the person's
//! page and the window it opened reach each other, as a sign-in's popup must
//! to hand its answer back, and one the UI closes is closed to its page. An
//! agent's page has none opened for it.
//!
//! It needs the CEF runtime the build linked, and no display.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::{fd::AsRawFd, unix::process::CommandExt},
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use cagents_browser::{
    agent,
    protocol::{self as wire, Event, MouseButton, Opened, PaneId, Pointer, Request, Size},
    transport::{self, Channel},
};

/// Opens the sign-in in a window at the first click, and takes the answer
/// that window sends.
const APP: &str = "<title>signed out</title><p>Sign in</p><script>\
    addEventListener('message', event => {\
      if (event.origin === location.origin) document.title = 'signed in as ' + event.data;\
    });\
    addEventListener('click', () => {\
      const opened = window.open('/signin', 'signin', 'width=400,height=300');\
      if (!opened) document.title = 'blocked';\
    }, {once: true});\
    </script>";
const SIGNIN: &str = "<title>sign in</title><script>\
    opener.postMessage('ada', location.origin); window.close();\
    </script>";
/// Opens a tab at the first click, by posting a form to it, and watches for
/// it to close.
const TAB: &str = "<title>opening</title><p>Show the rows</p><form method=post action=/posted target=tab>\
    <input name=rows value=all></form><script>\
    addEventListener('click', () => {\
      const tab = window.open('about:blank', 'tab');\
      document.forms[0].submit();\
      setInterval(() => { if (tab.closed) document.title = 'tab closed'; }, 50);\
    }, {once: true});\
    </script>";

fn answer(mut stream: TcpStream) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let mut length = 0;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap_or(0) == 0 || header.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length];
    let _ = reader.read_exact(&mut body);
    let page = match line.split_whitespace().nth(1) {
        Some("/app") => APP,
        Some("/signin") => SIGNIN,
        Some("/tab") => TAB,
        Some("/posted") if body == b"rows=all" => "<title>posted</title>",
        _ => "<title>not found</title>",
    };
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
        page.len()
    );
}

fn serve() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || answer(stream));
        }
    });
    base
}

struct Host {
    channel: Channel,
    child: Child,
    profile: PathBuf,
}

const PANE: PaneId = PaneId(1);

impl Host {
    fn start(name: &str) -> Self {
        let profile =
            std::env::temp_dir().join(format!("cagents-popups-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&profile);
        let (ours, theirs) = Channel::pair().unwrap();
        let theirs = transport::above_stdio(theirs.into()).unwrap();
        let number = theirs.as_raw_fd();
        let mut command = Command::new(env!("CARGO_BIN_EXE_cagents-browser"));
        command
            .env(wire::SOCKET_ENV, number.to_string())
            .env("CAGENTS_BROWSER_PROFILE", &profile)
            .env(wire::FRAMES_ENV, wire::SOFTWARE_FRAMES)
            .env(wire::HEADLESS_ENV, "1")
            .env("HOME", profile.join("home"))
            .env_remove("WAYLAND_DISPLAY")
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .env_remove(wire::ROLE_ENV)
            .env_remove(wire::DEVTOOLS_ENV)
            .stdin(Stdio::null())
            .process_group(0);
        // SAFETY: only clears close-on-exec on the inherited socket.
        unsafe {
            command.pre_exec(move || {
                let fd = std::os::fd::BorrowedFd::borrow_raw(number);
                rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::empty())?;
                Ok(())
            });
        }
        let child = command.spawn().expect("start the pane host");
        drop(theirs);
        let host = Self {
            channel: ours,
            child,
            profile,
        };
        host.send(Request::Hello {
            protocol: wire::PROTOCOL_VERSION,
            display: None,
        });
        host.until(|event| matches!(event, Event::Ready { .. }).then_some(()));
        host
    }

    fn open(&self, url: String, profile: Option<agent::Profile>) {
        self.send(Request::Open {
            pane: PANE,
            url,
            size: Size::new(400, 300),
            scale: 1.0,
            hidden: false,
            focused: false,
            profile,
            driven: false,
            software: true,
            scroll: None,
        });
    }

    fn send(&self, request: Request) {
        self.channel.send(&request, &[]).unwrap();
    }

    /// The first event from now that `wanted` picks something from.
    fn until<T>(&self, wanted: impl FnMut(&Event) -> Option<T>) -> T {
        self.within(Duration::from_secs(30), wanted)
            .expect("the pane host didn't say it")
    }

    /// As [`Host::until`], or nothing once `time` has passed.
    fn within<T>(&self, time: Duration, mut wanted: impl FnMut(&Event) -> Option<T>) -> Option<T> {
        let deadline = Instant::now() + time;
        loop {
            match self.channel.try_recv::<Event>() {
                Ok(Some(received)) => {
                    if let Some(found) = wanted(&received.message) {
                        return Some(found);
                    }
                }
                Ok(None) => panic!("the pane host closed its socket"),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => panic!("reading the pane host: {error}"),
            }
        }
    }

    /// Clicks the page, which opens a window at the first click it takes, and
    /// returns that window's address and where it is open. Chromium drops
    /// clicks until it has drawn the page, so it is clicked until it answers.
    fn popup(&self) -> (Option<String>, Option<Opened>) {
        for _ in 0..30 {
            for action in [
                Pointer::Move,
                Pointer::Press {
                    button: MouseButton::Left,
                },
                Pointer::Release {
                    button: MouseButton::Left,
                },
            ] {
                self.send(Request::Pointer {
                    pane: PANE,
                    x: 100.0,
                    y: 100.0,
                    action,
                });
            }
            let popup = self.within(Duration::from_secs(1), |event| match event {
                Event::Popup { pane, url, opened } => {
                    assert_eq!(*pane, PANE);
                    Some((url.clone(), *opened))
                }
                _ => None,
            });
            if let Some(popup) = popup {
                return popup;
            }
        }
        panic!("the page opened no window")
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.channel.shutdown();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !matches!(self.child.try_wait(), Ok(Some(_))) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.profile);
    }
}

fn titled(event: &Event, of: PaneId, wanted: &str) -> bool {
    matches!(event, Event::Title { pane, title: Some(title) } if *pane == of && title == wanted)
}

#[test]
fn a_sign_ins_window_answers_the_page_that_opened_it_and_closes_itself() {
    let base = serve();
    let host = Host::start("signin");
    host.open(format!("{base}/app"), None);
    let (url, opened) = host.popup();
    assert_eq!(url, Some(format!("{base}/signin")));
    let opened = opened.expect("the window is open");
    assert!(opened.window, "it asked for a size, so for a window");
    assert_ne!(opened.pane, PANE);
    let (mut answered, mut closed) = (false, false);
    host.until(|event| {
        answered |= titled(event, PANE, "signed in as ada");
        closed |= matches!(event, Event::Closed { pane } if *pane == opened.pane);
        (answered && closed).then_some(())
    });
}

#[test]
fn a_tab_keeps_the_form_posted_to_it_and_is_closed_to_its_page_once_the_ui_closes_it() {
    let base = serve();
    let host = Host::start("tab");
    host.open(format!("{base}/tab"), None);
    let (_, opened) = host.popup();
    let opened = opened.expect("the tab is open");
    assert!(!opened.window, "it asked for no window of its own");
    host.until(|event| titled(event, opened.pane, "posted").then_some(()));
    host.send(Request::Close { pane: opened.pane });
    let (mut told, mut closed) = (false, false);
    host.until(|event| {
        told |= titled(event, PANE, "tab closed");
        closed |= matches!(event, Event::Closed { pane } if *pane == opened.pane);
        (told && closed).then_some(())
    });
}

#[test]
fn an_agents_page_has_no_window_opened_for_it() {
    let base = serve();
    let host = Host::start("agent");
    let profile = agent::Profile::new("popups-test").expect("a profile name");
    host.open(format!("{base}/app"), Some(profile));
    let (url, opened) = host.popup();
    assert_eq!(url, Some(format!("{base}/signin")));
    assert_eq!(opened, None);
    host.until(|event| titled(event, PANE, "blocked").then_some(()));
}
